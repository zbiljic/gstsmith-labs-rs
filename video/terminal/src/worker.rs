//! The capture worker: provider I/O on its own thread, a latest-screen
//! mailbox for the streaming thread, and connection and status reports.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::provider::{Cancel, Provider, ProviderError, ProviderEvent, Records, Session};
use crate::screen::Screen;

const FIRST_RETRY: Duration = Duration::from_millis(250);
const LAST_RETRY: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Live,
    Disconnected,
    Ended,
}

impl ConnectionState {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Live => "live",
            Self::Disconnected => "disconnected",
            Self::Ended => "ended",
        }
    }
}

/// What the worker tells the element.
#[derive(Clone, Debug, PartialEq)]
pub enum Report {
    Connection {
        generation: u64,
        state: ConnectionState,
        reason: Option<&'static str>,
    },
    /// The complete current record set.
    Status {
        generation: u64,
        revision: u64,
        records: Records,
    },
    /// A configuration error: the worker has stopped.
    Fatal(String),
}

/// The latest valid screen, if any.
#[derive(Clone, Debug, Default)]
pub struct Latest {
    pub screen: Option<Arc<Screen>>,
    pub generation: u64,
    /// Increases whenever the screen changes.
    pub revision: u64,
    pub state: Option<ConnectionState>,
}

#[derive(Default)]
pub struct Shared {
    latest: Mutex<Latest>,
    captures: AtomicU64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    #[must_use]
    pub fn latest(&self) -> Latest {
        lock(&self.latest).clone()
    }

    /// Successful reads so far.
    #[must_use]
    pub fn captures(&self) -> u64 {
        self.captures.load(Ordering::Relaxed)
    }
}

type Reporter = Box<dyn Fn(Report) + Send>;

pub struct Worker {
    cancel: Arc<Cancel>,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn spawn(
        provider: Arc<dyn Provider>,
        interval: Duration,
        report: Reporter,
    ) -> std::io::Result<Self> {
        let cancel = Arc::new(Cancel::default());
        let shared = Arc::new(Shared::default());
        let mut run = Run {
            provider,
            interval,
            report,
            cancel: Arc::clone(&cancel),
            shared: Arc::clone(&shared),
            generation: 0,
            records: Records::new(),
            status_revision: 0,
            last_screen: None,
            jitter: seed(),
        };
        let thread = std::thread::Builder::new()
            .name("terminalsrc-capture".to_owned())
            .spawn(move || run.run())?;
        Ok(Self {
            cancel,
            shared,
            thread: Some(thread),
        })
    }

    #[must_use]
    pub fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// Cancel any blocked read and wait for the thread.
    pub fn stop(&mut self) {
        self.cancel.cancel();
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            // The thread panicked; nothing is left to clean up.
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.subsec_nanos());
    u64::from(nanos) | 1
}

