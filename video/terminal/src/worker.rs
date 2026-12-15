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

/// How a hold of the last screen ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldOutcome {
    /// A fresh screen of the same terminal replaced it.
    Recovered,
    /// The grace period passed: the slate is shown.
    Expired,
    /// A confirmed end or a configuration error dropped it.
    Cleared,
}

impl HoldOutcome {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Recovered => "recovered",
            Self::Expired => "expired",
            Self::Cleared => "cleared",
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
        /// On `Disconnected`: how long the last screen stays shown, zero
        /// when it is dropped now.
        hold: Option<Duration>,
    },
    /// A hold of the screen read in `generation` ended.
    Hold {
        generation: u64,
        outcome: HoldOutcome,
    },
    /// The complete record set of the screen on show: during a hold, the
    /// held screen's, until the hold ends.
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
    /// The current connection generation.
    pub generation: u64,
    /// The generation whose read produced `screen`.
    pub screen_generation: u64,
    /// Increases whenever the screen changes.
    pub revision: u64,
    pub state: Option<ConnectionState>,
    /// While the connection is lost, the screen is shown until then.
    pub held_until: Option<Instant>,
}

impl Latest {
    /// The screen to show at `now`: none once a hold has run out, even
    /// before the worker notices.
    #[must_use]
    pub fn shown(&self, now: Instant) -> Option<&Arc<Screen>> {
        if self.held_until.is_some_and(|until| now >= until) {
            None
        } else {
            self.screen.as_ref()
        }
    }
}

#[derive(Default)]
pub struct Shared {
    latest: Mutex<Latest>,
    captures: AtomicU64,
    holds: AtomicU64,
    hold_expiries: AtomicU64,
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

    /// Holds begun so far.
    #[must_use]
    pub fn holds(&self) -> u64 {
        self.holds.load(Ordering::Relaxed)
    }

    /// Holds that ended in the slate.
    #[must_use]
    pub fn hold_expiries(&self) -> u64 {
        self.hold_expiries.load(Ordering::Relaxed)
    }
}

type Reporter = Box<dyn Fn(Report) + Send>;

