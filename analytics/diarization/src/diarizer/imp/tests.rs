use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Instant;

use anyhow::{Context as _, Result, ensure};
use gst_check::Harness;

use super::*;
use crate::embedder::Error;
use crate::profile::{self, Profile};

/// Hears a speaker in the level of the audio: 0.1 and 0.2 are two voices.
struct Fake {
    profile: Profile,
}

impl SegmentEmbedder for Fake {
    fn profile(&self) -> &Profile {
        &self.profile
    }

    fn checksum(&self) -> &'static str {
        "fake"
    }

    fn embed(&mut self, pcm: &[f32]) -> Result<Vec<f32>, Error> {
        let min = self.profile.min_samples;
        if pcm.len() < min {
            return Err(Error::TooShort {
                samples: pcm.len(),
                min,
            });
        }
        #[expect(clippy::cast_precision_loss, reason = "a test level")]
        let level = pcm.iter().map(|v| v.abs()).sum::<f32>() / pcm.len() as f32;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a small positive level"
        )]
        let axis = (level * 10.0).round() as usize % 8;
        let mut embedding = vec![0.0; 8];
        if let Some(value) = embedding.get_mut(axis) {
            *value = 1.0;
        }
        Ok(embedding)
    }
}

const RATE: u64 = 16_000;
const A: f32 = 0.1;
const B: f32 = 0.2;

struct Fixture {
    element: super::super::Diarizer,
    audio: Harness,
    text: Harness,
    bus: gst::Bus,
}

fn diarizer(properties: &[(&str, glib::Value)]) -> Result<Fixture> {
    diarizer_with(
        properties,
        Arc::new(|| {
            Box::new(Fake {
                profile: profile::wespeaker_resnet34(),
            })
        }),
    )
}

fn diarizer_with(properties: &[(&str, glib::Value)], model: super::Fixture) -> Result<Fixture> {
    gst::init()?;
    let element: super::super::Diarizer = glib::Object::new();
    for (name, value) in properties {
        element.set_property_from_value(name, value);
    }
    *lock(&element.imp().fixture) = Some(model);
    let bus = gst::Bus::new();
    element.set_bus(Some(&bus));
    let mut audio = Harness::with_element(&element, Some("audio_sink"), None);
    let mut text = Harness::with_element(&element, Some("text_sink"), Some("src"));
    text.play();
    audio.set_src_caps_str("audio/x-raw,format=F32LE,layout=interleaved,rate=16000,channels=1");
    text.set_src_caps_str("text/x-raw,format=utf8");
    Ok(Fixture {
        element,
        audio,
        text,
        bus,
    })
}

/// Pushes `level` from `from_ms` to `to_ms` in 100 ms buffers.
fn push_audio(audio: &mut Harness, from_ms: u64, to_ms: u64, level: f32) -> Result<()> {
    let mut ms = from_ms;
    while ms < to_ms {
        let len = (to_ms - ms).min(100);
        let samples = usize::try_from(len * RATE / 1000)?;
        let bytes: Vec<u8> = std::iter::repeat_n(level.to_le_bytes(), samples)
            .flatten()
            .collect();
        let mut buffer = gst::Buffer::from_slice(bytes);
        {
            let buffer = buffer.get_mut().context("writable")?;
            buffer.set_pts(gst::ClockTime::from_mseconds(ms));
            buffer.set_duration(gst::ClockTime::from_mseconds(len));
        }
        audio.push(buffer)?;
        ms += len;
    }
    Ok(())
}

/// The voices A, B, A, then digital silence, over 10 s.
fn conversation(audio: &mut Harness) -> Result<()> {
    push_audio(audio, 0, 3000, A)?;
    push_audio(audio, 3000, 6000, B)?;
    push_audio(audio, 6000, 9000, A)?;
    push_audio(audio, 9000, 10_000, 0.0)
}

/// Pushes a cue and returns its output text and speaker document.
fn cue(
    text: &mut Harness,
    from_ms: u64,
    to_ms: u64,
    words: &str,
) -> Result<(String, schema::Speaker)> {
    let mut buffer = gst::Buffer::from_slice(words.as_bytes().to_vec());
    {
        let buffer = buffer.get_mut().context("writable")?;
        buffer.set_pts(gst::ClockTime::from_mseconds(from_ms));
        buffer.set_duration(gst::ClockTime::from_mseconds(to_ms - from_ms));
    }
    text.push(buffer)?;
    let out = text.pull()?;
    ensure!(out.pts() == Some(gst::ClockTime::from_mseconds(from_ms)));
    let meta = out
        .meta::<gst_analytics::AnalyticsRelationMeta>()
        .context("relation meta")?;
    let speaker = schema::speaker(&meta).context("x-speaker")?;
    let map = out.map_readable()?;
    Ok((String::from_utf8(map.as_slice().to_vec())?, speaker))
}

