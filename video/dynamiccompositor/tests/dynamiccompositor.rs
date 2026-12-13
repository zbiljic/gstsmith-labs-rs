#![expect(
    clippy::expect_used,
    reason = "test setup and assertions require successful GStreamer operations"
)]

//! `dynamiccompositor` keeps one live canvas while feeds come and go, go
//! quiet or end, and while its layout changes.

mod common;

use std::time::{Duration, Instant};

use common::{Colour, Program, rect, revision, slots, status, watchdog};
use gst::glib;
use gst::prelude::*;

const SECOND: Duration = Duration::from_secs(1);

fn availability(program: &Program, id: &str) -> Option<String> {
    program
        .inputs()
        .into_iter()
        .find(|input| input.get::<&str>("input-id").ok() == Some(id))
        .map(|input| input.get::<String>("availability").expect("availability"))
}

fn wait_availability(program: &Program, id: &str, wanted: &str, limit: Duration) -> Duration {
    let started = Instant::now();
    while started.elapsed() < limit && availability(program, id).as_deref() != Some(wanted) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let now = availability(program, id);
    assert_eq!(now.as_deref(), Some(wanted), "{id} within {limit:?}");
    started.elapsed()
}

#[test]
fn the_element_registers_with_its_pads_and_properties() {
    common::init();
    let factory = gst::ElementFactory::find("dynamiccompositor").expect("factory");
    let templates = factory
        .static_pad_templates()
        .iter()
        .map(|template| (template.name_template().to_string(), template.presence()))
        .collect::<Vec<_>>();
    assert!(templates.contains(&("src".to_owned(), gst::PadPresence::Always)));
    assert!(templates.contains(&("sink_%u".to_owned(), gst::PadPresence::Request)));
    let element = factory.create().build().expect("element");
    assert_eq!(element.property::<u64>("stall-timeout"), 2_000_000_000);
    assert_eq!(element.property::<u32>("background"), 0xff00_0000);
    let caps = element.property::<gst::Caps>("output-caps");
    assert_eq!(
        caps.to_string(),
        "video/x-raw, width=(int)1280, height=(int)720, framerate=(fraction)30/1, \
         pixel-aspect-ratio=(fraction)1/1"
    );
    // Caps it cannot use leave the old ones in place.
    element.set_property(
        "output-caps",
        "video/x-raw,width=[1,10]"
            .parse::<gst::Caps>()
            .expect("caps"),
    );
    assert_eq!(element.property::<gst::Caps>("output-caps"), caps);
}

#[test]
fn an_empty_program_plays_black() {
    let _guard = watchdog("empty", 30 * SECOND);
    let program = Program::new(320, 240, &[]);
    program.record(true);
    program.play();
    program.wait_frames(90);
    let frames = program.frames();
    assert!(frames.len() >= 90, "{} frames", frames.len());
    for frame in &frames {
        assert_eq!((frame.width, frame.height), (320, 240));
        assert_eq!(frame.colour(160, 120), Colour::Black);
        assert_eq!(frame.colour(5, 5), Colour::Black);
    }
    for pair in frames.windows(2) {
        let step = pair[1].pts.nseconds() - pair[0].pts.nseconds();
        assert!(
            (33_333_333..=33_333_334).contains(&step),
            "a {step} ns step"
        );
        let duration = pair[0].duration.expect("a duration").nseconds();
        assert!(
            (33_333_333..=33_333_334).contains(&duration),
            "a {duration} ns duration"
        );
    }
    let first = frames.first().expect("a frame").pts;
    let last = frames.last().expect("a frame").pts;
    assert!(
        last - first >= gst::ClockTime::from_mseconds(2900),
        "{first} to {last}"
    );
    assert!(program.failures().is_empty(), "{:?}", program.failures());
}

#[test]
fn feeds_attach_and_leave_while_the_program_plays() {
    let _guard = watchdog("attach", 60 * SECOND);
    let program = Program::new(320, 240, &[]);
    program.play();
    program.wait_frames(5);
    let red = program.attach("a", "red", 320, 240, 30);
    program.wait_for("a red canvas", 5 * SECOND, |frame| {
        frame.colour(160, 120) == Colour::Red
    });
    // Another size and rate: the grid gives each half the canvas.
    let blue = program.attach("b", "blue", 176, 144, 25);
    program.wait_for("red then blue", 5 * SECOND, |frame| {
        frame.colour(80, 120) == Colour::Red && frame.colour(240, 120) == Colour::Blue
    });
    program.detach(&red);
    program.wait_for("blue alone", 5 * SECOND, |frame| {
        frame.colour(160, 120) == Colour::Blue
    });
    program.detach(&blue);
    program.wait_for("black again", 5 * SECOND, |frame| {
        frame.colour(160, 120) == Colour::Black
    });
    let red = program.attach("a", "red", 320, 240, 30);
    program.wait_for("a red canvas again", 5 * SECOND, |frame| {
        frame.colour(160, 120) == Colour::Red
    });
    let frame = program.latest().expect("frame");
    assert_eq!((frame.width, frame.height), (320, 240));
    let attached = program.messages_named("input-attached");
    let detached = program.messages_named("input-detached");
    assert_eq!((attached.len(), detached.len()), (3, 2));
    let pads = attached
        .iter()
        .map(|message| message.get::<String>("pad").expect("pad"))
        .collect::<Vec<_>>();
    println!("pads: {pads:?}");
    program.detach(&red);
    assert!(program.failures().is_empty(), "{:?}", program.failures());
}

#[test]
fn the_fallback_covers_the_canvas_while_no_input_is_drawn() {
    let _guard = watchdog("fallback", 60 * SECOND);
    let program = Program::new(160, 120, &[("stall-timeout", 300_000_000_u64.to_value())]);
    program.play();
    program.wait_frames(3);
    let baseline = program.counts();
    let centre = |colour: Colour| move |frame: &common::Frame| frame.colour(80, 60) == colour;
    let fallback = program.attach_fallback("green");
    program.wait_for("the fallback", 5 * SECOND, centre(Colour::Green));
    assert_eq!(program.composition().get::<bool>("fallback"), Ok(true));

    let camera = program.attach("camera", "red", 160, 120, 30);
    program.wait_for("the camera", 5 * SECOND, centre(Colour::Red));
    assert_eq!(program.composition().get::<bool>("fallback"), Ok(false));

    // A stalled input's placeholder does not hide the fallback.
    camera.silence(true);
    program.wait_for(
        "the fallback over a stall",
        5 * SECOND,
        centre(Colour::Green),
    );
    camera.silence(false);
    program.wait_for("the camera back", 5 * SECOND, centre(Colour::Red));

    program.detach(&camera);
    program.wait_for(
        "the fallback after a release",
        5 * SECOND,
        centre(Colour::Green),
    );

    // A fallback source that ends leaves its last picture.
    fallback.source.send_event(gst::event::Eos::new());
    std::thread::sleep(SECOND);
    program.wait_for("the last fallback picture", SECOND, centre(Colour::Green));
    program.detach(&fallback);
    program.wait_for("the background", 5 * SECOND, centre(Colour::Black));
    assert_eq!(program.composition().get::<bool>("fallback"), Ok(false));
    assert_eq!(program.counts(), baseline, "children and mixer pads");
    assert!(program.failures().is_empty(), "{:?}", program.failures());
}

