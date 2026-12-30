use anyhow::{Context as _, Result, ensure};
use transcription::{Transcript, ms_sample, sample_ms, stitch::Word};

use super::*;

/// Words the fake model hears, on the stream timeline in milliseconds.
const SCRIPT: [(&str, i64, i64); 3] = [
    ("Hello", 500, 900),
    ("there.", 900, 1500),
    ("Bye.", 7000, 7600),
];
/// The PTS of the first sample.
const START: gst::ClockTime = gst::ClockTime::from_seconds(10);
/// Samples carry their own index, so the fake knows where a window starts.
const INDEX_SCALE: f32 = 16_777_216.0;

/// Hears the words of `SCRIPT` that start in a window.
struct Fake;

impl Transcriber for Fake {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "test samples encode non-negative indices below 2^24 exactly"
    )]
    fn transcribe(&mut self, pcm: &[f32]) -> Result<Transcript, String> {
        let index = (pcm.first().copied().unwrap_or_default() * INDEX_SCALE).round() as usize;
        let first = sample_ms(index);
        let end = first + sample_ms(pcm.len());
        Ok(Transcript {
            language: "en".to_owned(),
            words: SCRIPT
                .iter()
                .filter(|(_, start, _)| (first..end).contains(start))
                .map(|(text, start, stop)| Word {
                    text: (*text).to_owned(),
                    start_ms: start - first,
                    end_ms: (*stop).min(end) - first,
                    joined: false,
                })
                .collect(),
            ..Transcript::default()
        })
    }
}

fn element(properties: &[(&str, glib::Value)]) -> Result<super::super::TinyAsrTranscriber> {
    gst::init()?;
    let element: super::super::TinyAsrTranscriber = glib::Object::new();
    *lock(&element.imp().fixture) = Some(Arc::new(|| Box::new(Fake) as Box<dyn Transcriber>));
    for (name, value) in properties {
        element.set_property_from_value(name, value);
    }
    Ok(element)
}

/// `ms` of audio from 0, in 100 ms buffers.
#[expect(
    clippy::cast_precision_loss,
    reason = "test sample indices stay below 2^24"
)]
fn push_audio(harness: &mut gst_check::Harness, ms: i64) -> Result<()> {
    for at in (0..ms).step_by(100) {
        let first = ms_sample(at);
        let bytes: Vec<u8> = (first..first + ms_sample(100))
            .flat_map(|index| (index as f32 / INDEX_SCALE).to_le_bytes())
            .collect();
        let mut buffer = gst::Buffer::from_mut_slice(bytes);
        {
            let buffer = buffer.make_mut();
            buffer.set_pts(START + gst::ClockTime::from_mseconds(u64::try_from(at)?));
            buffer.set_duration(gst::ClockTime::from_mseconds(100));
        }
        harness
            .push(buffer)
            .map_err(|err| anyhow::anyhow!("push at {at} ms: {err:?}"))?;
    }
    Ok(())
}

#[test]
fn transcribes_windows_into_cues() -> Result<()> {
    let element = element(&[])?;
    let mut harness = gst_check::Harness::with_element(&element, Some("sink"), Some("src"));
    harness.play();
    harness.set_src_caps_str("audio/x-raw,format=F32LE,layout=interleaved,rate=16000,channels=1");
    push_audio(&mut harness, 12_000)?;
    ensure!(harness.push_event(gst::event::Eos::new()));
    let mut cues = Vec::new();
    while let Some(buffer) = harness.try_pull() {
        let map = buffer.map_readable()?;
        cues.push((
            (buffer.pts().context("pts")? - START).mseconds(),
            std::str::from_utf8(&map)?.to_owned(),
        ));
    }
    ensure!(
        cues == [(500, "Hello there.".to_owned()), (7000, "Bye.".to_owned())],
        "{cues:?}"
    );
    Ok(())
}

/// Records how much of each window it is told is committed, in milliseconds.
struct Told(Arc<Mutex<Vec<i64>>>);

impl Transcriber for Told {
    fn committed(&mut self, ms: i64) {
        lock(&self.0).push(ms);
    }

    fn transcribe(&mut self, pcm: &[f32]) -> Result<Transcript, String> {
        Fake.transcribe(pcm)
    }
}

