//! The transcriber: one recognizer at a time, changed when the language
//! asked for or heard is in another pack.

use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tinyasr::{DEFAULT_BEAM, Files, Models, Transcription, Vad, lid};
use transcription::stitch::Word;
use transcription::{Transcriber, Transcript, sample_ms};

use super::gaps;
use super::imp::{CAT, lock};
use super::packs::{self, Choice, LID, Pack, Store, VAD};
use super::units::Unspaced;

/// The language asked for, which can change while playing; `None` detects.
pub type Request = Arc<Mutex<Option<Choice>>>;

/// How sure detection has to be to leave the current language.
const SWITCH_PROBABILITY: f32 = 0.5;

/// Which language detection settled on. The first is taken as heard; to
/// change it, two windows in a row have to agree, so that one odd window
/// does not change the language, or a Serbian speaker's script.
#[derive(Clone, Copy, Default)]
struct Detected {
    current: Option<Choice>,
    next: Option<Choice>,
}

impl Detected {
    fn hear(&mut self, choice: Choice, probability: f32) {
        if self.current.is_none() || (self.next == Some(choice) && self.current != self.next) {
            self.current = Some(choice);
            self.next = None;
        } else if self.current == Some(choice) || probability < SWITCH_PROBABILITY {
            self.next = None;
        } else {
            self.next = Some(choice);
        }
    }
}

pub struct TinyAsr {
    store: Store,
    threads: usize,
    request: Request,
    /// What detection chooses among.
    allowed: Vec<Choice>,
    detected: Detected,
    /// Finds the speech a transcription left out.
    vad: Vad,
    /// How much of the next window is already committed.
    committed_ms: i64,
    lid: Option<lid::Model>,
    loaded: Option<(&'static Pack, Models)>,
}

impl TinyAsr {
    /// Whether `new` would find every file it needs on disk.
    pub fn is_on_disk(store: &Store, asked: Option<Choice>, allowed: &[Choice]) -> bool {
        let known = asked.as_ref().map_or(allowed, std::slice::from_ref);
        store.has(&VAD)
            && (asked.is_some() || store.has(&LID))
            && known.iter().all(|choice| store.has(&choice.pack.file))
    }

    /// Starts with the language `asked` for, which `request` can change later.
    /// Gets the files the settings are known to need, and loads the ones
    /// needed first. Without a language, an empty `allowed` detects any, and
    /// a pack is downloaded when its language is first heard.
    pub fn new(
        store: Store,
        threads: usize,
        asked: Option<Choice>,
        request: Request,
        allowed: Vec<Choice>,
    ) -> Result<Self, String> {
        let known: Vec<_> = asked.map_or_else(|| allowed.clone(), |choice| vec![choice]);
        let vad = store.path(&VAD, |message| gst::info!(CAT, "{message}"))?;
        let bytes = fs::read(&vad).map_err(|err| format!("{}: {err}", vad.display()))?;
        let vad = Vad::from_onnx(&bytes).map_err(|err| format!("{}: {err}", vad.display()))?;
        let mut this = Self {
            store,
            threads,
            request,
            allowed,
            detected: Detected::default(),
            vad,
            committed_ms: 0,
            lid: None,
            loaded: None,
        };
        if this.allowed.is_empty() {
            this.allowed = packs::all()
                .filter(|choice| this.store.download || this.store.has(&choice.pack.file))
                .collect();
        }
        for choice in &known {
            this.file(&choice.pack.file)?;
        }
        match asked {
            Some(choice) => {
                this.models(choice.pack)?;
            }
            None if this.allowed.is_empty() => {
                return Err(format!(
                    "no language to detect: {} has no models and download is off",
                    this.store.dir.display()
                ));
            }
            None => {
                this.lid()?;
            }
        }
        Ok(this)
    }

    fn file(&self, file: &'static packs::File) -> Result<std::path::PathBuf, String> {
        self.store
            .path(file, |message| gst::info!(CAT, "{message}"))
    }

    /// The recognizer of `pack`, in place of the one loaded.
    fn models(&mut self, pack: &'static Pack) -> Result<&Models, String> {
        // The one loaded stays until the other is there.
        let other = if self.loaded.as_ref().is_some_and(|(of, _)| *of == pack) {
            None
        } else {
            let (recognizer, vad) = (self.file(&pack.file)?, self.file(&VAD)?);
            let began = Instant::now();
            let mut models = if let Some(unspaced) = Unspaced::of(pack.languages) {
                load_unspaced(&recognizer, &vad, unspaced, pack.languages.len())
            } else {
                Models::load_file(&recognizer, &vad).map_err(str::to_owned)
            }
            .map_err(|err| format!("{}: {err}", recognizer.display()))?;
            models.set_threads(self.threads);
            gst::info!(CAT, "loaded {} in {:?}", pack.file.name, began.elapsed());
            Some((pack, models))
        };
        self.loaded = other.or_else(|| self.loaded.take());
        self.loaded
            .as_ref()
            .map(|(_, models)| models)
            .ok_or_else(|| "no model is loaded".to_owned())
    }

