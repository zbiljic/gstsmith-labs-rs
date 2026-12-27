//! The shared half of speech-to-text elements that transcribe rolling
//! windows: 16 kHz mono F32LE in, `text/x-raw,format=utf8` cues out.
//!
//! Whenever `chunk-duration` of new audio has arrived, a [`Runner`]
//! transcribes a window of `context-duration` of already committed audio
//! plus the new audio, with word times. The [`stitch::Stitcher`] commits each
//! word once, from the window that heard it with enough audio on both sides,
//! and groups the words into cues on the input's timeline. With
//! `chunk-duration=0` the whole recording is transcribed at EOS. A
//! transcriber with a streaming mode can be fed steps instead
//! ([`Mode::Stream`]).
//!
//! An element owns a `Runner`, forwards its pads' functions to it, and hands
//! it a loaded [`Transcriber`] and a [`Config`] when it starts.

mod runner;
pub mod stitch;

pub use runner::{Config, Mode, Runner, ms_sample, sample_ms};

use stitch::Word;

/// Input sample rate.
pub const RATE: usize = 16_000;

/// Words a transcriber heard. Silence has no words and an empty language.
#[derive(Debug, Default, PartialEq)]
pub struct Transcript {
    /// Detected or requested language; empty when not reported.
    pub language: String,
    /// Times are milliseconds from the first sample of the request, or of
    /// the stream.
    pub words: Vec<Word>,
    /// A stream's unconfirmed tail.
    pub pending: String,
    /// The stream's audio so far, in milliseconds.
    pub received_ms: i64,
}

/// A loaded speech model that transcribes 16 kHz mono PCM with word times.
pub trait Transcriber: Send {
    /// Transcribes one window, with times from its first sample.
    fn transcribe(&mut self, pcm: &[f32]) -> Result<Transcript, String>;

    /// Told before each window how much of it, in milliseconds, is already
    /// committed: new words there are dropped, so a transcriber need not
    /// look for them.
    fn committed(&mut self, _ms: i64) {}

    /// Feeds one step to the model's stream; with `last`, also stops it and
    /// adds its tail. Times are from the start of the stream.
    fn stream(&mut self, _pcm: &[f32], _last: bool) -> Result<Vec<Transcript>, String> {
        Err("this model has no streaming transcriber".to_owned())
    }

    /// Discards the stream's audio; the next step starts at time zero.
    fn reset_stream(&mut self) {}
}

/// Seconds as whole milliseconds, clamped to a day; not-a-number is 0.
#[expect(
    clippy::cast_possible_truncation,
    reason = "rounded and clamped to a day first"
)]
#[must_use]
pub fn milliseconds(seconds: f64) -> i64 {
    let ms = (seconds * 1000.0).round();
    if ms.is_finite() {
        ms.clamp(0.0, 86_400_000.0) as i64
    } else {
        0
    }
}

/// A word timed in seconds, trimmed; `None` when nothing is left of it.
/// An end before the start is moved to the start.
#[must_use]
pub fn word(text: &str, start: f64, end: f64) -> Option<Word> {
    let text = text.trim();
    (!text.is_empty()).then(|| Word {
        text: text.to_owned(),
        start_ms: milliseconds(start),
        end_ms: milliseconds(end).max(milliseconds(start)),
        joined: false,
    })
}

/// Marks the words that `text`, the transcription they were timed from,
/// writes with no space before them. A word not found in order in `text`
/// keeps its mark.
pub fn mark_joined(words: &mut [Word], text: &str) {
    let mut rest = text;
    for (index, word) in words.iter_mut().enumerate() {
        if let Some(at) = rest.find(word.text.as_str()) {
            let (gap, found) = rest.split_at(at);
            word.joined = index > 0 && gap.is_empty();
            rest = found.get(word.text.len()..).unwrap_or_default();
        }
    }
}

/// The primary language of a tag such as `en-US` or `pt_BR`, lowercased:
/// models know languages, not regions.
fn primary_language(tag: &str) -> String {
    tag.trim()
        .split(['-', '_'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// The code of `languages` that `tag` names, in the model's spelling: the
/// tag itself, ignoring ASCII case and `-` against `_`, or else its primary
/// language.
pub fn resolve_language(tag: &str, languages: &[impl AsRef<str>]) -> Result<String, String> {
    let normal = |code: &str| code.trim().to_ascii_lowercase().replace('_', "-");
    let find = |code: &str| {
        languages
            .iter()
            .map(AsRef::as_ref)
            .find(|language| normal(language) == code)
    };
    find(&normal(tag))
        .or_else(|| find(&primary_language(tag)))
        .map(str::to_owned)
        .ok_or_else(|| {
            let languages: Vec<_> = languages.iter().map(AsRef::as_ref).collect();
            format!("language {tag} is not one of {}", languages.join(", "))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_words_in_milliseconds() {
        assert_eq!(
            word(" quick. ", 0.24, 0.2),
            Some(Word {
                text: "quick.".into(),
                start_ms: 240,
                end_ms: 240,
                joined: false,
            })
        );
        assert_eq!(word(" ", 0.0, 1.0), None);
        assert_eq!(milliseconds(f64::NAN), 0);
        assert_eq!(milliseconds(-1.0), 0);
    }

    #[test]
    fn marks_words_the_text_joins() {
        let mut words: Vec<_> = ["今天是", "20", "2", "6", "年", "OK", "then."]
            .iter()
            .filter_map(|text| word(text, 0.0, 0.0))
            .collect();
        mark_joined(&mut words, "今天是2026年 OK then.");
        let joined: Vec<_> = words.iter().map(|word| word.joined).collect();
        assert_eq!(joined, [false, true, true, true, true, false, false]);
    }

    #[test]
    fn resolves_language_tags() {
        let tuned = ["pt-BR", "pt", "en"];
        let resolve = |tag| resolve_language(tag, &tuned);
        assert_eq!(resolve("pt_br").as_deref(), Ok("pt-BR"));
        assert_eq!(resolve("pt-PT").as_deref(), Ok("pt"));
        assert_eq!(resolve("EN_gb").as_deref(), Ok("en"));
        assert_eq!(
            resolve("de"),
            Err("language de is not one of pt-BR, pt, en".to_owned())
        );
    }
}
