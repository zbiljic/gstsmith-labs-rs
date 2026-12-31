#![cfg(unix)]
#![expect(
    clippy::expect_used,
    reason = "test setup and assertions require successful GStreamer operations"
)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gst::prelude::*;
use serde_json::json;

const BACKGROUND: [u8; 4] = [0x18, 0x14, 0x10, 0xff];

fn init() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        gst::init().expect("GStreamer");
        gstterminal::plugin_register_static().expect("register terminalsrc");
    });
}

/// How the mock Herdr server answers.
#[derive(Clone)]
struct Pane {
    text: String,
    status: &'static str,
    terminal_id: &'static str,
    /// Accept requests for this method (`*` for any) and never answer.
    stall: Option<&'static str>,
    /// Close connections for this method without answering.
    hang_up: Option<&'static str>,
    /// Mark reads as truncated.
    truncated: bool,
    /// The next read comes from another terminal that takes the pane.
    replace_on_read: bool,
    /// Close this many subscriptions after they start, as Herdr does to a
    /// reader that falls behind, each after this delay.
    drop_subscriptions: u32,
    drop_after: Duration,
    /// The event types of every subscription so far.
    subscribed: Vec<String>,
}

/// A Herdr TUI socket that serves one pane, `w1:p1`, of 20 × 4 cells.
struct MockHerdr {
    path: PathBuf,
    pane: Arc<Mutex<Pane>>,
    stop: Arc<AtomicBool>,
    held: Arc<Mutex<Vec<UnixStream>>>,
    requests: Arc<AtomicU64>,
    thread: Option<std::thread::JoinHandle<()>>,
}

fn reply(id: &serde_json::Value, result: &serde_json::Value) -> Vec<u8> {
    let mut line = serde_json::to_vec(&json!({"id": id, "result": result})).expect("json");
    line.push(b'\n');
    line
}

impl MockHerdr {
    fn path(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("tsrc-{}-{name}.sock", std::process::id()));
        if path.exists() {
            std::fs::remove_file(&path).expect("stale socket");
        }
        path
    }

    fn start(path: PathBuf, pane: Arc<Mutex<Pane>>) -> Self {
        let listener = UnixListener::bind(&path).expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let held = Arc::new(Mutex::new(Vec::new()));
        let requests = Arc::new(AtomicU64::new(0));
        let thread = {
            let (stop, held, pane, requests) =
                (stop.clone(), held.clone(), pane.clone(), requests.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            stream.set_nonblocking(false).expect("blocking");
                            requests.fetch_add(1, Ordering::SeqCst);
                            held.lock()
                                .expect("held")
                                .push(stream.try_clone().expect("clone"));
                            let pane = pane.clone();
                            std::thread::spawn(move || serve(stream, &pane));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            })
        };
        Self {
            path,
            pane,
            stop,
            held,
            requests,
            thread: Some(thread),
        }
    }

    /// Stop listening and drop every open connection.
    fn shut_down(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        self.stop.store(true, Ordering::SeqCst);
        thread.join().expect("mock thread");
        for stream in self.held.lock().expect("held").drain(..) {
            drop(stream.shutdown(std::net::Shutdown::Both));
        }
        drop(std::fs::remove_file(&self.path));
    }

    fn restart(&mut self) {
        self.shut_down();
        *self = Self::start(self.path.clone(), self.pane.clone());
    }
}

impl Drop for MockHerdr {
    fn drop(&mut self) {
        self.shut_down();
    }
}

fn serve(stream: UnixStream, shared: &Mutex<Pane>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut line = String::new();
    let hold = |mut reader: BufReader<UnixStream>| {
        // Hold the connection open without answering.
        let mut rest = Vec::new();
        drop(std::io::Read::read_to_end(&mut reader, &mut rest));
    };
    if reader.read_line(&mut line).is_err() {
        return hold(reader);
    }
    let request: serde_json::Value = serde_json::from_str(&line).expect("request");
    let id = request.get("id").expect("id");
    let method = request.get("method").and_then(serde_json::Value::as_str);
    let pane = {
        let mut shared = shared.lock().expect("pane");
        let pane = shared.clone();
        if pane.replace_on_read && method == Some("pane.read") {
            shared.terminal_id = "term_2";
            "\x1b[42m                    ".clone_into(&mut shared.text);
            shared.replace_on_read = false;
            Pane {
                text: shared.text.clone(),
                ..pane
            }
        } else {
            pane
        }
    };
    if pane
        .stall
        .is_some_and(|stall| stall == "*" || Some(stall) == method)
    {
        return hold(reader);
    }
    if pane.hang_up.is_some_and(|hang_up| Some(hang_up) == method) {
        drop(stream.shutdown(std::net::Shutdown::Both));
        return;
    }
    let info = json!({
        "pane_id": "w1:p1", "terminal_id": pane.terminal_id, "workspace_id": "w1",
        "tab_id": "w1:t1", "focused": false, "agent": "demo", "agent_status": pane.status,
        "label": "build", "title": "secret title",
        "scroll": {"offset_from_bottom": 0, "max_offset_from_bottom": 0, "viewport_rows": 4},
        "revision": 0,
    });
    let layout = json!({"workspace_id": "w1", "tab_id": "w1:t1", "zoomed": false,
        "area": {"x": 0, "y": 0, "width": 20, "height": 4}, "focused_pane_id": "w1:p1",
        "panes": [{"pane_id": "w1:p1", "focused": true,
                   "rect": {"x": 0, "y": 0, "width": 20, "height": 4}}],
        "splits": []});
    let answer = match method {
        Some("pane.get") => reply(id, &json!({"type": "pane_info", "pane": info})),
        Some("pane.layout") => reply(id, &json!({"type": "pane_layout", "layout": layout})),
        Some("pane.read") => reply(
            id,
            &json!({"type": "pane_read", "read": {"pane_id": "w1:p1", "workspace_id": "w1",
                "tab_id": "w1:t1", "source": "visible", "format": "ansi",
                "text": pane.text, "revision": 0, "truncated": pane.truncated}}),
        ),
        Some("session.snapshot") => reply(
            id,
            &json!({"type": "session_snapshot", "snapshot": {"version": "0", "protocol": 22,
                "workspaces": [], "tabs": [], "panes": [info], "layouts": [layout],
                "agents": []}}),
        ),
        Some("events.subscribe") => {
            let close = {
                let mut shared = shared.lock().expect("pane");
                let types = request
                    .pointer("/params/subscriptions")
                    .and_then(serde_json::Value::as_array)
                    .expect("subscriptions")
                    .iter()
                    .filter_map(|sub| sub.get("type")?.as_str().map(str::to_owned));
                shared.subscribed.extend(types);
                let close = (shared.drop_subscriptions > 0).then_some(shared.drop_after);
                shared.drop_subscriptions = shared.drop_subscriptions.saturating_sub(1);
                close
            };
            let mut stream = stream;
            stream
                .write_all(&reply(id, &json!({"type": "subscription_started"})))
                .expect("subscribed");
            if let Some(after) = close {
                std::thread::sleep(after);
                drop(stream.shutdown(std::net::Shutdown::Both));
            }
            return hold(reader);
        }
        _ => {
            let mut line =
                serde_json::to_vec(&json!({"id": id, "error": {"code": "invalid_request",
                    "message": "unknown"}}))
                .expect("json");
            line.push(b'\n');
            line
        }
    };
    let mut stream = stream;
    drop(stream.write_all(&answer));
}