    fn lid(&mut self) -> Result<&lid::Model, String> {
        let model = if let Some(model) = self.lid.take() {
            model
        } else {
            let (path, vad) = (self.file(&LID)?, self.file(&VAD)?);
            let mut model =
                lid::Model::from_file(&path).map_err(|err| format!("{}: {err}", path.display()))?;
            let bytes = fs::read(&vad).map_err(|err| format!("{}: {err}", vad.display()))?;
            model.set_vad(&bytes)?;
            model.set_threads(self.threads);
            model
        };
        Ok(self.lid.insert(model))
    }

    /// The language to transcribe a window in, with its pack loaded; `None`
    /// until speech is heard.
    fn choose(&mut self, pcm: &[f32]) -> Result<Option<Choice>, String> {
        let asked = *lock(&self.request);
        if asked.is_some() {
            // Detection starts over if it is asked for again.
            self.detected = Detected::default();
        }
        if let Some(choice) = asked {
            self.models(choice.pack)?;
            return Ok(asked);
        }
        if self.store.control.restarted.swap(false, Ordering::SeqCst) {
            self.detected = Detected::default();
        }
        while !self.allowed.is_empty() {
            let before = self.detected;
            let candidates: Vec<_> = self.allowed.iter().map(|choice| choice.language).collect();
            if let Some((code, probability)) = self.lid()?.detect(pcm, &candidates) {
                gst::debug!(CAT, "heard {code} ({probability:.2})");
                // The answer can be a language no pack has.
                if let Ok(choice) = packs::resolve(&code) {
                    self.detected.hear(choice, probability);
                }
            }
            let Some(choice) = self.detected.current else {
                return Ok(None);
            };
            match self.models(choice.pack).map(drop) {
                Ok(()) => return Ok(Some(choice)),
                Err(err) if self.store.control.cancelled() => return Err(err),
                // Nobody asked for this language, and it can be misheard: go
                // on with the packs on disk, as each further try could wait
                // for a network that is down.
                Err(err) => {
                    gst::warning!(
                        CAT,
                        "no {}, detecting only languages on disk: {err}",
                        choice.language
                    );
                    let store = &self.store;
                    self.allowed.retain(|allowed| {
                        allowed.pack != choice.pack && store.has(&allowed.pack.file)
                    });
                    self.detected = Detected {
                        current: before.current.filter(|kept| kept.pack != choice.pack),
                        next: None,
                    };
                }
            }
        }
        Err("no language is left to detect: their models are missing".to_owned())
    }
}

/// Loads its models with the first window, for when some have to be downloaded
/// first: a state change could not be cancelled, but this can.
pub struct Deferred {
    pub store: Store,
    pub threads: usize,
    pub request: Request,
    pub allowed: Vec<Choice>,
    pub committed_ms: i64,
    pub loaded: Option<TinyAsr>,
}

impl Transcriber for Deferred {
    fn committed(&mut self, ms: i64) {
        self.committed_ms = ms;
    }

    fn transcribe(&mut self, pcm: &[f32]) -> Result<Transcript, String> {
        let loaded = if let Some(loaded) = self.loaded.take() {
            loaded
        } else {
            let asked = *lock(&self.request);
            match TinyAsr::new(
                self.store.clone(),
                self.threads,
                asked,
                Arc::clone(&self.request),
                self.allowed.clone(),
            ) {
                Ok(loaded) => loaded,
                // After a flush, the next window tries again.
                Err(_) if self.store.control.cancelled() => return Ok(Transcript::default()),
                Err(err) => return Err(err),
            }
        };
        let loaded = self.loaded.insert(loaded);
        loaded.committed(self.committed_ms);
        loaded.transcribe(pcm)
    }
}

/// A word heard in audio from `start_ms` to `end_ms`. Every piece of an unspaced
/// phrase is given some time, which can put the last ones after the audio.
fn timed(heard: &tinyasr::Word, start_ms: i64, end_ms: i64) -> Option<Word> {
    let word = transcription::word(&heard.text, heard.start.into(), heard.end.into())?;
    Some(Word {
        start_ms: (word.start_ms + start_ms).min(end_ms),
        end_ms: (word.end_ms + start_ms).min(end_ms),
        joined: heard.join,
        ..word
    })
}

/// Loads a pack after adding the settings it lacks.
fn load_unspaced(
    recognizer: &Path,
    vad: &Path,
    unspaced: Unspaced,
    languages: usize,
) -> Result<Models, String> {
    let mut asr = fs::read(recognizer).map_err(|err| err.to_string())?;
    let vad = fs::read(vad).map_err(|err| err.to_string())?;
    unspaced
        .add(&mut asr, languages)
        .ok_or("not laid out as expected")?;
    Ok(Models::load(Files {
        asr: &asr,
        vad: &vad,
    })?)
}

impl Transcriber for TinyAsr {
    fn committed(&mut self, ms: i64) {
        self.committed_ms = ms;
    }

