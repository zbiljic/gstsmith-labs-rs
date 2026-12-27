use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;
use transcription::{Config, Runner};

use super::transcriber::{self, Request, Transcriber, Whistle};

#[cfg(test)]
mod tests;

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "cactuswhistle",
        gst::DebugColorFlags::empty(),
        Some("Cactus Whistle transcription"),
    )
});

/// Added to the automatic latency: a window takes 0.1–0.3 s to transcribe
/// on a laptop CPU, and a `describe` holding the engine lock can delay it by
/// about a second.
const AUTO_PROCESSING_MS: i64 = 2000;
/// The largest window part a property can ask for. Whistle transcribes up
/// to 30 seconds in one pass.
const MAX_WINDOW_MS: u32 = 30_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, glib::Enum)]
#[repr(u32)]
#[enum_type(name = "GstCactusWhistleMode")]
pub enum Mode {
    /// Stateless transcriptions of overlapping windows, stitched here.
    #[default]
    #[enum_value(name = "Transcribe rolling windows and stitch them", nick = "windows")]
    Windows,
    /// The engine's streaming transcriber, one per engine.
    #[enum_value(
        name = "The engine's streaming transcriber, one per engine",
        nick = "stream"
    )]
    Stream,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Settings {
    mode: Mode,
    model_file: Option<String>,
    language: Option<String>,
    keywords: Option<String>,
    engine: Option<String>,
    threads: u32,
    chunk_duration: u32,
    context_duration: u32,
    holdback: u32,
    agreement: u32,
    max_word_rate: u32,
    latency: u32,
}

impl Default for Settings {
    fn default() -> Self {
        let config = Config::default();
        Self {
            mode: Mode::Windows,
            model_file: None,
            language: None,
            keywords: None,
            engine: None,
            threads: 0,
            chunk_duration: config.chunk_duration,
            context_duration: config.context_duration,
            holdback: config.holdback,
            agreement: config.agreement,
            max_word_rate: config.max_word_rate,
            latency: config.latency,
        }
    }
}

impl Settings {
    fn config(&self) -> Config {
        Config {
            mode: match self.mode {
                Mode::Windows => transcription::Mode::Windows,
                Mode::Stream => transcription::Mode::Stream,
            },
            chunk_duration: self.chunk_duration,
            context_duration: self.context_duration,
            holdback: self.holdback,
            agreement: self.agreement,
            max_word_rate: self.max_word_rate,
            latency: self.latency,
            processing_ms: AUTO_PROCESSING_MS,
        }
    }

    /// Makes the request every window sends, with the language among the
    /// `languages` of the weights.
    fn request(&self, languages: &[impl AsRef<str>]) -> Result<Request, String> {
        let language = self
            .language
            .as_deref()
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .map(|tag| transcription::resolve_language(tag, languages))
            .transpose()?;
        let keywords = self.keywords.as_deref().map(|keywords| {
            keywords
                .split(',')
                .map(str::trim)
                .filter(|keyword| !keyword.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        });
        Ok(Request {
            language,
            keywords: keywords.filter(|keywords| !keywords.is_empty()),
        })
    }
}

#[expect(clippy::needless_pass_by_value, reason = "a map_err function")]
fn invalid(err: String) -> gst::ErrorMessage {
    gst::error_msg!(gst::LibraryError::Settings, ["{err}"])
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
pub(super) type Fixture = std::sync::Arc<dyn Fn() -> Box<dyn Transcriber> + Send + Sync>;

pub struct CactusWhistle {
    settings: Mutex<Settings>,
    runner: Runner,
    #[cfg(test)]
    pub(super) fixture: Mutex<Option<Fixture>>,
}

#[glib::object_subclass]
impl ObjectSubclass for CactusWhistle {
    const NAME: &'static str = "GstCactusWhistle";
    type Type = super::CactusWhistle;
    type ParentType = gst::Element;

    #[expect(
        clippy::expect_used,
        reason = "class pad templates are installed before construction"
    )]
    fn with_class(class: &Self::Class) -> Self {
        let sinkpad =
            gst::Pad::builder_from_template(&class.pad_template("sink").expect("sink template"))
                .chain_function(|_, parent, buffer| {
                    Self::catch_panic_pad_function(
                        parent,
                        || Err(gst::FlowError::Error),
                        |imp| imp.runner.chain(imp.obj().upcast_ref(), &buffer),
                    )
                })
                .event_function(|_, parent, event| {
                    Self::catch_panic_pad_function(
                        parent,
                        || false,
                        |imp| imp.runner.sink_event(imp.obj().upcast_ref(), event),
                    )
                })
                .build();
        let srcpad =
            gst::Pad::builder_from_template(&class.pad_template("src").expect("src template"))
                .query_function(|pad, parent, query| {
                    Self::catch_panic_pad_function(
                        parent,
                        || false,
                        |imp| {
                            let latency = lock(&imp.settings).config().latency();
                            imp.runner
                                .src_query(imp.obj().upcast_ref(), pad, query, latency)
                        },
                    )
                })
                .build();
        Self {
            settings: Mutex::new(Settings::default()),
            runner: Runner::new(*CAT, "cactuswhistle", sinkpad, srcpad),
            #[cfg(test)]
            fixture: Mutex::new(None),
        }
    }
}

