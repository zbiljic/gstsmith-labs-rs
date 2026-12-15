//! One scenario every provider must pass, played by a mock of each host
//! from that host's recorded payloads in `fixtures/`.
//!
//! The terminal shows styled, Serbian and wide text and a line about to be
//! erased while its program works; then the line is erased and the program
//! is done; then the program exits. Separately: an unknown terminal, a
//! listing, a cancelled wait and a host that stops.

use std::io::{BufRead as _, BufReader, ErrorKind, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{Cancel, Provider, ProviderError, ProviderEvent, Records, Session, Status};
use crate::screen::{Attrs, Color, Screen};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures");
const TIMEOUT: Duration = Duration::from_secs(2);

fn fixture(path: &str) -> Value {
    let text = std::fs::read_to_string(format!("{FIXTURES}/{path}")).expect("fixture");
    serde_json::from_str(&text).expect("fixture json")
}

/// A mock host: a Unix socket that plays the scenario's steps.
trait Host {
    fn provider(&self, terminal_id: &str) -> Box<dyn Provider>;
    /// The scenario's terminal.
    fn terminal(&self) -> &str;
    /// An ID of the host's form that names no terminal.
    fn unknown(&self) -> &'static str;
    /// Go to the next step: 0 working, 1 done, 2 exited.
    fn advance(&self);
    /// Stop answering and close every connection.
    fn stop(&self);
}

/// What the scenario has seen so far.
#[derive(Default)]
struct Seen {
    records: Records,
    screen: Option<Screen>,
    removed: Option<&'static str>,
}

impl Seen {
    fn apply(&mut self, events: Vec<ProviderEvent>) {
        for event in events {
            match event {
                ProviderEvent::Screen(screen) => self.screen = Some(screen),
                ProviderEvent::Status { id, record } => match record {
                    Some(record) => {
                        self.records.insert(id, record);
                    }
                    None => {
                        self.records.remove(&id);
                    }
                },
                ProviderEvent::Removed(reason) => self.removed = Some(reason),
            }
        }
    }

    fn status(&self) -> Option<Status> {
        self.records.get(&None).map(|record| record.status)
    }

    /// The row the scenario's first line is on.
    fn top(&self) -> Option<u16> {
        let screen = self.screen.as_ref()?;
        (0..screen.rows()).find(|row| screen.row_text(*row).starts_with("bold red"))
    }

    fn row(&self, offset: u16) -> String {
        let (Some(screen), Some(top)) = (&self.screen, self.top()) else {
            return String::new();
        };
        screen.row_text(top + offset)
    }
}

/// Poll and wait until `done`, or fail after a few seconds.
fn until(
    session: &mut Box<dyn Session>,
    cancel: &Arc<Cancel>,
    seen: &mut Seen,
    what: &str,
    done: impl Fn(&Seen) -> bool,
) {
    let started = Instant::now();
    while !done(seen) {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "never saw {what}"
        );
        let events = session.poll(cancel).expect("poll");
        seen.apply(events);
        if done(seen) {
            break;
        }
        let events = session
            .wait(Instant::now() + Duration::from_millis(50), cancel)
            .expect("wait");
        seen.apply(events);
    }
}

