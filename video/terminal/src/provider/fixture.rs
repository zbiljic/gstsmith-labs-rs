//! A scripted terminal host for repeatable runs without a real one.
//!
//! A script lists terminals, each with timed steps: a complete screen as
//! rows, a status report, a dropped connection or the terminal's removal.
//! Time runs from the first connection and pauses while disconnected. A
//! drop with `down_ms` keeps the host unreachable that long, like a
//! restarting host.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::{
    Cancel, Descriptor, Kind, ProgramRecord, Provider, ProviderError, ProviderEvent, Session,
    Status, bounded_label,
};
use crate::screen::Screen;

/// Scripts built into the element, by endpoint name.
const BUILT_IN: &[(&str, &str)] = &[
    ("demo", include_str!("../../fixtures/replay/demo.json")),
    ("idle", include_str!("../../fixtures/replay/idle.json")),
    ("flaky", include_str!("../../fixtures/replay/flaky.json")),
];

/// The largest script file read.
const MAX_SCRIPT: u64 = 4 * 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Script {
    terminals: Vec<Terminal>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Terminal {
    id: String,
    #[serde(default)]
    label: Option<String>,
    columns: u16,
    rows: u16,
    steps: Vec<Step>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    at_ms: u64,
    /// A complete screen, one string per row, with ANSI styling.
    #[serde(default)]
    screen: Option<Vec<String>>,
    /// A status for the default record, or `clear`.
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    app: Option<String>,
    #[serde(default)]
    progress: Option<u8>,
    /// For `blocked`: `permission`, `question` or `auth`.
    #[serde(default)]
    kind: Option<String>,
    /// Lose the connection here.
    #[serde(default)]
    drop: bool,
    /// After a drop, refuse connections this long.
    #[serde(default)]
    down_ms: u64,
    /// Remove the terminal for good, with this reason.
    #[serde(default)]
    gone: Option<String>,
}

impl Script {
    /// A built-in script by name, or a script file by absolute path.
    pub fn load(endpoint: &str) -> Result<Self, ProviderError> {
        let name = if endpoint.is_empty() {
            "demo"
        } else {
            endpoint
        };
        let text = if let Some((_, text)) = BUILT_IN.iter().find(|(known, _)| *known == name) {
            (*text).to_owned()
        } else if Path::new(name).is_absolute() {
            let file = std::fs::File::open(name)
                .map_err(|err| ProviderError::Config(format!("cannot open {name}: {err}")))?;
            let mut text = String::new();
            std::io::Read::read_to_string(&mut std::io::Read::take(file, MAX_SCRIPT), &mut text)
                .map_err(|err| ProviderError::Config(format!("cannot read {name}: {err}")))?;
            text
        } else {
            let names: Vec<_> = BUILT_IN.iter().map(|(name, _)| *name).collect();
            return Err(ProviderError::Config(format!(
                "unknown fixture {name:?}: use one of {names:?} or an absolute path"
            )));
        };
        serde_json::from_str(&text)
            .map_err(|err| ProviderError::Config(format!("invalid fixture {name}: {err}")))
    }
}

/// Script position kept across connections.
#[derive(Default)]
struct Position {
    next: usize,
    /// Script time already played.
    played: Duration,
    screen: Option<Screen>,
    /// Connections are refused until then.
    down_until: Option<Instant>,
}

pub struct Fixture {
    script: Arc<Script>,
    terminal: String,
    position: Arc<Mutex<Position>>,
}

impl Fixture {
    pub fn new(endpoint: &str, terminal: &str) -> Result<Self, ProviderError> {
        let script = Script::load(endpoint)?;
        let terminal = if terminal.is_empty() {
            script
                .terminals
                .first()
                .map(|terminal| terminal.id.clone())
                .unwrap_or_default()
        } else {
            terminal.to_owned()
        };
        Ok(Self {
            script: Arc::new(script),
            terminal,
            position: Arc::default(),
        })
    }
}

impl Provider for Fixture {
    fn connect(&self, cancel: &Arc<Cancel>) -> Result<Box<dyn Session>, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        let index = self
            .script
            .terminals
            .iter()
            .position(|terminal| terminal.id == self.terminal)
            .ok_or(ProviderError::Gone("not-found"))?;
        let played = {
            let position = self.position.lock().unwrap_or_else(PoisonError::into_inner);
            if position
                .down_until
                .is_some_and(|until| Instant::now() < until)
            {
                return Err(ProviderError::Unavailable("connect-failed"));
            }
            position.played
        };
        Ok(Box::new(FixtureSession {
            script: Arc::clone(&self.script),
            index,
            position: Arc::clone(&self.position),
            started: Instant::now()
                .checked_sub(played)
                .unwrap_or_else(Instant::now),
        }))
    }

    fn list(&self, _timeout: Duration) -> Result<Vec<Descriptor>, ProviderError> {
        Ok(self
            .script
            .terminals
            .iter()
            .map(|terminal| Descriptor {
                id: terminal.id.clone(),
                label: terminal.label.as_deref().and_then(bounded_label),
                app: None,
                status: None,
                columns: terminal.columns,
                rows: terminal.rows,
            })
            .collect())
    }
}