#[test]
fn tells_how_much_of_a_window_is_committed() -> Result<()> {
    let element = element(&[("context-duration", 3000u32.to_value())])?;
    let told = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&told);
    *lock(&element.imp().fixture) = Some(Arc::new(move || {
        Box::new(Told(Arc::clone(&record))) as Box<dyn Transcriber>
    }));
    let mut harness = gst_check::Harness::with_element(&element, Some("sink"), Some("src"));
    harness.play();
    harness.set_src_caps_str("audio/x-raw,format=F32LE,layout=interleaved,rate=16000,channels=1");
    push_audio(&mut harness, 12_000)?;
    ensure!(harness.push_event(gst::event::Eos::new()));
    // Nothing at first, then all of the context once there is enough.
    let told = lock(&told);
    ensure!(told.first() == Some(&0), "{told:?}");
    ensure!(told.last() == Some(&3000), "{told:?}");
    ensure!(told.is_sorted(), "{told:?}");
    Ok(())
}

#[test]
fn reports_latency() -> Result<()> {
    let element = element(&[])?;
    let mut harness = gst_check::Harness::with_element(&element, Some("sink"), Some("src"));
    harness.play();
    harness.set_upstream_latency(gst::ClockTime::from_mseconds(20));
    let latency = harness.query_latency().context("latency")?;
    // An open cue (8 s), a stalled window's wait (two 2 s chunks and the
    // 1 s holdback), then processing.
    ensure!(
        latency == gst::ClockTime::from_mseconds(20 + 8000 + 5000 + 2000),
        "{latency}"
    );
    Ok(())
}

#[test]
fn refuses_bad_settings_at_start() -> Result<()> {
    for (name, value) in [
        ("holdback", 2000u32.to_value()),
        ("language", "tlh".to_value()),
        ("allowed-languages", "sr,tlh".to_value()),
    ] {
        let bad = element(&[(name, value)])?;
        ensure!(bad.set_state(gst::State::Paused).is_err(), "{name}");
        bad.set_state(gst::State::Null)?;
    }
    // Without a fixture, the files are looked for, and not downloaded.
    let missing: super::super::TinyAsrTranscriber = glib::Object::new();
    missing.set_property("model-dir", "/nonexistent/tinyasr");
    missing.set_property("download", false);
    missing.set_property("language", "sr");
    ensure!(missing.set_state(gst::State::Paused).is_err(), "no model");
    missing.set_state(gst::State::Null)?;
    Ok(())
}

#[test]
fn starts_before_downloading() -> Result<()> {
    gst::init()?;
    let dir = std::env::temp_dir().join(format!("tinyasr-start-{}", std::process::id()));
    for language in ["sr", ""] {
        let element: super::super::TinyAsrTranscriber = glib::Object::new();
        element.set_property("model-dir", dir.to_str().context("path")?);
        element.set_property("language", language);
        element.set_state(gst::State::Paused)?;
        ensure!(!dir.exists(), "downloaded in the state change");
        element.set_state(gst::State::Null)?;
    }
    Ok(())
}

#[test]
fn changes_language_while_playing() -> Result<()> {
    let element = element(&[("language", "sr-Latn".to_value())])?;
    element.set_state(gst::State::Paused)?;
    let asked = || lock(&element.imp().request).map(|choice| choice.language);
    ensure!(asked() == Some("sr_latn"));
    element.set_property("language", "de-AT");
    ensure!(asked() == Some("de"));
    element.set_property("language", "tlh");
    ensure!(asked() == Some("de"), "a bad tag changed the language");
    ensure!(
        element.property::<Option<String>>("language").as_deref() == Some("de-AT"),
        "a bad tag was kept for the next start"
    );
    element.set_property("language", "");
    ensure!(asked().is_none(), "empty detects");
    element.set_state(gst::State::Null)?;
    Ok(())
}

#[test]
fn flushing_cancels_and_starts_detection_over() -> Result<()> {
    let element = element(&[])?;
    let mut harness = gst_check::Harness::with_element(&element, Some("sink"), Some("src"));
    harness.play();
    let control = &element.imp().control;
    harness.set_src_caps_str("audio/x-raw,format=F32LE,layout=interleaved,rate=16000,channels=1");
    ensure!(
        control.restarted.swap(false, Ordering::SeqCst),
        "a new stream"
    );
    ensure!(!control.cancelled());
    ensure!(harness.push_event(gst::event::FlushStart::new()));
    ensure!(control.cancelled(), "flushing");
    ensure!(harness.push_event(gst::event::FlushStop::new(true)));
    ensure!(!control.cancelled(), "flushed");
    ensure!(control.restarted.load(Ordering::SeqCst), "after a flush");
    element.set_state(gst::State::Null)?;
    ensure!(control.cancelled(), "stopped");
    Ok(())
}
