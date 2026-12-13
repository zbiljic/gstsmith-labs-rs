use std::sync::Arc;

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

fn element(properties: &[(&str, glib::Value)]) -> Result<super::super::CohereTranscriber> {
    gst::init()?;
    let element: super::super::CohereTranscriber = glib::Object::new();
    *lock(&element.imp().fixture) = Some(Arc::new(|| Box::new(Fake) as Box<dyn Transcriber>));
    element.set_property("model-dir", "fake");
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

#[test]
fn reports_latency_for_slow_windows() -> Result<()> {
    let element = element(&[])?;
    let mut harness = gst_check::Harness::with_element(&element, Some("sink"), Some("src"));
    harness.play();
    harness.set_upstream_latency(gst::ClockTime::from_mseconds(20));
    let latency = harness.query_latency().context("latency")?;
    // An open cue (8 s), a stalled window's wait (two 5 s chunks and the
    // 2 s holdback), then processing.
    ensure!(
        latency == gst::ClockTime::from_mseconds(20 + 8000 + 12_000 + 10_000),
        "{latency}"
    );
    Ok(())
}

#[test]
fn refuses_bad_settings_at_start() -> Result<()> {
    gst::init()?;
    let bad = element(&[("holdback", 5000u32.to_value())])?;
    ensure!(bad.set_state(gst::State::Paused).is_err(), "holdback");
    bad.set_state(gst::State::Null)?;
    let unset = element(&[])?;
    unset.set_property("model-dir", None::<&str>);
    ensure!(unset.set_state(gst::State::Paused).is_err(), "no model-dir");
    unset.set_state(gst::State::Null)?;
    // A missing directory is not a model, and without --cfg cohere there is
    // no model at all.
    let missing: super::super::CohereTranscriber = glib::Object::new();
    missing.set_property("model-dir", "/nonexistent/cohere-model");
    ensure!(missing.set_state(gst::State::Paused).is_err(), "no model");
    missing.set_state(gst::State::Null)?;
    Ok(())
}
