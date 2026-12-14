//! What a terminal host offers, independent of how it organises
//! workspaces, tabs or panes.

use std::collections::BTreeMap;

pub mod herdr;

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

/// The current report of one program in a terminal. Titles, messages and
/// command arguments are never kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgramRecord {
    pub status: Status,
    /// The program's kind, such as `claude`, when the host names it.
    pub app: Option<String>,
    /// 0 to 100.
    pub progress: Option<u8>,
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