fn speaker_changes(text: &mut Harness) -> Vec<String> {
    std::iter::from_fn(|| text.try_pull_event())
        .filter_map(|event| {
            let structure = event.structure()?;
            (structure.name() == SPEAKER_CHANGE)
                .then(|| structure.get::<String>("speaker").ok())
                .flatten()
        })
        .collect()
}

fn messages(bus: &gst::Bus, name: &str) -> Vec<gst::Structure> {
    std::iter::from_fn(|| bus.pop_filtered(&[gst::MessageType::Element]))
        .filter_map(|message| message.structure().map(ToOwned::to_owned))
        .filter(|structure| structure.name() == name)
        .collect()
}

#[test]
fn cues_get_speakers_documents_events_and_messages() -> Result<()> {
    let mut f = diarizer(&[])?;
    conversation(&mut f.audio)?;
    let cues = [
        (200, 2800, "one"),
        (3200, 5800, "two"),
        (6200, 7000, "three"),
        (7100, 8800, "four"),
        (8850, 8950, "hm"),
        (9100, 9900, "five"),
    ];
    let mut out = Vec::new();
    for (from, to, words) in cues {
        out.push(cue(&mut f.text, from, to, words)?);
    }
    let texts: Vec<_> = out.iter().map(|(text, _)| text.as_str()).collect();
    ensure!(
        texts == ["S1: one", "S2: two", "S1: three", "four", "hm", "five"],
        "{texts:?}"
    );
    let numbers: Vec<_> = out.iter().map(|(_, s)| s.n).collect();
    ensure!(
        numbers == [Some(1), Some(2), Some(1), Some(1), None, None],
        "{numbers:?}"
    );
    let new: Vec<_> = out.iter().map(|(_, s)| s.new).collect();
    ensure!(new == [true, true, false, false, false, false]);
    let (_, first) = out.first().context("first")?;
    ensure!(first.model == "wespeaker-resnet34" && !first.known);
    ensure!(first.label.as_deref() == Some("S1") && first.name.is_none());
    ensure!(first.id.as_ref().is_some_and(|id| id.len() == 8));
    let (_, third) = out.get(2).context("third")?;
    ensure!(third.id == first.id);
    ensure!(third.confidence.is_some_and(|c| c > 0.99));
    let (_, silent) = out.last().context("last")?;
    ensure!(silent.id.is_none() && silent.label.is_none() && silent.confidence.is_none());

    ensure!(speaker_changes(&mut f.text) == ["S1", "S2", "S1"]);
    let new = messages(&f.bus, "diarizer/speaker-new");
    ensure!(new.len() == 2);
    let texts: Vec<_> = new
        .iter()
        .filter_map(|s| s.get::<String>("text").ok())
        .collect();
    ensure!(texts == ["one", "two"], "{texts:?}");
    // The first pop drained the bus, so count per-cue messages again.
    let mut f = diarizer(&[])?;
    conversation(&mut f.audio)?;
    cue(&mut f.text, 200, 2800, "one")?;
    cue(&mut f.text, 9100, 9900, "five")?;
    let speakers = messages(&f.bus, "diarizer/speaker");
    ensure!(speakers.len() == 2);
    let first = speakers.first().context("first message")?;
    ensure!(first.get::<u32>("n")? == 1 && first.get::<String>("label")? == "S1");
    ensure!(first.get::<bool>("new")? && first.get::<String>("text")? == "one");
    let silent = speakers.get(1).context("second message")?;
    ensure!(!silent.has_field("n") && silent.get::<String>("model")? == "wespeaker-resnet34");
    Ok(())
}

