//! The model, in builds with `--cfg cohere`: libtorch on Linux, MLX on
//! macOS. Other builds have no model to load.

use std::path::Path;

use transcription::Transcriber;

#[cfg(cohere)]
use cohere::load;
#[cfg(not(cohere))]
use none::load;

#[cfg(cohere)]
mod cohere {
    use std::path::Path;
    use std::sync::{Mutex, PoisonError};

    use cohere_transcribe_rs::model::TranscribeOptions;
    use transcription::{RATE, Transcriber, Transcript};

    use super::super::imp::CAT;

    /// Decoded tokens allowed per second of audio, on top of `MIN_TOKENS`:
    /// speech needs well under ten, so a window the model loops on stops
    /// early.
    const TOKENS_PER_SECOND: usize = 20;
    const MIN_TOKENS: usize = 32;
    /// The upstream default, for one chunk of up to 35 s.
    const MAX_TOKENS: usize = 448;

    /// MLX evaluates on one global GPU stream, which is not safe to use
    /// from two threads at once: elements take turns with it.
    #[cfg(target_os = "macos")]
    static MLX: Mutex<()> = Mutex::new(());

    /// Runs `f` alone among the elements on MLX; libtorch needs no turns.
    fn exclusive<T>(f: impl FnOnce() -> T) -> T {
        #[cfg(target_os = "macos")]
        let _turn = MLX.lock().unwrap_or_else(PoisonError::into_inner);
        f()
    }

    /// A loaded model directory.
    pub struct Model(cohere_transcribe_rs::model::Model);

    /// Loads a model directory (`config.json`, `processor_config.json`,
    /// `tokenizer.json`, `model.safetensors`).
    pub fn load(dir: &Path) -> Result<Model, String> {
        let model = exclusive(|| cohere_transcribe_rs::model::Model::load(dir))
            .map_err(|err| format!("{err:#}"))?;
        if !model.supports_word_timestamps() {
            return Err("the model has no word timestamp head".to_owned());
        }
        Ok(Model(model))
    }

    /// libtorch's thread count, which the whole process shares: set by the
    /// first element that asks for one; 0 until then.
    #[cfg(not(target_os = "macos"))]
    static THREADS: Mutex<u32> = Mutex::new(0);

    impl Model {
        /// The languages the model transcribes.
        pub fn languages(&self) -> &[String] {
            &self.0.supported_languages
        }

        /// Whether an unset language can be detected.
        pub fn detects_language(&self) -> bool {
            self.0.supports_auto_language()
        }

        /// Sets libtorch's threads for the process, unless an element
        /// already did. Returns why `threads` is ignored, if it is.
        #[cfg(not(target_os = "macos"))]
        #[expect(clippy::unused_self, reason = "the threads of a loaded libtorch")]
        pub fn set_threads(&self, threads: u32) -> Option<String> {
            if threads == 0 {
                return None;
            }
            let mut current = THREADS.lock().unwrap_or_else(PoisonError::into_inner);
            match *current {
                0 => {
                    tch::set_num_threads(i32::try_from(threads).unwrap_or(i32::MAX));
                    *current = threads;
                    None
                }
                set if set == threads => None,
                set => Some(format!(
                    "threads={threads} is ignored: this process already runs libtorch with {set}"
                )),
            }
        }

        /// MLX runs on the GPU and takes no thread count.
        #[cfg(target_os = "macos")]
        #[expect(clippy::unused_self, reason = "the same signature as with libtorch")]
        pub fn set_threads(&self, threads: u32) -> Option<String> {
            (threads > 0).then(|| format!("threads={threads} is ignored with MLX"))
        }