impl ObjectImpl for CactusWhistle {
    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            let milliseconds = |name, nick, blurb, maximum, default| {
                glib::ParamSpecUInt::builder(name)
                    .nick(nick)
                    .blurb(blurb)
                    .maximum(maximum)
                    .default_value(default)
                    .mutable_ready()
                    .build()
            };
            let defaults = Settings::default();
            vec![
                glib::ParamSpecEnum::builder_with_default("mode", defaults.mode)
                    .nick("Mode")
                    .blurb("windows transcribes rolling windows and stitches them; stream uses the engine's streaming transcriber, of which each engine has one")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("model-file")
                    .nick("Model file")
                    .blurb("Path of the Whistle .cact weights (required)")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("language")
                    .nick("Language")
                    .blurb("Spoken language: one the weights list (en, de, fr, es, it, nl or pl for the published ones), or a tag such as en-US; empty detects it in each window")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("language-code")
                    .nick("Language code")
                    .blurb("Same as language, under the name transcriberbin sets")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("keywords")
                    .nick("Keywords")
                    .blurb("Comma-separated words to bias recognition towards, such as names")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("engine")
                    .nick("Engine")
                    .blurb("Cactus engine to run on. Elements naming the same engine share it and take turns; each name is a separate engine, with its own models and speech stream, that runs at the same time as the others. Unset is the default engine")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecUInt::builder("threads")
                    .nick("Threads")
                    .blurb("Threads of the model this element loads, fixed for the life of the process; 0 is the engine's choice (up to 4 on macOS, up to 12 on Linux)")
                    .maximum(cactus::MAX_THREADS)
                    .mutable_ready()
                    .build(),
                milliseconds(
                    "chunk-duration",
                    "Chunk duration",
                    "New audio per window or stream step in milliseconds; 0 transcribes the whole recording at EOS (mode=windows)",
                    MAX_WINDOW_MS,
                    defaults.chunk_duration,
                ),
                milliseconds(
                    "context-duration",
                    "Context duration",
                    "Committed audio repeated before each window's new audio, in milliseconds (mode=windows)",
                    MAX_WINDOW_MS,
                    defaults.context_duration,
                ),
                milliseconds(
                    "holdback",
                    "Holdback",
                    "Words ending this close to a window's end wait for the next window, in milliseconds (mode=windows)",
                    MAX_WINDOW_MS,
                    defaults.holdback,
                ),
                milliseconds(
                    "agreement",
                    "Agreement",
                    "Words ending within this many milliseconds of the commit point wait until two consecutive windows transcribe them alike, and silence waits for a second window; at chunk-duration or more every new word does, which drops most phrases a single window invents; 0 disables (mode=windows)",
                    MAX_WINDOW_MS,
                    defaults.agreement,
                ),
                glib::ParamSpecUInt::builder("max-word-rate")
                    .nick("Max word rate")
                    .blurb("Cues of two or more words spoken faster than this many words per second are dropped as invented; 0 keeps every cue")
                    .maximum(1000)
                    .default_value(defaults.max_word_rate)
                    .mutable_ready()
                    .build(),
                milliseconds(
                    "latency",
                    "Latency",
                    "Reported cue delay in milliseconds; 0 reports the longest a cue can wait: 8000 while it stays open, a chunk, or with agreement up to two chunks and the holdback (mode=stream: two steps and 1000), until its last word commits, and 2000 for processing",
                    3_600_000,
                    defaults.latency,
                ),
            ]
        });
        PROPERTIES.as_ref()
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        let mut settings = lock(&self.settings);
        let text = || value.get::<Option<String>>().ok().flatten();
        let number = |current: u32| value.get().unwrap_or(current);
        match pspec.name() {
            "mode" => settings.mode = value.get().unwrap_or(settings.mode),
            "model-file" => settings.model_file = text(),
            "language" | "language-code" => {
                settings.language = text();
            }
            "keywords" => settings.keywords = text(),
            "engine" => settings.engine = text(),
            "threads" => settings.threads = number(settings.threads),
            "chunk-duration" => settings.chunk_duration = number(settings.chunk_duration),
            "context-duration" => settings.context_duration = number(settings.context_duration),
            "holdback" => settings.holdback = number(settings.holdback),
            "agreement" => settings.agreement = number(settings.agreement),
            "max-word-rate" => settings.max_word_rate = number(settings.max_word_rate),
            "latency" => settings.latency = number(settings.latency),
            other => gst::error!(CAT, imp = self, "unknown property {other}"),
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        let settings = lock(&self.settings);
        match pspec.name() {
            "mode" => settings.mode.to_value(),
            "model-file" => settings.model_file.to_value(),
            "language" | "language-code" => settings.language.to_value(),
            "keywords" => settings.keywords.to_value(),
            "engine" => settings.engine.to_value(),
            "threads" => settings.threads.to_value(),
            "chunk-duration" => settings.chunk_duration.to_value(),
            "context-duration" => settings.context_duration.to_value(),
            "holdback" => settings.holdback.to_value(),
            "agreement" => settings.agreement.to_value(),
            "max-word-rate" => settings.max_word_rate.to_value(),
            "latency" => settings.latency.to_value(),
            other => {
                gst::error!(CAT, imp = self, "unknown property {other}");
                glib::Value::from_type(pspec.value_type())
            }
        }
    }

    #[expect(clippy::expect_used, reason = "fixed pad names are unique")]
    fn constructed(&self) {
        self.parent_constructed();
        self.obj().add_pad(self.runner.sinkpad()).expect("add sink");
        self.obj().add_pad(self.runner.srcpad()).expect("add src");
    }
}