#[test]
fn names_label_modes_and_merges() -> Result<()> {
    gst::init()?;
    let names = gst::Structure::builder("names")
        .field("S2", "Haise")
        .build();
    let mut f = diarizer(&[
        ("speaker-names", names.to_value()),
        ("label-mode", LabelMode::Always.to_value()),
        ("label-format", "[{label}] ".to_value()),
        ("unknown-label", "? ".to_value()),
        ("min-new-duration", 1000_u32.to_value()),
    ])?;
    conversation(&mut f.audio)?;
    let (one, first) = cue(&mut f.text, 200, 1500, "one")?;
    ensure!(one == "[S1] one");
    ensure!(cue(&mut f.text, 1600, 2800, "again")?.0 == "[S1] again");
    ensure!(
        f.element
            .emit_by_name::<bool>("set-speaker-name", &[&"S1", &"Lousma"])
    );
    ensure!(
        !f.element
            .emit_by_name::<bool>("set-speaker-name", &[&"nobody", &"X"])
    );
    let (two, document) = cue(&mut f.text, 3200, 4500, "two")?;
    ensure!(two == "[Haise] two");
    ensure!(document.name.as_deref() == Some("Haise"));
    let id2 = document.id.context("id")?;
    ensure!(
        f.element
            .emit_by_name::<bool>("set-speaker-name", &[&id2, &"Fred"])
    );
    let names = f.element.property::<gst::Structure>("speaker-names");
    ensure!(names.get::<String>("S1")? == "Lousma");
    ensure!(names.get::<String>(id2.as_str())? == "Fred");
    ensure!(
        !f.element
            .emit_by_name::<bool>("merge-speakers", &[&"S1", &"S9"])
    );
    ensure!(
        f.element
            .emit_by_name::<bool>("merge-speakers", &[&"S1", &"S2"])
    );
    // B's voice now belongs to S1, whose name wins.
    ensure!(cue(&mut f.text, 4600, 5800, "three")?.0 == "[Lousma] three");
    // Clearing by one key clears every key S1 goes by: S1, S2 and the ids.
    let id1 = first.id.context("id")?;
    ensure!(
        f.element
            .emit_by_name::<bool>("set-speaker-name", &[&id1, &""])
    );
    ensure!(cue(&mut f.text, 6200, 8800, "four")?.0 == "[S1] four");
    ensure!(cue(&mut f.text, 9100, 9900, "five")?.0 == "? five");
    ensure!(speaker_changes(&mut f.text) == ["S1", "Haise"]);
    Ok(())
}

#[test]
fn lost_audio_and_ended_audio_give_unknown_speakers() -> Result<()> {
    let mut f = diarizer(&[
        ("audio-buffer-duration", 1000_u32.to_value()),
        ("min-new-duration", 1000_u32.to_value()),
    ])?;
    push_audio(&mut f.audio, 0, 10_000, A)?;
    let (text, document) = cue(&mut f.text, 200, 2800, "early")?;
    ensure!(text == "early" && document.n.is_none(), "{document:?}");
    let (text, document) = cue(&mut f.text, 9000, 10_000, "late")?;
    ensure!(text == "S1: late" && document.new);
    ensure!(f.audio.push_event(gst::event::Eos::new()));
    let begin = Instant::now();
    let (_, document) = cue(&mut f.text, 12_000, 13_000, "after")?;
    ensure!(document.n.is_none());
    ensure!(
        begin.elapsed() < AUDIO_WAIT / 2,
        "waited for audio after EOS"
    );
    Ok(())
}

#[test]
fn audio_caps_follow_the_profile() -> Result<()> {
    let f = diarizer(&[])?;
    let pad = f.element.static_pad("audio_sink").context("audio_sink")?;
    let caps = pad.query_caps(None);
    ensure!(
        caps.to_string()
            == "audio/x-raw, format=(string)F32LE, layout=(string)interleaved, rate=(int)16000, channels=(int)1",
        "{caps}"
    );
    let wrong = gst::Caps::builder("audio/x-raw")
        .field("format", "F32LE")
        .field("layout", "interleaved")
        .field("rate", 48_000_i32)
        .field("channels", 1_i32)
        .build();
    ensure!(!pad.query_accept_caps(&wrong));
    Ok(())
}

/// A segment from `start`, whose running time starts at 0.
fn segment_from(start: gst::ClockTime) -> gst::Event {
    let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
    segment.set_start(start);
    segment.set_time(start);
    gst::event::Segment::new(&segment)
}

fn cue_buffer(from_ms: u64, to_ms: u64, words: &str) -> gst::Buffer {
    let mut buffer = gst::Buffer::from_slice(words.as_bytes().to_vec());
    if let Some(buffer) = buffer.get_mut() {
        buffer.set_pts(gst::ClockTime::from_mseconds(from_ms));
        buffer.set_duration(gst::ClockTime::from_mseconds(to_ms - from_ms));
    }
    buffer
}

/// Pushes a cue from another thread, so the test can act while it waits.
fn push_in_background(
    text: &Harness,
    from_ms: u64,
    to_ms: u64,
) -> Result<std::thread::JoinHandle<(Result<gst::FlowSuccess, gst::FlowError>, Duration)>> {
    let pad = text.srcpad().context("text src pad")?;
    let buffer = cue_buffer(from_ms, to_ms, "waiting");
    Ok(std::thread::spawn(move || {
        let begin = Instant::now();
        (pad.push(buffer), begin.elapsed())
    }))
}

