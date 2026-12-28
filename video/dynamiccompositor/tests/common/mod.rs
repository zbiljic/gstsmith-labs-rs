//! A `dynamiccompositor` program with live synthetic feeds, whose output
//! frames and element messages the tests read.

#![expect(
    clippy::expect_used,
    reason = "test setup and assertions require successful GStreamer operations"
)]
#![allow(dead_code, reason = "each test file uses part of the harness")]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gst::glib;
use gst::prelude::*;
use gst_video::prelude::*;

pub fn init() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        gst::init().expect("initializing GStreamer");
        gstdynamiccompositor::plugin_register_static().expect("registering the plugin");
    });
}

/// Exit the whole test process if `limit` passes before the returned guard
/// drops: a deadlocked teardown fails instead of hanging.
pub fn watchdog(name: &'static str, limit: Duration) -> impl Drop {
    struct Guard(Arc<Mutex<bool>>);
    impl Drop for Guard {
        fn drop(&mut self) {
            *self.0.lock().expect("watchdog") = true;
        }
    }
    let done = Arc::new(Mutex::new(false));
    let watched = Arc::clone(&done);
    std::thread::spawn(move || {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if *watched.lock().expect("watchdog") {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        eprintln!("{name}: still running after {limit:?}; a teardown or wait hung");
        std::process::exit(101);
    });
    Guard(done)
}

/// An output frame, RGBA.
#[derive(Clone)]
pub struct Frame {
    pub pts: gst::ClockTime,
    pub duration: Option<gst::ClockTime>,
    pub at: Instant,
    pub width: u32,
    pub height: u32,
    pub data: Arc<Vec<u8>>,
}

impl Frame {
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let offset = ((y * self.width + x) * 4) as usize;
        self.data
            .get(offset..offset + 4)
            .and_then(|pixel| <[u8; 4]>::try_from(pixel).ok())
            .expect("pixel in frame")
    }

    /// The colour of the area around a point, by name.
    pub fn colour(&self, x: u32, y: u32) -> Colour {
        Colour::of(self.pixel(x, y))
    }

    /// A digest of a rectangle's pixels, to tell whether it changed.
    pub fn digest(&self, x: u32, y: u32, width: u32, height: u32) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for row in y..y + height {
            for column in x..x + width {
                for byte in self.pixel(column, row) {
                    hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
                }
            }
        }
        hash
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Colour {
    Black,
    White,
    Red,
    Green,
    Blue,
    Other([u8; 4]),
}

impl Colour {
    pub fn of(pixel: [u8; 4]) -> Self {
        let near = |value: u8, target: u8| value.abs_diff(target) <= 40;
        let [r, g, b, _] = pixel;
        match (r, g, b) {
            _ if near(r, 0) && near(g, 0) && near(b, 0) => Self::Black,
            _ if near(r, 255) && near(g, 255) && near(b, 255) => Self::White,
            _ if near(r, 255) && near(g, 0) && near(b, 0) => Self::Red,
            _ if near(r, 0) && near(g, 255) && near(b, 0) => Self::Green,
            _ if near(r, 0) && near(g, 0) && near(b, 255) => Self::Blue,
            _ => Self::Other(pixel),
        }
    }

    /// The `videotestsrc` pattern of this colour.
    pub fn pattern(self) -> &'static str {
        match self {
            Self::Black => "black",
            Self::White => "white",
            Self::Red => "red",
            Self::Green => "green",
            Self::Blue => "blue",
            Self::Other(_) => "ball",
        }
    }
}

/// Keep `elements` stopped until [`start`]. `play` returns while the
/// pipeline is still starting, and it would start what is added then, before
/// it is linked.
pub fn hold(elements: &[&gst::Element]) {
    for element in elements {
        element.set_locked_state(true);
    }
}

/// Start `elements` kept by [`hold`], once they are linked.
pub fn start(elements: &[&gst::Element]) {
    for element in elements {
        element.set_locked_state(false);
        element.sync_state_with_parent().expect("starting a feed");
    }
}