impl GstObjectImpl for CactusWhistle {}

impl ElementImpl for CactusWhistle {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Transcriber",
                "Text/Audio/Filter",
                "Speech to text filter, using Cactus Whistle",
                "Nemanja Zbiljic <nemanja.zbiljic@gmail.com>",
            )
        });
        Some(&*METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(Runner::pad_templates);
        TEMPLATES.as_ref()
    }

    fn change_state(
        &self,
        transition: gst::StateChange,
    ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
        if transition == gst::StateChange::ReadyToPaused
            && let Err(err) = self.start()
        {
            self.post_error_message(err);
            return Err(gst::StateChangeError);
        }
        let result = self.parent_change_state(transition);
        if transition == gst::StateChange::PausedToReady
            || (transition == gst::StateChange::ReadyToPaused && result.is_err())
        {
            self.runner.stop();
        }
        result
    }
}

impl CactusWhistle {
    #[cfg_attr(
        not(test),
        expect(
            clippy::unused_self,
            reason = "tests swap in a fixture held by the element"
        )
    )]
    fn new_transcriber(&self) -> Box<dyn Transcriber> {
        #[cfg(test)]
        if let Some(fixture) = lock(&self.fixture).as_ref() {
            return fixture();
        }
        Box::<transcriber::Engine>::default()
    }

    /// The request for `settings`, with the language among those `weights`
    /// list, or the published ones when they list none.
    fn request(&self, settings: &Settings, weights: &[u8]) -> Result<Request, String> {
        if let Some(languages) = cactus::weights::speech_languages(weights) {
            gst::debug!(CAT, imp = self, "the weights list {}", languages.join(", "));
            settings.request(&languages)
        } else {
            gst::debug!(
                CAT,
                imp = self,
                "the weights list no languages; using the published ones"
            );
            settings.request(&cactus::weights::DEFAULT_SPEECH_LANGUAGES)
        }
    }

    fn start(&self) -> Result<(), gst::ErrorMessage> {
        let settings = lock(&self.settings).clone();
        let config = settings.config();
        config.check().map_err(invalid)?;
        let path = settings.model_file.as_deref().ok_or_else(|| {
            gst::error_msg!(gst::ResourceError::NotFound, ["model-file is required"])
        })?;
        let weights = std::fs::read(path).map_err(|err| {
            gst::error_msg!(gst::ResourceError::OpenRead, ["reading {path}: {err}"])
        })?;
        // Speech weights are checked before the engine loads them. Weights of
        // another kind reach the engine first, which refuses them by kind
        // rather than by the languages their tokenizer lists.
        let early = cactus::weights::kind(&weights) == Some(cactus::Kind::Speech);
        let request = early
            .then(|| self.request(&settings, &weights))
            .transpose()
            .map_err(invalid)?;
        let mut engine = self.new_transcriber();
        let (sha, threads) = engine
            .start(
                settings.engine.as_deref().unwrap_or_default(),
                &weights,
                settings.threads,
            )
            .map_err(|err| gst::error_msg!(gst::LibraryError::Init, ["{path}: {err}"]))?;
        if let cactus::Threads::Kept { requested, current } = threads {
            gst::warning!(
                CAT,
                imp = self,
                "threads={requested} is ignored: this engine already runs these weights with {}",
                crate::thread_count(current)
            );
        }
        gst::info!(
            CAT,
            imp = self,
            "loaded Whistle weights {sha} with {}",
            crate::thread_count(threads.count())
        );
        let request = match request {
            Some(request) => request,
            None => self.request(&settings, &weights).map_err(invalid)?,
        };
        if settings.mode == Mode::Stream {
            engine
                .open_stream()
                .map_err(|err| gst::error_msg!(gst::ResourceError::Busy, ["{err}"]))?;
        }
        self.runner
            .start(config, Box::new(Whistle { engine, request }));
        Ok(())
    }
}
