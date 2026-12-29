//! A placeholder layer added while the background starts. In a process of
//! its own, as it hooks into the log of `GStreamer`.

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

/// The tee passes an event on to the pads it has and keeps it for later
/// ones only afterwards. A pad requested in between misses it: a layer
/// without a format crashes the mixer once shown.
#[test]
fn a_layer_added_while_an_event_passes_gets_it() {
    common::init();
    gst::log::remove_default_log_function();
    gst::log::set_threshold_for_name("GST_PADS", gst::DebugLevel::Debug);
    for missed in [
        gst::EventType::StreamStart,
        gst::EventType::Caps,
        gst::EventType::Segment,
    ] {
        let _guard = watchdog("placeholder", Duration::from_secs(30));
        let program = Arc::new(Program::new(64, 64, &[]));
        let child = |name: &str| {
            program
                .compositor
                .downcast_ref::<gst::Bin>()
                .expect("a bin")
                .by_name(name)
                .expect("a child")
        };
        let tee = child("background-tee");
        let sink = tee.static_pad("sink").expect("tee sink");
        let first = tee.static_pad("src_0").expect("tee src");
        let has = move |pad: &gst::Pad| {
            let mut found = false;
            pad.sticky_events_foreach(|event| {
                found |= event.type_() == missed;
                std::ops::ControlFlow::Continue(gst::EventForeachAction::Keep)
            });
            found
        };
        let added = Arc::new(AtomicBool::new(false));
        let handle = {
            let program = Mutex::new(Some(Arc::clone(&program)));
            let added = Arc::clone(&added);
            let sink = sink.clone();
            gst::log::add_log_function(move |_, _, _, _, _, object, message| {
                let here = object.is_some_and(|object| object.as_ptr() == sink.as_ptr().cast());
                if here
                    && message
                        .get()
                        .is_some_and(|text| text.starts_with("sent event"))
                    && has(&first)
                    && !has(&sink)
                    && let Some(program) = program.lock().expect("program").take()
                {
                    program.apply(OVERLAPPING);
                    added.store(true, Ordering::SeqCst);
                }
            })
        };
        program.play();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !added.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "{missed:?} was not caught");
            std::thread::sleep(Duration::from_millis(5));
        }
        gst::log::remove_log_function(handle);
        let layers = child("mixer").sink_pads();
        assert_eq!(layers.len(), 2, "the background and a placeholder");
        for layer in layers {
            // What comes before a frame is there once one arrives.
            let (sender, frames) = mpsc::channel();
            layer.add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
                let _sent = sender.send(());
                gst::PadProbeReturn::Remove
            });
            frames
                .recv_timeout(Duration::from_secs(5))
                .expect("a frame on the layer");
            assert!(has(&layer), "{} has no {missed:?}", layer.name());
        }
        assert_eq!(program.failures(), Vec::<String>::new());
        program.stop();
    }
}