pub struct Worker {
    cancel: Arc<Cancel>,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    /// `grace` is how long the last screen stays shown after a transient
    /// loss; zero drops it at once.
    pub fn spawn(
        provider: Arc<dyn Provider>,
        interval: Duration,
        grace: Duration,
        report: Reporter,
    ) -> std::io::Result<Self> {
        let cancel = Arc::new(Cancel::default());
        let shared = Arc::new(Shared::default());
        let mut run = Run {
            provider,
            interval,
            grace,
            report,
            cancel: Arc::clone(&cancel),
            shared: Arc::clone(&shared),
            generation: 0,
            records: Records::new(),
            changed_since_read: false,
            posted: (0, Records::new()),
            status_revision: 0,
            last_screen: None,
            live_posted: false,
            held: None,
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

/// The last screen kept on show through a loss.
#[derive(Clone, Copy)]
struct Held {
    /// The generation that read it.
    generation: u64,
    until: Instant,
}

struct Run {
    provider: Arc<dyn Provider>,
    interval: Duration,
    grace: Duration,
    report: Reporter,
    cancel: Arc<Cancel>,
    shared: Arc<Shared>,
    generation: u64,
    /// This generation's records, as the provider reported them.
    records: Records,
    /// The records changed after the last screen read: the screen on show
    /// may not match them.
    changed_since_read: bool,
    /// The record set last posted, and the generation it came from.
    posted: (u64, Records),
    status_revision: u64,
    last_screen: Option<Arc<Screen>>,
    /// `live` was posted for this generation.
    live_posted: bool,
    held: Option<Held>,
    jitter: u64,
}

impl Run {
    fn connection(&self, state: ConnectionState, reason: Option<&'static str>) {
        self.connection_held(state, reason, None);
    }

    fn connection_held(
        &self,
        state: ConnectionState,
        reason: Option<&'static str>,
        hold: Option<Duration>,
    ) {
        let mut latest = lock(&self.shared.latest);
        latest.state = Some(state);
        latest.generation = self.generation;
        drop(latest);
        (self.report)(Report::Connection {
            generation: self.generation,
            state,
            reason,
            hold,
        });
    }

    /// Drop the screen, and any hold of it, at once.
    fn clear_screen(&mut self) {
        let mut latest = lock(&self.shared.latest);
        latest.screen = None;
        latest.held_until = None;
        drop(latest);
        self.last_screen = None;
        if let Some(held) = self.held.take() {
            (self.report)(Report::Hold {
                generation: held.generation,
                outcome: HoldOutcome::Cleared,
            });
        }
    }

    fn clear_records(&mut self) {
        self.records.clear();
        self.publish_status();
    }

    /// Drop the screen at once, say why, then drop this generation's
    /// records, so a listener never sees the old screen after the news.
    fn invalidate(&mut self, state: ConnectionState, reason: &'static str) {
        self.clear_screen();
        let hold = (state == ConnectionState::Disconnected).then_some(Duration::ZERO);
        self.connection_held(state, Some(reason), hold);
        self.clear_records();
    }

    /// A transient loss: keep the last screen and its records on show for
    /// the grace period, counted from the first loss since a fresh screen,
    /// or drop them at once when there is no screen or no grace. A screen
    /// whose records changed after it was read is not held either: either
    /// one may be ahead, such as a login prompt drawn before it is reported
    /// or reported cleared before it is redrawn.
    fn lose(&mut self, reason: &'static str) {
        let now = Instant::now();
        self.expire_hold_at(now);
        let mut latest = lock(&self.shared.latest);
        let unmatched = self.held.is_none() && self.changed_since_read;
        if self.grace.is_zero() || latest.shown(now).is_none() || unmatched {
            drop(latest);
            self.invalidate(ConnectionState::Disconnected, reason);
            return;
        }
        let held = *self.held.get_or_insert_with(|| {
            self.shared.holds.fetch_add(1, Ordering::Relaxed);
            Held {
                generation: latest.screen_generation,
                until: now + self.grace,
            }
        });
        latest.held_until = Some(held.until);
        drop(latest);
        // The next generation's first screen is always taken, even when
        // it matches.
        self.last_screen = None;
        self.connection_held(
            ConnectionState::Disconnected,
            Some(reason),
            Some(held.until.saturating_duration_since(now)),
        );
        // The lost generation's records go; the held ones stay posted.
        self.clear_records();
    }

    /// Show the slate once a hold has run out.
    fn expire_hold(&mut self) {
        self.expire_hold_at(Instant::now());
    }

    fn expire_hold_at(&mut self, now: Instant) {
        let Some(held) = self.held else {
            return;
        };
        if now < held.until {
            return;
        }
        self.held = None;
        let mut latest = lock(&self.shared.latest);
        latest.screen = None;
        latest.held_until = None;
        drop(latest);
        self.shared.hold_expiries.fetch_add(1, Ordering::Relaxed);
        (self.report)(Report::Hold {
            generation: held.generation,
            outcome: HoldOutcome::Expired,
        });
        // The held records go with the held screen.
        self.publish_status();
    }

    /// Sleep until `deadline`, ending a hold on time on the way; false
    /// when cancelled first.
    fn sleep_until(&mut self, deadline: Instant) -> bool {
        if let Some(held) = self.held
            && held.until < deadline
        {
            if !self.cancel.sleep_until(held.until) {
                return false;
            }
            self.expire_hold();
        }
        self.cancel.sleep_until(deadline)
    }

    /// Post the record set when it changed. During a hold the held
    /// screen's set stays posted, since it describes the screen on show.
    /// When the hold ends the current set replaces it, even an equal one,
    /// so that a listener that drops records with their generation keeps
    /// them.
    fn publish_status(&mut self) {
        if self.held.is_some() {
            return;
        }
        let (generation, posted) = &self.posted;
        let older = *generation != self.generation && !posted.is_empty();
        if *posted == self.records && !older {
            return;
        }
        self.posted = (self.generation, self.records.clone());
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
        self.connect_until_stopped();
        // Nothing held outlives the worker.
        let mut latest = lock(&self.shared.latest);
        latest.screen = None;
        latest.held_until = None;
    }

    fn connect_until_stopped(&mut self) {
        let mut attempt = 0_u32;
        loop {
            self.generation += 1;
            self.live_posted = false;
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
                    self.lose(reason);
                    let delay = self.backoff(attempt);
                    attempt = attempt.saturating_add(1);
                    if !self.sleep_until(Instant::now() + delay) {
                        return;
                    }
                }
            }
        }
    }

    fn failed(&mut self, error: &ProviderError) -> Outcome {
        if *error == ProviderError::Cancelled || self.cancel.is_cancelled() {
            return Outcome::Stop;
        }
        // Like a read, a failure that returns after the hold ran out finds
        // the slate already shown.
        self.expire_hold();
        match error {
            ProviderError::Cancelled => Outcome::Stop,
            ProviderError::Unavailable(reason) => Outcome::Lost(reason),
            ProviderError::Gone(reason) => Outcome::Ended(reason),
            ProviderError::Config(message) => {
                self.clear_screen();
                self.clear_records();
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
            self.expire_hold();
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
            // Pushed events are applied as they come, between polls. A
            // hold ends on time.
            let until = self.held.map_or(next, |held| held.until.min(next));
            let events = match session.wait(until, &self.cancel) {
                Ok(events) => events,
                Err(error) => return self.failed(&error),
            };
            if let Some(outcome) = self.apply(events, attempt) {
                return outcome;
            }
        }
    }

    /// Apply events in order. Every change of the record set is
    /// published on its own, except during a hold; only complete screens
    /// are coalesced.
    fn apply(&mut self, events: Vec<ProviderEvent>, attempt: &mut u32) -> Option<Outcome> {
        // A read that returns after the hold ran out does not recover it:
        // the slate has been shown.
        self.expire_hold();
        for event in events {
            match event {
                ProviderEvent::Status { id, record } => {
                    let previous = match &record {
                        Some(record) => self.records.insert(id, record.clone()),
                        None => self.records.remove(&id),
                    };
                    // Even a change that is undone before the next read
                    // may have been drawn in between.
                    self.changed_since_read |= previous != record;
                    self.publish_status();
                }
                ProviderEvent::Screen(screen) => {
                    // The deadline may have passed while earlier events
                    // were reported.
                    self.expire_hold();
                    self.changed_since_read = false;
                    if self.last_screen.as_deref() != Some(&screen) {
                        let recovered = self.held.take();
                        // This generation's records, reported before its
                        // screen, replace the held ones before it shows.
                        self.publish_status();
                        let screen = Arc::new(screen);
                        self.last_screen = Some(Arc::clone(&screen));
                        let mut latest = lock(&self.shared.latest);
                        latest.screen = Some(screen);
                        latest.screen_generation = self.generation;
                        latest.held_until = None;
                        latest.revision += 1;
                        drop(latest);
                        if !self.live_posted {
                            self.live_posted = true;
                            *attempt = 0;
                            self.connection(ConnectionState::Live, None);
                        }
                        if let Some(held) = recovered {
                            (self.report)(Report::Hold {
                                generation: held.generation,
                                outcome: HoldOutcome::Recovered,
                            });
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
        reports_with_grace(provider, Duration::ZERO)
    }

    fn reports_with_grace(
        provider: Arc<dyn Provider>,
        grace: Duration,
    ) -> (Worker, mpsc::Receiver<Report>) {
        reports_with(provider, Duration::from_millis(50), grace)
    }

    fn reports_with(
        provider: Arc<dyn Provider>,
        interval: Duration,
        grace: Duration,
    ) -> (Worker, mpsc::Receiver<Report>) {
        let (sender, receiver) = mpsc::channel();
        let sender = Mutex::new(sender);
        let worker = Worker::spawn(
            provider,
            interval,
            grace,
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
            hold: None,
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
                    ..
                } => Some((*generation, *state, *reason)),
                _ => None,
            })
            .collect();
        assert!(
            !seen
                .iter()
                .any(|report| matches!(report, Report::Hold { .. })),
            "no hold without grace"
        );
        assert!(seen.iter().any(|report| matches!(
            report,
            Report::Connection {
                state: ConnectionState::Disconnected,
                hold: Some(Duration::ZERO),
                ..
            }
        )));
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
            Duration::ZERO,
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
            grace: Duration::ZERO,
            report: Box::new(|_| {}),
            cancel: Arc::default(),
            shared: Arc::default(),
            generation: 0,
            records: Records::new(),
            changed_since_read: false,
            posted: (0, Records::new()),
            status_revision: 0,
            last_screen: None,
            live_posted: false,
            held: None,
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

    /// Reports until `done` accepts one.
    fn until(
        receiver: &mpsc::Receiver<Report>,
        mut done: impl FnMut(&Report) -> bool,
    ) -> Vec<Report> {
        let mut seen = Vec::new();
        loop {
            let report = next(receiver);
            let end = done(&report);
            seen.push(report);
            if end {
                return seen;
            }
        }
    }

    fn script(name: &str, steps: &str) -> Fixture {
        let path = std::env::temp_dir().join(format!("worker-{}-{name}.json", std::process::id()));
        std::fs::write(
            &path,
            format!(
                r#"{{"terminals": [{{"id": "t", "columns": 4, "rows": 1, "steps": [{steps}]}}]}}"#
            ),
        )
        .expect("script");
        let fixture = Fixture::new(path.to_str().expect("path"), "").expect("script");
        std::fs::remove_file(&path).expect("cleanup");
        fixture
    }

    fn is_lost(report: &Report) -> bool {
        matches!(
            report,
            Report::Connection {
                state: ConnectionState::Disconnected,
                ..
            }
        )
    }

    #[test]
    fn a_short_loss_holds_the_screen_until_the_next_one() {
        let fixture = Arc::new(Fixture::new("flaky", "").expect("flaky"));
        let (worker, receiver) = reports_with_grace(fixture, Duration::from_secs(2));
        let seen = until(&receiver, is_lost);
        assert_eq!(
            seen.last(),
            Some(&Report::Connection {
                generation: 1,
                state: ConnectionState::Disconnected,
                reason: Some("fixture-drop"),
                hold: Some(Duration::from_secs(2)),
            })
        );
        let latest = worker.shared().latest();
        assert!(latest.screen.is_some(), "still shown after the loss");
        assert_eq!(latest.screen_generation, 1);
        let seen = until(&receiver, |report| matches!(report, Report::Hold { .. }));
        let order: Vec<_> = seen
            .iter()
            .filter_map(|report| match report {
                Report::Connection {
                    generation, state, ..
                } => Some(format!("{generation} {}", state.as_str())),
                Report::Hold {
                    generation,
                    outcome,
                } => Some(format!("hold {generation} {}", outcome.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(order, ["2 connecting", "2 live", "hold 1 recovered"]);
        assert_eq!(worker.shared().latest().screen_generation, 2);
        assert_eq!(worker.shared().holds(), 1);
        assert_eq!(worker.shared().hold_expiries(), 0);
    }

    #[test]
    fn without_grace_a_loss_drops_the_screen_and_holds_nothing() {
        let fixture = Arc::new(Fixture::new("flaky", "").expect("flaky"));
        let (worker, receiver) = reports(fixture);
        let seen = until(&receiver, is_lost);
        assert!(matches!(
            seen.last(),
            Some(Report::Connection {
                hold: Some(Duration::ZERO),
                ..
            })
        ));
        let seen = until(&receiver, |report| {
            matches!(
                report,
                Report::Connection {
                    state: ConnectionState::Live,
                    ..
                }
            )
        });
        assert!(
            !seen
                .iter()
                .any(|report| matches!(report, Report::Hold { .. }))
        );
        assert_eq!(worker.shared().holds(), 0);
    }

    #[test]
    fn a_hold_expires_after_the_grace_period() {
        let fixture = script(
            "expire",
            r#"{"at_ms": 0, "screen": ["x"]},
               {"at_ms": 100, "drop": true, "down_ms": 1500},
               {"at_ms": 200, "screen": ["y"]}"#,
        );
        let (worker, receiver) = reports_with_grace(Arc::new(fixture), Duration::from_millis(300));
        until(&receiver, is_lost);
        let lost = Instant::now();
        assert!(worker.shared().latest().screen.is_some());
        let seen = until(&receiver, |report| matches!(report, Report::Hold { .. }));
        let waited = lost.elapsed();
        assert_eq!(
            seen.last(),
            Some(&Report::Hold {
                generation: 1,
                outcome: HoldOutcome::Expired,
            })
        );
        assert!(
            waited >= Duration::from_millis(280),
            "expired after {waited:?}"
        );
        assert!(
            waited < Duration::from_millis(1000),
            "expired after {waited:?}"
        );
        assert!(
            worker.shared().latest().screen.is_none(),
            "the slate is shown"
        );
        assert_eq!(worker.shared().hold_expiries(), 1);
    }

    #[test]
    fn an_end_during_a_hold_clears_it_first() {
        let fixture = script(
            "gone",
            r#"{"at_ms": 0, "screen": ["x"]},
               {"at_ms": 100, "drop": true},
               {"at_ms": 200, "gone": "exited"}"#,
        );
        let (worker, receiver) = reports_with_grace(Arc::new(fixture), Duration::from_secs(2));
        until(&receiver, is_lost);
        let seen = until(&receiver, |report| {
            matches!(
                report,
                Report::Connection {
                    state: ConnectionState::Ended,
                    ..
                }
            )
        });
        let tail: Vec<_> = seen.iter().rev().take(2).rev().cloned().collect();
        assert_eq!(
            tail,
            [
                Report::Hold {
                    generation: 1,
                    outcome: HoldOutcome::Cleared,
                },
                Report::Connection {
                    generation: 2,
                    state: ConnectionState::Ended,
                    reason: Some("exited"),
                    hold: None,
                },
            ]
        );
        assert!(worker.shared().latest().screen.is_none());
    }

    /// Reports as short lines, for checking their order.
    fn lines(reports: &[Report]) -> Vec<String> {
        reports
            .iter()
            .map(|report| match report {
                Report::Connection {
                    generation, state, ..
                } => format!("{generation} {}", state.as_str()),
                Report::Hold {
                    generation,
                    outcome,
                } => format!("hold {generation} {}", outcome.as_str()),
                Report::Status {
                    generation,
                    records,
                    ..
                } => {
                    let statuses: Vec<_> = records
                        .values()
                        .map(|record| record.status.as_str())
                        .collect();
                    format!("status {generation} [{}]", statuses.join(", "))
                }
                Report::Fatal(_) => "fatal".to_owned(),
            })
            .collect()
    }

    #[test]
    fn a_held_screen_keeps_its_records_until_a_fresh_one() {
        // The host reports the current status again on reconnecting.
        let fixture = script(
            "held-records",
            r#"{"at_ms": 0, "screen": ["x"]},
               {"at_ms": 0, "status": "blocked"},
               {"at_ms": 100, "drop": true},
               {"at_ms": 100, "status": "blocked"},
               {"at_ms": 100, "screen": ["y"]}"#,
        );
        let (_worker, receiver) = reports_with_grace(Arc::new(fixture), Duration::from_secs(2));
        let seen = until(&receiver, |report| matches!(report, Report::Hold { .. }));
        // The second set is posted although it is equal: it belongs to
        // the new generation, and it comes before the screen it describes.
        assert_eq!(
            lines(&seen),
            [
                "1 connecting",
                "status 1 [blocked]",
                "1 live",
                "1 disconnected",
                "2 connecting",
                "status 2 [blocked]",
                "2 live",
                "hold 1 recovered",
            ]
        );
    }

    /// Lines for a terminal whose status changes after 100 ms, pushed with
    /// no read before the connection drops at 200 ms.
    fn changed_before_a_drop(name: &str, before: &str, pushed: &[&str]) -> Vec<String> {
        let mut steps = vec![
            r#"{"at_ms": 0, "screen": ["x"]}"#.to_owned(),
            format!(r#"{{"at_ms": 0, "status": "{before}"}}"#),
            r#"{"at_ms": 50, "screen": ["y"]}"#.to_owned(),
        ];
        for (index, status) in pushed.iter().enumerate() {
            let at_ms = 100 + 20 * index;
            steps.push(format!(r#"{{"at_ms": {at_ms}, "status": "{status}"}}"#));
        }
        let last = pushed.last().expect("a change");
        steps.extend([
            r#"{"at_ms": 200, "drop": true}"#.to_owned(),
            format!(r#"{{"at_ms": 200, "status": "{last}"}}"#),
            r#"{"at_ms": 200, "screen": ["y"]}"#.to_owned(),
        ]);
        let fixture = script(name, &steps.join(","));
        let (worker, receiver) = reports_with(
            Arc::new(fixture),
            Duration::from_secs(5),
            Duration::from_secs(2),
        );
        let seen = until(&receiver, |report| {
            matches!(
                report,
                Report::Connection {
                    generation: 2,
                    state: ConnectionState::Live,
                    ..
                }
            )
        });
        assert!(seen.iter().any(|report| matches!(
            report,
            Report::Connection {
                state: ConnectionState::Disconnected,
                hold: Some(Duration::ZERO),
                ..
            }
        )));
        assert_eq!(worker.shared().holds(), 0);
        lines(&seen)
    }

    #[test]
    fn a_status_change_since_the_last_read_drops_the_screen_at_once() {
        // A prompt cleared from the status before its screen was read again.
        assert_eq!(
            changed_before_a_drop("cleared-unread", "blocked", &["working"]),
            [
                "1 connecting",
                "status 1 [blocked]",
                "1 live",
                "status 1 [working]",
                "1 disconnected",
                "status 1 []",
                "2 connecting",
                "status 2 [working]",
                "2 live",
            ]
        );
        // A prompt read on screen before it was reported.
        assert_eq!(
            changed_before_a_drop("reported-unread", "working", &["blocked"]),
            [
                "1 connecting",
                "status 1 [working]",
                "1 live",
                "status 1 [blocked]",
                "1 disconnected",
                "status 1 []",
                "2 connecting",
                "status 2 [blocked]",
                "2 live",
            ]
        );
        // A prompt reported and cleared between reads: the screen read
        // before may show it.
        assert_eq!(
            changed_before_a_drop("undone-unread", "working", &["blocked", "working"]),
            [
                "1 connecting",
                "status 1 [working]",
                "1 live",
                "status 1 [blocked]",
                "status 1 [working]",
                "1 disconnected",
                "status 1 []",
                "2 connecting",
                "status 2 [working]",
                "2 live",
            ]
        );
    }

    #[test]
    fn an_expired_hold_drops_its_records_with_the_screen() {
        let fixture = script(
            "expired-records",
            r#"{"at_ms": 0, "screen": ["x"]},
               {"at_ms": 0, "status": "blocked"},
               {"at_ms": 100, "drop": true, "down_ms": 1500},
               {"at_ms": 100, "status": "blocked"},
               {"at_ms": 100, "screen": ["y"]}"#,
        );
        let (worker, receiver) = reports_with_grace(Arc::new(fixture), Duration::from_millis(300));
        until(&receiver, is_lost);
        let mut seen = until(&receiver, |report| matches!(report, Report::Hold { .. }));
        assert_eq!(
            seen.last(),
            Some(&Report::Hold {
                generation: 1,
                outcome: HoldOutcome::Expired,
            })
        );
        seen.extend(until(&receiver, |report| {
            matches!(report, Report::Status { .. })
        }));
        let lines = lines(&seen);
        let statuses: Vec<_> = lines
            .iter()
            .filter(|line| line.starts_with("status"))
            .collect();
        assert_eq!(statuses.len(), 1, "{lines:?}");
        assert!(statuses[0].ends_with(" []"), "{lines:?}");
        assert!(
            lines.last().is_some_and(|line| line.ends_with(" []")),
            "{lines:?}"
        );
        assert!(worker.shared().latest().screen.is_none());
    }

    #[test]
    fn an_end_during_a_hold_drops_its_records_after_the_news() {
        let fixture = script(
            "ended-records",
            r#"{"at_ms": 0, "screen": ["x"]},
               {"at_ms": 0, "status": "blocked"},
               {"at_ms": 100, "drop": true},
               {"at_ms": 200, "gone": "exited"}"#,
        );
        let (_worker, receiver) = reports_with_grace(Arc::new(fixture), Duration::from_secs(2));
        until(&receiver, is_lost);
        let seen = until(&receiver, |report| matches!(report, Report::Status { .. }));
        assert_eq!(
            lines(&seen),
            ["2 connecting", "hold 1 cleared", "2 ended", "status 2 []"]
        );
    }

    /// Connects once to a scripted terminal, then finds the configuration
    /// broken.
    struct Misconfigured {
        fixture: Fixture,
        connects: AtomicU64,
    }

    impl Provider for Misconfigured {
        fn connect(&self, cancel: &Arc<Cancel>) -> Result<Box<dyn Session>, ProviderError> {
            if self.connects.fetch_add(1, Ordering::Relaxed) == 0 {
                self.fixture.connect(cancel)
            } else {
                Err(ProviderError::Config("broken".to_owned()))
            }
        }

        fn list(
            &self,
            _timeout: Duration,
        ) -> Result<Vec<crate::provider::Descriptor>, ProviderError> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn a_configuration_error_during_a_hold_drops_its_records() {
        let provider = Arc::new(Misconfigured {
            fixture: script(
                "misconfigured",
                r#"{"at_ms": 0, "screen": ["x"]},
                   {"at_ms": 0, "status": "blocked"},
                   {"at_ms": 100, "drop": true}"#,
            ),
            connects: AtomicU64::new(0),
        });
        let (_worker, receiver) = reports_with_grace(provider, Duration::from_secs(2));
        let seen = until(&receiver, |report| matches!(report, Report::Fatal(_)));
        assert_eq!(
            lines(&seen),
            [
                "1 connecting",
                "status 1 [blocked]",
                "1 live",
                "1 disconnected",
                "2 connecting",
                "hold 1 cleared",
                "status 2 []",
                "fatal",
            ]
        );
    }

    /// The second connection's first read blocks past the grace period,
    /// then succeeds, or finds the terminal gone.
    struct Late {
        connects: AtomicU64,
        gone: bool,
    }

    struct LateSession {
        first: bool,
        gone: bool,
        polls: u32,
    }

    impl Provider for Late {
        fn connect(&self, _cancel: &Arc<Cancel>) -> Result<Box<dyn Session>, ProviderError> {
            let first = self.connects.fetch_add(1, Ordering::Relaxed) == 0;
            Ok(Box::new(LateSession {
                first,
                gone: self.gone,
                polls: 0,
            }))
        }

        fn list(
            &self,
            _timeout: Duration,
        ) -> Result<Vec<crate::provider::Descriptor>, ProviderError> {
            Ok(Vec::new())
        }
    }

    impl Session for LateSession {
        fn poll(&mut self, cancel: &Arc<Cancel>) -> Result<Vec<ProviderEvent>, ProviderError> {
            self.polls += 1;
            if self.first && self.polls > 1 {
                return Err(ProviderError::Unavailable("closed"));
            }
            if !self.first
                && self.polls == 1
                && !cancel.sleep_until(Instant::now() + Duration::from_millis(700))
            {
                return Err(ProviderError::Cancelled);
            }
            if !self.first && self.gone {
                return Err(ProviderError::Gone("not-found"));
            }
            Ok(vec![ProviderEvent::Screen(Screen::decode("x", 4, 1))])
        }

        fn wait(
            &mut self,
            deadline: Instant,
            cancel: &Arc<Cancel>,
        ) -> Result<Vec<ProviderEvent>, ProviderError> {
            if cancel.sleep_until(deadline) {
                Ok(Vec::new())
            } else {
                Err(ProviderError::Cancelled)
            }
        }
    }

    /// Connection and hold reports after the loss, until `last`.
    fn late(gone: bool, last: ConnectionState) -> (Worker, Vec<String>) {
        let late = Arc::new(Late {
            connects: AtomicU64::new(0),
            gone,
        });
        let (worker, receiver) = reports_with_grace(late, Duration::from_millis(400));
        until(&receiver, is_lost);
        let seen = until(
            &receiver,
            |report| matches!(report, Report::Connection { state, .. } if *state == last),
        );
        let mut order: Vec<_> = seen
            .iter()
            .filter_map(|report| match report {
                Report::Connection {
                    generation, state, ..
                } => Some(format!("{generation} {}", state.as_str())),
                Report::Hold {
                    generation,
                    outcome,
                } => Some(format!("hold {generation} {}", outcome.as_str())),
                Report::Status { .. } | Report::Fatal(_) => None,
            })
            .collect();
        order.extend(
            receiver
                .recv_timeout(Duration::from_millis(200))
                .map(|report| format!("then {report:?}")),
        );
        (worker, order)
    }

    #[test]
    fn a_read_that_returns_after_the_grace_period_does_not_recover() {
        let (worker, order) = late(false, ConnectionState::Live);
        assert_eq!(order, ["2 connecting", "hold 1 expired", "2 live"]);
        assert_eq!(worker.shared().hold_expiries(), 1);
    }

    #[test]
    fn an_end_found_after_the_grace_period_is_an_expiry() {
        let (worker, order) = late(true, ConnectionState::Ended);
        assert_eq!(order, ["2 connecting", "hold 1 expired", "2 ended"]);
        assert_eq!(worker.shared().hold_expiries(), 1);
    }
}
