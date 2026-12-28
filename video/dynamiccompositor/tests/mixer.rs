#![expect(
    clippy::expect_used,
    reason = "test setup and assertions require successful GStreamer operations"
)]

//! What the stock `compositor` does with no inputs, an unused pad, a silent
//! input, an ended input and the last input removed, in the two ways to keep
//! it live: `force-live` alone, or a permanent black live source on the
//! bottom layer. `dynamiccompositor` keeps the background, the one that
//! passes every case; the `force-live` cases that fail are ignored, kept as
//! reproducers (`cargo test --test mixer -- --ignored`).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gst::prelude::*;

const FRAME: Duration = Duration::from_nanos(33_333_333);

fn init() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| gst::init().expect("initializing GStreamer"));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Live {
    /// `compositor force-live=true` and nothing else.
    Forced,
    /// A black live `videotestsrc` on `sink_0`, zorder 0.
    Background,
}

/// An output frame: its PTS, when it arrived, and its centre luma.
#[derive(Clone, Copy, Debug)]
struct Frame {
    pts: gst::ClockTime,
    at: Instant,
    luma: u8,
}

struct Mixer {
    pipeline: gst::Pipeline,
    compositor: gst::Element,
    frames: Arc<Mutex<Vec<Frame>>>,
    started: Instant,
}

fn output_caps() -> gst::Caps {
    gst::Caps::builder("video/x-raw")
        .field("format", "I420")
        .field("width", 320_i32)
        .field("height", 240_i32)
        .field("framerate", gst::Fraction::new(30, 1))
        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
        .build()
}

fn centre_luma(sample: &gst::Sample) -> u8 {
    let buffer = sample.buffer().expect("buffer");
    let map = buffer.map_readable().expect("readable");
    // I420 320x240: the luma plane comes first, 320 bytes a row.
    map.get(120 * 320 + 160).copied().expect("centre pixel")
}