    fn transcribe(&mut self, pcm: &[f32]) -> Result<Transcript, String> {
        match self.hear(pcm) {
            // The element is stopping or flushing, which is not a failure.
            Err(_) if self.store.control.cancelled() => Ok(Transcript::default()),
            result => result,
        }
    }
}

impl TinyAsr {
    fn hear(&mut self, pcm: &[f32]) -> Result<Transcript, String> {
        let Some(choice) = self.choose(pcm)? else {
            return Ok(Transcript::default());
        };
        self.models(choice.pack)?;
        let mut words = self.words(choice, pcm, 0)?;
        for gap in gaps::unheard(&gaps::speech(&self.vad, pcm), &words) {
            if gap.is_committed(self.committed_ms) {
                continue;
            }
            let Some(range) = gap.samples(pcm.len()) else {
                continue;
            };
            let start_ms = sample_ms(range.start);
            let audio = pcm.get(range).unwrap_or_default();
            gaps::fill(&mut words, self.words(choice, audio, start_ms)?, gap);
        }
        Ok(Transcript {
            language: if words.is_empty() {
                String::new()
            } else {
                choice.primary().to_owned()
            },
            words,
            ..Transcript::default()
        })
    }

    /// The words the loaded recognizer hears in `pcm`, which starts at
    /// `start_ms`.
    fn words(&self, choice: Choice, pcm: &[f32], start_ms: i64) -> Result<Vec<Word>, String> {
        // A stretch without words has no piece to check at.
        if self.store.control.cancelled() {
            return Err("cancelled".to_owned());
        }
        let (_, models) = self.loaded.as_ref().ok_or("no model is loaded")?;
        let mut transcription = Transcription::new(models, choice.language, DEFAULT_BEAM)?;
        transcription.push(pcm);
        transcription.finish();
        let end_ms = start_ms + sample_ms(pcm.len());
        let mut words = Vec::new();
        for piece in transcription {
            // A whole recording takes many pieces.
            if self.store.control.cancelled() {
                return Err("cancelled".to_owned());
            }
            words.extend(
                piece
                    .into_iter()
                    .filter_map(|heard| timed(&heard, start_ms, end_ms)),
            );
        }
        Ok(match Unspaced::of(choice.pack.languages) {
            Some(unspaced) => unspaced.restore(words),
            None => words,
        })
    }
}

#[cfg(test)]
mod tests {
    use anyhow::{Error, Result, ensure};

    use super::*;

    #[test]
    fn detection_changes_after_two_agreeing_windows() -> Result<()> {
        let (serbian, english) = (
            packs::resolve("sr").map_err(Error::msg)?,
            packs::resolve("en").map_err(Error::msg)?,
        );
        let mut detected = Detected::default();
        detected.hear(serbian, 0.3);
        ensure!(detected.current == Some(serbian));
        // One window, or an unsure one, changes nothing.
        detected.hear(english, 0.9);
        detected.hear(serbian, 0.9);
        detected.hear(english, 0.9);
        ensure!(detected.current == Some(serbian));
        detected.hear(english, 0.9);
        ensure!(detected.current == Some(english));
        detected.hear(serbian, 0.4);
        detected.hear(serbian, 0.4);
        ensure!(detected.current == Some(english));
        Ok(())
    }

    #[test]
    fn times_no_word_after_the_audio() -> Result<()> {
        let heard = |start, end| tinyasr::Word {
            text: "เจ้า".to_owned(),
            start,
            end,
            join: true,
        };
        for (start, end, expected) in [
            (1.0, 1.2, (4000, 4200)),
            (1.84, 2.04, (4840, 5000)),
            (2.04, 2.08, (5000, 5000)),
        ] {
            let word =
                timed(&heard(start, end), 3000, 5000).ok_or_else(|| Error::msg("no word"))?;
            ensure!((word.start_ms, word.end_ms) == expected && word.joined);
        }
        Ok(())
    }
}