        /// Word timing loads its aligner on first use: load it now, so a
        /// failure shows at start and the first window is not slower.
        pub fn warm_up(&self) -> Result<(), String> {
            let silence = vec![0.0; RATE];
            let options = TranscribeOptions {
                language: self
                    .0
                    .supported_languages
                    .first()
                    .map_or("en", String::as_str),
                word_timestamps: true,
                max_tokens: MIN_TOKENS,
                ..TranscribeOptions::default()
            };
            exclusive(|| self.0.transcribe_detailed(&silence, &options))
                .map(drop)
                .map_err(|err| format!("warming up: {err:#}"))
        }

        /// The transcriber for `language`, or detecting it when `None`.
        pub fn transcriber(self, language: Option<String>) -> Box<dyn Transcriber> {
            Box::new(Cohere {
                model: self.0,
                language,
            })
        }
    }

    /// One model per element; a model runs one transcription at a time.
    struct Cohere {
        model: cohere_transcribe_rs::model::Model,
        language: Option<String>,
    }

    impl Transcriber for Cohere {
        fn transcribe(&mut self, pcm: &[f32]) -> Result<Transcript, String> {
            let options = TranscribeOptions {
                language: self.language.as_deref().unwrap_or("auto"),
                word_timestamps: true,
                max_tokens: (MIN_TOKENS + pcm.len() / RATE * TOKENS_PER_SECOND).min(MAX_TOKENS),
                ..TranscribeOptions::default()
            };
            let transcription = exclusive(|| self.model.transcribe_detailed(pcm, &options))
                .map_err(|err| format!("{err:#}"))?;
            // Words of a chunk that could not be timed are left out; the
            // window counts as silence there.
            if let Some(err) = &transcription.alignment_error {
                gst::warning!(CAT, "words left out, timing them failed: {err}");
            }
            let mut words: Vec<_> = transcription
                .words
                .unwrap_or_default()
                .iter()
                .filter_map(|word| transcription::word(&word.text, word.start, word.end))
                .collect();
            // Chinese and Japanese pieces, and digits split into pieces, are
            // written without spaces.
            transcription::mark_joined(&mut words, &transcription.text);
            Ok(Transcript {
                // Detected languages are not reported.
                language: self.language.clone().unwrap_or_default(),
                words,
                ..Transcript::default()
            })
        }
    }
}

#[cfg(not(cohere))]
mod none {
    use std::path::Path;

    use transcription::Transcriber;

    /// No model can be loaded in this build.
    pub enum Model {}

    pub fn load(_dir: &Path) -> Result<Model, String> {
        Err(
            "this build has no Cohere model support; build with RUSTFLAGS=\"--cfg cohere\""
                .to_owned(),
        )
    }

    impl Model {
        pub fn languages(&self) -> &[String] {
            match *self {}
        }

        pub fn detects_language(&self) -> bool {
            match *self {}
        }

        pub fn set_threads(&self, _threads: u32) -> Option<String> {
            match *self {}
        }

        pub fn warm_up(&self) -> Result<(), String> {
            match *self {}
        }

        pub fn transcriber(self, _language: Option<String>) -> Box<dyn Transcriber> {
            match self {}
        }
    }
}

/// Why no transcriber could be made.
pub enum Error {
    /// The model directory did not load.
    Load(String),
    /// The settings do not suit the model.
    Settings(String),
}

/// Loads `dir` and makes the transcriber for the language `tag` names, or a
/// detecting one. Sets `threads` once the settings suit the model, before
/// the first inference.
pub fn transcriber(
    dir: &Path,
    threads: u32,
    tag: Option<&str>,
    warn: impl Fn(&str),
) -> Result<Box<dyn Transcriber>, Error> {
    let model = load(dir).map_err(Error::Load)?;
    let language = tag
        .map(|tag| transcription::resolve_language(tag, model.languages()))
        .transpose()
        .map_err(Error::Settings)?;
    if language.is_none() && !model.detects_language() {
        return Err(Error::Settings("this model needs a language".to_owned()));
    }
    if let Some(ignored) = model.set_threads(threads) {
        warn(&ignored);
    }
    model.warm_up().map_err(Error::Load)?;
    Ok(model.transcriber(language))
}