fn pane(text: &str) -> Arc<Mutex<Pane>> {
    Arc::new(Mutex::new(Pane {
        text: text.to_owned(),
        status: "working",
        terminal_id: "term_1",
        stall: None,
        hang_up: None,
        truncated: false,
        replace_on_read: false,
        drop_subscriptions: 0,
        drop_after: Duration::ZERO,
        subscribed: Vec::new(),
    }))
}

struct Run {
    pipeline: gst::Pipeline,
    src: gst::Element,
    sink: gst_app::AppSink,
}

fn pipeline(source: &str) -> Run {
    init();
    let pipeline = gst::parse::launch(&format!(
        "terminalsrc name=src {source} ! appsink name=sink sync=false max-buffers=4 drop=true"
    ))
    .expect("pipeline")
    .downcast::<gst::Pipeline>()
    .expect("pipeline");
    let src = pipeline.by_name("src").expect("src");
    let sink = pipeline
        .by_name("sink")
        .expect("sink")
        .downcast::<gst_app::AppSink>()
        .expect("appsink");
    Run {
        pipeline,
        src,
        sink,
    }
}

impl Run {
    fn pull(&self) -> gst::Sample {
        self.sink
            .try_pull_sample(gst::ClockTime::from_seconds(3))
            .expect("a frame")
    }

    fn stat(&self, field: &str) -> u64 {
        self.src
            .property::<gst::Structure>("stats")
            .get::<u64>(field)
            .expect("stat")
    }

    /// Element messages from the source, until `done` accepts one.
    fn messages_until(
        &self,
        timeout: Duration,
        mut done: impl FnMut(&gst::StructureRef) -> bool,
    ) -> Vec<gst::Structure> {
        let bus = self.pipeline.bus().expect("bus");
        let deadline = Instant::now() + timeout;
        let mut seen = Vec::new();
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            // Keep frames flowing while waiting.
            drop(self.sink.try_pull_sample(gst::ClockTime::ZERO));
            let Some(message) = bus.timed_pop_filtered(
                gst::ClockTime::from_mseconds(
                    u64::try_from(left.as_millis().min(50)).unwrap_or(50),
                ),
                &[gst::MessageType::Element, gst::MessageType::Error],
            ) else {
                continue;
            };
            let failed = matches!(message.view(), gst::MessageView::Error(_));
            assert!(!failed, "pipeline error: {message:?}");
            if let Some(structure) = message.structure() {
                seen.push(structure.to_owned());
                if done(structure) {
                    return seen;
                }
            }
        }
        assert!(Instant::now() < deadline, "timed out; saw {seen:?}");
        seen
    }
}

fn connection(structure: &gst::StructureRef) -> Option<(u64, String)> {
    (structure.name() == "terminal-connection").then(|| {
        (
            structure.get::<u64>("generation").expect("generation"),
            structure.get::<String>("state").expect("state"),
        )
    })
}

fn is_slate(sample: &gst::Sample) -> bool {
    let buffer = sample.buffer().expect("buffer");
    let map = buffer.map_readable().expect("map");
    map.as_slice()
        .as_chunks::<4>()
        .0
        .iter()
        .all(|pixel| *pixel == BACKGROUND)
}

#[test]
fn negotiates_defaults_and_reuses_an_unchanged_frame() {
    let run = pipeline("provider=fixture endpoint=idle");
    run.pipeline.set_state(gst::State::Playing).expect("play");
    let first = run.pull();
    let caps = first.caps().expect("caps");
    let info = gst_video::VideoInfo::from_caps(caps).expect("video info");
    assert_eq!((info.width(), info.height()), (1280, 720));
    assert_eq!(info.format(), gst_video::VideoFormat::Bgra);
    assert_eq!(info.fps(), gst::Fraction::new(15, 1));
    let mut last = first.buffer().expect("buffer").pts().expect("pts");
    // Each PTS is the start of its frame on the 15 fps timeline.
    let boundary = |buffer: &gst::BufferRef| {
        let index = u128::from(buffer.offset());
        u64::try_from(index * 1_000_000_000 / 15).expect("time")
    };
    let mut previous_memory = None;
    let mut shared = 0;
    // Let the screen arrive, then count redraws over the next 2 s.
    for _ in 0..8 {
        last = run.pull().buffer().expect("buffer").pts().expect("pts");
    }
    let redraws = run.stat("redraws");
    for _ in 0..30 {
        let sample = run.pull();
        let buffer = sample.buffer().expect("buffer");
        let pts = buffer.pts().expect("pts");
        assert!(pts > last, "{pts} after {last}");
        assert_eq!(pts.nseconds(), boundary(buffer), "on a frame boundary");
        last = pts;
        let memory = buffer.peek_memory(0).map_readable().expect("map").as_ptr() as usize;
        if previous_memory == Some(memory) {
            shared += 1;
        }
        previous_memory = Some(memory);
    }
    assert_eq!(
        run.stat("redraws"),
        redraws,
        "an unchanged screen is not redrawn"
    );
    assert!(shared >= 28, "frames share pixel memory ({shared})");
    assert!(
        run.stat("captures") >= 8,
        "captures {}",
        run.stat("captures")
    );
    assert_eq!(run.stat("revisions"), 1);
    assert!(run.stat("frames") >= 39);
    run.pipeline.set_state(gst::State::Null).expect("stop");
}

#[test]
fn a_herdr_pane_goes_live_drops_and_comes_back() {
    let pane = pane("\x1b[42mhello\x1b[0m");
    let mut herdr = MockHerdr::start(MockHerdr::path("live"), pane);
    let run = pipeline(&format!(
        "provider=herdr endpoint={} terminal-id=w1:p1 capture-rate=20 disconnect-grace-ms=0",
        herdr.path.display()
    ));
    run.pipeline.set_state(gst::State::Playing).expect("play");
    let (mut live, mut reported) = (false, false);
    let seen = run.messages_until(Duration::from_secs(5), |s| {
        live |= connection(s) == Some((1, "live".to_owned()));
        reported |= s.name() == "terminal-status";
        live && reported
    });
    assert_eq!(connection(&seen[0]), Some((1, "connecting".to_owned())));
    let status = seen
        .iter()
        .find(|s| s.name() == "terminal-status")
        .expect("status");
    let records = status.get::<gst::Array>("records").expect("records");
    let record = records
        .first()
        .expect("a record")
        .get::<gst::Structure>()
        .expect("record");
    assert_eq!(record.get::<String>("status").expect("status"), "working");
    assert_eq!(record.get::<String>("app").expect("app"), "demo");
    assert!(!record.has_field("title"), "titles stay private");
    std::thread::sleep(Duration::from_millis(200));
    for _ in 0..4 {
        drop(run.pull());
    }
    let frame = run.pull();
    assert!(!is_slate(&frame), "the pane is drawn");

    herdr.shut_down();
    let seen = run.messages_until(Duration::from_secs(5), |s| {
        connection(s).is_some_and(|(_, state)| state == "disconnected")
    });
    let lost = seen.last().expect("lost");
    assert_eq!(lost.get::<u64>("generation").expect("generation"), 1);
    assert!(lost.has_field("reason"));
    assert_eq!(lost.get::<u64>("hold-ms").expect("hold-ms"), 0);
    let cleared = run.messages_until(Duration::from_secs(1), |s| s.name() == "terminal-status");
    let cleared = cleared.last().expect("records cleared after the loss");
    assert!(
        cleared
            .get::<gst::Array>("records")
            .expect("records")
            .is_empty()
    );
    std::thread::sleep(Duration::from_millis(200));
    for _ in 0..4 {
        drop(run.pull());
    }
    assert!(is_slate(&run.pull()), "a lost pane is not shown");

    herdr.restart();
    let seen = run.messages_until(Duration::from_secs(10), |s| {
        connection(s).is_some_and(|(_, state)| state == "live")
    });
    let (generation, _) = connection(seen.last().expect("live")).expect("connection");
    assert!(generation >= 2, "a new generation after the loss");
    std::thread::sleep(Duration::from_millis(200));
    for _ in 0..4 {
        drop(run.pull());
    }
    assert!(!is_slate(&run.pull()), "the pane is back");
    run.pipeline.set_state(gst::State::Null).expect("stop");
}