fn joined<T>(handle: std::thread::JoinHandle<T>) -> Result<T> {
    handle
        .join()
        .map_err(|_panic| anyhow::anyhow!("the pushing thread panicked"))
}

#[test]
fn a_cue_waits_for_its_audio() -> Result<()> {
    let mut f = diarizer(&[])?;
    let waiting = push_in_background(&f.text, 200, 2800)?;
    std::thread::sleep(Duration::from_millis(100));
    push_audio(&mut f.audio, 0, 3000, A)?;
    let (pushed, elapsed) = joined(waiting)?;
    ensure!(
        pushed.is_ok() && elapsed < AUDIO_WAIT,
        "{pushed:?} after {elapsed:?}"
    );
    let out = f.text.pull()?;
    let map = out.map_readable()?;
    ensure!(map.as_slice() == b"S1: waiting");
    Ok(())
}

#[test]
fn a_cue_without_audio_waits_once() -> Result<()> {
    let mut f = diarizer(&[])?;
    let begin = Instant::now();
    ensure!(cue(&mut f.text, 200, 2800, "one")?.1.n.is_none());
    ensure!(begin.elapsed() >= AUDIO_WAIT);
    let begin = Instant::now();
    ensure!(cue(&mut f.text, 3200, 5800, "two")?.1.n.is_none());
    ensure!(
        begin.elapsed() < AUDIO_WAIT / 2,
        "waited again without audio"
    );
    push_audio(&mut f.audio, 5000, 9000, A)?;
    ensure!(cue(&mut f.text, 6200, 8800, "three")?.0 == "S1: three");
    Ok(())
}

#[test]
fn flushing_or_stopping_releases_a_waiting_cue() -> Result<()> {
    let mut f = diarizer(&[])?;
    let waiting = push_in_background(&f.text, 200, 2800)?;
    std::thread::sleep(Duration::from_millis(100));
    ensure!(f.text.push_event(gst::event::FlushStart::new()));
    let (pushed, elapsed) = joined(waiting)?;
    ensure!(pushed == Err(gst::FlowError::Flushing), "{pushed:?}");
    ensure!(elapsed < AUDIO_WAIT * 4 / 5, "released after {elapsed:?}");
    ensure!(f.text.push_event(gst::event::FlushStop::new(true)));
    ensure!(f.text.push_event(segment_from(gst::ClockTime::ZERO)));

    let waiting = push_in_background(&f.text, 3200, 5800)?;
    std::thread::sleep(Duration::from_millis(100));
    f.element.set_state(gst::State::Ready)?;
    let (pushed, elapsed) = joined(waiting)?;
    ensure!(
        pushed.is_err() && elapsed < AUDIO_WAIT * 4 / 5,
        "{pushed:?} after {elapsed:?}"
    );
    Ok(())
}

#[test]
fn gaps_and_segments_keep_audio_and_cues_on_running_time() -> Result<()> {
    let mut f = diarizer(&[])?;
    // Audio from PTS 10 s and cues from PTS 100 s both start at running
    // time 0.
    ensure!(
        f.audio
            .push_event(segment_from(gst::ClockTime::from_seconds(10)))
    );
    ensure!(
        f.text
            .push_event(segment_from(gst::ClockTime::from_seconds(100)))
    );
    push_audio(&mut f.audio, 10_000, 13_000, A)?;
    ensure!(
        f.audio.push_event(
            gst::event::Gap::builder(gst::ClockTime::from_seconds(13))
                .duration(gst::ClockTime::from_seconds(2))
                .build()
        )
    );
    push_audio(&mut f.audio, 15_000, 18_000, B)?;
    ensure!(cue(&mut f.text, 100_200, 102_800, "one")?.0 == "S1: one");
    let (text, document) = cue(&mut f.text, 103_200, 104_800, "gap")?;
    ensure!(
        text == "gap" && document.n.is_none(),
        "the audio gap is silence"
    );
    ensure!(cue(&mut f.text, 105_200, 107_800, "two")?.0 == "S2: two");
    // A text gap tells that no cue starts before its end, so audio before
    // it goes once more audio arrives.
    ensure!(
        f.text.push_event(
            gst::event::Gap::builder(gst::ClockTime::from_seconds(108))
                .duration(gst::ClockTime::from_seconds(10))
                .build()
        )
    );
    push_audio(&mut f.audio, 18_000, 19_000, B)?;
    ensure!(cue(&mut f.text, 108_200, 108_900, "late")?.1.n.is_none());
    Ok(())
}

