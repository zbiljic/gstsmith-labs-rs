#![expect(
    clippy::expect_used,
    reason = "test setup and assertions require successful GStreamer operations"
)]

use gst::prelude::*;
use gststandbysrc::{Pattern, Status};

fn pull(sink: &gst_app::AppSink) -> gst::Buffer {
    let sample = sink
        .try_pull_sample(gst::ClockTime::SECOND * 2)
        .expect("frame");
    let buffer = sample.buffer_owned().expect("buffer");
    assert_eq!(buffer.size(), 1280 * 720 * 3 / 2);
    assert_eq!(buffer.duration(), Some(gst::ClockTime::SECOND / 12));
    buffer
}

fn assert_idle(sink: &gst_app::AppSink) {
    assert!(
        sink.try_pull_sample(gst::ClockTime::from_mseconds(200))
            .is_none()
    );
    assert!(!sink.is_eos());
}

fn setup() -> (gst::Pipeline, gst::Element, gst_app::AppSink) {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        gst::init().expect("GStreamer");
        gststandbysrc::plugin_register_static().expect("register standby source");
    });
    let pipeline = gst::parse::launch(
        "standbysrc name=src animate=false ! video/x-raw,format=I420,width=1280,height=720,framerate=12/1 ! appsink name=sink sync=false",
    ).expect("pipeline").downcast::<gst::Pipeline>().expect("pipeline");
    let src = pipeline.by_name("src").expect("standby");
    let sink = pipeline
        .by_name("sink")
        .expect("sink")
        .downcast::<gst_app::AppSink>()
        .expect("appsink");
    (pipeline, src, sink)
}

#[test]
fn disabling_animation_preserves_pending_updates_in_either_order() {
    let (pipeline, src, sink) = setup();
    for disable_first in [false, true] {
        for change_pattern in [false, true] {
            src.set_property("pattern", Pattern::Globe);
            src.set_property("status", Status::Connecting);
            src.set_property("animate", true);
            // Change properties as the first buffer leaves, before the next create().
            let source = src.clone();
            src.static_pad("src").expect("source pad").add_probe(
                gst::PadProbeType::BUFFER,
                move |_, _| {
                    if disable_first {
                        source.set_property("animate", false);
                    }
                    if change_pattern {
                        source.set_property("pattern", Pattern::Sunset);
                    } else {
                        source.set_property("status", Status::SignalLost);
                    }
                    if !disable_first {
                        source.set_property("animate", false);
                    }
                    gst::PadProbeReturn::Remove
                },
            );
            pipeline.set_state(gst::State::Playing).expect("play");
            let first = pull(&sink);
            let frame = pull(&sink);
            assert_idle(&sink);
            pipeline.set_state(gst::State::Null).expect("stop");
            let before = first.map_readable().expect("first frame");
            let after = frame.map_readable().expect("updated frame");
            let band = 480 * 1280..560 * 1280;
            assert_ne!(before.get(band.clone()), after.get(band));
            assert_eq!(before.get(..1280) != after.get(..1280), change_pattern);
        }
    }
}

#[test]
fn rapid_still_updates_do_not_delay_animation() {
    let (pipeline, src, sink) = setup();
    pipeline.set_state(gst::State::Playing).expect("play");
    pull(&sink);
    for status in [Status::Reconnecting, Status::SignalLost].repeat(6) {
        src.set_property("status", status);
        pull(&sink);
    }
    let start = std::time::Instant::now();
    src.set_property("animate", true);
    pull(&sink);
    pull(&sink);
    assert!(start.elapsed() < std::time::Duration::from_millis(400));
    pipeline.set_state(gst::State::Null).expect("stop");
}

#[test]
fn still_updates_animation_and_restart() {
    let (pipeline, src, sink) = setup();
    pipeline.set_state(gst::State::Playing).expect("play");
    let first = pull(&sink);
    assert_eq!(src.property::<Status>("status"), Status::Connecting);
    assert_idle(&sink);
    let first_pixels = first.map_readable().expect("pixels");
    assert_eq!(src.property::<Pattern>("pattern"), Pattern::Globe);
    let mut previous = first.pts().expect("first pts");
    for pattern in [
        Pattern::Sunset,
        Pattern::Aurora,
        Pattern::Prism,
        Pattern::Singularity,
        Pattern::Globe,
    ] {
        src.set_property("pattern", pattern);
        let still = pull(&sink);
        let pts = still.pts().expect("pattern pts");
        assert!(pts > previous);
        previous = pts;
        let pixels = still.map_readable().expect("pixels");
        assert_eq!(
            pixels.as_slice() == first_pixels.as_slice(),
            pattern == Pattern::Globe
        );
        src.set_property("pattern", pattern);
        assert_idle(&sink);
    }

    let mut titles = Vec::new();
    for status in [Status::Connecting, Status::Reconnecting, Status::SignalLost] {
        src.set_property("status", status);
        let frame = if status == Status::Connecting {
            first.clone()
        } else {
            let update = pull(&sink);
            let pts = update.pts().expect("updated pts");
            assert!(pts > previous);
            previous = pts;
            update
        };
        let pixels = frame.map_readable().expect("pixels");
        let title = pixels.get(480 * 1280..560 * 1280).expect("title").to_vec();
        assert!(!titles.contains(&title));
        titles.push(title);
        assert_eq!(pixels.get(..480 * 1280), first_pixels.get(..480 * 1280));
        assert_eq!(pixels.get(560 * 1280..), first_pixels.get(560 * 1280..));
        assert_idle(&sink);
    }

    let start = std::time::Instant::now();
    src.set_property("animate", true);
    let mut last = None;
    for _ in 0..=36 {
        let frame = pull(&sink);
        let pts = frame.pts().expect("live pts");
        assert!(pts > previous);
        previous = pts;
        let pixels = frame.map_readable().expect("pixels");
        let globe = pixels.get(188 * 1280..412 * 1280).expect("globe").to_vec();
        assert_ne!(last.as_ref(), Some(&globe));
        last = Some(globe);
    }
    assert!(start.elapsed() >= std::time::Duration::from_millis(2900));
    assert_eq!(last.as_deref(), first_pixels.get(188 * 1280..412 * 1280));
    src.set_property("animate", false);
    // A stalled test thread can let one more animated frame through.
    let _ = sink.try_pull_sample(gst::ClockTime::from_mseconds(100));
    assert_idle(&sink);
    pipeline
        .set_state(gst::State::Null)
        .expect("stop while idle");
    pipeline.set_state(gst::State::Playing).expect("restart");
    let restarted = pull(&sink);
    let pixels = restarted.map_readable().expect("pixels");
    assert_eq!(
        pixels.get(480 * 1280..560 * 1280),
        titles.last().map(Vec::as_slice)
    );
    assert_idle(&sink);
    assert!(pipeline.send_event(gst::event::Eos::new()));
    let bus = pipeline.bus().expect("bus");
    bus.timed_pop_filtered(gst::ClockTime::SECOND * 2, &[gst::MessageType::Eos])
        .expect("EOS wakes an idle source");
    pipeline.set_state(gst::State::Null).expect("stop");
}