#[test]
fn a_closed_subscription_is_a_gap_not_a_loss() {
    let pane = pane("hello");
    // The first subscription closes as soon as it starts.
    pane.lock().expect("pane").drop_subscriptions = 1;
    let herdr = MockHerdr::start(MockHerdr::path("gap"), pane.clone());
    let run = pipeline(&format!(
        "provider=herdr endpoint={} terminal-id=w1:p1 capture-rate=2",
        herdr.path.display()
    ));
    run.pipeline.set_state(gst::State::Playing).expect("play");
    run.messages_until(Duration::from_secs(5), |s| {
        connection(s) == Some((1, "live".to_owned()))
    });
    // A second one replaces it.
    let deadline = Instant::now() + Duration::from_secs(5);
    while pane.lock().expect("pane").subscribed.len() < 6 && Instant::now() < deadline {
        drop(run.sink.try_pull_sample(gst::ClockTime::from_mseconds(50)));
    }
    let bus = run.pipeline.bus().expect("bus");
    while let Some(message) = bus.pop_filtered(&[gst::MessageType::Element]) {
        let structure = message.structure().expect("structure");
        assert!(
            connection(structure).is_none(),
            "no connection change: {structure:?}"
        );
    }
    let subscribed = pane.lock().expect("pane").subscribed.clone();
    assert_eq!(subscribed.len(), 6, "subscribed twice: {subscribed:?}");
    assert!(
        !subscribed.iter().any(|kind| kind == "layout.updated"),
        "the session-wide layout stream is not subscribed"
    );
    assert_eq!(run.stat("generation"), 1);
    assert!(!is_slate(&run.pull()), "the pane stays on screen");
    run.pipeline.set_state(gst::State::Null).expect("stop");
}

#[test]
fn a_subscription_that_keeps_closing_is_a_loss() {
    let pane = pane("hello");
    {
        let mut pane = pane.lock().expect("pane");
        pane.drop_subscriptions = 2;
        pane.drop_after = Duration::from_millis(300);
    }
    let herdr = MockHerdr::start(MockHerdr::path("closing"), pane);
    let run = pipeline(&format!(
        "provider=herdr endpoint={} terminal-id=w1:p1 capture-rate=2",
        herdr.path.display()
    ));
    run.pipeline.set_state(gst::State::Playing).expect("play");
    let seen = run.messages_until(Duration::from_secs(5), |s| {
        connection(s).is_some_and(|(_, state)| state == "disconnected")
    });
    let lost = seen.last().expect("lost");
    assert_eq!(lost.get::<u64>("generation").expect("generation"), 1);
    assert_eq!(
        lost.get::<String>("reason").expect("reason"),
        "events-closed"
    );
    run.pipeline.set_state(gst::State::Null).expect("stop");
}

#[test]
fn a_request_closed_before_its_reply_is_closed() {
    let pane = pane("hello");
    pane.lock().expect("pane").hang_up = Some("pane.read");
    let herdr = MockHerdr::start(MockHerdr::path("hangup"), pane);
    let run = pipeline(&format!(
        "provider=herdr endpoint={} terminal-id=w1:p1 capture-rate=2",
        herdr.path.display()
    ));
    run.pipeline.set_state(gst::State::Playing).expect("play");
    let seen = run.messages_until(Duration::from_secs(5), |s| {
        connection(s).is_some_and(|(_, state)| state == "disconnected")
    });
    let lost = seen.last().expect("lost");
    assert_eq!(lost.get::<u64>("generation").expect("generation"), 1);
    assert_eq!(lost.get::<String>("reason").expect("reason"), "closed");
    run.pipeline.set_state(gst::State::Null).expect("stop");
}

#[test]
fn another_terminal_under_the_same_pane_id_ends_the_source() {
    let pane = pane("hello");
    let herdr = MockHerdr::start(MockHerdr::path("replaced"), pane.clone());
    let run = pipeline(&format!(
        "provider=herdr endpoint={} terminal-id=w1:p1 capture-rate=20",
        herdr.path.display()
    ));
    run.pipeline.set_state(gst::State::Playing).expect("play");
    run.messages_until(Duration::from_secs(5), |s| {
        connection(s) == Some((1, "live".to_owned()))
    });
    pane.lock().expect("pane").terminal_id = "term_2";
    let seen = run.messages_until(Duration::from_secs(5), |s| {
        connection(s).is_some_and(|(_, state)| state == "ended")
    });
    let ended = seen.last().expect("ended");
    assert_eq!(ended.get::<String>("reason").expect("reason"), "replaced");
    run.pipeline.set_state(gst::State::Null).expect("stop");
}

#[test]
fn a_blocked_read_is_cancelled_on_shutdown() {
    let pane = pane("hello");
    pane.lock().expect("pane").stall = Some("*");
    let herdr = MockHerdr::start(MockHerdr::path("silent"), pane);
    let run = pipeline(&format!(
        "provider=herdr endpoint={} terminal-id=w1:p1",
        herdr.path.display()
    ));
    run.pipeline.set_state(gst::State::Playing).expect("play");
    assert!(is_slate(&run.pull()), "nothing to show yet");
    let deadline = Instant::now() + Duration::from_secs(1);
    while herdr.requests.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        herdr.requests.load(Ordering::SeqCst),
        1,
        "one read is pending"
    );
    let started = Instant::now();
    run.pipeline.set_state(gst::State::Null).expect("stop");
    let took = started.elapsed();
    assert!(took < Duration::from_millis(500), "shutdown took {took:?}");
}