fn conformance(host: &dyn Host) {
    let provider = host.provider(host.terminal());
    let cancel = Arc::new(Cancel::default());
    let mut session = provider.connect(&cancel).expect("connect");
    let mut seen = Seen::default();

    until(
        &mut session,
        &cancel,
        &mut seen,
        "the first screen",
        |seen| seen.top().is_some() && seen.status() == Some(Status::Working),
    );
    let record = seen.records.get(&None).expect("default record");
    assert_eq!(record.app.as_deref(), Some("demo"));
    let screen = seen.screen.as_ref().expect("screen");
    let top = seen.top().expect("top");
    let style = screen.cell(0, top).expect("cell").style;
    assert_eq!(style.fg, Color::Indexed(1));
    assert!(style.attrs.contains(Attrs::BOLD));
    assert!(seen.row(0).contains("rgb orange"));
    assert!(seen.row(1).contains("Čačak Đurđevdan šž"));
    assert!(seen.row(1).contains("Ћирилица Љубав Џеп"));
    assert_eq!(seen.row(2), "wide: 中文 ok");
    let wide = screen.cell(6, top + 2).map(|cell| (cell.ch, cell.width));
    assert_eq!(wide, Some(('中', 2)));
    assert_eq!(seen.row(3), "TO BE ERASED");

    host.advance();
    until(
        &mut session,
        &cancel,
        &mut seen,
        "the erased line",
        |seen| seen.row(4) == "counter:    19" && seen.status() == Some(Status::Done),
    );
    assert_eq!(seen.row(3), "", "the erased row is blank");
    assert_eq!(seen.row(5), "done, idle", "rows below keep their place");

    host.advance();
    until(&mut session, &cancel, &mut seen, "the exit", |seen| {
        seen.removed.is_some()
    });
    assert_eq!(seen.removed, Some("exited"));
    drop(session);

    let unknown = host.provider(host.unknown());
    assert_eq!(
        unknown.connect(&cancel).err(),
        Some(ProviderError::Gone("not-found"))
    );

    let listed = provider.list(TIMEOUT).expect("list");
    let terminal = listed
        .iter()
        .find(|terminal| terminal.id == host.terminal())
        .expect("listed");
    assert!(
        terminal.columns >= 80 && terminal.rows >= 23,
        "{terminal:?}"
    );

    // A blocked wait ends as soon as it is cancelled.
    let stopper = Arc::new(Cancel::default());
    let mut session = provider.connect(&stopper).expect("connect again");
    session.poll(&stopper).expect("read before the wait");
    let canceller = {
        let stopper = Arc::clone(&stopper);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            stopper.cancel();
        })
    };
    let started = Instant::now();
    let waited = session.wait(Instant::now() + Duration::from_secs(10), &stopper);
    assert_eq!(waited.err(), Some(ProviderError::Cancelled));
    assert!(started.elapsed() < Duration::from_secs(1));
    canceller.join().expect("canceller");
    drop(session);

    // A host that stops is unavailable, not gone.
    let mut session = provider.connect(&cancel).expect("connect before the stop");
    host.stop();
    let failed = session
        .poll(&cancel)
        .and_then(|_| session.wait(Instant::now() + Duration::from_millis(500), &cancel))
        .and_then(|_| session.poll(&cancel));
    assert!(
        matches!(failed, Err(ProviderError::Unavailable(_))),
        "{failed:?}"
    );
    assert!(matches!(
        provider.connect(&cancel).err(),
        Some(ProviderError::Unavailable(_))
    ));
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A socket path and the state every connection of a mock shares.
struct Mock {
    path: PathBuf,
    step: AtomicUsize,
    stopped: AtomicBool,
    /// Rex: report a resize before the next screen read's reply.
    resize: AtomicBool,
    open: Mutex<Vec<UnixStream>>,
    accept: Mutex<Option<JoinHandle<()>>>,
}

impl Mock {
    fn new(name: &str) -> Arc<Self> {
        static MOCKS: AtomicUsize = AtomicUsize::new(0);
        let serial = MOCKS.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "terminal-conformance-{name}-{}-{serial}.sock",
            std::process::id()
        ));
        if let Err(err) = std::fs::remove_file(&path) {
            drop(err);
        }
        Arc::new(Self {
            path,
            step: AtomicUsize::new(0),
            stopped: AtomicBool::new(false),
            resize: AtomicBool::new(false),
            open: Mutex::new(Vec::new()),
            accept: Mutex::new(None),
        })
    }

    /// Accept connections, each served on its own thread.
    fn serve(self: &Arc<Self>, handle: fn(&Arc<Self>, UnixStream)) {
        let listener = UnixListener::bind(&self.path).expect("bind");
        let mock = Arc::clone(self);
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if mock.stopped.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(stream) = stream else { continue };
                lock(&mock.open).push(stream.try_clone().expect("clone"));
                let mock = Arc::clone(&mock);
                std::thread::spawn(move || handle(&mock, stream));
            }
        });
        *lock(&self.accept) = Some(thread);
    }

    fn step(&self) -> usize {
        self.step.load(Ordering::SeqCst)
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        for stream in lock(&self.open).drain(..) {
            if let Err(err) = stream.shutdown(std::net::Shutdown::Both) {
                drop(err);
            }
        }
        // Wake the accept loop so it sees the stop, then take the socket away.
        if let Ok(stream) = UnixStream::connect(&self.path) {
            drop(stream);
        }
        if let Some(thread) = lock(&self.accept).take() {
            thread.join().expect("accept loop");
        }
        if let Err(err) = std::fs::remove_file(&self.path) {
            drop(err);
        }
    }
}

/// The Herdr TUI socket: one JSON request and one reply per connection,
/// events on a held subscription.
struct MockHerdr(Arc<Mock>);