struct FixtureSession {
    script: Arc<Script>,
    index: usize,
    position: Arc<Mutex<Position>>,
    started: Instant,
}

impl FixtureSession {
    /// Play the steps due by now. Screens only update the position; status
    /// and removal become events, in order.
    fn advance(&mut self) -> Result<Vec<ProviderEvent>, ProviderError> {
        let Some(terminal) = self.script.terminals.get(self.index) else {
            return Err(ProviderError::Gone("not-found"));
        };
        let elapsed = self.started.elapsed();
        let mut position = self.position.lock().unwrap_or_else(PoisonError::into_inner);
        position.played = elapsed;
        let mut events = Vec::new();
        while let Some(step) = terminal.steps.get(position.next) {
            // Deliver what came before a drop first; the drop waits for the
            // next call.
            if Duration::from_millis(step.at_ms) > elapsed || (step.drop && !events.is_empty()) {
                break;
            }
            position.next += 1;
            if let Some(rows) = &step.screen {
                position.screen = Some(Screen::decode(
                    &rows.join("\r\n"),
                    terminal.columns,
                    terminal.rows,
                ));
            }
            if let Some(status) = &step.status {
                let record = Status::parse(status).map(|status| ProgramRecord {
                    status,
                    app: step.app.as_deref().and_then(bounded_label),
                    progress: step.progress.map(|progress| progress.min(100)),
                    kind: step.kind.as_deref().and_then(Kind::parse),
                });
                events.push(ProviderEvent::Status { id: None, record });
            }
            if let Some(reason) = &step.gone {
                events.push(ProviderEvent::Removed(match reason.as_str() {
                    "exited" => "exited",
                    "closed" => "closed",
                    _ => "removed",
                }));
                return Ok(events);
            }
            if step.drop {
                position.screen = None;
                position.down_until = Some(Instant::now() + Duration::from_millis(step.down_ms));
                return Err(ProviderError::Unavailable("fixture-drop"));
            }
        }
        Ok(events)
    }

    /// When the next step is due.
    fn next_step(&self) -> Option<Instant> {
        let terminal = self.script.terminals.get(self.index)?;
        let next = self
            .position
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .next;
        let step = terminal.steps.get(next)?;
        Some(self.started + Duration::from_millis(step.at_ms))
    }
}