#[test]
fn pausing_and_restarting_keep_timestamps_increasing() {
    let run = pipeline("provider=fixture endpoint=idle");
    for _ in 0..2 {
        run.pipeline.set_state(gst::State::Playing).expect("play");
        let mut last = None;
        for round in 0..3 {
            for _ in 0..4 {
                let pts = run.pull().buffer().expect("buffer").pts().expect("pts");
                assert!(last.is_none_or(|last| pts > last), "round {round}");
                last = Some(pts);
            }
            run.pipeline.set_state(gst::State::Paused).expect("pause");
            std::thread::sleep(Duration::from_millis(150));
            run.pipeline.set_state(gst::State::Playing).expect("resume");
        }
        assert!(run.stat("frames") >= 12);
        run.pipeline.set_state(gst::State::Null).expect("stop");
    }
}

#[test]
fn lists_terminals_without_starting() {
    init();
    let pane = pane("hello");
    let herdr = MockHerdr::start(MockHerdr::path("list"), pane);
    let src = gst::ElementFactory::make("terminalsrc")
        .property_from_str("provider", "herdr")
        .property("endpoint", herdr.path.display().to_string())
        .build()
        .expect("terminalsrc");
    let listed = src.emit_by_name::<gst::Structure>("list-terminals", &[&500_u32]);
    let terminals = listed.get::<gst::Array>("terminals").expect("terminals");
    let terminal = terminals
        .first()
        .expect("one")
        .get::<gst::Structure>()
        .expect("terminal");
    assert_eq!(terminal.get::<String>("id").expect("id"), "w1:p1");
    assert_eq!(terminal.get::<String>("label").expect("label"), "build");
    assert_eq!(terminal.get::<String>("status").expect("status"), "working");
    assert_eq!(
        (
            terminal.get::<u32>("columns").expect("columns"),
            terminal.get::<u32>("rows").expect("rows")
        ),
        (20, 4)
    );
    assert!(!terminal.has_field("title"));
    drop(herdr);
    let listed = src.emit_by_name::<gst::Structure>("list-terminals", &[&200_u32]);
    assert!(listed.has_field("error"), "{listed}");

    src.set_property_from_str("provider", "none");
    let listed = src.emit_by_name::<gst::Structure>("list-terminals", &[&0_u32]);
    assert!(
        listed
            .get::<String>("error")
            .is_ok_and(|error| error.contains("choose a provider")),
        "{listed}"
    );

    src.set_property_from_str("provider", "fixture");
    src.set_property("endpoint", "demo");
    let listed = src.emit_by_name::<gst::Structure>("list-terminals", &[&0_u32]);
    assert_eq!(
        listed
            .get::<gst::Array>("terminals")
            .expect("terminals")
            .len(),
        1
    );
}

#[test]
fn bad_configuration_fails_at_start() {
    for source in [
        "",
        "terminal-id=w1:p1",
        "provider=herdr",
        "provider=herdr terminal-id=w1:p1 endpoint=relative/path",
        "provider=fixture endpoint=nope",
        "provider=fixture font=/nonexistent/font.ttf",
    ] {
        let run = pipeline(source);
        assert!(
            run.pipeline.set_state(gst::State::Playing).is_err(),
            "{source} should not start"
        );
        run.pipeline.set_state(gst::State::Null).expect("stop");
    }
}

/// xterm green, BGRA.
const GREEN: [u8; 4] = [0x00, 0xcd, 0x00, 0xff];

#[test]
fn a_read_from_a_replacement_terminal_is_never_shown() {
    let pane = pane("hello");
    let herdr = MockHerdr::start(MockHerdr::path("swap"), pane.clone());
    let run = pipeline(&format!(
        "provider=herdr endpoint={} terminal-id=w1:p1 capture-rate=20",
        herdr.path.display()
    ));
    run.pipeline.set_state(gst::State::Playing).expect("play");
    run.messages_until(Duration::from_secs(5), |s| {
        connection(s) == Some((1, "live".to_owned()))
    });
    let green = Arc::new(AtomicU64::new(0));
    let counted = green.clone();
    run.src
        .static_pad("src")
        .expect("pad")
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(gst::PadProbeData::Buffer(buffer)) = &info.data {
                let map = buffer.map_readable().expect("map");
                if map.as_slice().as_chunks::<4>().0.contains(&GREEN) {
                    counted.fetch_add(1, Ordering::SeqCst);
                }
            }
            gst::PadProbeReturn::Ok
        });
    pane.lock().expect("pane").replace_on_read = true;
    let seen = run.messages_until(Duration::from_secs(5), |s| {
        connection(s).is_some_and(|(_, state)| state == "ended")
    });
    assert_eq!(
        seen.last()
            .expect("ended")
            .get::<String>("reason")
            .expect("reason"),
        "replaced"
    );
    for _ in 0..10 {
        drop(run.pull());
    }
    run.pipeline.set_state(gst::State::Null).expect("stop");
    assert_eq!(
        green.load(Ordering::SeqCst),
        0,
        "the replacement's screen was shown"
    );
}

#[test]
fn a_truncated_read_is_not_shown() {
    let pane = pane("\x1b[42mhello");
    pane.lock().expect("pane").truncated = true;
    let herdr = MockHerdr::start(MockHerdr::path("truncated"), pane);
    let run = pipeline(&format!(
        "provider=herdr endpoint={} terminal-id=w1:p1 capture-rate=20",
        herdr.path.display()
    ));
    run.pipeline.set_state(gst::State::Playing).expect("play");
    let seen = run.messages_until(Duration::from_secs(5), |s| {
        connection(s).is_some_and(|(_, state)| state == "disconnected")
    });
    assert!(
        seen.iter()
            .all(|s| connection(s).is_none_or(|(_, state)| state != "live"))
    );
    assert_eq!(
        seen.last()
            .expect("lost")
            .get::<String>("reason")
            .expect("reason"),
        "truncated"
    );
    assert!(is_slate(&run.pull()));
    run.pipeline.set_state(gst::State::Null).expect("stop");
}

#[test]
fn a_stalled_subscription_is_cancelled_on_shutdown() {
    let pane = pane("hello");
    pane.lock().expect("pane").stall = Some("events.subscribe");
    let herdr = MockHerdr::start(MockHerdr::path("stall"), pane);
    let run = pipeline(&format!(
        "provider=herdr endpoint={} terminal-id=w1:p1",
        herdr.path.display()
    ));
    run.pipeline.set_state(gst::State::Playing).expect("play");
    drop(run.pull());
    let deadline = Instant::now() + Duration::from_secs(1);
    while herdr.requests.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(herdr.requests.load(Ordering::SeqCst), 2, "get, subscribe");
    let started = Instant::now();
    run.pipeline.set_state(gst::State::Null).expect("stop");
    let took = started.elapsed();
    assert!(took < Duration::from_millis(500), "shutdown took {took:?}");
}

#[derive(Debug, PartialEq)]
enum Seen {
    Lost,
    Frame { slate: bool },
}