enum Outcome {
    /// Reconnect after a backoff, with this reason.
    Lost(&'static str),
    Ended(&'static str),
    Stop,
}

struct Run {
    provider: Arc<dyn Provider>,
    interval: Duration,
    report: Reporter,
    cancel: Arc<Cancel>,
    shared: Arc<Shared>,
    generation: u64,
    records: Records,
    status_revision: u64,
    last_screen: Option<Arc<Screen>>,
    jitter: u64,
}

impl Run {
    fn connection(&self, state: ConnectionState, reason: Option<&'static str>) {
        let mut latest = lock(&self.shared.latest);
        latest.state = Some(state);
        latest.generation = self.generation;
        drop(latest);
        (self.report)(Report::Connection {
            generation: self.generation,
            state,
            reason,
        });
    }

    /// Drop the screen at once, say why, then drop this generation's
    /// records, so a listener never sees the old screen after the news.
    fn invalidate(&mut self, state: ConnectionState, reason: &'static str) {
        lock(&self.shared.latest).screen = None;
        self.last_screen = None;
        self.connection(state, Some(reason));
        if !self.records.is_empty() {
            self.records.clear();
            self.publish_status();
        }
    }

    fn publish_status(&mut self) {
        self.status_revision += 1;
        (self.report)(Report::Status {
            generation: self.generation,
            revision: self.status_revision,
            records: self.records.clone(),
        });
    }

    /// A delay from 250 ms doubling to 5 s, with ±20 % jitter.
    fn backoff(&mut self, attempt: u32) -> Duration {
        let base = FIRST_RETRY
            .saturating_mul(1 << attempt.min(5))
            .min(LAST_RETRY);
        self.jitter ^= self.jitter << 13;
        self.jitter ^= self.jitter >> 7;
        self.jitter ^= self.jitter << 17;
        let permille = 800 + u32::try_from(self.jitter % 401).unwrap_or(0);
        base * permille / 1000
    }

    fn run(&mut self) {
        let mut attempt = 0_u32;
        loop {
            self.generation += 1;
            self.connection(ConnectionState::Connecting, None);
            let outcome = match self.provider.connect(&self.cancel) {
                Ok(session) => self.serve(session, &mut attempt),
                Err(error) => self.failed(&error),
            };
            match outcome {
                Outcome::Stop => return,
                Outcome::Ended(reason) => {
                    self.invalidate(ConnectionState::Ended, reason);
                    return;
                }
                Outcome::Lost(reason) => {
                    self.invalidate(ConnectionState::Disconnected, reason);
                    let delay = self.backoff(attempt);
                    attempt = attempt.saturating_add(1);
                    if !self.cancel.sleep_until(Instant::now() + delay) {
                        return;
                    }
                }
            }
        }
    }

    fn failed(&mut self, error: &ProviderError) -> Outcome {
        match error {
            ProviderError::Cancelled => Outcome::Stop,
            _ if self.cancel.is_cancelled() => Outcome::Stop,
            ProviderError::Unavailable(reason) => Outcome::Lost(reason),
            ProviderError::Gone(reason) => Outcome::Ended(reason),
            ProviderError::Config(message) => {
                lock(&self.shared.latest).screen = None;
                (self.report)(Report::Fatal(message.clone()));
                Outcome::Stop
            }
        }
    }

    fn serve(&mut self, mut session: Box<dyn Session>, attempt: &mut u32) -> Outcome {
        let mut next = Instant::now();
        loop {
            if self.cancel.is_cancelled() {
                return Outcome::Stop;
            }
            if Instant::now() >= next {
                let events = match session.poll(&self.cancel) {
                    Ok(events) => events,
                    Err(error) => return self.failed(&error),
                };
                self.shared.captures.fetch_add(1, Ordering::Relaxed);
                if let Some(outcome) = self.apply(events, attempt) {
                    return outcome;
                }
                // Skip overdue polls instead of catching up.
                next = (next + self.interval).max(Instant::now());
            }
            // Pushed events are applied as they come, between polls.
            let events = match session.wait(next, &self.cancel) {
                Ok(events) => events,
                Err(error) => return self.failed(&error),
            };
            if let Some(outcome) = self.apply(events, attempt) {
                return outcome;
            }
        }
    }

    /// Apply events in order. Every change of the record set is
    /// published on its own; only complete screens are coalesced.
    fn apply(&mut self, events: Vec<ProviderEvent>, attempt: &mut u32) -> Option<Outcome> {
        for event in events {
            match event {
                ProviderEvent::Status { id, record } => {
                    let changed = match record {
                        Some(record) => {
                            self.records.get(&id) != Some(&record) && {
                                self.records.insert(id, record);
                                true
                            }
                        }
                        None => self.records.remove(&id).is_some(),
                    };
                    if changed {
                        self.publish_status();
                    }
                }
                ProviderEvent::Screen(screen) => {
                    if self.last_screen.as_deref() != Some(&screen) {
                        let screen = Arc::new(screen);
                        self.last_screen = Some(Arc::clone(&screen));
                        let mut latest = lock(&self.shared.latest);
                        let first = latest.screen.is_none();
                        latest.screen = Some(screen);
                        latest.revision += 1;
                        drop(latest);
                        if first {
                            *attempt = 0;
                            self.connection(ConnectionState::Live, None);
                        }
                    }
                }
                ProviderEvent::Removed(reason) => return Some(Outcome::Ended(reason)),
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::provider::Status::{Blocked, Done, Working};
    use crate::provider::fixture::Fixture;

    fn reports(provider: Arc<dyn Provider>) -> (Worker, mpsc::Receiver<Report>) {
        let (sender, receiver) = mpsc::channel();
        let sender = Mutex::new(sender);
        let worker = Worker::spawn(
            provider,
            Duration::from_millis(50),
            Box::new(move |report| {
                if lock(&sender).send(report).is_err() {
                    // The test stopped listening.
                }
            }),
        )
        .expect("worker");
        (worker, receiver)
    }

    fn next(receiver: &mpsc::Receiver<Report>) -> Report {
        receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("report")
    }

    #[test]
    fn reports_live_status_loss_and_end() {
        let fixture = Arc::new(Fixture::new("flaky", "").expect("flaky"));
        let (worker, receiver) = reports(fixture);
        let connection = |generation, state, reason| Report::Connection {
            generation,
            state,
            reason,
        };
        assert_eq!(
            next(&receiver),
            connection(1, ConnectionState::Connecting, None)
        );
        let mut seen = Vec::new();
        loop {
            let report = next(&receiver);
            let end = matches!(
                report,
                Report::Connection {
                    state: ConnectionState::Ended,
                    ..
                }
            );
            seen.push(report);
            if end {
                break;
            }
        }
        // The cleared records follow the news of the end.
        seen.extend(receiver.recv_timeout(Duration::from_millis(500)));
        let states: Vec<_> = seen
            .iter()
            .filter_map(|report| match report {
                Report::Connection {
                    generation,
                    state,
                    reason,
                } => Some((*generation, *state, *reason)),
                _ => None,
            })
            .collect();
        assert_eq!(
            states,
            [
                (1, ConnectionState::Live, None),
                (1, ConnectionState::Disconnected, Some("fixture-drop")),
                (2, ConnectionState::Connecting, None),
                (2, ConnectionState::Live, None),
                (2, ConnectionState::Ended, Some("exited")),
            ]
        );
        let statuses: Vec<_> = seen
            .iter()
            .filter_map(|report| match report {
                Report::Status {
                    generation,
                    records,
                    ..
                } => Some((*generation, records.get(&None).map(|record| record.status))),
                _ => None,
            })
            .collect();
        assert_eq!(
            statuses,
            [(1, Some(Working)), (1, None), (2, Some(Done)), (2, None)]
        );
        let latest = worker.shared().latest();
        assert!(latest.screen.is_none(), "ended shows no screen");
        assert_eq!(latest.generation, 2);
        assert_eq!(latest.state, Some(ConnectionState::Ended));
    }

    #[test]
    fn every_status_change_is_reported_in_order() {
        let path = std::env::temp_dir().join(format!("worker-{}.json", std::process::id()));
        let step = |at_ms: u64, status: &str| {
            format!(r#"{{"at_ms": {at_ms}, "status": "{status}", "app": "demo"}}"#)
        };
        let steps = [
            r#"{"at_ms": 0, "screen": ["x"]}"#.to_owned(),
            step(0, "working"),
            step(50, "blocked"),
            step(100, "clear"),
            step(150, "working"),
        ];
        std::fs::write(
            &path,
            format!(
                r#"{{"terminals": [{{"id": "t", "columns": 4, "rows": 1, "steps": [{}]}}]}}"#,
                steps.join(",")
            ),
        )
        .expect("script");
        let fixture = Fixture::new(path.to_str().expect("path"), "").expect("script");
        let (sender, receiver) = mpsc::channel();
        let sender = Mutex::new(sender);
        let mut worker = Worker::spawn(
            Arc::new(fixture),
            // Polls far apart: status must not wait for them.
            Duration::from_secs(5),
            Box::new(move |report| {
                if lock(&sender).send(report).is_err() {
                    // The test stopped listening.
                }
            }),
        )
        .expect("worker");
        let mut statuses = Vec::new();
        while statuses.len() < 4 {
            if let Report::Status { records, .. } = next(&receiver) {
                statuses.push(records.get(&None).map(|record| record.status));
            }
        }
        worker.stop();
        std::fs::remove_file(&path).expect("cleanup");
        assert_eq!(
            statuses,
            [Some(Working), Some(Blocked), None, Some(Working)]
        );
    }

    #[test]
    fn an_unchanged_screen_keeps_its_revision() {
        let fixture = Arc::new(Fixture::new("idle", "").expect("idle"));
        let (mut worker, _receiver) = reports(fixture);
        std::thread::sleep(Duration::from_millis(400));
        let latest = worker.shared().latest();
        assert_eq!(latest.revision, 1);
        assert!(
            worker.shared().captures() >= 4,
            "{}",
            worker.shared().captures()
        );
        let started = Instant::now();
        worker.stop();
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn backoff_grows_to_a_bound_with_jitter() {
        let fixture = Arc::new(Fixture::new("idle", "").expect("idle"));
        let mut run = Run {
            provider: fixture,
            interval: Duration::from_millis(200),
            report: Box::new(|_| {}),
            cancel: Arc::default(),
            shared: Arc::default(),
            generation: 0,
            records: Records::new(),
            status_revision: 0,
            last_screen: None,
            jitter: 1,
        };
        for (attempt, base) in [(0, 250), (1, 500), (3, 2000), (5, 5000), (30, 5000)] {
            let delay = run.backoff(attempt).as_millis();
            assert!(
                delay >= base * 8 / 10 && delay <= base * 12 / 10,
                "{attempt}: {delay}"
            );
        }
    }
}