impl MockHerdr {
    const PANE: &str = "w1:p1";

    fn start() -> Self {
        let mock = Mock::new("herdr");
        mock.serve(Self::handle);
        Self(mock)
    }

    fn handle(mock: &Arc<Mock>, stream: UnixStream) {
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            return;
        }
        let request: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        let method = request.get("method").and_then(Value::as_str).unwrap_or("");
        let pane = request
            .pointer("/params/pane_id")
            .and_then(Value::as_str)
            .unwrap_or(Self::PANE);
        let mut writer = stream;
        let mut send = |value: &Value| {
            let mut text = value.to_string();
            text.push('\n');
            writer.write_all(text.as_bytes()).is_ok()
        };
        if pane != Self::PANE {
            send(&fixture("herdr/pane-not-found.json"));
            return;
        }
        let step = mock.step();
        let status = if step == 0 { "working" } else { "done" };
        match method {
            "pane.get" => {
                let mut reply = fixture("herdr/pane-get.json");
                reply["result"]["pane"]["agent_status"] = Value::from(status);
                send(&reply);
            }
            "pane.layout" => {
                send(&fixture("herdr/pane-layout-split.json"));
            }
            "pane.read" => {
                send(&fixture(if step == 0 {
                    "herdr/pane-read-before-erase.json"
                } else {
                    "herdr/pane-read-after-erase.json"
                }));
            }
            "session.snapshot" => {
                send(&fixture("herdr/session-snapshot.json"));
            }
            "events.subscribe" => {
                if !send(&json!({"id": "sub", "result": {"type": "subscription_started"}})) {
                    return;
                }
                let mut told = step;
                while !mock.stopped.load(Ordering::SeqCst) {
                    let now = mock.step();
                    if now > told {
                        told = now;
                        let data = json!({"pane_id": Self::PANE, "workspace_id": "w1"});
                        let event = if now == 1 {
                            let mut data = data;
                            data["agent"] = Value::from("demo");
                            data["agent_status"] = Value::from("done");
                            json!({"event": "pane.agent_status_changed", "data": data})
                        } else {
                            json!({"event": "pane_exited", "data": data})
                        };
                        if !send(&event) {
                            return;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            _ => {
                send(&json!({"id": "x", "error": {"code": "unknown_method"}}));
            }
        }
    }
}

impl Host for MockHerdr {
    fn provider(&self, terminal_id: &str) -> Box<dyn Provider> {
        let endpoint = self.0.path.to_str().expect("path");
        Box::new(super::herdr::Herdr::new(endpoint, terminal_id, TIMEOUT).expect("herdr"))
    }

    fn terminal(&self) -> &str {
        Self::PANE
    }

    fn unknown(&self) -> &'static str {
        "w1:p9"
    }

    fn advance(&self) {
        self.0.step.fetch_add(1, Ordering::SeqCst);
    }

    fn stop(&self) {
        self.0.stop();
    }
}

/// The Herdr Core socket: JSON lines, frames after a framed `hello`,
/// events on a held plain subscription.
struct MockHerdrCore(Arc<Mock>);

impl MockHerdrCore {
    const TERMINAL: &str = "t1";

    fn start() -> Self {
        let mock = Mock::new("herdr-core");
        mock.serve(Self::handle);
        Self(mock)
    }

    /// The terminal's facts at a step. Its exit reaches the session only
    /// as an event, so the scenario can connect to it again, as to the
    /// other hosts' terminals.
    fn facts(step: usize) -> Value {
        let mut facts = fixture("herdr-core/terminal-get.json")["result"].clone();
        facts["status"]["state"] = Value::from(if step == 0 { "working" } else { "done" });
        facts
    }

    fn error(id: &Value, kind: &str) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": kind,
            "data": {"kind": kind}}})
    }

    fn handle(mock: &Arc<Mock>, stream: UnixStream) {
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            return;
        }
        let request: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let method = request.get("method").and_then(Value::as_str).unwrap_or("");
        let terminal = request
            .pointer("/params/terminal")
            .and_then(Value::as_str)
            .unwrap_or(Self::TERMINAL);
        let mut writer = stream;
        let mut send = |value: &Value| {
            let mut text = value.to_string();
            text.push('\n');
            writer.write_all(text.as_bytes()).is_ok()
        };
        let reply = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
        if terminal != Self::TERMINAL {
            send(&Self::error(&id, "not_found"));
            return;
        }
        match method {
            "hello" => {
                if send(&fixture("herdr-core/hello.json")) {
                    Self::framed(mock, reader);
                }
            }
            "terminal.get" => {
                send(&reply(Self::facts(mock.step())));
            }
            "terminal.list" => {
                send(&fixture("herdr-core/terminal-list.json"));
            }
            "events.subscribe" => {
                let step = mock.step();
                let snapshot = json!({"seq": 2, "terminals": [Self::facts(step)]});
                if !send(&reply(snapshot)) {
                    return;
                }
                // The recorded events of the demo: done, then its exit.
                let recorded: Vec<Value> =
                    std::fs::read_to_string(format!("{FIXTURES}/herdr-core/events.jsonl"))
                        .expect("events")
                        .lines()
                        .map(|line| serde_json::from_str(line).expect("event"))
                        .collect();
                let at = |seq: u64| {
                    recorded
                        .iter()
                        .find(|event| event.pointer("/params/seq") == Some(&Value::from(seq)))
                        .cloned()
                        .expect("recorded event")
                };
                let mut told = step;
                while !mock.stopped.load(Ordering::SeqCst) {
                    let now = mock.step();
                    if now > told {
                        told = now;
                        let event = if now == 1 { at(8) } else { at(11) };
                        if !send(&event) {
                            return;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            _ => {
                send(&Self::error(&id, "method_not_found"));
            }
        }
    }

    /// Frames after `hello`: attaches on channel 0, each answered with
    /// the step's facts and first paint on a channel of its own.
    fn framed(mock: &Arc<Mock>, mut reader: BufReader<UnixStream>) {
        use std::io::Read as _;
        let mut writer = reader.get_ref().try_clone().expect("clone");
        let mut channel = 0_u32;
        loop {
            let mut header = [0_u8; super::herdr_core::HEADER];
            if reader.read_exact(&mut header).is_err() {
                return;
            }
            let (from, kind, length) = super::herdr_core::header(&header).expect("header");
            let mut payload = vec![0_u8; length];
            if reader.read_exact(&mut payload).is_err() {
                return;
            }
            if from != 0 || kind != super::herdr_core::DATA {
                continue;
            }
            let request: Value = serde_json::from_slice(&payload).unwrap_or(Value::Null);
            let id = request.get("id").cloned().unwrap_or(Value::Null);
            let terminal = request.pointer("/params/terminal").and_then(Value::as_str);
            let step = mock.step();
            let mut frames = Vec::new();
            let observe = request.pointer("/params/observe") == Some(&json!(true));
            if !observe {
                // Only an observer leaves the terminal's input alone.
                frames.push((
                    0,
                    Self::error(&id, "invalid_params").to_string().into_bytes(),
                ));
            } else if terminal == Some(Self::TERMINAL) {
                channel += 1;
                let result = json!({"channel": channel, "terminal": Self::facts(step),
                    "automatic_input": true, "resize_notifications": false});
                let reply = json!({"jsonrpc": "2.0", "id": id, "result": result});
                frames.push((0, reply.to_string().into_bytes()));
                let paint = fixture(if step == 0 {
                    "herdr-core/paint-before-erase.json"
                } else {
                    "herdr-core/paint-after-erase.json"
                });
                let paint = paint["data"].as_str().expect("paint").as_bytes().to_vec();
                // In two frames, as a large paint comes.
                let (first, second) = paint.split_at(paint.len() / 2);
                frames.push((channel, first.to_vec()));
                frames.push((channel, second.to_vec()));
            } else {
                frames.push((0, Self::error(&id, "not_found").to_string().into_bytes()));
            }
            for (to, bytes) in frames {
                let frame = super::herdr_core::frame(to, super::herdr_core::DATA, &bytes);
                if writer.write_all(&frame).is_err() {
                    return;
                }
            }
        }
    }
}

impl Host for MockHerdrCore {
    fn provider(&self, terminal_id: &str) -> Box<dyn Provider> {
        let endpoint = self.0.path.to_str().expect("path");
        Box::new(
            super::herdr_core::HerdrCore::new(endpoint, terminal_id, TIMEOUT).expect("herdr core"),
        )
    }

    fn terminal(&self) -> &str {
        Self::TERMINAL
    }

    fn unknown(&self) -> &'static str {
        "t9"
    }

    fn advance(&self) {
        self.0.step.fetch_add(1, Ordering::SeqCst);
    }

    fn stop(&self) {
        self.0.stop();
    }
}

/// The Rex control API: a WebSocket of JSON requests, replies and
/// numbered events.
struct MockRex(Arc<Mock>);

impl MockRex {
    const SESSION: &str = "session:01a27768-570e-79df-9ece-fcf7e31b79eb";
    const BLOCK: &str = "block:01a27768-570e-7a8b-b815-fe09e23296a1";

    fn start() -> Self {
        let mock = Mock::new("rex");
        mock.serve(Self::handle);
        Self(mock)
    }

    fn handle(mock: &Arc<Mock>, stream: UnixStream) {
        let accepted = tungstenite::accept_hdr(stream, subprotocol);
        let Ok(mut socket) = accepted else { return };
        let mut seq = 0_u64;
        let mut attached = false;
        let mut told = mock.step();
        let send = |socket: &mut tungstenite::WebSocket<UnixStream>, value: Value| {
            socket
                .send(tungstenite::Message::text(value.to_string()))
                .is_ok()
        };
        if socket
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(10)))
            .is_err()
        {
            return;
        }
        while !mock.stopped.load(Ordering::SeqCst) {
            let now = mock.step();
            if attached && now > told {
                told = now;
                seq += 1;
                let event = if now == 1 {
                    json!({"name": "program_status_changed", "payload": {
                        "id": "", "reason": "report",
                        "record": {"state": "done", "app": "demo", "updated_at": "x"}}})
                } else {
                    json!({"name": "child_exited", "payload": {"exit_code": 0}})
                };
                let mut fields = event;
                fields["block_id"] = Value::from(Self::BLOCK);
                fields["creator_name"] = Value::from("com.superlogical.terminal");
                let message = json!({"type": "event", "seq": seq, "payload": {
                    "type": "session_event",
                    "payload": {"session_id": Self::SESSION,
                                "event": {"type": "block_event", "payload": fields}}}});
                if !send(&mut socket, message) {
                    return;
                }
            }
            let text = match socket.read() {
                Ok(tungstenite::Message::Text(text)) => text,
                Ok(_) => continue,
                Err(tungstenite::Error::Io(err))
                    if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    continue;
                }
                Err(_) => return,
            };
            let message: Value = serde_json::from_str(text.as_str()).unwrap_or(Value::Null);
            let reply = match message.get("type").and_then(Value::as_str) {
                Some("hello") => json!({"type": "welcome", "protocol": "rex.control.v1",
                    "limits": {"max_message_bytes": 1_048_576}, "api_revision": 31}),
                Some("request") => {
                    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
                    let payload = message.get("payload").cloned().unwrap_or(Value::Null);
                    if method == "session.attach" {
                        attached = true;
                    }
                    if method == "com.superlogical.terminal.format"
                        && mock.resize.swap(false, Ordering::SeqCst)
                    {
                        seq += 1;
                        let resized = json!({"type": "event", "seq": seq, "payload": {
                            "type": "session_event",
                            "payload": {"session_id": Self::SESSION, "event": {
                                "type": "block_event",
                                "payload": {"block_id": Self::BLOCK,
                                    "creator_name": "com.superlogical.terminal",
                                    "name": "size_changed",
                                    "payload": {"columns": 80, "rows": 20}}}}}});
                        if !send(&mut socket, resized) {
                            return;
                        }
                    }
                    let mut reply = json!({"type": "response", "id": message["id"], "seq": seq});
                    match Self::answer(method, &payload, mock.step()) {
                        Ok(result) => reply["payload"] = result,
                        Err(code) => {
                            reply["error"] = json!({"code": code, "message": code, "status": 404});
                        }
                    }
                    reply
                }
                _ => continue,
            };
            if !send(&mut socket, reply) {
                return;
            }
        }
    }

    fn answer(method: &str, payload: &Value, step: usize) -> Result<Value, &'static str> {
        let block = payload.get("block_id").and_then(Value::as_str);
        if block.is_some_and(|block| block != Self::BLOCK) {
            return Err("not_found");
        }
        Ok(match method {
            "target.resolve" => {
                let query = payload.pointer("/queries/0").and_then(Value::as_str);
                if query == Some(Self::BLOCK) {
                    json!({"results": [{"query": Self::BLOCK, "status": "resolved",
                        "target": {"kind": "session", "session_id": Self::SESSION, "label": "fixtures"}}]})
                } else {
                    json!({"results": [{"query": query, "status": "not_found", "reason": "none"}]})
                }
            }
            "session.attach" => {
                json!({"client_id": "client:1", "view": {}})
            }
            "session.attach_all" => {
                json!({"sessions": [{"session_id": Self::SESSION, "label": "fixtures"}]})
            }
            "session.list_blocks" => fixture("rex/session-list-blocks.json"),
            "session.describe_block" => json!({"block": {"block_id": Self::BLOCK, "label": "build",
                "creator_name": "com.superlogical.terminal", "placement": "placed"}}),
            "com.superlogical.terminal.size" => fixture("rex/size.json"),
            "com.superlogical.terminal.format" => fixture(if step == 0 {
                "rex/format-before-erase.json"
            } else {
                "rex/format-after-erase.json"
            }),
            "com.superlogical.terminal.program_status" => {
                if step == 0 {
                    fixture("rex/program-status.json")
                } else {
                    json!({"records": [{"state": "done", "app": "demo", "updated_at": "x"}]})
                }
            }
            _ => return Err("method_not_found"),
        })
    }
}