#[test]
fn the_first_frame_after_a_loss_is_the_slate() {
    init();
    // Offline from 1.25 s until the script's next screen at 3 s: several
    // frame boundaries at 2 fps. The loss falls between two of them, since
    // a frame already on its way out may still follow the news.
    let script = std::env::temp_dir().join(format!("tsrc-{}-offline.json", std::process::id()));
    std::fs::write(
        &script,
        r#"{"terminals": [{"id": "t", "columns": 8, "rows": 2, "steps": [
            {"at_ms": 0, "screen": ["\u001b[42m        "]},
            {"at_ms": 1250, "drop": true},
            {"at_ms": 3000, "screen": ["back"]}]}]}"#,
    )
    .expect("script");
    let pipeline = gst::parse::launch(&format!(
        "terminalsrc name=src provider=fixture endpoint={} capture-rate=30 \
         disconnect-grace-ms=0 \
         ! video/x-raw,width=64,height=36,framerate=2/1 ! fakesink name=sink sync=false",
        script.display()
    ))
    .expect("pipeline")
    .downcast::<gst::Pipeline>()
    .expect("pipeline");
    let log = Arc::new(Mutex::new(Vec::new()));
    let frames = log.clone();
    pipeline
        .by_name("src")
        .expect("src")
        .static_pad("src")
        .expect("pad")
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(gst::PadProbeData::Buffer(buffer)) = &info.data {
                let map = buffer.map_readable().expect("map");
                let slate = map
                    .as_slice()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| *pixel == BACKGROUND);
                frames.lock().expect("log").push(Seen::Frame { slate });
            }
            gst::PadProbeReturn::Ok
        });
    let messages = log.clone();
    pipeline
        .bus()
        .expect("bus")
        .set_sync_handler(move |_, message| {
            if let Some(structure) = message.structure()
                && connection(structure).is_some_and(|(_, state)| state == "disconnected")
            {
                assert_eq!(structure.get::<u64>("hold-ms").expect("hold-ms"), 0);
                messages.lock().expect("log").push(Seen::Lost);
            }
            gst::BusSyncReply::Drop
        });
    pipeline.set_state(gst::State::Playing).expect("play");
    std::thread::sleep(Duration::from_millis(2600));
    pipeline.set_state(gst::State::Null).expect("stop");
    std::fs::remove_file(&script).expect("cleanup");
    let log = log.lock().expect("log");
    let lost = log
        .iter()
        .position(|seen| *seen == Seen::Lost)
        .expect("a loss");
    assert_eq!(
        log.get(lost + 1),
        Some(&Seen::Frame { slate: true }),
        "{log:?}"
    );
    assert!(
        log.iter()
            .take(lost)
            .any(|seen| *seen == Seen::Frame { slate: false }),
        "{log:?}"
    );
}

#[test]
fn a_new_frame_rate_keeps_frames_coming() {
    init();
    let pipeline = gst::parse::launch(
        "terminalsrc provider=fixture endpoint=idle ! capsfilter name=caps \
         caps=video/x-raw,width=64,height=36,framerate=15/1 \
         ! appsink name=sink sync=false max-buffers=4 drop=true",
    )
    .expect("pipeline")
    .downcast::<gst::Pipeline>()
    .expect("pipeline");
    let sink = pipeline
        .by_name("sink")
        .expect("sink")
        .downcast::<gst_app::AppSink>()
        .expect("appsink");
    let caps = pipeline.by_name("caps").expect("caps");
    pipeline.set_state(gst::State::Playing).expect("play");
    let pull = || {
        sink.try_pull_sample(gst::ClockTime::from_mseconds(1500))
            .expect("a frame")
    };
    let mut last = gst::ClockTime::ZERO;
    for _ in 0..15 {
        last = pull().buffer().expect("buffer").pts().expect("pts");
    }
    for rate in [2, 30, 15] {
        caps.set_property(
            "caps",
            format!("video/x-raw,width=64,height=36,framerate={rate}/1")
                .parse::<gst::Caps>()
                .expect("caps"),
        );
        for _ in 0..4 {
            let pts = pull().buffer().expect("buffer").pts().expect("pts");
            assert!(pts > last, "at {rate} fps: {pts} after {last}");
            last = pts;
        }
    }
    pipeline.set_state(gst::State::Null).expect("stop");
}

#[test]
fn rapid_pauses_do_not_delay_the_next_frame() {
    let run =
        pipeline("provider=fixture endpoint=idle ! video/x-raw,width=64,height=36,framerate=2/1");
    run.pipeline.set_state(gst::State::Playing).expect("play");
    drop(run.pull());
    for _ in 0..3 {
        run.pipeline.set_state(gst::State::Paused).expect("pause");
        std::thread::sleep(Duration::from_millis(50));
        run.pipeline.set_state(gst::State::Playing).expect("resume");
        std::thread::sleep(Duration::from_millis(50));
    }
    let resumed = Instant::now();
    drop(run.pull());
    let waited = resumed.elapsed();
    assert!(
        waited < Duration::from_millis(700),
        "next frame after {waited:?}"
    );
    run.pipeline.set_state(gst::State::Null).expect("stop");
}

/// xterm magenta, BGRA.
const MAGENTA: [u8; 4] = [0xcd, 0x00, 0xcd, 0xff];

#[derive(Clone, Debug)]
enum Logged {
    /// A frame: the slate, or showing the marked colour.
    Frame {
        slate: bool,
        marked: bool,
    },
    Message(gst::Structure),
}

type Log = Arc<Mutex<Vec<(Instant, Logged)>>>;

/// A source into a fake sink, logging every frame and element message
/// with the time it was seen.
struct Recorded {
    pipeline: gst::Pipeline,
    src: gst::Element,
    log: Log,
}

fn recorded(source: &str, framerate: u32) -> Recorded {
    init();
    let pipeline = gst::parse::launch(&format!(
        "terminalsrc name=src {source} \
         ! video/x-raw,width=64,height=36,framerate={framerate}/1 ! fakesink sync=false"
    ))
    .expect("pipeline")
    .downcast::<gst::Pipeline>()
    .expect("pipeline");
    let src = pipeline.by_name("src").expect("src");
    let log: Log = Arc::default();
    let frames = log.clone();
    src.static_pad("src")
        .expect("pad")
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(gst::PadProbeData::Buffer(buffer)) = &info.data {
                let map = buffer.map_readable().expect("map");
                let pixels = map.as_slice().as_chunks::<4>().0;
                let slate = pixels.iter().all(|pixel| *pixel == BACKGROUND);
                let marked = pixels.contains(&MAGENTA);
                frames
                    .lock()
                    .expect("log")
                    .push((Instant::now(), Logged::Frame { slate, marked }));
            }
            gst::PadProbeReturn::Ok
        });
    let messages = log.clone();
    pipeline
        .bus()
        .expect("bus")
        .set_sync_handler(move |_, message| {
            if let Some(structure) = message.structure() {
                messages
                    .lock()
                    .expect("log")
                    .push((Instant::now(), Logged::Message(structure.to_owned())));
            }
            gst::BusSyncReply::Drop
        });
    Recorded { pipeline, src, log }
}

fn hold(structure: &gst::StructureRef) -> Option<(u64, String)> {
    (structure.name() == "terminal-hold").then(|| {
        (
            structure.get::<u64>("generation").expect("generation"),
            structure.get::<String>("outcome").expect("outcome"),
        )
    })
}