#[test]
fn latency_and_rules_follow_the_properties() -> Result<()> {
    let mut f = diarizer(&[])?;
    f.text.set_upstream_latency(gst::ClockTime::from_seconds(2));
    let mut query = gst::query::Latency::new();
    let src = f.element.static_pad("src").context("src")?;
    ensure!(src.query(&mut query));
    let (_, min, _) = query.result();
    ensure!(
        min == gst::ClockTime::from_mseconds(2000 + PROCESSING_MS),
        "{min}"
    );
    let matching = |f: &Fixture| {
        lock(&f.element.imp().state)
            .registry
            .as_ref()
            .map(|registry| (registry.rules().matching, registry.rules().short_matching))
    };
    ensure!(matching(&f) == Some((0.4, 0.3)));

    let mut f = diarizer(&[
        ("match-threshold", 0.7_f64.to_value()),
        ("short-match-threshold", 0.25_f64.to_value()),
        ("max-speakers", 1_u32.to_value()),
    ])?;
    ensure!(
        matching(&f)
            .is_some_and(|(m, short)| (m - 0.7).abs() < 1e-6 && (short - 0.25).abs() < 1e-6)
    );
    conversation(&mut f.audio)?;
    ensure!(cue(&mut f.text, 200, 2800, "one")?.0 == "S1: one");
    let (two, document) = cue(&mut f.text, 3200, 5800, "two")?;
    ensure!(
        two == "two" && document.n == Some(1),
        "a stranger joins the only speaker"
    );
    Ok(())
}

#[test]
fn every_named_model_profile_value_is_a_builtin_profile() -> Result<()> {
    gst::init()?;
    let class = glib::EnumClass::with_type(ModelProfile::static_type()).context("enum")?;
    let nicks: Vec<_> = class
        .values()
        .iter()
        .map(|value| value.nick().to_owned())
        .filter(|nick| !profile::RESERVED.contains(&nick.as_str()))
        .collect();
    let builtin: Vec<_> = profile::builtin().into_iter().map(|p| p.name).collect();
    ensure!(nicks == builtin, "{nicks:?} against {builtin:?}");
    for value in class.values() {
        let profile = value.to_value(&class).get::<ModelProfile>()?;
        ensure!(
            profile
                .name()
                .is_none_or(|name| profile::by_name(name).is_some())
        );
    }
    Ok(())
}

#[test]
fn audio_that_jumps_back_starts_a_new_timeline() -> Result<()> {
    let mut f = diarizer(&[("audio-buffer-duration", 10_000_u32.to_value())])?;
    push_audio(&mut f.audio, 100_000, 103_000, A)?;
    ensure!(cue(&mut f.text, 100_200, 102_800, "before")?.0 == "S1: before");
    // A restarted source: audio and cues from 10 s again.
    push_audio(&mut f.audio, 10_000, 13_000, B)?;
    let (text, document) = cue(&mut f.text, 10_200, 12_800, "after")?;
    ensure!(text == "S2: after" && document.new, "{text} {document:?}");
    Ok(())
}

#[test]
fn other_rates_are_refused() -> Result<()> {
    let f = diarizer(&[])?;
    let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
    segment.set_rate(2.0);
    for pad in ["audio_sink", "text_sink"] {
        let pad = f.element.static_pad(pad).context("pad")?;
        ensure!(
            !pad.send_event(gst::event::Segment::new(&segment)),
            "{}",
            pad.name()
        );
    }
    Ok(())
}

#[test]
fn a_shown_unknown_label_is_followed_by_a_label() -> Result<()> {
    let mut f = diarizer(&[("unknown-label", "? ".to_value())])?;
    push_audio(&mut f.audio, 0, 3000, A)?;
    push_audio(&mut f.audio, 3000, 4000, 0.0)?;
    push_audio(&mut f.audio, 4000, 7000, A)?;
    ensure!(cue(&mut f.text, 200, 2800, "one")?.0 == "S1: one");
    ensure!(cue(&mut f.text, 3100, 3900, "silent")?.0 == "? silent");
    // Unlabelled, it would read as the unknown speaker's.
    ensure!(cue(&mut f.text, 4200, 6800, "two")?.0 == "S1: two");
    ensure!(
        speaker_changes(&mut f.text) == ["S1"],
        "no change of speaker"
    );
    Ok(())
}

/// Fails as a model would on segments shorter than `below`.
struct Picky {
    fake: Fake,
    below: usize,
}

impl SegmentEmbedder for Picky {
    fn profile(&self) -> &Profile {
        self.fake.profile()
    }

