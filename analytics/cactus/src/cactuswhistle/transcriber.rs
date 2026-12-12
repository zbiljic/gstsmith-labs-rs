//! The engine behind `cactuswhistle`, replaceable by a fixture in tests.

use serde::Deserialize;
use transcription::Transcript;

/// What one transcription request asks for besides the audio.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Request {
    pub language: Option<String>,
    /// Newline-separated.
    pub keywords: Option<String>,
}

/// Loads weights and transcribes 16 kHz mono PCM with word times.
pub trait Transcriber: Send {
    /// Loads the weights on the named engine to run with `threads`.
    /// Returns their SHA-256 and the threads the model runs with.
    fn start(
        &mut self,
        engine: &str,
        weights: &[u8],
        threads: u32,
    ) -> Result<(String, cactus::Threads), String>;
    /// Returns the engine JSON for `pcm`, with word timestamps.
    fn transcribe(&mut self, pcm: &[f32], request: &Request) -> Result<String, String>;
    /// Reserves the engine's one speech stream.
    fn open_stream(&mut self) -> Result<(), String>;
    /// Feeds one step to the stream; with `last`, also stops it and adds its
    /// tail. Returns the JSON of each engine call.
    fn stream(&mut self, pcm: &[f32], request: &Request, last: bool)
    -> Result<Vec<String>, String>;
    /// Discards the stream's audio; the next step starts at time zero.
    fn reset_stream(&mut self);
}

/// A named Cactus engine, chosen at start.
#[derive(Default)]
pub struct Engine {
    name: String,
    stream: Option<cactus::StreamId>,
}

impl Engine {
    fn lock(&self) -> Result<cactus::Engine, String> {
        cactus::Engine::lock(&self.name).map_err(|err| err.to_string())
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Some(id) = self.stream.take()
            && let Ok(mut engine) = self.lock()
        {
            engine.close_stream(id);
        }
    }
}

fn speech_request(request: &Request) -> cactus::SpeechRequest<'_> {
    cactus::SpeechRequest {
        language: request.language.as_deref(),
        keywords: request.keywords.as_deref(),
        word_timestamps: true,
    }
}

impl Transcriber for Engine {
    fn start(
        &mut self,
        engine: &str,
        weights: &[u8],
        threads: u32,
    ) -> Result<(String, cactus::Threads), String> {
        engine.clone_into(&mut self.name);
        let mut engine = self.lock()?;
        let threads = engine
            .load_speech(weights, threads)
            .map_err(|err| err.to_string())?;
        Ok((cactus::sha256_hex(weights), threads))
    }

    fn transcribe(&mut self, pcm: &[f32], request: &Request) -> Result<String, String> {
        self.lock()?
            .transcribe(pcm, speech_request(request))
            .map(|transcription| transcription.json)
            .map_err(|err| err.to_string())
    }

    fn open_stream(&mut self) -> Result<(), String> {
        if self.stream.is_none() {
            self.stream = Some(self.lock()?.open_stream().map_err(|err| err.to_string())?);
        }
        Ok(())
    }

    fn stream(
        &mut self,
        pcm: &[f32],
        request: &Request,
        last: bool,
    ) -> Result<Vec<String>, String> {
        let id = self.stream.ok_or("the stream is not open")?;
        let mut engine = self.lock()?;
        let mut steps = Vec::new();
        if !pcm.is_empty() {
            let step = engine.stream_process(id, pcm, speech_request(request));
            match step {
                Ok(step) => steps.push(step.json),
                Err(err) => {
                    // A failed step released the stream.
                    self.stream = None;
                    return Err(err.to_string());
                }
            }
        }
        if last {
            steps.push(engine.stream_stop(id).map_err(|err| err.to_string())?.json);
        }
        Ok(steps)
    }

    fn reset_stream(&mut self) {
        if let Some(id) = self.stream
            && let Ok(mut engine) = self.lock()
        {
            let _tail = engine.stream_stop(id);
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawWord {
    word: String,
    start: f64,
    end: f64,
}

#[derive(Debug, Deserialize)]
struct Raw {
    #[serde(default)]
    language: String,
    #[serde(default)]
    words: Vec<RawWord>,
    #[serde(default)]
    pending: String,
    #[serde(default)]
    received: f64,
}

/// Parses the engine JSON of one transcription or stream step.
pub fn parse(json: &str) -> Result<Transcript, String> {
    let raw: Raw =
        serde_json::from_str(json).map_err(|err| format!("parsing the transcription: {err}"))?;
    Ok(Transcript {
        language: raw.language,
        words: raw
            .words
            .iter()
            .filter_map(|word| transcription::word(&word.word, word.start, word.end))
            .collect(),
        pending: raw.pending.trim().to_owned(),
        received_ms: transcription::milliseconds(raw.received),
    })
}

/// An engine with the request every window sends, as the runner's
/// transcriber.
pub struct Whistle {
    pub engine: Box<dyn Transcriber>,
    pub request: Request,
}

impl transcription::Transcriber for Whistle {
    fn transcribe(&mut self, pcm: &[f32]) -> Result<Transcript, String> {
        parse(&self.engine.transcribe(pcm, &self.request)?)
    }

    fn stream(&mut self, pcm: &[f32], last: bool) -> Result<Vec<Transcript>, String> {
        self.engine
            .stream(pcm, &self.request, last)?
            .iter()
            .map(|json| parse(json))
            .collect()
    }

    fn reset_stream(&mut self) {
        self.engine.reset_stream();
    }
}

#[cfg(test)]
mod tests {
    use transcription::stitch::Word;

    use super::*;

    #[test]
    fn parses_words_in_milliseconds() {
        let transcript = parse(
            r#"{"text":"The quick.","language":"en","words":[{"word":"The","start":0.00,"end":0.24,"probability":0.9},{"word":" quick.","start":0.24,"end":0.2,"probability":0.8}],"ttft_ms":1.0,"decode_tps":2.0}"#,
        )
        .expect("parse");
        assert_eq!(transcript.language, "en");
        assert_eq!(
            transcript.words,
            [
                Word {
                    text: "The".into(),
                    start_ms: 0,
                    end_ms: 240,
                    joined: false,
                },
                Word {
                    text: "quick.".into(),
                    start_ms: 240,
                    end_ms: 240,
                    joined: false,
                }
            ]
        );
        let silence =
            parse(r#"{"text":"","language":"","ttft_ms":0.0,"decode_tps":0.0}"#).expect("silence");
        assert_eq!(silence, Transcript::default());
        let step = parse(
            r#"{"text":"","words":[],"pending":"The Quick Brown Fox","language":"en","received":1.00,"pass_ms":13.2}"#,
        )
        .expect("stream step");
        assert_eq!(
            (step.pending.as_str(), step.received_ms),
            ("The Quick Brown Fox", 1000)
        );
        let _err = parse("not json").expect_err("not JSON");
    }
}