impl Recorded {
    /// Wait for a message `done` accepts, after `since`; its time and
    /// structure.
    fn wait_for(
        &self,
        since: Instant,
        timeout: Duration,
        done: impl Fn(&gst::StructureRef) -> bool,
    ) -> (Instant, gst::Structure) {
        let deadline = Instant::now() + timeout;
        loop {
            let found =
                self.log
                    .lock()
                    .expect("log")
                    .iter()
                    .find_map(|(at, logged)| match logged {
                        Logged::Message(structure) if *at >= since && done(structure) => {
                            Some((*at, structure.clone()))
                        }
                        _ => None,
                    });
            if let Some(found) = found {
                return found;
            }
            assert!(
                Instant::now() < deadline,
                "timed out; saw {:?}",
                self.log.lock().expect("log")
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn state(&self, since: Instant, timeout: Duration, state: &str) -> (Instant, gst::Structure) {
        self.wait_for(since, timeout, |s| {
            connection(s).is_some_and(|(_, seen)| seen == state)
        })
    }

    /// Frames seen in `from..to`: their times, slate flags and marks.
    fn frames(&self, from: Instant, to: Instant) -> Vec<(Instant, bool, bool)> {
        self.log
            .lock()
            .expect("log")
            .iter()
            .filter_map(|(at, logged)| match logged {
                Logged::Frame { slate, marked } if (from..to).contains(at) => {
                    Some((*at, *slate, *marked))
                }
                _ => None,
            })
            .collect()
    }

    fn stat(&self, field: &str) -> u64 {
        self.src
            .property::<gst::Structure>("stats")
            .get::<u64>(field)
            .expect("stat")
    }
}

#[test]
fn a_short_loss_keeps_the_last_frame() {
    let pane = pane("\x1b[42mhello\x1b[0m");
    let mut herdr = MockHerdr::start(MockHerdr::path("short"), pane);
    let run = recorded(
        &format!(
            "provider=herdr endpoint={} terminal-id=w1:p1 capture-rate=20 \
             disconnect-grace-ms=1000",
            herdr.path.display()
        ),
        10,
    );
    let started = Instant::now();
    run.pipeline.set_state(gst::State::Playing).expect("play");
    run.state(started, Duration::from_secs(5), "live");
    std::thread::sleep(Duration::from_millis(300));
    herdr.shut_down();
    std::thread::sleep(Duration::from_millis(150));
    herdr.restart();
    let (recovered_at, _) = run.wait_for(started, Duration::from_secs(5), |s| hold(s).is_some());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(run.stat("holds"), 1);
    assert_eq!(run.stat("hold-expiries"), 0);
    run.pipeline.set_state(gst::State::Null).expect("stop");
    let log = run.log.lock().expect("log").clone();
    let messages: Vec<_> = log
        .iter()
        .filter_map(|(_, logged)| match logged {
            Logged::Message(structure) => connection(structure)
                .map(|(generation, state)| format!("{generation} {state}"))
                .or_else(|| {
                    hold(structure)
                        .map(|(generation, outcome)| format!("hold {generation} {outcome}"))
                }),
            Logged::Frame { .. } => None,
        })
        .collect();
    let lost = messages
        .iter()
        .position(|message| message == "1 disconnected")
        .expect("a loss");
    let recovered = messages
        .iter()
        .position(|message| message == "hold 1 recovered")
        .expect("recovered");
    let live = messages
        .iter()
        .rposition(|message| message.ends_with(" live"))
        .expect("live again");
    assert!(lost < live && live < recovered, "{messages:?}");
    let (generation, _) = messages[live].split_once(' ').expect("generation");
    assert!(
        generation.parse::<u64>().expect("number") >= 2,
        "{messages:?}"
    );
    let frames = run.frames(started, recovered_at + Duration::from_millis(300));
    let first = frames
        .iter()
        .position(|(_, slate, _)| !slate)
        .expect("the pane was drawn");
    assert!(
        frames[first..].iter().all(|(_, slate, _)| !slate),
        "a slate frame after the first screen: {messages:?}"
    );
}

#[test]
fn a_sustained_loss_shows_the_slate_after_the_grace_period() {
    let pane = pane("\x1b[42mhello\x1b[0m");
    let mut herdr = MockHerdr::start(MockHerdr::path("sustained"), pane);
    let run = recorded(
        &format!(
            "provider=herdr endpoint={} terminal-id=w1:p1 capture-rate=20 \
             disconnect-grace-ms=500",
            herdr.path.display()
        ),
        10,
    );
    let started = Instant::now();
    run.pipeline.set_state(gst::State::Playing).expect("play");
    let (live, _) = run.state(started, Duration::from_secs(5), "live");
    std::thread::sleep(Duration::from_millis(300));
    herdr.shut_down();
    let (lost, structure) = run.state(started, Duration::from_secs(5), "disconnected");
    assert_eq!(structure.get::<u64>("hold-ms").expect("hold-ms"), 500);
    let (expired_at, structure) =
        run.wait_for(started, Duration::from_secs(5), |s| hold(s).is_some());
    assert_eq!(hold(&structure), Some((1, "expired".to_owned())));
    assert!(expired_at >= lost + Duration::from_millis(450));
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(run.stat("holds"), 1);
    assert_eq!(run.stat("hold-expiries"), 1);
    run.pipeline.set_state(gst::State::Null).expect("stop");
    let frame = Duration::from_millis(100);
    let held = run.frames(live + frame, lost + Duration::from_millis(400));
    assert!(held.len() >= 6, "{held:?}");
    assert!(held.iter().all(|(_, slate, _)| !slate), "held: {held:?}");
    let after = run.frames(lost + Duration::from_millis(500) + frame, Instant::now());
    assert!(after.len() >= 10, "{after:?}");
    assert!(after.iter().all(|(_, slate, _)| *slate), "after: {after:?}");
}

#[test]
fn a_stalled_reconnect_does_not_delay_the_slate() {
    let pane = pane("\x1b[42mhello\x1b[0m");
    let herdr = MockHerdr::start(MockHerdr::path("stalled"), pane.clone());
    let run = recorded(
        &format!(
            "provider=herdr endpoint={} terminal-id=w1:p1 capture-rate=20 \
             disconnect-grace-ms=300",
            herdr.path.display()
        ),
        10,
    );
    let started = Instant::now();
    run.pipeline.set_state(gst::State::Playing).expect("play");
    run.state(started, Duration::from_secs(5), "live");
    std::thread::sleep(Duration::from_millis(300));
    {
        // The next read is cut off, and the reconnect that follows waits
        // for a reply that never comes, up to the 2 s request timeout.
        let mut pane = pane.lock().expect("pane");
        pane.hang_up = Some("pane.read");
        pane.stall = Some("pane.get");
    }
    let (lost, _) = run.state(started, Duration::from_secs(5), "disconnected");
    std::thread::sleep(Duration::from_millis(1200));
    let blocked = run
        .log
        .lock()
        .expect("log")
        .iter()
        .filter(|(at, logged)| {
            *at > lost
                && matches!(logged, Logged::Message(s) if connection(s).is_some_and(|(_, state)| state != "connecting"))
        })
        .count();
    assert_eq!(blocked, 0, "the reconnect is still blocked");
    run.pipeline.set_state(gst::State::Null).expect("stop");
    let frame = Duration::from_millis(100);
    let after = run.frames(
        lost + Duration::from_millis(300) + frame,
        lost + Duration::from_millis(1200),
    );
    assert!(after.len() >= 6, "{after:?}");
    assert!(after.iter().all(|(_, slate, _)| *slate), "{after:?}");
}

#[test]
fn repeated_losses_do_not_extend_the_hold() {
    let script = std::env::temp_dir().join(format!("tsrc-{}-repeated.json", std::process::id()));
    std::fs::write(
        &script,
        r#"{"terminals": [{"id": "t", "columns": 8, "rows": 2, "steps": [
            {"at_ms": 0, "screen": ["\u001b[42m        "]},
            {"at_ms": 1000, "drop": true},
            {"at_ms": 1300, "drop": true},
            {"at_ms": 1600, "drop": true},
            {"at_ms": 1900, "drop": true},
            {"at_ms": 4000, "screen": ["\u001b[42mback    "]}]}]}"#,
    )
    .expect("script");
    let run = recorded(
        &format!(
            "provider=fixture endpoint={} capture-rate=30 disconnect-grace-ms=1000",
            script.display()
        ),
        10,
    );
    let started = Instant::now();
    run.pipeline.set_state(gst::State::Playing).expect("play");
    let (first, structure) = run.state(started, Duration::from_secs(5), "disconnected");
    assert_eq!(structure.get::<u64>("hold-ms").expect("hold-ms"), 1000);
    let (second, structure) = run.state(
        first + Duration::from_millis(1),
        Duration::from_secs(5),
        "disconnected",
    );
    let left = structure.get::<u64>("hold-ms").expect("hold-ms");
    let since = u64::try_from((second - first).as_millis()).expect("ms");
    assert!(
        left + since <= 1010,
        "the hold was extended: {left} ms left after {since} ms"
    );
    let (back, _) = run.state(first, Duration::from_secs(15), "live");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(run.stat("holds"), 1, "one hold for all the losses");
    assert_eq!(run.stat("hold-expiries"), 1);
    run.pipeline.set_state(gst::State::Null).expect("stop");
    std::fs::remove_file(&script).expect("cleanup");
    let frame = Duration::from_millis(100);
    let slate = run.frames(first + Duration::from_millis(1000) + frame, back);
    assert!(slate.len() >= 10, "{slate:?}");
    assert!(slate.iter().all(|(_, slate, _)| *slate), "{slate:?}");
    let losses = run
        .log
        .lock()
        .expect("log")
        .iter()
        .filter(|(_, logged)| matches!(logged, Logged::Message(s) if connection(s).is_some_and(|(_, state)| state == "disconnected")))
        .count();
    assert!(losses >= 3, "{losses} losses");
}

