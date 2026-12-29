#![expect(
    clippy::expect_used,
    reason = "test setup and assertions require successful GStreamer operations"
)]

//! A placeholder layer added while the program ends: the program still
//! ends. In a process of its own, as it hooks into the log of `GStreamer`.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use common::{Program, watchdog};
use gst::prelude::*;

/// Slots over each other: the upper one has a placeholder layer.
const OVERLAPPING: &str = "layout, type=slots, slots=<\
     [slot, id=main, input=a, x=0.0, y=0.0, width=1.0, height=1.0], \
     [slot, id=inset, input=b, x=0.5, y=0.5, width=0.5, height=0.5]>";

const THREE_OVERLAPPING: &str = "layout, type=slots, slots=<\
     [slot, id=main, input=a, x=0.0, y=0.0, width=1.0, height=1.0], \
     [slot, id=inset, input=b, x=0.5, y=0.5, width=0.5, height=0.5], \
     [slot, id=corner, input=c, x=0.0, y=0.0, width=0.5, height=0.5]>";

fn child(program: &Program, name: &str) -> gst::Element {
    program
        .compositor
        .downcast_ref::<gst::Bin>()
        .expect("a bin")
        .by_name(name)
        .expect("a child")
}

fn has_eos(pad: &gst::Pad) -> bool {
    pad.sticky_event::<gst::event::Eos>(0).is_some()
}

fn wait_until(what: &str, check: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !check() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_end(program: &Program) {
    wait_until("no EOS", || !program.failures().is_empty());
    assert_eq!(program.failures(), ["EOS"]);
}

/// The background ends first, and a feed goes on for a while.
#[test]
fn a_layer_added_after_the_background_ended_ends_too() {
    let _guard = watchdog("late layer", Duration::from_secs(30));
    let program = Program::new(64, 64, &[]);
    program.play();
    let feed = program.attach("a", "red", 64, 64, 30);
    program.wait_frames(5);
    let sink = child(&program, "background-tee")
        .static_pad("sink")
        .expect("tee sink");
    child(&program, "background").send_event(gst::event::Eos::new());
    wait_until("the background goes on", || has_eos(&sink));
    program.wait_frames(5);
    program.apply(OVERLAPPING);
    program.wait_frames(5);
    assert_eq!(program.failures(), Vec::<String>::new());
    feed.source.send_event(gst::event::Eos::new());
    wait_end(&program);
}

/// The tee passes EOS on to the pads it has and keeps it for later ones
/// only afterwards; nothing follows it.
#[test]
fn a_layer_added_while_eos_passes_ends_too() {
    let _guard = watchdog("passing EOS", Duration::from_secs(30));
    common::init();
    gst::log::remove_default_log_function();
    gst::log::set_threshold_for_name("GST_PADS", gst::DebugLevel::Debug);
    let program = Arc::new(Program::new(64, 64, &[]));
    program.play();
    let feed = program.attach("a", "red", 64, 64, 30);
    program.wait_frames(5);
    let tee = child(&program, "background-tee");
    let sink = tee.static_pad("sink").expect("tee sink");
    let first = tee.static_pad("src_0").expect("tee src");
    let added = Arc::new(AtomicBool::new(false));
    let handle = {
        let program = Mutex::new(Some(Arc::clone(&program)));
        let added = Arc::clone(&added);
        gst::log::add_log_function(move |_, _, _, _, _, object, message| {
            let here = object.is_some_and(|object| object.as_ptr() == sink.as_ptr().cast());
            if here
                && message
                    .get()
                    .is_some_and(|text| text.starts_with("sent event"))
                && has_eos(&first)
                && !has_eos(&sink)
                && let Some(program) = program.lock().expect("program").take()
            {
                program.apply(OVERLAPPING);
                added.store(true, Ordering::SeqCst);
            }
        })
    };
    child(&program, "background").send_event(gst::event::Eos::new());
    wait_until("EOS was not caught", || added.load(Ordering::SeqCst));
    gst::log::remove_log_function(handle);
    program.wait_frames(5);
    assert_eq!(program.failures(), Vec::<String>::new());
    feed.source.send_event(gst::event::Eos::new());
    wait_end(&program);
}

/// One thread adds a layer as the tee passes EOS on, so the tee gives the
/// layer its events, and the caps notification of those adds another.
#[test]
fn layers_added_on_two_threads_while_eos_passes_end_too() {
    let _guard = watchdog("two threads", Duration::from_secs(30));
    let program = Arc::new(Program::new(64, 64, &[]));
    program.play();
    let feed = program.attach("a", "red", 64, 64, 30);
    program.wait_frames(5);
    let linked = Arc::new(AtomicBool::new(false));
    let notified = Arc::new(AtomicBool::new(false));
    let first = AtomicBool::new(true);
    child(&program, "mixer").connect_pad_added({
        let (linked, notified) = (Arc::clone(&linked), Arc::clone(&notified));
        let program = Arc::downgrade(&program);
        move |_mixer, pad| {
            if !first.swap(false, Ordering::SeqCst) {
                return;
            }
            let (linked, passing) = (Arc::clone(&linked), Arc::clone(&notified));
            pad.connect_linked(move |_pad, _peer| {
                linked.store(true, Ordering::SeqCst);
                wait_until("no caps", || passing.load(Ordering::SeqCst));
            });
            let (notified, program) = (Arc::clone(&notified), program.clone());
            pad.connect_caps_notify(move |_pad| {
                if !notified.swap(true, Ordering::SeqCst)
                    && let Some(program) = program.upgrade()
                {
                    // Time for the other thread to try to send the EOS.
                    std::thread::sleep(Duration::from_millis(100));
                    program.apply(THREE_OVERLAPPING);
                }
            });
        }
    });
    let (sender, layouts) = mpsc::channel();
    child(&program, "background-tee")
        .static_pad("src_0")
        .expect("tee src")
        .add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, {
            let program = Arc::downgrade(&program);
            move |_pad, info| {
                if let Some(gst::PadProbeData::Event(event)) = &info.data
                    && event.type_() == gst::EventType::Eos
                    && let Some(program) = program.upgrade()
                {
                    let layout = std::thread::spawn(move || {
                        program.apply(OVERLAPPING);
                    });
                    sender.send(layout).expect("a receiver");
                    wait_until("no layer", || linked.load(Ordering::SeqCst));
                }
                gst::PadProbeReturn::Ok
            }
        });
    child(&program, "background").send_event(gst::event::Eos::new());
    let layout = layouts
        .recv_timeout(Duration::from_secs(5))
        .expect("a layout");
    layout.join().expect("applying a layout");
    program.wait_frames(5);
    assert!(notified.load(Ordering::SeqCst), "no caps on the layer");
    assert_eq!(program.failures(), Vec::<String>::new());
    feed.source.send_event(gst::event::Eos::new());
    wait_end(&program);
}