    fn checksum(&self) -> &str {
        self.fake.checksum()
    }

    fn embed(&mut self, pcm: &[f32]) -> Result<Vec<f32>, Error> {
        if pcm.len() < self.below {
            return Err(Error::Model("cannot run on this length".to_owned()));
        }
        self.fake.embed(pcm)
    }
}

#[test]
fn a_model_error_is_posted_with_no_lock_held() -> Result<()> {
    let mut f = diarizer_with(
        &[],
        Arc::new(|| {
            Box::new(Picky {
                fake: Fake {
                    profile: profile::wespeaker_resnet34(),
                },
                below: usize::MAX,
            })
        }),
    )?;
    // A handler on the posting thread reads the element.
    let read = Arc::new(AtomicUsize::new(0));
    let (element, counted) = (f.element.downgrade(), Arc::clone(&read));
    f.bus.set_sync_handler(move |_, message| {
        if message.type_() == gst::MessageType::Error
            && let Some(element) = element.upgrade()
        {
            let _list = element.property::<gst::Array>("stored-speakers");
            counted.fetch_add(1, Ordering::Relaxed);
        }
        gst::BusSyncReply::Pass
    });
    push_audio(&mut f.audio, 0, 3000, A)?;
    let mut buffer = gst::Buffer::from_slice(b"one".to_vec());
    {
        let buffer = buffer.get_mut().context("writable")?;
        buffer.set_pts(gst::ClockTime::from_mseconds(200));
        buffer.set_duration(gst::ClockTime::from_mseconds(2600));
    }
    ensure!(f.text.push(buffer) == Err(gst::FlowError::Error));
    ensure!(read.load(Ordering::Relaxed) == 1);
    Ok(())
}

#[test]
fn halves_report_a_failing_model_but_not_a_short_half() -> Result<()> {
    let two = |samples: usize| {
        let mut pcm = vec![A; samples / 2];
        pcm.resize(samples, B);
        pcm
    };
    let mut picky = Picky {
        fake: Fake {
            profile: profile::wespeaker_resnet34(),
        },
        below: 20_000,
    };
    let pcm = two(24_000);
    ensure!(matches!(
        halves_agree(&mut picky, &pcm, 0.2),
        Err(Error::Model(_))
    ));
    ensure!(matches!(halves_agree(&mut picky, &pcm, -1.0), Ok(true)));
    picky.below = 0;
    ensure!(matches!(halves_agree(&mut picky, &pcm, 0.2), Ok(false)));
    // Halves under the profile's minimum cannot tell two voices apart.
    ensure!(matches!(
        halves_agree(&mut picky, &two(15_000), 0.2),
        Ok(true)
    ));
    Ok(())
}

#[test]
fn a_cue_of_two_voices_starts_no_speaker() -> Result<()> {
    // The profile's 0.2, then the check turned off.
    for (threshold, bar, both, one) in [(0.0, 0.2, None, 1), (-1.0, -1.0, Some(1), 2)] {
        let mut f = diarizer(&[("halves-threshold", threshold.to_value())])?;
        ensure!((lock(&f.element.imp().state).halves - bar).abs() < 1e-6);
        conversation(&mut f.audio)?;
        // A for its first half, B for its second.
        let (_, document) = cue(&mut f.text, 1500, 4500, "both")?;
        ensure!(document.n == both, "{threshold}: {:?}", document.n);
        // A cue of one voice starts a speaker either way.
        let (_, document) = cue(&mut f.text, 6200, 8800, "one")?;
        ensure!(document.n == Some(one) && document.new);
    }
    Ok(())
}

/// `stored-speakers` as numbers, names and whether present.
fn stored(element: &super::super::Diarizer) -> Result<Vec<(u32, Option<String>, bool)>> {
    element
        .property::<gst::Array>("stored-speakers")
        .iter()
        .map(|value| {
            let speaker = value.get::<gst::Structure>()?;
            ensure!(speaker.get::<String>("id")?.len() == 8);
            Ok((
                speaker.get("n")?,
                speaker.get_optional("name")?,
                speaker.get("present")?,
            ))
        })
        .collect()
}

/// Counts the notifications of `stored-speakers`, reading it in each.
fn count_stored(element: &super::super::Diarizer) -> Arc<AtomicUsize> {
    let count = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&count);
    element.connect_notify(Some("stored-speakers"), move |element, _| {
        let _list = element.property::<gst::Array>("stored-speakers");
        counted.fetch_add(1, Ordering::Relaxed);
    });
    count
}