#[test]
fn a_terminal_that_ends_during_a_hold_clears_at_once() {
    let script = std::env::temp_dir().join(format!("tsrc-{}-ends.json", std::process::id()));
    std::fs::write(
        &script,
        r#"{"terminals": [{"id": "t", "columns": 8, "rows": 2, "steps": [
            {"at_ms": 0, "screen": ["\u001b[42m        "]},
            {"at_ms": 500, "drop": true},
            {"at_ms": 600, "gone": "exited"}]}]}"#,
    )
    .expect("script");
    let run = recorded(
        &format!(
            "provider=fixture endpoint={} capture-rate=30 disconnect-grace-ms=2000",
            script.display()
        ),
        10,
    );
    let started = Instant::now();
    run.pipeline.set_state(gst::State::Playing).expect("play");
    let (ended, structure) = run.state(started, Duration::from_secs(5), "ended");
    assert_eq!(structure.get::<String>("reason").expect("reason"), "exited");
    std::thread::sleep(Duration::from_millis(500));
    run.pipeline.set_state(gst::State::Null).expect("stop");
    std::fs::remove_file(&script).expect("cleanup");
    let (cleared, structure) = run.wait_for(started, Duration::ZERO, |s| hold(s).is_some());
    assert_eq!(hold(&structure), Some((1, "cleared".to_owned())));
    assert!(cleared <= ended);
    let after = run.frames(ended, Instant::now());
    assert!(after.len() >= 3, "{after:?}");
    assert!(after.iter().all(|(_, slate, _)| *slate), "{after:?}");
    let held = run.frames(started, ended);
    assert!(held.iter().any(|(_, slate, _)| !slate), "{held:?}");
}

impl Recorded {
    /// Connection, hold and status messages so far, as short lines.
    fn lines(&self) -> Vec<String> {
        self.log
            .lock()
            .expect("log")
            .iter()
            .filter_map(|(_, logged)| match logged {
                Logged::Message(s) if s.name() == "terminal-status" => {
                    let records = s.get::<gst::Array>("records").expect("records");
                    let statuses: Vec<_> = records
                        .iter()
                        .map(|record| {
                            let record = record.get::<gst::Structure>().expect("record");
                            record.get::<String>("status").expect("status")
                        })
                        .collect();
                    Some(format!(
                        "status {} [{}]",
                        s.get::<u64>("generation").expect("generation"),
                        statuses.join(", ")
                    ))
                }
                Logged::Message(s) => connection(s)
                    .map(|(generation, state)| format!("{generation} {state}"))
                    .or_else(|| {
                        hold(s).map(|(generation, outcome)| format!("hold {generation} {outcome}"))
                    }),
                Logged::Frame { .. } => None,
            })
            .collect()
    }
}

/// A fixture script of one blocked terminal that drops at 500 ms for
/// `down_ms`, then reports the same status and a fresh screen.
fn blocked_then_dropped(name: &str, down_ms: u64) -> PathBuf {
    let script = std::env::temp_dir().join(format!("tsrc-{}-{name}.json", std::process::id()));
    std::fs::write(
        &script,
        format!(
            r#"{{"terminals": [{{"id": "t", "columns": 8, "rows": 2, "steps": [
                {{"at_ms": 0, "screen": ["\u001b[42m        "]}},
                {{"at_ms": 0, "status": "blocked"}},
                {{"at_ms": 500, "drop": true, "down_ms": {down_ms}}},
                {{"at_ms": 500, "status": "blocked"}},
                {{"at_ms": 500, "screen": ["\u001b[42mback    "]}}]}}]}}"#
        ),
    )
    .expect("script");
    script
}