/// A live synthetic source feeding one request pad.
pub struct Feed {
    pub id: String,
    pub source: gst::Element,
    pub caps: gst::Element,
    pub valve: gst::Element,
    pub pad: gst::Pad,
}

impl Feed {
    /// Drop every frame from now on, without EOS.
    pub fn silence(&self, silent: bool) {
        self.valve.set_property("drop", silent);
    }
}

/// An RGBA sample's frame, rows packed.
fn frame_of(sample: &gst::Sample) -> Option<Frame> {
    let info = gst_video::VideoInfo::from_caps(sample.caps()?).ok()?;
    let buffer = sample.buffer()?;
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info).ok()?;
    let stride = usize::try_from(*frame.plane_stride().first()?).ok()?;
    let row = info.width() as usize * 4;
    let data = frame
        .plane_data(0)
        .ok()?
        .chunks(stride)
        .take(info.height() as usize)
        .flat_map(|line| line.get(..row).unwrap_or_default().to_vec())
        .collect::<Vec<_>>();
    Some(Frame {
        pts: buffer.pts().unwrap_or_default(),
        duration: buffer.duration(),
        at: Instant::now(),
        width: info.width(),
        height: info.height(),
        data: Arc::new(data),
    })
}

pub struct Program {
    pub pipeline: gst::Pipeline,
    pub compositor: gst::Element,
    frames: Arc<Mutex<Vec<Frame>>>,
    /// Keep every frame rather than the last few.
    record: Arc<Mutex<bool>>,
    count: Arc<Mutex<u64>>,
    messages: Arc<Mutex<Vec<gst::Structure>>>,
    failures: Arc<Mutex<Vec<String>>>,
}