#[test]
fn a_program_with_a_fallback_still_ends() {
    let _guard = watchdog("fallback end", 30 * SECOND);
    let program = Program::new(160, 120, &[]);
    program.play();
    let _fallback = program.attach_fallback("green");
    program.wait_for("the fallback", 5 * SECOND, |frame| {
        frame.colour(80, 60) == Colour::Green
    });
    program.pipeline.send_event(gst::event::Eos::new());
    let deadline = Instant::now() + 5 * SECOND;
    while !program.failures().iter().any(|failure| failure == "EOS") {
        assert!(Instant::now() < deadline, "no EOS");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn there_is_one_fallback_pad_at_most() {
    let _guard = watchdog("one fallback", 30 * SECOND);
    let program = Program::new(160, 120, &[]);
    let first = program
        .compositor
        .request_pad_simple("fallback")
        .expect("a fallback pad");
    assert!(program.compositor.request_pad_simple("fallback").is_none());
    assert!(program.inputs().is_empty(), "the fallback is not an input");
    program.compositor.release_request_pad(&first);
    assert!(program.compositor.request_pad_simple("fallback").is_some());
}

#[test]
fn a_hundred_attach_and_release_cycles_leave_nothing_behind() {
    let _guard = watchdog("cycles", 120 * SECOND);
    let program = Program::new(160, 120, &[]);
    program.play();
    program.wait_frames(3);
    let baseline = program.counts();
    for cycle in 0..100 {
        let feed = program.attach(
            "cycling",
            if cycle % 2 == 0 { "red" } else { "blue" },
            160,
            120,
            30,
        );
        if cycle % 10 == 0 {
            program.wait_for("the cycling feed", 5 * SECOND, |frame| {
                frame.colour(80, 60) != Colour::Black
            });
        }
        program.detach(&feed);
    }
    assert_eq!(program.counts(), baseline, "children and mixer pads");
    assert_eq!(program.inputs().len(), 0);
    program.wait_frames(10);
    assert!(program.failures().is_empty(), "{:?}", program.failures());
}

#[test]
fn an_input_whose_upstream_fails_the_latency_query_does_not_stall_the_output() {
    let _guard = watchdog("latency", 30 * SECOND);
    let program = Program::new(160, 120, &[]);
    program.play();
    let other = program.attach("other", "red", 160, 120, 30);
    program.wait_frames(3);
    let upstream = gst::Pad::builder(gst::PadDirection::Src)
        .name("mute")
        .query_function(|_pad, _parent, _query| false)
        .build();
    upstream
        .set_active(true)
        .expect("activating the upstream pad");
    upstream
        .link(&program.request("mute"))
        .expect("linking the upstream pad");
    // The mixer asks for its latency again once a pad is released.
    program.detach(&other);
    let start = program.count();
    std::thread::sleep(SECOND);
    let produced = program.count() - start;
    assert!(produced >= 10, "{produced} frames in a second");
}

#[test]
fn a_second_pad_with_a_linked_input_id_is_refused() {
    let _guard = watchdog("duplicate", 30 * SECOND);
    let program = Program::new(160, 120, &[]);
    program.play();
    let original = program.attach("camera", "red", 160, 120, 30);
    program.wait_for("the original", 5 * SECOND, |frame| {
        frame.colour(80, 60) == Colour::Red
    });
    let pad = program.request("camera");
    let source = gst::ElementFactory::make("videotestsrc")
        .property("is-live", true)
        .property_from_str("pattern", "blue")
        .build()
        .expect("source");
    program.pipeline.add(&source).expect("adding");
    let linked = source.static_pad("src").expect("src").link(&pad);
    assert_eq!(linked, Err(gst::PadLinkError::Refused));
    let rejected = program.messages_named("input-rejected");
    assert_eq!(rejected.len(), 1);
    assert_eq!(
        rejected
            .first()
            .and_then(|message| message.get::<&str>("reason").ok()),
        Some("duplicate-input-id")
    );
    program.wait_frames(10);
    assert_eq!(program.latest().expect("frame").colour(80, 60), Colour::Red);
    program.pipeline.remove(&source).expect("removing");
    program.compositor.release_request_pad(&pad);
    program.detach(&original);
}

#[test]
fn state_changes_repeat_cleanly() {
    let _guard = watchdog("states", 60 * SECOND);
    let program = Program::new(160, 120, &[]);
    let feed = program.attach("a", "red", 160, 120, 30);
    for _ in 0..3 {
        program.play();
        program.wait_for("red", 5 * SECOND, |frame| {
            frame.colour(80, 60) == Colour::Red
        });
        program
            .pipeline
            .set_state(gst::State::Ready)
            .expect("ready");
        program.play();
        program.wait_frames(5);
        program.stop();
    }
    program.play();
    program.wait_for("red at last", 5 * SECOND, |frame| {
        frame.colour(80, 60) == Colour::Red
    });
    program.detach(&feed);
    program.stop();
}

/// Health with a short timeout: a silent feed stalls, its slot shows a
/// placeholder while the other keeps moving, and it comes back.
#[test]
fn a_silent_feed_stalls_and_recovers_while_the_other_keeps_moving() {
    let _guard = watchdog("stall", 60 * SECOND);
    let timeout = Duration::from_millis(400);
    let program = Program::new(320, 240, &[("stall-timeout", 400_000_000_u64.to_value())]);
    program.play();
    let moving = program.attach("a", "ball", 320, 240, 30);
    let quiet = program.attach("b", "blue", 320, 240, 30);
    program.wait_for("both", 5 * SECOND, |frame| {
        frame.colour(240, 120) == Colour::Blue
    });
    wait_availability(&program, "a", "live", 5 * SECOND);
    program.clear_messages();
    quiet.silence(true);
    let took = wait_availability(&program, "b", "stalled", 5 * SECOND);
    println!("stalled after {took:?} for a {timeout:?} timeout");
    assert!(
        took < timeout + Duration::from_millis(300),
        "stall seen after {took:?}"
    );
    program.wait_for("the placeholder", 2 * SECOND, |frame| {
        frame.colour(240, 120) == Colour::Black
    });
    // The other region keeps changing: its frames are not repeats.
    let before = program.latest().expect("frame").digest(0, 60, 160, 120);
    program.wait_for("the ball moving", 2 * SECOND, |frame| {
        frame.digest(0, 60, 160, 120) != before
    });
    let slot = program.slot("b").expect("slot b");
    assert_eq!(slot.get::<&str>("shows"), Ok("placeholder"));
    assert_eq!(slot.get::<&str>("reason"), Ok("stalled"));
    quiet.silence(false);
    wait_availability(&program, "b", "live", 2 * SECOND);
    program.wait_for("blue again", 2 * SECOND, |frame| {
        frame.colour(240, 120) == Colour::Blue
    });
    let events = program
        .messages_named("input-availability")
        .iter()
        .map(|message| {
            (
                message.get::<String>("input-id").expect("id"),
                message.get::<String>("availability").expect("availability"),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        events,
        [
            ("b".to_owned(), "stalled".to_owned()),
            ("b".to_owned(), "live".to_owned())
        ],
        "one event per change"
    );
    program.detach(&moving);
    program.detach(&quiet);
}

#[test]
fn the_hide_policy_shows_the_layers_under_a_stalled_inset() {
    let _guard = watchdog("hide", 60 * SECOND);
    let program = Program::new(320, 240, &[("stall-timeout", 300_000_000_u64.to_value())]);
    program.compositor.set_property_from_str("layout", "pip");
    program.play();
    let main = program.attach("a", "red", 320, 240, 30);
    let inset = program.attach("b", "blue", 320, 240, 30);
    // The inset sits at the bottom right: 0.25 of the canvas, 0.025 in.
    let (x, y) = (248, 186);
    program.wait_for("the inset", 5 * SECOND, |frame| {
        frame.colour(x, y) == Colour::Blue
    });
    inset.silence(true);
    program.wait_for(
        "a black placeholder over the main picture",
        3 * SECOND,
        |frame| frame.colour(x, y) == Colour::Black && frame.colour(40, 40) == Colour::Red,
    );
    program
        .compositor
        .set_property_from_str("offline-policy", "hide");
    program.wait_for(
        "the main picture through the hidden inset",
        3 * SECOND,
        |frame| frame.colour(x, y) == Colour::Red,
    );
    assert_eq!(
        program
            .slot("b")
            .and_then(|slot| slot.get::<String>("shows").ok())
            .as_deref(),
        Some("nothing")
    );
    program.detach(&main);
    program.detach(&inset);
}

#[test]
fn an_ended_feed_comes_back_on_a_new_pad_with_its_id() {
    let _guard = watchdog("eos", 60 * SECOND);
    let program = Program::new(320, 240, &[]);
    program.play();
    program.apply(
        "layout, type=slots, slots=<[slot, id=left, input=a, x=0.0, y=0.0, width=0.5, height=1.0], \
         [slot, id=right, input=b, x=0.5, y=0.0, width=0.5, height=1.0]>",
    );
    let steady = program.attach("a", "red", 320, 240, 30);
    let ending = program.attach("b", "blue", 320, 240, 30);
    program.wait_for("both", 5 * SECOND, |frame| {
        frame.colour(80, 120) == Colour::Red && frame.colour(240, 120) == Colour::Blue
    });
    let first_pad = ending.pad.name();
    ending.pad.send_event(gst::event::Eos::new());
    wait_availability(&program, "b", "ended", 2 * SECOND);
    program.wait_for("the placeholder", 2 * SECOND, |frame| {
        frame.colour(240, 120) == Colour::Black && frame.colour(80, 120) == Colour::Red
    });
    assert_eq!(
        program
            .slot("right")
            .and_then(|slot| slot.get::<String>("reason").ok())
            .as_deref(),
        Some("ended")
    );
    program.detach(&ending);
    assert_eq!(
        program
            .slot("right")
            .and_then(|slot| slot.get::<String>("reason").ok())
            .as_deref(),
        Some("detached")
    );
    let back = program.attach("b", "green", 320, 240, 30);
    assert_ne!(back.pad.name(), first_pad);
    program.wait_for("the right slot reclaimed", 5 * SECOND, |frame| {
        frame.colour(240, 120) == Colour::Green
    });
    // Every feed ending leaves the program playing.
    steady.pad.send_event(gst::event::Eos::new());
    back.pad.send_event(gst::event::Eos::new());
    wait_availability(&program, "a", "ended", 2 * SECOND);
    wait_availability(&program, "b", "ended", 2 * SECOND);
    program.wait_frames(30);
    assert!(program.failures().is_empty(), "{:?}", program.failures());
    program.detach(&steady);
    program.detach(&back);
}

#[test]
fn pads_that_never_send_a_frame_wait_without_stalling_the_output() {
    let _guard = watchdog("waiting", 30 * SECOND);
    let program = Program::new(320, 240, &[("stall-timeout", 200_000_000_u64.to_value())]);
    let unlinked = program.request("idle");
    program.play();
    let silent = program.attach_with("silent", "red", (320, 240, 30), true);
    program.wait_frames(30);
    let started = Instant::now();
    program.wait_frames(30);
    assert!(
        started.elapsed() < 2 * SECOND,
        "30 frames took {:?}",
        started.elapsed()
    );
    assert_eq!(availability(&program, "silent").as_deref(), Some("waiting"));
    let inputs = program.inputs();
    let idle = inputs
        .iter()
        .find(|input| input.get::<&str>("pad").ok() == Some(unlinked.name().as_str()))
        .expect("the unlinked pad is listed");
    assert_eq!(idle.get::<bool>("linked"), Ok(false));
    let slot = program.slot("silent").expect("slot");
    assert_eq!(slot.get::<&str>("reason"), Ok("waiting"));
    assert_eq!(
        program.latest().expect("frame").colour(160, 120),
        Colour::Black
    );
    program.compositor.release_request_pad(&unlinked);
    program.detach(&silent);
}

#[test]
fn pausing_longer_than_the_timeout_does_not_stall_feeds() {
    let _guard = watchdog("pause", 30 * SECOND);
    let program = Program::new(160, 120, &[("stall-timeout", 300_000_000_u64.to_value())]);
    program.play();
    let feed = program.attach("a", "red", 160, 120, 30);
    wait_availability(&program, "a", "live", 5 * SECOND);
    program.clear_messages();
    program
        .pipeline
        .set_state(gst::State::Paused)
        .expect("pausing");
    std::thread::sleep(Duration::from_millis(800));
    program.play();
    program.wait_frames(30);
    assert!(
        program.messages_named("input-availability").is_empty(),
        "{:?}",
        program.messages()
    );
    program.detach(&feed);
}

#[test]
fn a_stalled_feed_can_be_released() {
    let _guard = watchdog("release stalled", 30 * SECOND);
    let program = Program::new(160, 120, &[("stall-timeout", 200_000_000_u64.to_value())]);
    program.play();
    let feed = program.attach("a", "red", 160, 120, 30);
    wait_availability(&program, "a", "live", 5 * SECOND);
    feed.silence(true);
    wait_availability(&program, "a", "stalled", 2 * SECOND);
    program.detach(&feed);
    assert_eq!(program.inputs().len(), 0);
    program.wait_for("black", 2 * SECOND, |frame| {
        frame.colour(80, 60) == Colour::Black
    });
}

#[test]
fn a_disabled_feed_keeps_its_slot_but_is_not_drawn() {
    let _guard = watchdog("disabled", 30 * SECOND);
    let program = Program::new(320, 240, &[]);
    program.play();
    program.apply(
        "layout, type=slots, slots=<[slot, id=all, input=a, x=0.0, y=0.0, width=1.0, height=1.0]>",
    );
    let feed = program.attach("a", "red", 320, 240, 30);
    program.wait_for("red", 5 * SECOND, |frame| {
        frame.colour(160, 120) == Colour::Red
    });
    feed.pad.set_property("enabled", false);
    program.wait_for("disabled", 2 * SECOND, |frame| {
        frame.colour(160, 120) == Colour::Black
    });
    assert_eq!(
        program
            .slot("all")
            .and_then(|slot| slot.get::<String>("reason").ok())
            .as_deref(),
        Some("disabled")
    );
    assert_eq!(availability(&program, "a").as_deref(), Some("live"));
    feed.pad.set_property("enabled", true);
    program.wait_for("enabled", 2 * SECOND, |frame| {
        frame.colour(160, 120) == Colour::Red
    });
    program.detach(&feed);
}

const FIXTURE: &str = "request, expected-revision=(guint64)0, layout=[layout, type=slots, slots=< \
    [slot, id=main, input=camera-1, x=0.0, y=0.0, width=0.6666666666666666, height=1.0], \
    [slot, id=upper, input=camera-2, x=0.6666666666666666, y=0.0, width=0.3333333333333333, height=0.5], \
    [slot, id=lower, input=slides, x=0.6666666666666666, y=0.5, width=0.3333333333333333, height=0.5] >]";

/// The acceptance scenario: the three-slot layout before any feed, feeds
/// out of order, camera-2 stalls, leaves and comes back on a new pad.
#[test]
fn the_three_slot_scenario_changes_only_the_upper_region() {
    let _guard = watchdog("fixture", 60 * SECOND);
    let program = Program::new(960, 540, &[("stall-timeout", 400_000_000_u64.to_value())]);
    let result = program.apply(FIXTURE);
    assert_eq!(
        (status(&result).as_str(), revision(&result)),
        ("applied", 1)
    );
    program.play();
    let rects = slots(&program.composition())
        .iter()
        .map(|slot| (slot.get::<String>("id").expect("id"), rect(slot)))
        .collect::<Vec<_>>();
    assert_eq!(
        rects,
        [
            ("main".to_owned(), (0, 0, 640, 540)),
            ("upper".to_owned(), (640, 0, 320, 270)),
            ("lower".to_owned(), (640, 270, 320, 270)),
        ]
    );
    let slides = program.attach("slides", "green", 640, 360, 15);
    let camera_1 = program.attach("camera-1", "ball", 640, 540, 30);
    let camera_2 = program.attach("camera-2", "blue", 320, 270, 30);
    let upper = (800, 135);
    let lower = (800, 405);
    program.wait_for("all three", 5 * SECOND, |frame| {
        frame.colour(upper.0, upper.1) == Colour::Blue
            && frame.colour(lower.0, lower.1) == Colour::Green
    });
    let before = program.composition();
    camera_2.silence(true);
    wait_availability(&program, "camera-2", "stalled", 3 * SECOND);
    let frame = program.wait_for("the upper placeholder", 2 * SECOND, |frame| {
        frame.colour(upper.0, upper.1) == Colour::Black
    });
    assert_eq!(frame.colour(lower.0, lower.1), Colour::Green);
    let moving = frame.digest(0, 0, 640, 540);
    program.wait_for("the main picture moving", 2 * SECOND, |frame| {
        frame.digest(0, 0, 640, 540) != moving
    });
    let after = program.composition();
    let changed = slots(&before)
        .iter()
        .zip(slots(&after))
        .filter(|(a, b)| *a != b)
        .map(|(_, b)| b.get::<String>("id").expect("id"))
        .collect::<Vec<_>>();
    assert_eq!(changed, ["upper"]);
    program.detach(&camera_2);
    let camera_2 = program.attach("camera-2", "red", 320, 270, 30);
    program.wait_for("camera-2 back in the upper slot", 5 * SECOND, |frame| {
        frame.colour(upper.0, upper.1) == Colour::Red
            && frame.colour(lower.0, lower.1) == Colour::Green
    });
    let layout = program
        .compositor
        .emit_by_name::<gst::Structure>("get-layout", &[]);
    assert_eq!(
        layout.get::<u64>("revision"),
        Ok(1),
        "outages leave the layout alone"
    );
    assert_eq!(program.messages_named("layout-applied").len(), 1);
    for feed in [slides, camera_1, camera_2] {
        program.detach(&feed);
    }
}

#[test]
fn presets_place_inputs_by_priority_then_id() {
    let _guard = watchdog("presets", 30 * SECOND);
    let program = Program::new(800, 600, &[]);
    let ids = ["c", "a", "b"];
    let pads = ids.map(|id| program.request(id));
    let sources = pads
        .iter()
        .map(|pad| {
            let source = gst::ElementFactory::make("videotestsrc")
                .property("is-live", true)
                .build()
                .expect("source");
            program.pipeline.add(&source).expect("adding");
            source
                .static_pad("src")
                .expect("src")
                .link(pad)
                .expect("linking");
            source
        })
        .collect::<Vec<_>>();
    pads.first().expect("c").set_property("priority", 1);
    let expected = [
        (
            "grid",
            vec![
                ("c", (0, 0, 400, 300)),
                ("a", (400, 0, 400, 300)),
                ("b", (0, 300, 400, 300)),
            ],
        ),
        (
            "row",
            vec![
                ("c", (0, 0, 267, 600)),
                ("a", (267, 0, 266, 600)),
                ("b", (533, 0, 267, 600)),
            ],
        ),
        (
            "column",
            vec![
                ("c", (0, 0, 800, 200)),
                ("a", (0, 200, 800, 200)),
                ("b", (0, 400, 800, 200)),
            ],
        ),
        (
            "spotlight",
            vec![
                ("c", (0, 0, 600, 600)),
                ("a", (600, 0, 200, 300)),
                ("b", (600, 300, 200, 300)),
            ],
        ),
        (
            "pip",
            vec![
                ("c", (0, 0, 800, 600)),
                ("a", (580, 435, 200, 150)),
                ("b", (360, 435, 200, 150)),
            ],
        ),
    ];
    for (preset, rects) in expected {
        program.compositor.set_property_from_str("layout", preset);
        let found = slots(&program.composition())
            .iter()
            .map(|slot| (slot.get::<String>("id").expect("id"), rect(slot)))
            .collect::<Vec<_>>();
        let rects = rects
            .into_iter()
            .map(|(id, rect)| (id.to_owned(), rect))
            .collect::<Vec<_>>();
        assert_eq!(found, rects, "{preset}");
        let kind = program.compositor.property_value("layout");
        let kind = glib::EnumValue::from_value(&kind).expect("enum").1.nick();
        assert_eq!(kind, preset);
    }
    for (source, pad) in sources.iter().zip(&pads) {
        program.pipeline.remove(source).expect("removing");
        program.compositor.release_request_pad(pad);
    }
}

#[test]
fn layout_requests_are_validated_and_revisioned() {
    let _guard = watchdog("requests", 30 * SECOND);
    let program = Program::new(960, 540, &[]);
    let applied = program.apply(FIXTURE);
    assert_eq!(
        (status(&applied).as_str(), revision(&applied)),
        ("applied", 1)
    );
    let snapshot = program.composition();
    let layout = program
        .compositor
        .emit_by_name::<gst::Structure>("get-layout", &[]);
    // The same request again: its expected revision is stale now.
    let stale = program.apply(FIXTURE);
    assert_eq!((status(&stale).as_str(), revision(&stale)), ("conflict", 1));
    assert_eq!(stale.get::<&str>("code"), Ok("stale-revision"));
    // The same layout at the current revision changes nothing.
    let same = program.apply(&FIXTURE.replace(
        "expected-revision=(guint64)0",
        "expected-revision=(guint64)1",
    ));
    assert_eq!((status(&same).as_str(), revision(&same)), ("unchanged", 1));
    let invalid = [
        (
            "request, layout=[layout, type=slots, slots=<[slot, id=a, x=0.0, y=0.0, width=0.5, height=1.0], [slot, id=a, x=0.5, y=0.0, width=0.5, height=1.0]>]",
            "duplicate-slot",
            "layout.slots[1].id",
        ),
        (
            "request, layout=[layout, type=slots, slots=<[slot, id=a, x=0.0, y=0.0, width=-1.0, height=1.0]>]",
            "invalid-dimensions",
            "layout.slots[0].width",
        ),
        (
            "request, layout=[layout, type=tree]",
            "unsupported-type",
            "layout.type",
        ),
        (
            "request, layout=[layout, type=slots, slots=<[slot, id=a, input=x, x=0.0, y=0.0, width=0.5, height=1.0], [slot, id=b, input=x, x=0.5, y=0.0, width=0.5, height=1.0]>]",
            "duplicate-input",
            "layout.slots[1].input",
        ),
    ];
    for (request, code, field) in invalid {
        let result = program.apply(request);
        assert_eq!(
            (
                status(&result).as_str(),
                result.get::<&str>("code"),
                result.get::<&str>("field")
            ),
            ("rejected", Ok(code), Ok(field)),
            "{request}"
        );
        assert_eq!(revision(&result), 1);
    }
    assert_eq!(program.composition(), snapshot, "rejections change nothing");
    assert_eq!(
        program
            .compositor
            .emit_by_name::<gst::Structure>("get-layout", &[]),
        layout
    );
    // A dry run resolves without applying.
    let dry = program.resolve("request, layout=[layout, type=column]");
    assert_eq!((status(&dry).as_str(), revision(&dry)), ("resolved", 1));
    assert!(dry.has_field("composition"));
    assert_eq!(program.composition(), snapshot);
    let rejected = program.messages_named("layout-rejected");
    assert_eq!(rejected.len(), 5, "the conflict and four invalid layouts");
    assert_eq!(program.messages_named("layout-applied").len(), 1);
}

/// Swap two inputs back and forth while recording every output frame: no
/// frame may show both halves in one colour.
#[test]
fn swapping_slots_never_draws_a_mixed_frame() {
    let _guard = watchdog("swap", 60 * SECOND);
    let program = Program::new(320, 240, &[]);
    program.play();
    let red = program.attach("red", "red", 320, 240, 30);
    let blue = program.attach("blue", "blue", 320, 240, 30);
    let layout = |left: &str, right: &str| {
        format!(
            "layout, type=slots, slots=<[slot, id=left, input={left}, x=0.0, y=0.0, width=0.5, height=1.0], \
             [slot, id=right, input={right}, x=0.5, y=0.0, width=0.5, height=1.0]>"
        )
    };
    program.apply(&layout("red", "blue"));
    program.wait_for("red and blue", 5 * SECOND, |frame| {
        frame.colour(80, 120) == Colour::Red && frame.colour(240, 120) == Colour::Blue
    });
    program.record(true);
    let mut revisions = Vec::new();
    for swap in 0..60 {
        let result = if swap % 2 == 0 {
            program.apply(&layout("blue", "red"))
        } else {
            program.apply(&layout("red", "blue"))
        };
        revisions.push(revision(&result));
        // Some swaps land between frames, some several in one frame.
        std::thread::sleep(Duration::from_millis(if swap % 3 == 0 { 5 } else { 40 }));
    }
    program.wait_frames(5);
    program.record(false);
    let frames = program.frames();
    assert!(frames.len() > 40, "{} frames recorded", frames.len());
    let mixed = frames
        .iter()
        .filter(|frame| {
            let left = frame.colour(80, 120);
            let right = frame.colour(240, 120);
            !matches!(
                (left, right),
                (Colour::Red, Colour::Blue) | (Colour::Blue, Colour::Red)
            )
        })
        .count();
    let swapped = frames
        .iter()
        .filter(|frame| frame.colour(80, 120) == Colour::Blue)
        .count();
    println!("{} frames, {mixed} mixed, {swapped} swapped", frames.len());
    assert_eq!(mixed, 0, "frames mixing two plans");
    assert!(
        swapped > 0 && swapped < frames.len(),
        "both orders are drawn"
    );
    assert_eq!(
        revisions,
        (2..62).collect::<Vec<u64>>(),
        "one revision per accepted change"
    );
    program.detach(&red);
    program.detach(&blue);
}

#[test]
fn manual_mode_places_inputs_by_their_pad_properties() {
    let _guard = watchdog("manual", 30 * SECOND);
    let program = Program::new(320, 240, &[]);
    program.compositor.set_property_from_str("layout", "manual");
    program.play();
    let feed = program.attach("a", "red", 320, 240, 30);
    for (name, value) in [
        ("xpos", 160_i32),
        ("ypos", 0),
        ("width", 160),
        ("height", 120),
    ] {
        feed.pad.set_property(name, value);
    }
    program.wait_for("red at the top right", 5 * SECOND, |frame| {
        frame.colour(240, 60) == Colour::Red && frame.colour(80, 180) == Colour::Black
    });
    assert_eq!(
        program.slot("a").map(|slot| rect(&slot)),
        Some((160, 0, 160, 120))
    );
    program.detach(&feed);
}

/// Record every output frame through attach, stall, release, reconnect
/// and EOS: each PTS is one frame after the last, and the wall-clock gaps
/// stay under a watchdog of ten frame periods. Max and p95 are printed.
#[test]
fn the_output_keeps_its_cadence_through_churn() {
    let _guard = watchdog("cadence", 60 * SECOND);
    let program = Program::new(320, 240, &[("stall-timeout", 300_000_000_u64.to_value())]);
    program.play();
    program.wait_frames(10);
    program.record(true);
    let a = program.attach("a", "ball", 320, 240, 30);
    let b = program.attach("b", "blue", 640, 480, 60);
    program.wait_frames(20);
    b.silence(true);
    wait_availability(&program, "b", "stalled", 3 * SECOND);
    program.wait_frames(10);
    program.detach(&b);
    let b = program.attach("b", "red", 160, 120, 15);
    program.wait_frames(20);
    a.pad.send_event(gst::event::Eos::new());
    b.pad.send_event(gst::event::Eos::new());
    wait_availability(&program, "a", "ended", 3 * SECOND);
    wait_availability(&program, "b", "ended", 3 * SECOND);
    program.wait_frames(20);
    program.record(false);
    let frames = program.frames();
    for pair in frames.windows(2) {
        let step = pair[1].pts.nseconds() - pair[0].pts.nseconds();
        assert!(
            (33_333_333..=33_333_334).contains(&step),
            "a {step} ns PTS step"
        );
    }
    let mut gaps = frames
        .windows(2)
        .map(|pair| pair[1].at - pair[0].at)
        .collect::<Vec<_>>();
    gaps.sort_unstable();
    let max = gaps.last().copied().unwrap_or_default();
    let p95 = gaps.get(gaps.len() * 95 / 100).copied().unwrap_or_default();
    println!(
        "{} frames through churn: gaps max {max:?} p95 {p95:?}",
        frames.len()
    );
    assert!(max < Duration::from_millis(333), "a {max:?} gap");
    assert!(program.failures().is_empty(), "{:?}", program.failures());
    program.detach(&a);
    program.detach(&b);
}

/// Releasing an inset over a picture replaces it with a placeholder in one
/// frame: no frame shows the picture under it in between, and placeholder
/// layers go once they are not needed.
#[test]
fn releasing_an_overlapping_input_never_shows_what_lies_under_it() {
    let _guard = watchdog("overlap release", 60 * SECOND);
    let program = Program::new(320, 240, &[]);
    program.compositor.set_property_from_str("layout", "pip");
    program.play();
    program.wait_frames(5);
    let baseline = program.counts();
    let main = program.attach("a", "red", 320, 240, 30);
    for round in 0..5 {
        let inset = program.attach(&format!("b{round}"), "blue", 320, 240, 30);
        let (x, y) = (248, 186);
        program.wait_for("the inset", 5 * SECOND, |frame| {
            frame.colour(x, y) == Colour::Blue
        });
        program.record(true);
        program.detach(&inset);
        program.wait_frames(5);
        program.record(false);
        let seen = program
            .frames()
            .iter()
            .map(|frame| frame.colour(x, y))
            .collect::<Vec<_>>();
        assert!(
            seen.iter().all(|colour| *colour != Colour::Black),
            "the preset reflows with no placeholder: {seen:?}"
        );
        assert!(
            seen.iter()
                .all(|colour| matches!(colour, Colour::Blue | Colour::Red)),
            "{seen:?}"
        );
        assert!(
            !seen
                .windows(2)
                .any(|pair| pair == [Colour::Red, Colour::Blue]),
            "{seen:?}"
        );
    }
    // Slots keep the inset's place: a placeholder replaces it.
    program.apply(
        "layout, type=slots, slots=<[slot, id=main, input=a, x=0.0, y=0.0, width=1.0, height=1.0], \
         [slot, id=inset, input=b, x=0.7, y=0.7, width=0.25, height=0.25]>",
    );
    for _ in 0..3 {
        let inset = program.attach("b", "blue", 320, 240, 30);
        program.wait_for("the inset", 5 * SECOND, |frame| {
            frame.colour(272, 204) == Colour::Blue
        });
        program.record(true);
        program.detach(&inset);
        program.wait_frames(5);
        program.record(false);
        let seen = program
            .frames()
            .iter()
            .map(|frame| frame.colour(272, 204))
            .collect::<Vec<_>>();
        assert!(
            seen.iter()
                .all(|colour| matches!(colour, Colour::Blue | Colour::Black)),
            "the main picture showed through: {seen:?}"
        );
        assert_eq!(seen.last(), Some(&Colour::Black));
    }
    program.detach(&main);
    program.compositor.set_property_from_str("layout", "grid");
    program.wait_frames(5);
    assert_eq!(program.counts(), baseline, "children and mixer pads");
}

#[test]
fn a_stalled_feed_stays_stalled_across_a_pause() {
    let _guard = watchdog("pause stalled", 30 * SECOND);
    let program = Program::new(160, 120, &[("stall-timeout", 300_000_000_u64.to_value())]);
    program.play();
    let feed = program.attach("a", "red", 160, 120, 30);
    wait_availability(&program, "a", "live", 5 * SECOND);
    feed.silence(true);
    wait_availability(&program, "a", "stalled", 2 * SECOND);
    program.wait_for("the placeholder", 2 * SECOND, |frame| {
        frame.colour(80, 60) == Colour::Black
    });
    program
        .pipeline
        .set_state(gst::State::Paused)
        .expect("pausing");
    std::thread::sleep(Duration::from_millis(300));
    program.clear_messages();
    program.record(true);
    program.play();
    program.wait_frames(20);
    program.record(false);
    assert!(
        program
            .frames()
            .iter()
            .all(|frame| frame.colour(80, 60) == Colour::Black),
        "the stalled feed's last frame came back"
    );
    assert_eq!(program.messages_named("input-availability").len(), 0);
    feed.silence(false);
    wait_availability(&program, "a", "live", 2 * SECOND);
    program.detach(&feed);
}

/// An application stopping the pipeline from an availability notification,
/// on the health thread itself, neither panics nor hangs.
#[test]
fn stopping_from_an_availability_notification_does_not_hang() {
    let _guard = watchdog("stop from notify", 30 * SECOND);
    let program = Program::new(160, 120, &[("stall-timeout", 200_000_000_u64.to_value())]);
    program.play();
    let feed = program.attach("a", "red", 160, 120, 30);
    wait_availability(&program, "a", "live", 5 * SECOND);
    let pipeline = program.pipeline.downgrade();
    let (stopped, done) = std::sync::mpsc::channel();
    feed.pad
        .connect_notify(Some("availability"), move |pad, _| {
            let availability = pad.property_value("availability");
            let nick = glib::EnumValue::from_value(&availability).map(|(_, value)| value.nick());
            if nick == Some("stalled")
                && let Some(pipeline) = pipeline.upgrade()
            {
                let result = pipeline.set_state(gst::State::Null);
                let _sent = stopped.send(result.is_ok());
            }
        });
    feed.silence(true);
    let result = done.recv_timeout(5 * SECOND).expect("the pipeline stopped");
    assert!(result);
    assert_eq!(program.pipeline.current_state(), gst::State::Null);
}

/// In manual mode a zero size is the input's own: overlaps and the
/// composition use it.
#[test]
fn manual_inputs_of_their_own_size_are_covered_when_they_stall() {
    let _guard = watchdog("manual own size", 30 * SECOND);
    let program = Program::new(320, 240, &[("stall-timeout", 200_000_000_u64.to_value())]);
    program.compositor.set_property_from_str("layout", "manual");
    program.play();
    let lower = program.attach("lower", "red", 320, 240, 30);
    let upper = program.attach("upper", "blue", 160, 120, 30);
    upper.pad.set_property("zorder", 1_u32);
    program.wait_for("blue over red", 5 * SECOND, |frame| {
        frame.colour(80, 60) == Colour::Blue && frame.colour(240, 180) == Colour::Red
    });
    assert_eq!(
        program.slot("upper").map(|slot| rect(&slot)),
        Some((0, 0, 160, 120))
    );
    // Renegotiated, the feed's own size changes its place.
    upper.caps.set_property(
        "caps",
        "video/x-raw,width=80,height=60,framerate=30/1"
            .parse::<gst::Caps>()
            .expect("caps"),
    );
    program.wait_for("the smaller blue", 3 * SECOND, |frame| {
        frame.colour(40, 30) == Colour::Blue && frame.colour(120, 90) == Colour::Red
    });
    assert_eq!(
        program.slot("upper").map(|slot| rect(&slot)),
        Some((0, 0, 80, 60))
    );
    upper.silence(true);
    program.wait_for("a placeholder over red", 3 * SECOND, |frame| {
        frame.colour(40, 30) == Colour::Black && frame.colour(240, 180) == Colour::Red
    });
    program.detach(&upper);
    program.detach(&lower);
}

/// A source inside a bin, linked through its ghost pad, is bound to its
/// input ID and reported linked until unlinked.
#[test]
fn a_feed_inside_a_bin_is_bound_to_its_input_id() {
    let _guard = watchdog("bin feed", 30 * SECOND);
    let program = Program::new(160, 120, &[]);
    program.play();
    let feed = gst::parse::bin_from_description(
        "videotestsrc is-live=true pattern=red ! capsfilter caps=video/x-raw,width=160,height=120",
        true,
    )
    .expect("bin");
    program.pipeline.add(&feed).expect("adding");
    let pad = program.request("boxed");
    feed.static_pad("src")
        .expect("src")
        .link(&pad)
        .expect("linking");
    feed.sync_state_with_parent().expect("starting");
    program.wait_for("the boxed feed", 5 * SECOND, |frame| {
        frame.colour(80, 60) == Colour::Red
    });
    let input = program.inputs().into_iter().next().expect("an input");
    assert_eq!(input.get::<bool>("bound"), Ok(true));
    assert_eq!(input.get::<bool>("linked"), Ok(true));
    feed.set_state(gst::State::Null).expect("stopping");
    feed.static_pad("src")
        .expect("src")
        .unlink(&pad)
        .expect("unlinking");
    let input = program.inputs().into_iter().next().expect("an input");
    assert_eq!(input.get::<bool>("linked"), Ok(false));
    program.compositor.release_request_pad(&pad);
    program.pipeline.remove(&feed).expect("removing");
}

/// `shown-pts` is the PTS of a frame drawn with the composition.
#[test]
fn shown_pts_names_the_first_frame_of_a_composition() {
    let _guard = watchdog("shown", 30 * SECOND);
    let program = Program::new(320, 240, &[]);
    program.play();
    let feed = program.attach("a", "red", 320, 240, 30);
    program.wait_for("red", 5 * SECOND, |frame| {
        frame.colour(160, 120) == Colour::Red
    });
    program.record(true);
    program.apply(
        "layout, type=slots, slots=<[slot, id=left, input=a, x=0.0, y=0.0, width=0.5, height=1.0]>",
    );
    program.wait_frames(5);
    program.record(false);
    let composition = program.composition();
    let sequence = composition.get::<u64>("sequence").expect("sequence");
    assert_eq!(composition.get::<u64>("shown-sequence"), Ok(sequence));
    let shown = gst::ClockTime::from_nseconds(composition.get::<u64>("shown-pts").expect("pts"));
    let frames = program.frames();
    let first = frames
        .iter()
        .position(|frame| frame.pts == shown)
        .expect("a frame with the shown PTS");
    assert_eq!(
        frames[first].colour(240, 120),
        Colour::Black,
        "drawn with the new layout"
    );
    if let Some(before) = first.checked_sub(1).and_then(|index| frames.get(index)) {
        assert_eq!(
            before.colour(240, 120),
            Colour::Red,
            "the frame before is the old layout"
        );
    }
    program.detach(&feed);
}

/// GAP buffers are no evidence of pictures: a feed sending only them
/// waits, and stalls once its pictures stop.
#[test]
fn gap_buffers_do_not_keep_a_feed_live() {
    let _guard = watchdog("gap", 30 * SECOND);
    let program = Program::new(160, 120, &[("stall-timeout", 200_000_000_u64.to_value())]);
    program.play();
    let source = gst::ElementFactory::make("appsrc")
        .property(
            "caps",
            "video/x-raw,format=RGBA,width=16,height=16,framerate=30/1"
                .parse::<gst::Caps>()
                .expect("caps"),
        )
        .property_from_str("format", "time")
        .property("is-live", true)
        .property("do-timestamp", true)
        .build()
        .expect("appsrc");
    program.pipeline.add(&source).expect("adding");
    let pad = program.request("gaps");
    source
        .static_pad("src")
        .expect("src")
        .link(&pad)
        .expect("linking");
    source.sync_state_with_parent().expect("starting");
    let push = |gap: bool| {
        let mut buffer = gst::Buffer::with_size(16 * 16 * 4).expect("buffer");
        if gap {
            buffer
                .get_mut()
                .expect("writable")
                .set_flags(gst::BufferFlags::GAP);
        }
        let pushed = source.emit_by_name::<gst::FlowReturn>("push-buffer", &[&buffer]);
        assert_eq!(pushed, gst::FlowReturn::Ok);
        std::thread::sleep(Duration::from_millis(33));
    };
    for _ in 0..15 {
        push(true);
    }
    assert_eq!(availability(&program, "gaps").as_deref(), Some("waiting"));
    for _ in 0..10 {
        push(false);
    }
    assert_eq!(availability(&program, "gaps").as_deref(), Some("live"));
    for _ in 0..15 {
        push(true);
    }
    assert_eq!(availability(&program, "gaps").as_deref(), Some("stalled"));
    source.set_state(gst::State::Null).expect("stopping");
    program.compositor.release_request_pad(&pad);
    program.pipeline.remove(&source).expect("removing");
}

/// Layout edits race attachments and releases on other threads; when
/// they settle, the drawn plan is the newest one.
#[test]
fn layout_edits_racing_releases_settle_on_the_newest_composition() {
    let _guard = watchdog("races", 120 * SECOND);
    let program = std::sync::Arc::new(Program::new(
        320,
        240,
        &[("stall-timeout", 200_000_000_u64.to_value())],
    ));
    program.play();
    program.wait_frames(5);
    let baseline = program.counts();
    let editor = {
        let program = std::sync::Arc::clone(&program);
        std::thread::spawn(move || {
            let presets = ["grid", "row", "column", "spotlight", "pip"];
            for round in 0..150 {
                let preset = presets[round % presets.len()];
                let result = program.apply(&format!("layout, type={preset}"));
                assert_ne!(status(&result), "rejected");
                std::thread::sleep(Duration::from_millis(3));
            }
        })
    };
    for round in 0..20 {
        let a = program.attach("a", "red", 160, 120, 30);
        let b = program.attach("b", "blue", 160, 120, 30);
        if round % 3 == 0 {
            b.silence(true);
        }
        std::thread::sleep(Duration::from_millis(20));
        program.detach(&b);
        program.detach(&a);
    }
    editor.join().expect("the editor");
    program.wait_frames(5);
    let composition = program.composition();
    assert_eq!(
        composition.get::<u64>("shown-sequence"),
        composition.get::<u64>("sequence"),
        "the raced composition is drawn"
    );
    assert_eq!(
        program.latest().expect("a frame").colour(160, 120),
        Colour::Black
    );
    let a = program.attach("a", "red", 160, 120, 30);
    program.apply("layout, type=grid");
    program.wait_for("red alone", 5 * SECOND, |frame| {
        frame.colour(160, 120) == Colour::Red
    });
    program.wait_frames(3);
    let composition = program.composition();
    assert_eq!(
        composition.get::<u64>("shown-sequence"),
        composition.get::<u64>("sequence"),
        "the newest composition is drawn"
    );
    program.detach(&a);
    program.wait_frames(3);
    assert_eq!(program.counts(), baseline, "children and mixer pads");
    assert!(program.failures().is_empty(), "{:?}", program.failures());
}

/// While paused, compositions apply at once, one at a time: one made by
/// a notification of the first is applied after it, and is what plays.
#[test]
fn a_layout_changed_from_a_notification_while_paused_is_drawn() {
    let _guard = watchdog("paused reentry", 30 * SECOND);
    let program = Program::new(320, 240, &[]);
    program.play();
    let red = program.attach("a", "red", 320, 240, 30);
    let blue = program.attach("b", "blue", 320, 240, 30);
    program.wait_for("grid", 5 * SECOND, |frame| {
        frame.colour(80, 120) == Colour::Red && frame.colour(240, 120) == Colour::Blue
    });
    program
        .pipeline
        .set_state(gst::State::Paused)
        .expect("pausing");
    let compositor = program.compositor.downgrade();
    let once = std::sync::Once::new();
    let handler = program.compositor.connect("deep-notify", false, move |_| {
        if let Some(compositor) = compositor.upgrade() {
            once.call_once(|| {
                let request = "layout, type=grid"
                    .parse::<gst::Structure>()
                    .expect("request");
                compositor.emit_by_name::<gst::Structure>("apply-layout", &[&request]);
            });
        }
        None
    });
    let column = "layout, type=column"
        .parse::<gst::Structure>()
        .expect("request");
    program
        .compositor
        .emit_by_name::<gst::Structure>("apply-layout", &[&column]);
    program.compositor.disconnect(handler);
    let kind = program.compositor.property_value("layout");
    let kind = glib::EnumValue::from_value(&kind).expect("enum").1.nick();
    assert_eq!(kind, "grid");
    program.play();
    program.wait_frames(5);
    program.wait_for("grid again", 3 * SECOND, |frame| {
        frame.colour(80, 120) == Colour::Red && frame.colour(240, 120) == Colour::Blue
    });
    let composition = program.composition();
    assert_eq!(
        composition.get::<u64>("shown-sequence"),
        composition.get::<u64>("sequence")
    );
    program.detach(&red);
    program.detach(&blue);
}

/// A longer timeout does not bring back a stalled feed's last frame.
#[test]
fn raising_the_timeout_does_not_revive_a_stalled_feed() {
    let _guard = watchdog("timeout raised", 30 * SECOND);
    let program = Program::new(160, 120, &[("stall-timeout", 200_000_000_u64.to_value())]);
    program.play();
    let feed = program.attach("a", "red", 160, 120, 30);
    wait_availability(&program, "a", "live", 5 * SECOND);
    feed.silence(true);
    wait_availability(&program, "a", "stalled", 2 * SECOND);
    program.wait_for("the placeholder", 2 * SECOND, |frame| {
        frame.colour(80, 60) == Colour::Black
    });
    program
        .compositor
        .set_property("stall-timeout", 5_000_000_000_u64);
    program.record(true);
    program.wait_frames(15);
    program.record(false);
    assert!(
        program
            .frames()
            .iter()
            .all(|frame| frame.colour(80, 60) == Colour::Black),
        "the stalled feed came back without a frame"
    );
    assert_eq!(availability(&program, "a").as_deref(), Some("stalled"));
    program.detach(&feed);
}

/// A composition accepted while paused counts as drawn only once a frame
/// shows it.
#[test]
fn a_composition_accepted_while_paused_is_shown_after_resuming() {
    let _guard = watchdog("paused shown", 30 * SECOND);
    let program = Program::new(320, 240, &[]);
    program.play();
    let feed = program.attach("a", "red", 320, 240, 30);
    program.wait_for("red", 5 * SECOND, |frame| {
        frame.colour(160, 120) == Colour::Red
    });
    program
        .pipeline
        .set_state(gst::State::Paused)
        .expect("pausing");
    let before = program.composition();
    program.apply(
        "layout, type=slots, slots=<[slot, id=left, input=a, x=0.0, y=0.0, width=0.5, height=1.0]>",
    );
    let paused = program.composition();
    assert_eq!(
        paused.get::<u64>("shown-sequence"),
        before.get::<u64>("shown-sequence"),
        "nothing new is drawn while paused"
    );
    program.play();
    program.wait_frames(5);
    let resumed = program.composition();
    assert_eq!(
        resumed.get::<u64>("shown-sequence"),
        resumed.get::<u64>("sequence")
    );
    let shown = gst::ClockTime::from_nseconds(resumed.get::<u64>("shown-pts").expect("pts"));
    assert!(shown > gst::ClockTime::ZERO);
    program.detach(&feed);
}

/// The placeholder layer of a slot over another is ready before it is
/// needed, so a slow input under it never shows through on release.
#[test]
fn a_slow_input_never_shows_through_a_released_inset() {
    let _guard = watchdog("slow lower", 60 * SECOND);
    let program = Program::new(320, 240, &[]);
    program.play();
    program.apply(
        "layout, type=slots, slots=<[slot, id=main, input=a, x=0.0, y=0.0, width=1.0, height=1.0], \
         [slot, id=inset, input=b, x=0.5, y=0.5, width=0.5, height=0.5]>",
    );
    let lower = program.attach("a", "red", 320, 240, 5);
    for _ in 0..3 {
        let inset = program.attach("b", "blue", 320, 240, 30);
        program.wait_for("the inset", 5 * SECOND, |frame| {
            frame.colour(240, 180) == Colour::Blue && frame.colour(80, 60) == Colour::Red
        });
        program.record(true);
        program.detach(&inset);
        program.wait_frames(8);
        program.record(false);
        let seen = program
            .frames()
            .iter()
            .map(|frame| frame.colour(240, 180))
            .collect::<Vec<_>>();
        assert!(
            seen.iter()
                .all(|colour| matches!(colour, Colour::Blue | Colour::Black)),
            "the slow input showed through: {seen:?} {:?}",
            program
                .frames()
                .iter()
                .map(|frame| frame.pts)
                .collect::<Vec<_>>()
        );
    }
    program.detach(&lower);
}

/// A new session marks what is drawn as awaiting its first frame, even
/// when nothing changed.
#[test]
fn an_empty_canvas_restarted_reports_its_first_frame() {
    let _guard = watchdog("restart shown", 30 * SECOND);
    let program = Program::new(160, 120, &[]);
    for _ in 0..2 {
        program.play();
        program.wait_frames(5);
        let composition = program.composition();
        assert_eq!(
            composition.get::<u64>("shown-sequence"),
            composition.get::<u64>("sequence")
        );
        assert!(composition.has_field("shown-pts"), "{composition}");
        program.stop();
    }
}

/// With no format in `output-caps`, the first negotiated one stays for
/// the session: an input of another format does not change the output.
#[test]
fn the_output_format_stays_for_the_session() {
    let _guard = watchdog("format", 30 * SECOND);
    common::init();
    let pipeline = gst::Pipeline::new();
    let compositor = gst::ElementFactory::make("dynamiccompositor")
        .property(
            "output-caps",
            "video/x-raw,width=320,height=240,framerate=30/1"
                .parse::<gst::Caps>()
                .expect("caps"),
        )
        .build()
        .expect("element");
    let filter = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            "video/x-raw,format={I420,NV12}"
                .parse::<gst::Caps>()
                .expect("caps"),
        )
        .build()
        .expect("capsfilter");
    let sink = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .build()
        .expect("sink");
    pipeline
        .add_many([&compositor, &filter, &sink])
        .expect("adding");
    gst::Element::link_many([&compositor, &filter, &sink]).expect("linking");
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let noted = std::sync::Arc::clone(&seen);
    sink.static_pad("sink").expect("sink pad").add_probe(
        gst::PadProbeType::EVENT_DOWNSTREAM,
        move |_pad, info| {
            if let Some(gst::PadProbeData::Event(event)) = &info.data
                && let gst::EventView::Caps(caps) = event.view()
            {
                noted.lock().expect("caps").push(caps.caps().to_string());
            }
            gst::PadProbeReturn::Ok
        },
    );
    pipeline.set_state(gst::State::Playing).expect("playing");
    std::thread::sleep(Duration::from_millis(300));
    let source = gst::ElementFactory::make("videotestsrc")
        .property("is-live", true)
        .build()
        .expect("source");
    let caps = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            "video/x-raw,format=NV12,width=1280,height=720"
                .parse::<gst::Caps>()
                .expect("caps"),
        )
        .build()
        .expect("capsfilter");
    pipeline.add_many([&source, &caps]).expect("adding");
    source.link(&caps).expect("linking");
    let pad = compositor.request_pad_simple("sink_%u").expect("pad");
    caps.static_pad("src")
        .expect("src")
        .link(&pad)
        .expect("linking the input");
    caps.sync_state_with_parent().expect("starting");
    source.sync_state_with_parent().expect("starting");
    std::thread::sleep(Duration::from_millis(700));
    pipeline.set_state(gst::State::Null).expect("stopping");
    let seen = seen.lock().expect("caps").clone();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(
        seen.first().is_some_and(|caps| caps.contains("I420")),
        "{seen:?}"
    );
}

/// A new session moves inputs back to waiting, and says so on the bus.
#[test]
fn a_new_session_reports_inputs_waiting() {
    let _guard = watchdog("session", 30 * SECOND);
    let program = Program::new(160, 120, &[]);
    program.play();
    let feed = program.attach("a", "red", 160, 120, 30);
    wait_availability(&program, "a", "live", 5 * SECOND);
    program.clear_messages();
    program
        .pipeline
        .set_state(gst::State::Ready)
        .expect("ready");
    let changes = program
        .messages_named("input-availability")
        .iter()
        .map(|message| {
            (
                message.get::<String>("previous").expect("previous"),
                message.get::<String>("availability").expect("availability"),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(changes, [("live".to_owned(), "waiting".to_owned())]);
    program.play();
    wait_availability(&program, "a", "live", 5 * SECOND);
    program.detach(&feed);
}

/// A peer pad with a link function of its own skips this element's: the
/// `linked` signal still binds the input, and a duplicate stays unbound
/// and is never drawn.
#[test]
fn a_peer_with_its_own_link_function_is_still_checked() {
    let _guard = watchdog("peer link", 30 * SECOND);
    let program = Program::new(160, 120, &[]);
    program.play();
    let first = program.attach("cam", "red", 160, 120, 30);
    program.wait_for("red", 5 * SECOND, |frame| {
        frame.colour(80, 60) == Colour::Red
    });
    let peer = gst::Pad::builder(gst::PadDirection::Src)
        .name("peer")
        .link_function(|_pad, _parent, _peer| Ok(gst::PadLinkSuccess))
        .build();
    let pad = program.request("cam");
    peer.link(&pad).expect("the peer's link function accepts");
    let rejected = program.messages_named("input-rejected");
    assert_eq!(rejected.len(), 1, "{:?}", program.messages());
    let inputs = program.inputs();
    let duplicate = inputs
        .iter()
        .find(|input| input.get::<&str>("pad").ok() == Some(pad.name().as_str()))
        .expect("listed");
    assert_eq!(duplicate.get::<bool>("bound"), Ok(false));
    assert_eq!(duplicate.get::<bool>("linked"), Ok(true));
    program.wait_frames(5);
    assert_eq!(
        program.latest().expect("a frame").colour(80, 60),
        Colour::Red
    );
    peer.unlink(&pad).expect("unlinking");
    program.compositor.release_request_pad(&pad);
    // With a fresh ID, the linked signal binds it.
    let fresh = gst::Pad::builder(gst::PadDirection::Src)
        .name("fresh")
        .link_function(|_pad, _parent, _peer| Ok(gst::PadLinkSuccess))
        .build();
    let pad = program.request("other");
    fresh.link(&pad).expect("linking");
    let bound = program
        .inputs()
        .into_iter()
        .find(|input| input.get::<&str>("pad").ok() == Some(pad.name().as_str()))
        .expect("listed");
    assert_eq!(bound.get::<bool>("bound"), Ok(true));
    assert_eq!(bound.get::<&str>("input-id"), Ok("other"));
    fresh.unlink(&pad).expect("unlinking");
    program.compositor.release_request_pad(&pad);
    program.detach(&first);
}

#[test]
fn the_background_colour_changes_while_playing() {
    let _guard = watchdog("background", 30 * SECOND);
    let program = Program::new(160, 120, &[]);
    program.play();
    program.wait_for("black", 5 * SECOND, |frame| {
        frame.colour(80, 60) == Colour::Black
    });
    program
        .compositor
        .set_property("background", 0xff00_00ff_u32);
    program.wait_for("blue", 5 * SECOND, |frame| {
        frame.colour(80, 60) == Colour::Blue
    });
}

/// With an opaque output, an input with alpha attaches while playing: it
/// is converted on its way to the mixer.
#[test]
fn an_input_with_alpha_is_drawn_on_an_opaque_program() {
    let _guard = watchdog("alpha", 30 * SECOND);
    common::init();
    let pipeline = gst::Pipeline::new();
    let compositor = gst::ElementFactory::make("dynamiccompositor")
        .property(
            "output-caps",
            "video/x-raw,format=I420,width=320,height=240,framerate=30/1"
                .parse::<gst::Caps>()
                .expect("caps"),
        )
        .build()
        .expect("element");
    let convert = gst::ElementFactory::make("videoconvert")
        .build()
        .expect("videoconvert");
    let sink = gst_app::AppSink::builder()
        .caps(
            &"video/x-raw,format=RGBA"
                .parse::<gst::Caps>()
                .expect("caps"),
        )
        .sync(false)
        .max_buffers(1)
        .drop(true)
        .build();
    pipeline
        .add_many([&compositor, &convert, sink.upcast_ref()])
        .expect("adding");
    gst::Element::link_many([&compositor, &convert, sink.upcast_ref()]).expect("linking");
    pipeline.set_state(gst::State::Playing).expect("playing");
    let inputs = [("BGRA", "red"), ("RGBA", "green"), ("AYUV", "blue")];
    for (format, pattern) in inputs {
        let source = gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .property_from_str("pattern", pattern)
            .build()
            .expect("source");
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                format!("video/x-raw,format={format},width=160,height=120")
                    .parse::<gst::Caps>()
                    .expect("caps"),
            )
            .build()
            .expect("capsfilter");
        pipeline.add_many([&source, &caps]).expect("adding");
        source.link(&caps).expect("linking");
        let pad = compositor.request_pad_simple("sink_%u").expect("pad");
        pad.set_property("input-id", format);
        caps.static_pad("src")
            .expect("src")
            .link(&pad)
            .expect("an alpha input links");
        caps.sync_state_with_parent().expect("starting");
        source.sync_state_with_parent().expect("starting");
    }
    // A grid of three on 320x240: cells of 160x120 by input ID, so AYUV,
    // BGRA, RGBA.
    let centres = [(80, 60), (240, 60), (80, 180)];
    let wanted = [Colour::Blue, Colour::Red, Colour::Green];
    let deadline = Instant::now() + 5 * SECOND;
    let mut seen = Vec::new();
    while seen != wanted {
        assert!(Instant::now() < deadline, "the inputs drawn as {seen:?}");
        let Some(sample) = sink.try_pull_sample(100 * gst::ClockTime::MSECOND) else {
            continue;
        };
        let info = gst_video::VideoInfo::from_caps(sample.caps().expect("caps")).expect("info");
        let buffer = sample.buffer().expect("buffer");
        let map = buffer.map_readable().expect("map");
        let stride = usize::try_from(info.stride()[0]).expect("stride");
        seen = centres
            .iter()
            .map(|&(x, y)| {
                let at = y * stride + x * 4;
                let pixel: [u8; 4] = map[at..at + 4].try_into().expect("pixel");
                Colour::of(pixel)
            })
            .collect();
    }
    let error = pipeline
        .bus()
        .expect("bus")
        .pop_filtered(&[gst::MessageType::Error]);
    assert!(error.is_none(), "{error:?}");
    pipeline.set_state(gst::State::Null).expect("stopping");
}