#[test]
fn a_held_screen_keeps_its_records() {
    let script = blocked_then_dropped("held-records", 0);
    let run = recorded(
        &format!(
            "provider=fixture endpoint={} capture-rate=30 disconnect-grace-ms=1000",
            script.display()
        ),
        10,
    );
    let started = Instant::now();
    run.pipeline.set_state(gst::State::Playing).expect("play");
    let (recovered, _) = run.wait_for(started, Duration::from_secs(5), |s| hold(s).is_some());
    std::thread::sleep(Duration::from_millis(300));
    run.pipeline.set_state(gst::State::Null).expect("stop");
    std::fs::remove_file(&script).expect("cleanup");
    // A consumer that hides a terminal by its records keeps hiding it
    // while the held screen is shown; the new generation's records come
    // before its screen.
    assert_eq!(
        run.lines(),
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
    let frames = run.frames(started, recovered + Duration::from_millis(300));
    let first = frames
        .iter()
        .position(|(_, slate, _)| !slate)
        .expect("the terminal was drawn");
    assert!(
        frames[first..].iter().all(|(_, slate, _)| !slate),
        "{frames:?}"
    );
}

#[test]
fn an_expired_hold_drops_its_records_with_the_screen() {
    let script = blocked_then_dropped("expired-records", 1500);
    let run = recorded(
        &format!(
            "provider=fixture endpoint={} capture-rate=30 disconnect-grace-ms=300",
            script.display()
        ),
        10,
    );
    let started = Instant::now();
    run.pipeline.set_state(gst::State::Playing).expect("play");
    run.state(started, Duration::from_secs(5), "disconnected");
    let (expired, structure) = run.wait_for(started, Duration::from_secs(5), |s| hold(s).is_some());
    assert_eq!(hold(&structure), Some((1, "expired".to_owned())));
    let (back, _) = run.state(expired, Duration::from_secs(10), "live");
    std::thread::sleep(Duration::from_millis(200));
    run.pipeline.set_state(gst::State::Null).expect("stop");
    std::fs::remove_file(&script).expect("cleanup");
    let lines = run.lines();
    let lost = lines
        .iter()
        .position(|line| line == "1 disconnected")
        .expect("lost");
    let statuses: Vec<_> = lines[lost..]
        .iter()
        .filter(|line| line.starts_with("status"))
        .collect();
    // Nothing until the hold ends, then none, then the reconnected
    // terminal's.
    assert_eq!(statuses.len(), 2, "{lines:?}");
    let ended = lines
        .iter()
        .position(|line| line == "hold 1 expired")
        .expect("expired");
    assert!(
        lines[lost..ended]
            .iter()
            .all(|line| !line.starts_with("status")),
        "{lines:?}"
    );
    assert!(statuses[0].ends_with(" []"), "{lines:?}");
    assert!(statuses[1].ends_with(" [blocked]"), "{lines:?}");
    let slate = run.frames(expired + Duration::from_millis(100), back);
    assert!(slate.len() >= 5, "{slate:?}");
    assert!(slate.iter().all(|(_, slate, _)| *slate), "{slate:?}");
}

#[test]
fn a_replacement_during_a_hold_is_never_shown() {
    let pane = pane("\x1b[42mhello\x1b[0m");
    let herdr = MockHerdr::start(MockHerdr::path("replace-hold"), pane.clone());
    let run = recorded(
        &format!(
            "provider=herdr endpoint={} terminal-id=w1:p1 capture-rate=20 \
             disconnect-grace-ms=1000",
            herdr.path.display()
        ),
        10,
    );
    let started = Instant::now();
    run.pipeline.set_state(gst::State::Playing).expect("play");
    run.state(started, Duration::from_secs(5), "live");
    std::thread::sleep(Duration::from_millis(300));
    // A read is cut off: the screen is held, and the reconnect, a
    // quarter of a second later, finds another terminal in the pane.
    pane.lock().expect("pane").hang_up = Some("pane.read");
    let (_, lost) = run.state(started, Duration::from_secs(5), "disconnected");
    assert_eq!(lost.get::<u64>("hold-ms").expect("hold-ms"), 1000);
    {
        let mut pane = pane.lock().expect("pane");
        "\x1b[45mREPLACED\x1b[0m".clone_into(&mut pane.text);
        pane.terminal_id = "term_2";
        pane.hang_up = None;
    }
    let (ended, structure) = run.state(started, Duration::from_secs(5), "ended");
    assert_eq!(
        structure.get::<String>("reason").expect("reason"),
        "replaced"
    );
    std::thread::sleep(Duration::from_millis(500));
    run.pipeline.set_state(gst::State::Null).expect("stop");
    let (cleared, structure) = run.wait_for(started, Duration::ZERO, |s| hold(s).is_some());
    assert_eq!(hold(&structure), Some((1, "cleared".to_owned())));
    assert!(cleared <= ended);
    let frames = run.frames(started, Instant::now());
    assert!(
        frames.iter().all(|(_, _, marked)| !marked),
        "the replacement was shown"
    );
    let after = run.frames(ended, Instant::now());
    assert!(after.len() >= 3, "{after:?}");
    assert!(after.iter().all(|(_, slate, _)| *slate), "{after:?}");
}

#[test]
fn a_loss_before_the_first_screen_shows_the_slate() {
    let pane = pane("\x1b[42mhello\x1b[0m");
    pane.lock().expect("pane").stall = Some("pane.read");
    let herdr = MockHerdr::start(MockHerdr::path("early"), pane);
    let run = recorded(
        &format!(
            "provider=herdr endpoint={} terminal-id=w1:p1 disconnect-grace-ms=1000",
            herdr.path.display()
        ),
        10,
    );
    let started = Instant::now();
    run.pipeline.set_state(gst::State::Playing).expect("play");
    let (_, structure) = run.state(started, Duration::from_secs(5), "disconnected");
    assert_eq!(
        structure.get::<String>("reason").expect("reason"),
        "timeout"
    );
    assert_eq!(structure.get::<u64>("hold-ms").expect("hold-ms"), 0);
    run.pipeline.set_state(gst::State::Null).expect("stop");
    let frames = run.frames(started, Instant::now());
    assert!(frames.len() >= 10, "{frames:?}");
    assert!(frames.iter().all(|(_, slate, _)| *slate), "{frames:?}");
    assert!(
        !run.log
            .lock()
            .expect("log")
            .iter()
            .any(|(_, logged)| matches!(logged, Logged::Message(s) if hold(s).is_some())),
        "nothing to hold"
    );
}

#[test]
fn a_restart_during_a_hold_starts_on_the_slate() {
    let pane = pane("\x1b[42mhello\x1b[0m");
    let mut herdr = MockHerdr::start(MockHerdr::path("restart-hold"), pane);
    let run = recorded(
        &format!(
            "provider=herdr endpoint={} terminal-id=w1:p1 capture-rate=20 \
             disconnect-grace-ms=5000",
            herdr.path.display()
        ),
        10,
    );
    let started = Instant::now();
    run.pipeline.set_state(gst::State::Playing).expect("play");
    run.state(started, Duration::from_secs(5), "live");
    std::thread::sleep(Duration::from_millis(300));
    herdr.shut_down();
    let (lost, _) = run.state(started, Duration::from_secs(5), "disconnected");
    std::thread::sleep(Duration::from_millis(300));
    let held = run.frames(lost, Instant::now());
    assert!(held.iter().all(|(_, slate, _)| !slate), "held: {held:?}");
    run.pipeline.set_state(gst::State::Null).expect("stop");
    let restarted = Instant::now();
    run.pipeline
        .set_state(gst::State::Playing)
        .expect("play again");
    std::thread::sleep(Duration::from_millis(600));
    run.pipeline.set_state(gst::State::Null).expect("stop");
    let after = run.frames(restarted, Instant::now());
    assert!(after.len() >= 3, "{after:?}");
    assert!(after.iter().all(|(_, slate, _)| *slate), "{after:?}");
}