#[expect(
    clippy::result_large_err,
    clippy::unnecessary_wraps,
    reason = "the callback type tungstenite asks for"
)]
fn subprotocol(
    _request: &tungstenite::handshake::server::Request,
    mut response: tungstenite::handshake::server::Response,
) -> Result<tungstenite::handshake::server::Response, tungstenite::handshake::server::ErrorResponse>
{
    response.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        tungstenite::http::HeaderValue::from_static("rex.control.v1"),
    );
    Ok(response)
}

impl Host for MockRex {
    fn provider(&self, terminal_id: &str) -> Box<dyn Provider> {
        let endpoint = self.0.path.to_str().expect("path");
        Box::new(super::rex::Rex::new(endpoint, terminal_id, TIMEOUT).expect("rex"))
    }

    fn terminal(&self) -> &str {
        Self::BLOCK
    }

    fn unknown(&self) -> &'static str {
        "block:01a20000-0000-7000-8000-000000000000"
    }

    fn advance(&self) {
        self.0.step.fetch_add(1, Ordering::SeqCst);
    }

    fn stop(&self) {
        self.0.stop();
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_file(&self.path) {
            drop(err);
        }
    }
}

#[test]
fn herdr_conforms() {
    conformance(&MockHerdr::start());
}

#[test]
fn rex_conforms() {
    conformance(&MockRex::start());
}

