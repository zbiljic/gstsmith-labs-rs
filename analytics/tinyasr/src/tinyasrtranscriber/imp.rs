use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;
use transcription::{Config, Runner, Transcriber};

use super::model::{Deferred, Request, TinyAsr};
use super::packs::{self, Control, REVISION, Store};

#[cfg(test)]
mod tests;

pub(super) static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "tinyasrtranscriber",
        gst::DebugColorFlags::empty(),
        Some("TinyASR transcription"),
    )
});

/// The largest window part a property can ask for.
const MAX_WINDOW_MS: u32 = 30_000;
/// Threads by default, at most: more gain little on windows this short.
const AUTO_THREADS: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Settings {
    model_dir: Option<String>,
    download: bool,
    language: Option<String>,
    allowed_languages: Option<String>,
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
            model_dir: None,
            download: true,
            language: None,
            allowed_languages: None,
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
            mode: transcription::Mode::Windows,
            chunk_duration: self.chunk_duration,
            context_duration: self.context_duration,
            holdback: self.holdback,
            agreement: self.agreement,
            max_word_rate: self.max_word_rate,
            latency: self.latency,
            ..Config::default()
        }
    }

    /// The language asked for; `None` detects it.
    fn choice(&self) -> Result<Option<packs::Choice>, String> {
        self.language
            .as_deref()
            .filter(|tag| !tag.trim().is_empty())
            .map(packs::resolve)
            .transpose()
    }

    fn model_dir(&self) -> PathBuf {
        self.model_dir.as_ref().map_or_else(
            || {
                glib::user_cache_dir()
                    .join("gstsmith/tinyasr")
                    .join(REVISION)
            },
            PathBuf::from,
        )
    }

    fn threads(&self) -> usize {
        match usize::try_from(self.threads) {
            Ok(threads) if threads > 0 => threads,
            _ => std::thread::available_parallelism()
                .map_or(1, usize::from)
                .min(AUTO_THREADS),
        }
    }
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
pub(super) type Fixture = Arc<dyn Fn() -> Box<dyn Transcriber> + Send + Sync>;

pub struct TinyAsrTranscriber {
    settings: Mutex<Settings>,
    runner: Runner,
    /// The language the transcriber reads before each window.
    request: Request,
    control: Arc<Control>,
    #[cfg(test)]
    pub(super) fixture: Mutex<Option<Fixture>>,
}

#[glib::object_subclass]
impl ObjectSubclass for TinyAsrTranscriber {
    const NAME: &'static str = "GstTinyAsrTranscriber";
    type Type = super::TinyAsrTranscriber;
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
                    Self::catch_panic_pad_function(parent, || false, |imp| imp.sink_event(event))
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
            runner: Runner::new(*CAT, "tinyasrtranscriber", sinkpad, srcpad),
            request: Request::default(),
            control: Arc::default(),
            #[cfg(test)]
            fixture: Mutex::new(None),
        }
    }
}