impl Program {
    pub fn new(width: u32, height: u32, properties: &[(&str, glib::Value)]) -> Self {
        init();
        let pipeline = gst::Pipeline::new();
        let caps = format!("video/x-raw,format=RGBA,width={width},height={height},framerate=30/1")
            .parse::<gst::Caps>()
            .expect("caps");
        let mut compositor = gst::ElementFactory::make("dynamiccompositor")
            .name("program")
            .property("output-caps", caps);
        for (name, value) in properties {
            compositor = compositor.property(name, value.clone());
        }
        let compositor = compositor.build().expect("dynamiccompositor");
        let sink = gst_app::AppSink::builder()
            .sync(false)
            .max_buffers(4)
            .drop(true)
            .build();
        pipeline
            .add_many([&compositor, sink.upcast_ref()])
            .expect("adding");
        compositor.link(&sink).expect("linking");
        let frames = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::new(Mutex::new(false));
        let count = Arc::new(Mutex::new(0_u64));
        let collected = Arc::clone(&frames);
        let recording = Arc::clone(&record);
        let counted = Arc::clone(&count);
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_err| gst::FlowError::Eos)?;
                    let frame = frame_of(&sample).ok_or(gst::FlowError::Error)?;
                    let mut frames = collected.lock().expect("frames");
                    if !*recording.lock().expect("record") && frames.len() >= 8 {
                        frames.remove(0);
                    }
                    frames.push(frame);
                    *counted.lock().expect("count") += 1;
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        let messages = Arc::new(Mutex::new(Vec::new()));
        let failures = Arc::new(Mutex::new(Vec::new()));
        let bus = pipeline.bus().expect("bus");
        let noted = Arc::clone(&messages);
        let failed = Arc::clone(&failures);
        bus.set_sync_handler(move |_bus, message| {
            match message.view() {
                gst::MessageView::Element(element) => {
                    if let Some(structure) = element.structure()
                        && structure.name().starts_with("dynamiccompositor-")
                    {
                        noted.lock().expect("messages").push(structure.to_owned());
                    }
                }
                gst::MessageView::Error(err) => failed.lock().expect("failures").push(format!(
                    "error: {} ({:?})",
                    err.error(),
                    err.debug()
                )),
                gst::MessageView::Eos(_) => failed.lock().expect("failures").push("EOS".to_owned()),
                _ => {}
            }
            gst::BusSyncReply::Drop
        });
        Self {
            pipeline,
            compositor,
            frames,
            record,
            count,
            messages,
            failures,
        }
    }

    pub fn play(&self) {
        self.pipeline
            .set_state(gst::State::Playing)
            .expect("playing");
    }

    pub fn stop(&self) {
        self.pipeline.set_state(gst::State::Null).expect("stopping");
    }

    /// A live `pattern` source at `width` × `height` and `rate` fps on a
    /// new request pad with input ID `id`.
    pub fn attach(&self, id: &str, pattern: &str, width: u32, height: u32, rate: i32) -> Feed {
        self.attach_with(id, pattern, (width, height, rate), false)
    }

    /// As [`Program::attach`], with the valve closed from the start when
    /// `silent`, so not even a first frame passes.
    pub fn attach_with(
        &self,
        id: &str,
        pattern: &str,
        format: (u32, u32, i32),
        silent: bool,
    ) -> Feed {
        let pad = self.request(id);
        self.feed(id, pattern, format, silent, pad)
    }

    /// A live `pattern` source on the fallback pad.
    pub fn attach_fallback(&self, pattern: &str) -> Feed {
        let pad = self
            .compositor
            .request_pad_simple("fallback")
            .expect("fallback pad");
        self.feed("fallback", pattern, (160, 120, 30), false, pad)
    }

    fn feed(
        &self,
        id: &str,
        pattern: &str,
        format: (u32, u32, i32),
        silent: bool,
        pad: gst::Pad,
    ) -> Feed {
        let (width, height, rate) = format;
        let source = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .property_from_str("pattern", pattern)
            .build()
            .expect("videotestsrc");
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                format!("video/x-raw,width={width},height={height},framerate={rate}/1")
                    .parse::<gst::Caps>()
                    .expect("caps"),
            )
            .build()
            .expect("capsfilter");
        let valve = gst::ElementFactory::make("valve")
            .property("drop", silent)
            .build()
            .expect("valve");
        hold(&[&source, &caps, &valve]);
        self.pipeline
            .add_many([&source, &caps, &valve])
            .expect("adding a feed");
        gst::Element::link_many([&source, &caps, &valve]).expect("linking a feed");
        valve
            .static_pad("src")
            .expect("valve src")
            .link(&pad)
            .expect("linking a feed to the program");
        start(&[&valve, &caps, &source]);
        Feed {
            id: id.to_owned(),
            source,
            caps,
            valve,
            pad,
        }
    }

    /// A request pad for input `id`, not linked.
    pub fn request(&self, id: &str) -> gst::Pad {
        let pad = self
            .compositor
            .request_pad_simple("sink_%u")
            .expect("request pad");
        pad.set_property("input-id", id);
        pad
    }

    /// Stop a feed's elements, unlink and release its pad and take the
    /// elements out, as an application does.
    pub fn detach(&self, feed: &Feed) {
        // Locked, a state change of the pipeline still under way cannot
        // start them again.
        for element in [&feed.source, &feed.caps, &feed.valve] {
            element.set_locked_state(true);
            element
                .set_state(gst::State::Null)
                .expect("stopping a feed");
        }
        let src = feed.valve.static_pad("src").expect("valve src");
        if src.is_linked() {
            src.unlink(&feed.pad).expect("unlinking");
        }
        self.compositor.release_request_pad(&feed.pad);
        self.pipeline
            .remove_many([&feed.source, &feed.caps, &feed.valve])
            .expect("removing a feed");
    }

    pub fn frames(&self) -> Vec<Frame> {
        self.frames.lock().expect("frames").clone()
    }

    pub fn count(&self) -> u64 {
        *self.count.lock().expect("count")
    }

    /// Keep every frame from now on, or stop.
    pub fn record(&self, on: bool) {
        *self.record.lock().expect("record") = on;
        if on {
            self.frames.lock().expect("frames").clear();
        }
    }

    pub fn latest(&self) -> Option<Frame> {
        self.frames.lock().expect("frames").last().cloned()
    }

    /// Wait for a frame that satisfies `check`, at most `limit`; panic with
    /// `what` otherwise.
    pub fn wait_for(&self, what: &str, limit: Duration, check: impl Fn(&Frame) -> bool) -> Frame {
        let deadline = Instant::now() + limit;
        let mut last = None;
        let mut found = None;
        while found.is_none() && Instant::now() < deadline {
            match self.latest() {
                Some(frame) if check(&frame) => found = Some(frame),
                frame => {
                    last = frame.or(last);
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        let detail = last.map_or("no frame at all".to_owned(), |frame| {
            format!(
                "last frame pts {}, centre {:?}",
                frame.pts,
                frame.colour(frame.width / 2, frame.height / 2)
            )
        });
        assert!(
            found.is_some(),
            "{what}: not seen within {limit:?}; {detail}; failures {:?}",
            self.failures()
        );
        found.expect("found")
    }

    /// Wait until `count` more frames arrived.
    pub fn wait_frames(&self, count: u64) {
        let target = self.count() + count;
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.count() < target {
            assert!(
                Instant::now() < deadline,
                "the output stopped at {}",
                self.count()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn messages(&self) -> Vec<gst::Structure> {
        self.messages.lock().expect("messages").clone()
    }

    pub fn clear_messages(&self) {
        self.messages.lock().expect("messages").clear();
    }

    /// Element messages named `name` (without the prefix).
    pub fn messages_named(&self, name: &str) -> Vec<gst::Structure> {
        let name = format!("dynamiccompositor-{name}");
        self.messages()
            .into_iter()
            .filter(|message| message.name() == name.as_str())
            .collect()
    }

    pub fn failures(&self) -> Vec<String> {
        self.failures.lock().expect("failures").clone()
    }

    pub fn composition(&self) -> gst::Structure {
        self.compositor
            .emit_by_name::<gst::Structure>("get-composition", &[])
    }

    pub fn inputs(&self) -> Vec<gst::Structure> {
        self.compositor
            .emit_by_name::<gst::Structure>("list-inputs", &[])
            .get::<gst::Array>("inputs")
            .expect("inputs")
            .iter()
            .map(|value| value.get::<gst::Structure>().expect("input"))
            .collect()
    }

    pub fn apply(&self, request: &str) -> gst::Structure {
        let request = request.parse::<gst::Structure>().expect("request");
        self.compositor
            .emit_by_name::<gst::Structure>("apply-layout", &[&request])
    }

    pub fn resolve(&self, request: &str) -> gst::Structure {
        let request = request.parse::<gst::Structure>().expect("request");
        self.compositor
            .emit_by_name::<gst::Structure>("resolve-layout", &[&request])
    }

    /// The composition's slot `id`.
    pub fn slot(&self, id: &str) -> Option<gst::Structure> {
        slots(&self.composition())
            .into_iter()
            .find(|slot| slot.get::<&str>("id").ok() == Some(id))
    }

    /// Children of the program bin, and pads of its mixer.
    pub fn counts(&self) -> (usize, usize) {
        let bin = self.compositor.downcast_ref::<gst::Bin>().expect("bin");
        let mixer = bin.by_name("mixer").expect("mixer");
        (bin.children().len(), mixer.sink_pads().len())
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _stopped = self.pipeline.set_state(gst::State::Null);
    }
}

pub fn slots(composition: &gst::Structure) -> Vec<gst::Structure> {
    composition
        .get::<gst::Array>("slots")
        .expect("slots")
        .iter()
        .map(|value| value.get::<gst::Structure>().expect("slot"))
        .collect()
}

/// A slot's rectangle.
pub fn rect(slot: &gst::Structure) -> (i32, i32, i32, i32) {
    let field = |name: &str| slot.get::<i32>(name).expect("rectangle field");
    (field("x"), field("y"), field("width"), field("height"))
}

pub fn status(result: &gst::Structure) -> String {
    result.get::<String>("status").expect("status")
}

pub fn revision(result: &gst::Structure) -> u64 {
    result.get::<u64>("revision").expect("revision")
}
