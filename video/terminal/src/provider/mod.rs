//! What a terminal host offers, independent of how it organises
//! workspaces, tabs or panes.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

#[cfg(test)]
#[cfg(unix)]
mod conformance;
pub mod fixture;
pub mod herdr;
pub mod herdr_core;
pub mod rex;

/// A program's reported state, in the vocabulary of OSC 7501.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Idle,
    Working,
    Blocked,
    Done,
    Error,
}

impl Status {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Error => "error",
        }
    }

    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "idle" => Self::Idle,
            "working" => Self::Working,
            "blocked" => Self::Blocked,
            "done" => Self::Done,
            "error" => Self::Error,
            _ => return None,
        })
    }
}

/// What a blocked program waits for, in the vocabulary of OSC 7501.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Permission,
    Question,
    /// A password, token or other credential.
    Auth,
}

impl Kind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
            Self::Auth => "auth",
        }
    }

    /// A kind this crate does not know is left out, as OSC 7501 asks.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "permission" => Self::Permission,
            "question" => Self::Question,
            "auth" => Self::Auth,
            _ => return None,
        })
    }
}

/// The current report of one program in a terminal. Titles, messages and
/// command arguments are never kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgramRecord {
    pub status: Status,
    /// The program's kind, such as `claude`, when the host names it.
    pub app: Option<String>,
    /// 0 to 100.
    pub progress: Option<u8>,
    /// For `blocked`, what the program waits for, when it says.
    pub kind: Option<Kind>,
}

/// Records of one terminal generation by record ID. `None` is the
/// default record.
pub type Records = BTreeMap<Option<String>, ProgramRecord>;

/// The longest record ID or app name kept.
pub const MAX_LABEL: usize = 64;

/// Keep a label short and printable.
#[must_use]
pub fn bounded_label(text: &str) -> Option<String> {
    let text: String = text
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_LABEL)
        .collect();
    (!text.is_empty()).then_some(text)
}

/// The longest OSC 7501 sequence, and so the longest record ID.
const MAX_RECORD_ID: usize = 4096;

/// A record ID: the root record's is empty or left out. IDs are kept
/// whole, so two records never merge into one.
#[must_use]
pub fn record_id(id: Option<&str>) -> Option<String> {
    id.filter(|id| !id.is_empty()).map(|id| {
        let id: String = id.chars().filter(|c| !c.is_control()).collect();
        let mut end = id.len().min(MAX_RECORD_ID);
        while !id.is_char_boundary(end) {
            end -= 1;
        }
        id.get(..end).unwrap_or_default().to_owned()
    })
}

/// One change seen by a provider session.
#[derive(Clone, Debug, PartialEq)]
pub enum ProviderEvent {
    /// A complete screen.
    Screen(crate::screen::Screen),
    /// Replace one record, or remove it with `None`.
    Status {
        id: Option<String>,
        record: Option<ProgramRecord>,
    },
    /// The terminal is gone for good; the reason is a short code.
    Removed(&'static str),
}

/// A provider failure. `Config` is the operator's to fix; the others may
/// pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderError {
    Config(String),
    /// The host could not be reached or stopped answering; a short code.
    Unavailable(&'static str),
    /// The terminal does not exist, or another one took its place.
    Gone(&'static str),
    /// Shutdown interrupted the request.
    Cancelled,
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(message) => write!(f, "{message}"),
            Self::Unavailable(code) => write!(f, "provider unavailable: {code}"),
            Self::Gone(code) => write!(f, "terminal gone: {code}"),
            Self::Cancelled => write!(f, "cancelled"),
        }
    }
}

impl std::error::Error for ProviderError {}

/// A terminal a provider can show, for discovery. No titles, paths or
/// command lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Descriptor {
    /// The ID to select it with.
    pub id: String,
    /// A label the operator gave it, if any.
    pub label: Option<String>,
    pub app: Option<String>,
    pub status: Option<Status>,
    pub columns: u16,
    pub rows: u16,
}

/// A connected terminal: one generation.
pub trait Session: Send {
    /// Read the terminal now. Returns at least a screen on success. Status
    /// comes before the screen it goes with: a connection's first poll
    /// reports the current records first, which a recovered hold relies on.
    fn poll(&mut self, cancel: &Arc<Cancel>) -> Result<Vec<ProviderEvent>, ProviderError>;

    /// Wait until `deadline` for pushed events, returning as soon as there
    /// are some.
    fn wait(
        &mut self,
        deadline: Instant,
        cancel: &Arc<Cancel>,
    ) -> Result<Vec<ProviderEvent>, ProviderError>;
}

/// A terminal host and the terminal selected on it.
pub trait Provider: Send + Sync {
    /// Connect to the selected terminal.
    fn connect(&self, cancel: &Arc<Cancel>) -> Result<Box<dyn Session>, ProviderError>;

    /// The terminals this host offers, within `timeout`.
    fn list(&self, timeout: Duration) -> Result<Vec<Descriptor>, ProviderError>;
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

type Closer = Box<dyn Fn() + Send>;

/// Cancels a worker: wakes its sleeps and shuts down the connections it
/// has open, so a blocked read returns at once.
#[derive(Default)]
pub struct Cancel {
    cancelled: AtomicBool,
    next: AtomicU64,
    open: Mutex<HashMap<u64, Closer>>,
    sleep: Mutex<()>,
    wake: Condvar,
}

/// Unregisters a connection when dropped.
pub struct OpenGuard {
    cancel: Arc<Cancel>,
    id: u64,
}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        lock(&self.cancel.open).remove(&self.id);
    }
}

impl Cancel {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        for close in lock(&self.open).values() {
            close();
        }
        let _sleeping = lock(&self.sleep);
        self.wake.notify_all();
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Register a way to close a connection while it is in use.
    pub fn open(self: &Arc<Self>, close: Closer) -> Result<OpenGuard, ProviderError> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        lock(&self.open).insert(id, close);
        let guard = OpenGuard {
            cancel: Arc::clone(self),
            id,
        };
        if self.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        Ok(guard)
    }

    /// Sleep until `deadline`; false when cancelled first.
    pub fn sleep_until(&self, deadline: Instant) -> bool {
        let mut guard = lock(&self.sleep);
        while !self.is_cancelled() {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return true;
            };
            guard = self
                .wake
                .wait_timeout(guard, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        false
    }
}
