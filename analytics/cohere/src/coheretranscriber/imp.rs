use std::path::Path;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;
use transcription::{Config, Runner, Transcriber};

use super::model;

#[cfg(test)]
mod tests;

pub(super) static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "coheretranscriber",
        gst::DebugColorFlags::empty(),
        Some("Cohere Transcribe transcription"),
    )
});

/// Time allowed for transcription in the automatic latency.
const AUTO_PROCESSING_MS: i64 = 10_000;
/// The largest window part a property can ask for; the model transcribes up
/// to 35 seconds in one pass.
const MAX_WINDOW_MS: u32 = 30_000;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Settings {
    model_dir: Option<String>,
    language: Option<String>,
    threads: u32,
    chunk_duration: u32,
    context_duration: u32,
    holdback: u32,
    agreement: u32,
    max_word_rate: u32,
    latency: u32,
}

impl Default for Settings {
    /// Windows long enough for the model to keep up on CPU.
    fn default() -> Self {
        let config = Config::default();
        Self {
            model_dir: None,
            language: None,
            threads: 0,
            chunk_duration: 5000,
            context_duration: config.context_duration,
            holdback: 2000,
            agreement: 5000,
            max_word_rate: config.max_word_rate,
            latency: config.latency,
        }
    }
}

impl Settings {
    fn config(&self) -> Config {
        Config {
            mode: transcription::Mode::Windows,
            chunk_duration: self.chunk_duration,
            context_duration: self.context_duration,
            holdback: self.holdback,
            agreement: self.agreement,
            max_word_rate: self.max_word_rate,
            latency: self.latency,
            processing_ms: AUTO_PROCESSING_MS,
        }
    }

    fn language(&self) -> Option<&str> {
        self.language
            .as_deref()
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
pub(super) type Fixture = std::sync::Arc<dyn Fn() -> Box<dyn Transcriber> + Send + Sync>;

pub struct CohereTranscriber {
    settings: Mutex<Settings>,
    runner: Runner,
    #[cfg(test)]
    pub(super) fixture: Mutex<Option<Fixture>>,
}

#[glib::object_subclass]
impl ObjectSubclass for CohereTranscriber {
    const NAME: &'static str = "GstCohereTranscriber";
    type Type = super::CohereTranscriber;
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
            runner: Runner::new(*CAT, "coheretranscriber", sinkpad, srcpad),
            #[cfg(test)]
            fixture: Mutex::new(None),
        }
    }
}

impl ObjectImpl for CohereTranscriber {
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
                glib::ParamSpecString::builder("model-dir")
                    .nick("Model directory")
                    .blurb("Cohere Transcribe 2.0 model directory, with config.json, processor_config.json, tokenizer.json and model.safetensors (required)")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("language")
                    .nick("Language")
                    .blurb("Spoken language: one the model lists, or a tag such as en-US; empty detects it")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("language-code")
                    .nick("Language code")
                    .blurb("Same as language, under the name transcriberbin sets")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecUInt::builder("threads")
                    .nick("Threads")
                    .blurb("libtorch's threads for the whole process, set by the first element that asks; 0 is libtorch's choice. Ignored with MLX")
                    .maximum(1024)
                    .mutable_ready()
                    .build(),
                milliseconds(
                    "chunk-duration",
                    "Chunk duration",
                    "New audio per window in milliseconds; 0 transcribes the whole recording at EOS",
                    MAX_WINDOW_MS,
                    defaults.chunk_duration,
                ),
                milliseconds(
                    "context-duration",
                    "Context duration",
                    "Committed audio repeated before each window's new audio, in milliseconds",
                    MAX_WINDOW_MS,
                    defaults.context_duration,
                ),
                milliseconds(
                    "holdback",
                    "Holdback",
                    "Words ending this close to a window's end wait for the next window, in milliseconds",
                    MAX_WINDOW_MS,
                    defaults.holdback,
                ),
                milliseconds(
                    "agreement",
                    "Agreement",
                    "Words ending within this many milliseconds of the commit point wait until two consecutive windows transcribe them alike, and silence waits for a second window; 0 disables",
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
                    "Reported cue delay in milliseconds; 0 reports the longest a cue can wait",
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
            "model-dir" => settings.model_dir = text(),
            "language" | "language-code" => settings.language = text(),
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
            "model-dir" => settings.model_dir.to_value(),
            "language" | "language-code" => settings.language.to_value(),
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

impl GstObjectImpl for CohereTranscriber {}

impl ElementImpl for CohereTranscriber {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Transcriber",
                "Text/Audio/Filter",
                "Speech to text filter, using Cohere Transcribe",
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

impl CohereTranscriber {
    fn start(&self) -> Result<(), gst::ErrorMessage> {
        let settings = lock(&self.settings).clone();
        let config = settings.config();
        config
            .check()
            .map_err(|err| gst::error_msg!(gst::LibraryError::Settings, ["{err}"]))?;
        let dir = settings.model_dir.as_deref().ok_or_else(|| {
            gst::error_msg!(gst::ResourceError::NotFound, ["model-dir is required"])
        })?;
        let transcriber = self.load(&settings, dir)?;
        self.runner.start(config, transcriber);
        Ok(())
    }

    /// Loads the model directory and makes the transcriber the settings ask
    /// for.
    fn load(
        &self,
        settings: &Settings,
        dir: &str,
    ) -> Result<Box<dyn Transcriber>, gst::ErrorMessage> {
        #[cfg(test)]
        if let Some(fixture) = lock(&self.fixture).as_ref() {
            return Ok(fixture());
        }
        let began = Instant::now();
        let transcriber = model::transcriber(
            Path::new(dir),
            settings.threads,
            settings.language(),
            |ignored| gst::warning!(CAT, imp = self, "{ignored}"),
        )
        .map_err(|err| match err {
            model::Error::Load(err) => gst::error_msg!(gst::LibraryError::Init, ["{dir}: {err}"]),
            model::Error::Settings(err) => gst::error_msg!(gst::LibraryError::Settings, ["{err}"]),
        })?;
        gst::info!(CAT, imp = self, "loaded {dir} in {:?}", began.elapsed());
        Ok(transcriber)
    }
}