#[test]
fn herdr_core_conforms() {
    conformance(&MockHerdrCore::start());
}

/// A resize between the size and the screen read drops that screen.
#[test]
fn rex_skips_a_screen_read_across_a_resize() {
    let host = MockRex::start();
    let provider = host.provider(host.terminal());
    let cancel = Arc::new(Cancel::default());
    let mut session = provider.connect(&cancel).expect("connect");
    let screens = |events: Vec<ProviderEvent>| {
        events
            .iter()
            .filter(|event| matches!(event, ProviderEvent::Screen(_)))
            .count()
    };
    assert_eq!(screens(session.poll(&cancel).expect("poll")), 1);
    host.0.resize.store(true, Ordering::SeqCst);
    assert_eq!(screens(session.poll(&cancel).expect("across")), 0);
    assert_eq!(screens(session.poll(&cancel).expect("after")), 1);
    drop(session);
    host.stop();
}

/// The same fixtures through the pure decoders: one grid each, same rows.
#[test]
fn both_fixtures_decode_to_the_same_rows() {
    let herdr = super::herdr::screen(
        &serde_json::from_value::<super::herdr::Read>(
            fixture("herdr/pane-read-after-erase.json")["result"]["read"].clone(),
        )
        .expect("read"),
        80,
        23,
    );
    let rex = super::rex::screen(
        fixture("rex/format-after-erase.json")["content"]
            .as_str()
            .expect("content"),
        80,
        24,
    );
    let rows = |screen: &Screen| -> Vec<String> {
        let top = (0..screen.rows())
            .find(|row| screen.row_text(*row).starts_with("bold red"))
            .expect("top");
        (top..top + 6).map(|row| screen.row_text(row)).collect()
    };
    assert_eq!(rows(&herdr), rows(&rex));
    let full = super::rex::screen(
        fixture("rex/format-fullscreen.json")["content"]
            .as_str()
            .expect("content"),
        80,
        24,
    );
    assert_eq!(full.row_text(0), "", "leading blank rows are kept");
    assert_eq!(full.row_text(21), "#!/bin/sh");
    assert_eq!(full.row_text(23), "demo.sh (END)");
}