impl Mixer {
    fn new(live: Live) -> Self {
        init();
        let pipeline = gst::Pipeline::new();
        let compositor = gst::ElementFactory::make("compositor")
            .property("force-live", live == Live::Forced)
            .property_from_str("background", "black")
            .build()
            .expect("compositor");
        let caps = gst::ElementFactory::make("capsfilter")
            .property("caps", output_caps())
            .build()
            .expect("capsfilter");
        let sink = gst_app::AppSink::builder().sync(false).build();
        pipeline
            .add_many([&compositor, &caps, sink.upcast_ref()])
            .expect("adding");
        gst::Element::link_many([&compositor, &caps, sink.upcast_ref()]).expect("linking");
        if live == Live::Background {
            let source = gst::ElementFactory::make("videotestsrc")
                .property("is-live", true)
                .property_from_str("pattern", "black")
                .build()
                .expect("videotestsrc");
            let filter = gst::ElementFactory::make("capsfilter")
                .property("caps", output_caps())
                .build()
                .expect("capsfilter");
            pipeline.add_many([&source, &filter]).expect("adding");
            source.link(&filter).expect("linking");
            let pad = compositor.request_pad_simple("sink_%u").expect("mixer pad");
            pad.set_property("zorder", 0_u32);
            filter
                .static_pad("src")
                .expect("src")
                .link(&pad)
                .expect("linking the background");
        }
        let frames = Arc::new(Mutex::new(Vec::new()));
        let collected = Arc::clone(&frames);
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_err| gst::FlowError::Eos)?;
                    let pts = sample
                        .buffer()
                        .and_then(gst::BufferRef::pts)
                        .ok_or(gst::FlowError::Error)?;
                    let frame = Frame {
                        pts,
                        at: Instant::now(),
                        luma: centre_luma(&sample),
                    };
                    collected.lock().expect("frames").push(frame);
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
        Self {
            pipeline,
            compositor,
            frames,
            started: Instant::now(),
        }
    }

    fn play(&mut self) {
        self.started = Instant::now();
        self.pipeline
            .set_state(gst::State::Playing)
            .expect("playing");
    }

    /// A live coloured source on a new mixer pad, behind a valve; returns
    /// the source, the valve and the pad.
    fn input(&self, pattern: &str, buffers: Option<i32>) -> (gst::Element, gst::Element, gst::Pad) {
        let mut source = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .property_from_str("pattern", pattern);
        if let Some(buffers) = buffers {
            source = source.property("num-buffers", buffers);
        }
        let source = source.build().expect("videotestsrc");
        let valve = gst::ElementFactory::make("valve").build().expect("valve");
        let caps = gst::ElementFactory::make("capsfilter")
            .property("caps", output_caps())
            .build()
            .expect("capsfilter");
        // A pipeline still starting would start them before they are linked.
        for element in [&source, &caps, &valve] {
            element.set_locked_state(true);
        }
        self.pipeline
            .add_many([&source, &caps, &valve])
            .expect("adding");
        gst::Element::link_many([&source, &caps, &valve]).expect("linking");
        let pad = self
            .compositor
            .request_pad_simple("sink_%u")
            .expect("mixer pad");
        pad.set_property("zorder", 1_u32);
        valve
            .static_pad("src")
            .expect("src")
            .link(&pad)
            .expect("linking the input");
        for element in [&valve, &caps, &source] {
            element.set_locked_state(false);
            element.sync_state_with_parent().expect("syncing");
        }
        (source, valve, pad)
    }

    fn frames(&self) -> Vec<Frame> {
        self.frames.lock().expect("frames").clone()
    }

    /// Wait until at least `count` frames arrived, at most `limit`.
    fn wait_for(&self, count: usize, limit: Duration) -> Vec<Frame> {
        let deadline = Instant::now() + limit;
        loop {
            let frames = self.frames();
            if frames.len() >= count || Instant::now() > deadline {
                return frames;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn stop(&self) {
        self.pipeline.set_state(gst::State::Null).expect("stopping");
    }
}

impl Drop for Mixer {
    fn drop(&mut self) {
        let _stopped = self.pipeline.set_state(gst::State::Null);
    }
}

/// Timing of a run of frames: the first frame's delay from PLAYING, the
/// largest and 95th percentile wall-clock gaps after the first ten frames,
/// and whether every PTS step is one frame.
struct Timing {
    first: Duration,
    max_gap: Duration,
    p95_gap: Duration,
    steady_pts: bool,
}

fn timing(started: Instant, frames: &[Frame]) -> Timing {
    let first = frames
        .first()
        .map_or(Duration::MAX, |frame| frame.at - started);
    let mut gaps = frames
        .windows(2)
        .skip(10)
        .filter_map(|pair| match pair {
            [a, b] => Some(b.at - a.at),
            _ => None,
        })
        .collect::<Vec<_>>();
    gaps.sort_unstable();
    let max_gap = gaps.last().copied().unwrap_or_default();
    let p95_gap = gaps.get(gaps.len() * 95 / 100).copied().unwrap_or_default();
    let steady_pts = frames.windows(2).all(|pair| match pair {
        [a, b] => {
            let step = b.pts.nseconds().saturating_sub(a.pts.nseconds());
            let steady = (33_333_332..=33_333_334).contains(&step);
            if !steady {
                println!("PTS {} -> {} after {:?}", a.pts, b.pts, b.at - a.at);
            }
            steady
        }
        _ => true,
    });
    Timing {
        first,
        max_gap,
        p95_gap,
        steady_pts,
    }
}

/// The run keeps one frame per period: every PTS one frame after the last,
/// and no wall-clock gap above ten frame periods after warm-up. The target
/// on a quiet machine is three; ten is a watchdog that a busy machine
/// running tests in parallel still meets. The printed numbers are the
/// measurement.
fn assert_continuous(name: &str, started: Instant, frames: &[Frame]) {
    let timing = timing(started, frames);
    println!(
        "{name}: {} frames, first after {:?}, gaps max {:?} p95 {:?}",
        frames.len(),
        timing.first,
        timing.max_gap,
        timing.p95_gap
    );
    assert!(timing.steady_pts, "{name}: PTS steps are not one frame");
    assert!(
        timing.max_gap < FRAME * 10,
        "{name}: a {:?} gap between frames",
        timing.max_gap
    );
}

fn black(frame: &Frame) -> bool {
    frame.luma <= 20
}

fn empty_canvas_plays(live: Live) {
    let mut mixer = Mixer::new(live);
    mixer.play();
    let frames = mixer.wait_for(90, Duration::from_secs(10));
    assert!(frames.len() >= 90, "{live:?}: {} frames", frames.len());
    assert!(
        frames.iter().all(black),
        "{live:?}: the empty canvas is black"
    );
    assert_continuous(&format!("{live:?} empty"), mixer.started, &frames);
    mixer.stop();
}

#[test]
fn an_empty_forced_live_compositor_plays() {
    empty_canvas_plays(Live::Forced);
}

#[test]
fn an_empty_compositor_with_a_background_plays() {
    empty_canvas_plays(Live::Background);
}

fn unused_pad_does_not_stall(live: Live) {
    let mut mixer = Mixer::new(live);
    let _unused = mixer.compositor.request_pad_simple("sink_%u").expect("pad");
    mixer.play();
    let frames = mixer.wait_for(60, Duration::from_secs(10));
    assert!(frames.len() >= 60, "{live:?}: {} frames", frames.len());
    assert_continuous(&format!("{live:?} unused pad"), mixer.started, &frames);
}

#[test]
fn an_unused_pad_does_not_stall_a_forced_live_compositor() {
    unused_pad_does_not_stall(Live::Forced);
}

#[test]
fn an_unused_pad_does_not_stall_a_compositor_with_a_background() {
    unused_pad_does_not_stall(Live::Background);
}

/// A white input plays, then its valve drops every buffer: the output goes
/// on, and the mixer repeats the input's last frame.
fn silent_input_repeats(live: Live) {
    let mut mixer = Mixer::new(live);
    mixer.play();
    mixer.wait_for(15, Duration::from_secs(10));
    let (_source, valve, _pad) = mixer.input("white", None);
    let before = mixer.wait_for(45, Duration::from_secs(10)).len();
    valve.set_property("drop", true);
    let frames = mixer.wait_for(before + 60, Duration::from_secs(10));
    assert!(frames.len() >= before + 60, "{live:?}: output stopped");
    assert_continuous(&format!("{live:?} silent input"), mixer.started, &frames);
    let last = frames.last().expect("a frame");
    assert!(
        !black(last),
        "{live:?}: a silent input's last frame stays on the canvas"
    );
}

#[test]
#[ignore = "on 1.28.9 the output PTS restarts at 0 when the first input joins"]
fn a_silent_input_freezes_in_a_forced_live_compositor() {
    silent_input_repeats(Live::Forced);
}

#[test]
fn a_silent_input_freezes_in_a_compositor_with_a_background() {
    silent_input_repeats(Live::Background);
}

/// A white input sends 30 frames and EOS: the output goes on.
fn ended_input_keeps_playing(live: Live) {
    let mut mixer = Mixer::new(live);
    mixer.play();
    mixer.wait_for(15, Duration::from_secs(10));
    let (_source, _valve, _pad) = mixer.input("white", Some(30));
    let frames = mixer.wait_for(120, Duration::from_secs(10));
    assert!(frames.len() >= 120, "{live:?}: {} frames", frames.len());
    assert_continuous(&format!("{live:?} ended input"), mixer.started, &frames);
    assert!(
        frames.iter().any(|frame| !black(frame)),
        "{live:?}: the input was drawn"
    );
    let last = frames.last().expect("a frame");
    println!("{live:?} ended input: last centre luma {}", last.luma);
}

#[test]
#[ignore = "on 1.28.9 the output PTS restarts at 0 when the first input joins, and after its EOS the output is no longer paced"]
fn an_ended_input_does_not_end_a_forced_live_compositor() {
    ended_input_keeps_playing(Live::Forced);
}

#[test]
fn an_ended_input_does_not_end_a_compositor_with_a_background() {
    ended_input_keeps_playing(Live::Background);
}

/// The only input is unlinked, released and removed while playing: the
/// output goes on, black.
fn last_input_removed(live: Live) {
    let mut mixer = Mixer::new(live);
    mixer.play();
    let (source, valve, pad) = mixer.input("white", None);
    let before = mixer.wait_for(45, Duration::from_secs(10)).len();
    let caps = source
        .static_pad("src")
        .and_then(|pad| pad.peer())
        .and_then(|peer| peer.parent_element())
        .expect("capsfilter");
    for element in [&source, &caps, &valve] {
        element.set_state(gst::State::Null).expect("stopping");
    }
    let src = valve.static_pad("src").expect("src");
    src.unlink(&pad).expect("unlinking");
    mixer.compositor.release_request_pad(&pad);
    mixer
        .pipeline
        .remove_many([&source, &caps, &valve])
        .expect("removing");
    let frames = mixer.wait_for(before + 60, Duration::from_secs(10));
    assert!(frames.len() >= before + 60, "{live:?}: output stopped");
    assert_continuous(
        &format!("{live:?} last input removed"),
        mixer.started,
        &frames,
    );
    assert!(
        frames.last().is_some_and(black),
        "{live:?}: the canvas is black again"
    );
}

#[test]
#[ignore = "on 1.28.9 the output PTS restarts at 0 when the first input joins"]
fn removing_the_last_input_keeps_a_forced_live_compositor_playing() {
    last_input_removed(Live::Forced);
}

#[test]
fn removing_the_last_input_keeps_a_compositor_with_a_background_playing() {
    last_input_removed(Live::Background);
}