#[test]
fn stored_speakers_return_after_a_restart() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("diarizer-store-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("speakers.json");
    let store = path.to_str().context("path")?.to_owned();

    // 24.5 s of A in five cues: enough to store.
    let mut f = diarizer(&[("profile-store", store.to_value())])?;
    let notified = count_stored(&f.element);
    push_audio(&mut f.audio, 0, 25_000, A)?;
    let mut known = Vec::new();
    for i in 0..5 {
        ensure!(stored(&f.element)?.is_empty());
        known.push(cue(&mut f.text, i * 5000, i * 5000 + 4900, "a")?.1.known);
    }
    ensure!(known == [false, false, false, false, true], "{known:?}");
    ensure!(stored(&f.element)? == [(1, None, true)]);
    let names = gst::Structure::builder("names").field("S1", "Jack").build();
    f.element.set_property("speaker-names", &names);
    ensure!(stored(&f.element)? == [(1, Some("Jack".to_owned()), true)]);
    ensure!(
        f.element
            .emit_by_name::<bool>("set-speaker-name", &[&"S1", &"Lousma"])
    );
    ensure!(stored(&f.element)? == [(1, Some("Lousma".to_owned()), true)]);
    ensure!(notified.load(Ordering::Relaxed) == 3);
    f.element.set_state(gst::State::Null)?;
    ensure!(stored(&f.element)?.is_empty() && notified.load(Ordering::Relaxed) == 4);
    // Listed from the start, and not heard yet.
    f.element.set_state(gst::State::Paused)?;
    ensure!(stored(&f.element)? == [(1, Some("Lousma".to_owned()), false)]);
    ensure!(notified.load(Ordering::Relaxed) == 5);
    f.element.set_state(gst::State::Null)?;
    drop(f);
    let text = std::fs::read_to_string(&path)?;
    ensure!(text.contains(r#""n":1,"name":"Lousma""#), "{text}");

    let mut f = diarizer(&[("profile-store", store.to_value())])?;
    let notified = count_stored(&f.element);
    // A second element cannot use the same store.
    let other: super::super::Diarizer = glib::Object::builder()
        .property("profile-store", &store)
        .build();
    *lock(&other.imp().fixture) = Some(Arc::new(|| {
        Box::new(Fake {
            profile: profile::wespeaker_resnet34(),
        })
    }));
    ensure!(other.set_state(gst::State::Paused).is_err());
    push_audio(&mut f.audio, 0, 5000, B)?;
    push_audio(&mut f.audio, 5000, 25_000, A)?;
    let mut out = vec![cue(&mut f.text, 0, 4900, "b")?];
    for i in 1..5 {
        out.push(cue(&mut f.text, i * 5000, i * 5000 + 4900, "a")?);
    }
    let texts: Vec<_> = out.iter().map(|(text, _)| text.as_str()).collect();
    // A starts as S3 and is recognized at 9.8 s of audio from two cues.
    ensure!(
        texts == ["S2: b", "S3: a", "Lousma: a", "a", "a"],
        "{texts:?}"
    );
    let speakers: Vec<_> = out.iter().map(|(_, s)| (s.n, s.known)).collect();
    ensure!(
        speakers
            == [
                (Some(2), false),
                (Some(3), false),
                (Some(1), true),
                (Some(1), true),
                (Some(1), true)
            ],
        "{speakers:?}"
    );
    ensure!(speaker_changes(&mut f.text) == ["S2", "S3", "Lousma"]);
    // Recognized at the third cue; B has too little audio to be stored.
    ensure!(stored(&f.element)? == [(1, Some("Lousma".to_owned()), true)]);
    ensure!(notified.load(Ordering::Relaxed) == 1);
    ensure!(f.element.emit_by_name::<bool>("forget-speaker", &[&"S1"]));
    ensure!(stored(&f.element)?.is_empty() && notified.load(Ordering::Relaxed) == 2);
    ensure!(!f.element.emit_by_name::<bool>("forget-speaker", &[&"S1"]));
    let (text, document) = cue(&mut f.text, 24_000, 24_900, "a")?;
    ensure!(!document.known && document.label.as_deref() == Some("S1"));
    ensure!(text == "a");
    let text = std::fs::read_to_string(&path)?;
    ensure!(text.contains(r#""speakers":[]"#), "{text}");
    f.element.set_state(gst::State::Null)?;
    drop(f);
    let _removed = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn names_follow_stored_speakers() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("diarizer-names-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let store = dir
        .join("speakers.json")
        .to_str()
        .context("path")?
        .to_owned();
    let mut f = diarizer(&[("profile-store", store.to_value())])?;
    push_audio(&mut f.audio, 0, 25_000, A)?;
    for i in 0..5 {
        cue(&mut f.text, i * 5000, i * 5000 + 4900, "a")?;
    }
    ensure!(
        f.element
            .emit_by_name::<bool>("set-speaker-name", &[&"S1", &"Lousma"])
    );
    f.element.set_state(gst::State::Null)?;
    drop(f);

    // A tentative name does not override a stored one.
    let names = gst::Structure::builder("names").field("S3", "Jack").build();
    let mut f = diarizer(&[
        ("profile-store", store.to_value()),
        ("speaker-names", names.to_value()),
    ])?;
    push_audio(&mut f.audio, 0, 5000, B)?;
    push_audio(&mut f.audio, 5000, 30_000, A)?;
    ensure!(cue(&mut f.text, 0, 4900, "b")?.0 == "S2: b");
    ensure!(
        f.element
            .emit_by_name::<bool>("set-speaker-name", &[&"S2", &"Alice"])
    );
    let mut texts = Vec::new();
    for i in 1..4 {
        texts.push(cue(&mut f.text, i * 5000, i * 5000 + 4900, "a")?.0);
    }
    ensure!(texts == ["Jack: a", "Lousma: a", "a"], "{texts:?}");
    // Setting the property again with the tentative name does not
    // replace the stored one.
    let names = gst::Structure::builder("names")
        .field("S3", "Jack")
        .field("S2", "Alice")
        .build();
    f.element.set_property("speaker-names", &names);
    let (_, document) = cue(&mut f.text, 20_000, 22_400, "a")?;
    ensure!(document.name.as_deref() == Some("Lousma"), "{document:?}");
    // Renames through the property and the action are stored.
    let names = gst::Structure::builder("names")
        .field("S1", "Bob")
        .field("S2", "Alice")
        .build();
    f.element.set_property("speaker-names", &names);
    let (_, document) = cue(&mut f.text, 22_500, 24_900, "a")?;
    ensure!(document.name.as_deref() == Some("Bob") && document.known);
    ensure!(
        f.element
            .emit_by_name::<bool>("set-speaker-name", &[&"S1", &"Carl"])
    );
    let (_, document) = cue(&mut f.text, 25_000, 29_900, "a")?;
    ensure!(document.name.as_deref() == Some("Carl"), "{document:?}");
    // Also with no cue after it.
    let names = gst::Structure::builder("names")
        .field("S1", "Dave")
        .field("S2", "Alice")
        .build();
    f.element.set_property("speaker-names", &names);
    f.element.set_state(gst::State::Null)?;
    let text = std::fs::read_to_string(dir.join("speakers.json"))?;
    ensure!(text.contains(r#""name":"Dave""#), "{text}");
    // Numbered names are dropped, so the next session's S2 is not Alice.
    let names = f.element.property::<gst::Structure>("speaker-names");
    ensure!(names.n_fields() == 0, "{names}");
    drop(f);
    let _removed = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn names_set_before_the_start_or_by_id_are_stored() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("diarizer-launch-{}", std::process::id()));
    let _stale = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("speakers.json");
    let store = path.to_str().context("path")?.to_owned();
    let mut f = diarizer(&[("profile-store", store.to_value())])?;
    push_audio(&mut f.audio, 0, 25_000, A)?;
    let mut id = None;
    for i in 0..5 {
        id = cue(&mut f.text, i * 5000, i * 5000 + 4900, "a")?.1.id;
    }
    let id = id.context("id")?;
    f.element.set_state(gst::State::Null)?;
    drop(f);

    let names = |name: &str| {
        gst::Structure::builder("names")
            .field("S1", name)
            .build()
            .to_value()
    };
    let f = diarizer(&[
        ("profile-store", store.to_value()),
        ("speaker-names", names("Alice")),
    ])?;
    f.element.set_state(gst::State::Null)?;
    drop(f);
    ensure!(std::fs::read_to_string(&path)?.contains(r#""name":"Alice""#));

    // A rename by id also clears the number's name, which would win.
    let f = diarizer(&[
        ("profile-store", store.to_value()),
        ("speaker-names", names("Carol")),
    ])?;
    ensure!(
        f.element
            .emit_by_name::<bool>("set-speaker-name", &[&id, &"Bob"])
    );
    let names = f.element.property::<gst::Structure>("speaker-names");
    ensure!(names.n_fields() == 0, "{names}");
    f.element.set_state(gst::State::Null)?;
    drop(f);
    ensure!(std::fs::read_to_string(&path)?.contains(r#""name":"Bob""#));
    let _removed = std::fs::remove_dir_all(&dir);
    Ok(())
}