impl ObjectImpl for TinyAsrTranscriber {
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
                    .blurb("Directory of unpacked TinyASR files, where missing ones are downloaded to; unset is gstsmith/tinyasr in the user's cache directory")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecBoolean::builder("download")
                    .nick("Download")
                    .blurb("Download model files that are missing; otherwise they are an error")
                    .default_value(defaults.download)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("language")
                    .nick("Language")
                    .blurb("Spoken language as a tag, such as en, de-AT or zh-Hant; empty detects it among allowed-languages. A change while playing applies from the next window")
                    .mutable_playing()
                    .build(),
                glib::ParamSpecString::builder("language-code")
                    .nick("Language code")
                    .blurb("Same as language, under the name transcriberbin sets")
                    .mutable_playing()
                    .build(),
                glib::ParamSpecString::builder("allowed-languages")
                    .nick("Allowed languages")
                    .blurb("Comma-separated languages to detect among when language is empty, such as en,de; empty is every language")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecUInt::builder("threads")
                    .nick("Threads")
                    .blurb("Inference threads; 0 is up to 4")
                    .maximum(64)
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
            "language" | "language-code" => {
                let before = std::mem::replace(&mut settings.language, text());
                match settings.choice() {
                    Ok(choice) => *lock(&self.request) = choice,
                    Err(err) => {
                        gst::warning!(CAT, imp = self, "{err}");
                        // A bad tag fails the start; once started, the
                        // language stays as it was.
                        if self.obj().current_state() >= gst::State::Paused {
                            settings.language = before;
                        }
                    }
                }
            }
            "allowed-languages" => settings.allowed_languages = text(),
            "download" => settings.download = value.get().unwrap_or(settings.download),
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
            "allowed-languages" => settings.allowed_languages.to_value(),
            "download" => settings.download.to_value(),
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

impl GstObjectImpl for TinyAsrTranscriber {}

impl ElementImpl for TinyAsrTranscriber {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Transcriber",
                "Text/Audio/Filter",
                "Speech to text filter, using TinyASR",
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
        if transition == gst::StateChange::PausedToReady {
            // Stopping the pads waits for the streaming thread, which can be
            // waiting for a download.
            self.control.stopping.store(true, Ordering::SeqCst);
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

impl TinyAsrTranscriber {
    fn sink_event(&self, event: gst::Event) -> bool {
        let control = &self.control;
        match event.view() {
            // The streaming thread can be in a download or a long recording,
            // and FLUSH_STOP waits for it.
            gst::EventView::FlushStart(_) => control.flushing.store(true, Ordering::SeqCst),
            gst::EventView::FlushStop(_) => {
                control.flushing.store(false, Ordering::SeqCst);
                control.restarted.store(true, Ordering::SeqCst);
            }
            gst::EventView::StreamStart(_) | gst::EventView::Segment(_) => {
                control.restarted.store(true, Ordering::SeqCst);
            }
            _ => (),
        }
        self.runner.sink_event(self.obj().upcast_ref(), event)
    }

    fn start(&self) -> Result<(), gst::ErrorMessage> {
        let settings = lock(&self.settings).clone();
        let config = settings.config();
        config
            .check()
            .map_err(|err| gst::error_msg!(gst::LibraryError::Settings, ["{err}"]))?;
        let bad = |err: String| gst::error_msg!(gst::LibraryError::Settings, ["{err}"]);
        let choice = settings.choice().map_err(bad)?;
        let allowed = packs::resolve_list(settings.allowed_languages.as_deref().unwrap_or(""))
            .map_err(bad)?;
        *lock(&self.request) = choice;
        self.control.stopping.store(false, Ordering::SeqCst);
        self.control.flushing.store(false, Ordering::SeqCst);
        let transcriber = self.load(&settings, allowed)?;
        self.runner.start(config, transcriber);
        Ok(())
    }

    fn load(
        &self,
        settings: &Settings,
        allowed: Vec<packs::Choice>,
    ) -> Result<Box<dyn Transcriber>, gst::ErrorMessage> {
        #[cfg(test)]
        if let Some(fixture) = lock(&self.fixture).as_ref() {
            return Ok(fixture());
        }
        let store = Store {
            dir: settings.model_dir(),
            download: settings.download,
            control: Arc::clone(&self.control),
        };
        let asked = *lock(&self.request);
        if store.download && !TinyAsr::is_on_disk(&store, asked, &allowed) {
            // Not here: nothing could stop the element before the end of the
            // download.
            return Ok(Box::new(Deferred {
                store,
                threads: settings.threads(),
                request: Arc::clone(&self.request),
                allowed,
                committed_ms: 0,
                loaded: None,
            }));
        }
        TinyAsr::new(
            store,
            settings.threads(),
            // Not read again: it can have changed to one that is missing.
            asked,
            Arc::clone(&self.request),
            allowed,
        )
        .map(|transcriber| Box::new(transcriber) as Box<dyn Transcriber>)
        .map_err(|err| gst::error_msg!(gst::LibraryError::Init, ["{err}"]))
    }
}