impl Session for FixtureSession {
    fn poll(&mut self, cancel: &Arc<Cancel>) -> Result<Vec<ProviderEvent>, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        let mut events = self.advance()?;
        if events
            .iter()
            .any(|event| matches!(event, ProviderEvent::Removed(_)))
        {
            return Ok(events);
        }
        let position = self.position.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(screen) = &position.screen {
            events.push(ProviderEvent::Screen(screen.clone()));
        }
        Ok(events)
    }

    /// Status and removal steps arrive when due; screens wait for a poll,
    /// as with a host that pushes status but not repaints.
    fn wait(
        &mut self,
        deadline: Instant,
        cancel: &Arc<Cancel>,
    ) -> Result<Vec<ProviderEvent>, ProviderError> {
        loop {
            let until = self.next_step().map_or(deadline, |next| next.min(deadline));
            if !cancel.sleep_until(until) {
                return Err(ProviderError::Cancelled);
            }
            let events = self.advance()?;
            if !events.is_empty() || Instant::now() >= deadline {
                return Ok(events);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_scripts_parse() {
        for (name, _) in BUILT_IN {
            let fixture = Fixture::new(name, "").expect(name);
            assert!(
                !fixture.list(Duration::ZERO).expect("list").is_empty(),
                "{name}"
            );
        }
    }

    #[test]
    fn relative_paths_and_unknown_names_are_refused() {
        for endpoint in ["nope", "fixtures/replay/demo.json"] {
            assert!(matches!(
                Fixture::new(endpoint, "").err(),
                Some(ProviderError::Config(_))
            ));
        }
    }

    #[test]
    fn a_drop_resumes_after_the_drop() {
        let fixture = Fixture::new("flaky", "").expect("flaky");
        let cancel = Arc::new(Cancel::default());
        let mut session = fixture.connect(&cancel).expect("connect");
        let events = session.poll(&cancel).expect("first screen");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ProviderEvent::Screen(_)))
        );
        std::thread::sleep(Duration::from_millis(1100));
        assert_eq!(
            session.poll(&cancel).err(),
            Some(ProviderError::Unavailable("fixture-drop"))
        );
        let mut session = fixture.connect(&cancel).expect("reconnect");
        std::thread::sleep(Duration::from_millis(50));
        let events = session.poll(&cancel).expect("after the drop");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ProviderEvent::Screen(_)))
        );
    }

    #[test]
    fn a_host_that_goes_down_refuses_connections_for_a_while() {
        let path = std::env::temp_dir().join(format!("fixture-down-{}.json", std::process::id()));
        std::fs::write(
            &path,
            r#"{"terminals": [{"id": "t", "columns": 4, "rows": 1, "steps": [
                {"at_ms": 0, "screen": ["x"]},
                {"at_ms": 50, "drop": true, "down_ms": 300}]}]}"#,
        )
        .expect("script");
        let fixture = Fixture::new(path.to_str().expect("path"), "").expect("script");
        std::fs::remove_file(&path).expect("cleanup");
        let cancel = Arc::new(Cancel::default());
        let mut session = fixture.connect(&cancel).expect("connect");
        session.poll(&cancel).expect("first screen");
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(
            session.poll(&cancel).err(),
            Some(ProviderError::Unavailable("fixture-drop"))
        );
        assert_eq!(
            fixture.connect(&cancel).err(),
            Some(ProviderError::Unavailable("connect-failed"))
        );
        std::thread::sleep(Duration::from_millis(350));
        fixture.connect(&cancel).expect("back up");
    }

    #[test]
    fn status_before_a_drop_is_delivered_first() {
        let path = std::env::temp_dir().join(format!("fixture-{}.json", std::process::id()));
        std::fs::write(
            &path,
            r#"{"terminals": [{"id": "t", "columns": 4, "rows": 1, "steps": [
                {"at_ms": 0, "screen": ["x"]},
                {"at_ms": 0, "status": "working"},
                {"at_ms": 100, "status": "blocked"},
                {"at_ms": 100, "drop": true}]}]}"#,
        )
        .expect("script");
        let fixture = Fixture::new(path.to_str().expect("path"), "").expect("script");
        std::fs::remove_file(&path).expect("cleanup");
        let cancel = Arc::new(Cancel::default());
        let mut session = fixture.connect(&cancel).expect("connect");
        let status = |events: &[ProviderEvent]| {
            events
                .iter()
                .filter_map(|event| match event {
                    ProviderEvent::Status { record, .. } => {
                        Some(record.as_ref().map(|record| record.status))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            status(&session.poll(&cancel).expect("poll")),
            [Some(Status::Working)]
        );
        let deadline = Instant::now() + Duration::from_secs(1);
        assert_eq!(
            status(&session.wait(deadline, &cancel).expect("blocked")),
            [Some(Status::Blocked)]
        );
        assert_eq!(
            session.wait(deadline, &cancel).err(),
            Some(ProviderError::Unavailable("fixture-drop"))
        );
    }

    #[test]
    fn unknown_terminals_are_gone() {
        let fixture = Fixture::new("demo", "missing").expect("demo");
        assert_eq!(
            fixture
                .connect(&Arc::new(Cancel::default()))
                .err()
                .map(|err| err.to_string()),
            Some("terminal gone: not-found".to_owned())
        );
    }
}