/// Nothing more comes out of a program that ended.
#[test]
fn a_layer_added_after_the_end_does_not_wake_the_program() {
    let _guard = watchdog("after the end", Duration::from_secs(30));
    let program = Program::new(64, 64, &[]);
    program.play();
    program.wait_frames(5);
    program.pipeline.send_event(gst::event::Eos::new());
    wait_end(&program);
    let woken = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&woken);
    program
        .compositor
        .static_pad("src")
        .expect("src pad")
        .add_probe(gst::PadProbeType::DATA_DOWNSTREAM, move |_pad, info| {
            seen.lock().expect("woken").push(match &info.data {
                Some(gst::PadProbeData::Event(event)) => event.type_().to_string(),
                _ => "a frame".to_owned(),
            });
            gst::PadProbeReturn::Ok
        });
    program.apply(OVERLAPPING);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(*woken.lock().expect("woken"), Vec::<String>::new());
}

/// Two layers that go on, after the first run ended.
fn check_second_run(program: &Program) {
    program.wait_frames(5);
    program.apply(OVERLAPPING);
    program.wait_frames(5);
    let layers = child(program, "mixer").sink_pads();
    assert_eq!(layers.len(), 2, "the background and a placeholder");
    for layer in layers {
        assert!(!has_eos(&layer), "{} ended", layer.name());
    }
    assert_eq!(program.failures(), ["EOS"], "of the first run");
}

/// The end of one run does not end layers of the next.
#[test]
fn a_layer_added_after_a_restart_goes_on() {
    let _guard = watchdog("restart", Duration::from_secs(30));
    let program = Program::new(64, 64, &[]);
    program.play();
    program.wait_frames(5);
    program.pipeline.send_event(gst::event::Eos::new());
    wait_end(&program);
    program
        .pipeline
        .set_state(gst::State::Ready)
        .expect("stopping");
    program.play();
    check_second_run(&program);
}

/// A flushing seek starts the background again without `STREAM_START`.
#[test]
fn a_layer_added_after_a_flush_goes_on() {
    let _guard = watchdog("flush", Duration::from_secs(30));
    let program = Program::new(64, 64, &[]);
    program.play();
    program.wait_frames(5);
    program.pipeline.send_event(gst::event::Eos::new());
    wait_end(&program);
    program
        .pipeline
        .seek_simple(gst::SeekFlags::FLUSH, gst::ClockTime::ZERO)
        .expect("seeking");
    check_second_run(&program);
}
