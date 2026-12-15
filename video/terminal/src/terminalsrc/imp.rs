use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use gst::glib;
use gst::prelude::*;
use gst_base::prelude::*;
use gst_base::subclass::base_src::CreateSuccess;
use gst_base::subclass::prelude::*;

use super::ProviderKind;
use crate::provider::fixture::Fixture;
use crate::provider::{Descriptor, Provider, ProviderError, Records};
use crate::render::{Canvas, Fonts, Renderer};
use crate::worker::{ConnectionState, Latest, Report, Worker};

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "terminalsrc",
        gst::DebugColorFlags::empty(),
        Some("Live video of a terminal"),
    )
});

const DEFAULT_CAPTURE_RATE: f64 = 5.0;
const DEFAULT_BACKGROUND: u32 = 0xff10_1418;
const DEFAULT_LIST_TIMEOUT_MS: u32 = 2000;
const DEFAULT_DISCONNECT_GRACE_MS: u32 = 1000;
/// A frozen picture never passes for live longer than this.
const MAX_DISCONNECT_GRACE_MS: u32 = 10_000;
/// How long one provider request may take before the connection counts
/// as lost.
#[cfg(unix)]
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_DIMENSION: i32 = 4096;

#[derive(Clone, Debug)]
struct Settings {
    provider: ProviderKind,
    endpoint: String,
    terminal_id: String,
    capture_rate: f64,
    font: String,
    font_size: u32,
    background: u32,
    disconnect_grace_ms: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            provider: ProviderKind::default(),
            endpoint: String::new(),
            terminal_id: String::new(),
            capture_rate: DEFAULT_CAPTURE_RATE,
            font: String::new(),
            font_size: 0,
            background: DEFAULT_BACKGROUND,
            disconnect_grace_ms: DEFAULT_DISCONNECT_GRACE_MS,
        }
    }
}

/// What the cached frame shows: the generation that read the screen and
/// its revision, or the slate.
type FrameKey = Option<(u64, u64)>;

#[derive(Default)]
struct State {
    worker: Option<Worker>,
    renderer: Option<Renderer>,
    info: Option<gst_video::VideoInfo>,
    cached: Option<(FrameKey, gst::Buffer)>,
    /// Where the last frame sent ends, in running time.
    sent_until: Option<gst::ClockTime>,
    /// The pending wait for a frame's time, to cancel on unlock.
    wait: Option<gst::SingleShotClockId>,
    flushing: bool,
    frames: u64,
    redraws: u64,
    skipped: u64,
    font: Option<String>,
}

#[derive(Default)]
pub struct TerminalSrc {
    settings: Mutex<Settings>,
    state: Mutex<State>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn provider(settings: &Settings) -> Result<Arc<dyn Provider>, ProviderError> {
    match settings.provider {
        ProviderKind::None => Err(ProviderError::Config(
            "choose a provider: fixture, herdr, herdr-core or rex".to_owned(),
        )),
        ProviderKind::Herdr => herdr(settings),
        ProviderKind::Fixture => Ok(Arc::new(Fixture::new(
            &settings.endpoint,
            &settings.terminal_id,
        )?)),
        ProviderKind::HerdrCore => herdr_core(settings),
        ProviderKind::Rex => rex(settings),
    }
}

#[cfg(unix)]
fn herdr_core(settings: &Settings) -> Result<Arc<dyn Provider>, ProviderError> {
    Ok(Arc::new(crate::provider::herdr_core::HerdrCore::new(
        &settings.endpoint,
        &settings.terminal_id,
        REQUEST_TIMEOUT,
    )?))
}

#[cfg(not(unix))]
fn herdr_core(_settings: &Settings) -> Result<Arc<dyn Provider>, ProviderError> {
    Err(ProviderError::Config(
        "Herdr Core needs Unix domain sockets".to_owned(),
    ))
}

#[cfg(unix)]
fn rex(settings: &Settings) -> Result<Arc<dyn Provider>, ProviderError> {
    Ok(Arc::new(crate::provider::rex::Rex::new(
        &settings.endpoint,
        &settings.terminal_id,
        REQUEST_TIMEOUT,
    )?))
}

#[cfg(not(unix))]
fn rex(_settings: &Settings) -> Result<Arc<dyn Provider>, ProviderError> {
    Err(ProviderError::Config(
        "Rex needs Unix domain sockets".to_owned(),
    ))
}

#[cfg(unix)]
fn herdr(settings: &Settings) -> Result<Arc<dyn Provider>, ProviderError> {
    Ok(Arc::new(crate::provider::herdr::Herdr::new(
        &settings.endpoint,
        &settings.terminal_id,
        REQUEST_TIMEOUT,
    )?))
}

#[cfg(not(unix))]
fn herdr(_settings: &Settings) -> Result<Arc<dyn Provider>, ProviderError> {
    Err(ProviderError::Config(
        "Herdr needs Unix domain sockets".to_owned(),
    ))
}

fn records_value(records: &Records) -> gst::Array {
    gst::Array::new(records.iter().map(|(id, record)| {
        let mut structure = gst::Structure::builder("record")
            .field("status", record.status.as_str())
            .build();
        if let Some(id) = id {
            structure.set("id", id);
        }
        if let Some(app) = &record.app {
            structure.set("app", app);
        }
        if let Some(progress) = record.progress {
            structure.set("progress", u32::from(progress));
        }
        if let Some(kind) = record.kind {
            structure.set("kind", kind.as_str());
        }
        structure.to_send_value()
    }))
}

fn descriptor_value(descriptor: &Descriptor) -> glib::SendValue {
    let mut structure = gst::Structure::builder("terminal")
        .field("id", &descriptor.id)
        .field("columns", u32::from(descriptor.columns))
        .field("rows", u32::from(descriptor.rows))
        .build();
    if let Some(label) = &descriptor.label {
        structure.set("label", label);
    }
    if let Some(app) = &descriptor.app {
        structure.set("app", app);
    }
    if let Some(status) = descriptor.status {
        structure.set("status", status.as_str());
    }
    structure.to_send_value()
}

/// The start of frame `index` at `rate` frames per second.
fn frame_time(index: u64, rate: gst::Fraction) -> gst::ClockTime {
    let numerator = u128::from(rate.numer().unsigned_abs().max(1));
    let denominator = u128::from(rate.denom().unsigned_abs().max(1));
    let nanos =
        u128::from(index) * u128::from(gst::ClockTime::SECOND.nseconds()) * denominator / numerator;
    gst::ClockTime::from_nseconds(u64::try_from(nanos).unwrap_or(u64::MAX))
}

/// The first frame starting at or after `time`.
fn frame_from(time: gst::ClockTime, rate: gst::Fraction) -> u64 {
    let numerator = u128::from(rate.numer().unsigned_abs().max(1));
    let denominator = u128::from(rate.denom().unsigned_abs().max(1));
    let index = (u128::from(time.nseconds()) * numerator)
        .div_ceil(u128::from(gst::ClockTime::SECOND.nseconds()) * denominator);
    u64::try_from(index).unwrap_or(u64::MAX)
}

/// The frame under way at `time`.
fn frame_at(time: gst::ClockTime, rate: gst::Fraction) -> u64 {
    let numerator = u128::from(rate.numer().unsigned_abs().max(1));
    let denominator = u128::from(rate.denom().unsigned_abs().max(1));
    let index = u128::from(time.nseconds()) * numerator
        / (u128::from(gst::ClockTime::SECOND.nseconds()) * denominator);
    u64::try_from(index).unwrap_or(u64::MAX)
}

impl TerminalSrc {
    fn report(element: &super::TerminalSrc, report: Report) {
        let structure = match report {
            Report::Connection {
                generation,
                state,
                reason,
                hold,
            } => {
                gst::info!(
                    CAT,
                    obj = element,
                    "generation {generation}: {}",
                    state.as_str()
                );
                let mut structure = gst::Structure::builder("terminal-connection")
                    .field("generation", generation)
                    .field("state", state.as_str())
                    .build();
                if let Some(reason) = reason {
                    structure.set("reason", reason);
                }
                if let Some(hold) = hold {
                    structure.set(
                        "hold-ms",
                        u64::try_from(hold.as_millis()).unwrap_or(u64::MAX),
                    );
                }
                structure
            }
            Report::Hold {
                generation,
                outcome,
            } => {
                gst::info!(
                    CAT,
                    obj = element,
                    "hold of generation {generation}: {}",
                    outcome.as_str()
                );
                gst::Structure::builder("terminal-hold")
                    .field("generation", generation)
                    .field("outcome", outcome.as_str())
                    .build()
            }
            Report::Status {
                generation,
                revision,
                records,
            } => gst::Structure::builder("terminal-status")
                .field("generation", generation)
                .field("revision", revision)
                .field("records", records_value(&records))
                .build(),
            Report::Fatal(message) => {
                gst::element_error!(element, gst::ResourceError::Settings, ["{message}"]);
                return;
            }
        };
        let message = gst::message::Element::builder(structure)
            .src(element)
            .build();
        if element.post_message(message).is_err() {
            gst::debug!(CAT, obj = element, "no bus to report to");
        }
    }

    fn list_terminals(&self, timeout_ms: u32) -> gst::Structure {
        let settings = lock(&self.settings).clone();
        let timeout = Duration::from_millis(u64::from(if timeout_ms == 0 {
            DEFAULT_LIST_TIMEOUT_MS
        } else {
            timeout_ms
        }));
        let listed = provider(&settings).and_then(|provider| provider.list(timeout));
        let mut structure = gst::Structure::new_empty("terminals");
        match listed {
            Ok(terminals) => {
                structure.set(
                    "terminals",
                    gst::Array::new(terminals.iter().map(descriptor_value)),
                );
            }
            Err(error) => structure.set("error", error.to_string()),
        }
        structure
    }

    fn stats(&self) -> gst::Structure {
        let state = lock(&self.state);
        let latest = state.worker.as_ref().map(|worker| {
            let shared = worker.shared();
            (
                shared.latest(),
                shared.captures(),
                shared.holds(),
                shared.hold_expiries(),
            )
        });
        let (latest, captures, holds, hold_expiries) =
            latest.unwrap_or((Latest::default(), 0, 0, 0));
        let mut structure = gst::Structure::builder("terminalsrc-stats")
            .field("captures", captures)
            .field("revisions", latest.revision)
            .field("redraws", state.redraws)
            .field("frames", state.frames)
            .field("skipped", state.skipped)
            .field("holds", holds)
            .field("hold-expiries", hold_expiries)
            .field("generation", latest.generation)
            .field(
                "state",
                latest.state.map_or("stopped", ConnectionState::as_str),
            )
            .build();
        if let Some(font) = &state.font {
            structure.set("font", font);
        }
        structure
    }

    /// The next frame index, the frame under way now but never before the
    /// end of the last frame sent at whatever rate it had, and how many
    /// frames that skips. Nothing is committed until the frame is sent.
    fn timing(&self, state: &State, rate: gst::Fraction) -> (u64, u64) {
        let element = self.obj();
        let now = element
            .clock()
            .zip(element.base_time())
            .map(|(clock, base)| clock.time().saturating_sub(base));
        let next = state.sent_until.map_or(0, |until| frame_from(until, rate));
        let index = now.map_or(next, |now| frame_at(now, rate).max(next));
        let skipped = if state.sent_until.is_some() {
            index - next
        } else {
            0
        };
        (index, skipped)
    }

    /// Wait for running time `time` on the pipeline clock; Flushing when
    /// unlocked first.
    fn wait_until(&self, time: gst::ClockTime) -> Result<(), gst::FlowError> {
        let element = self.obj();
        let Some((clock, base)) = element.clock().zip(element.base_time()) else {
            return Ok(());
        };
        let id = clock.new_single_shot_id(base + time);
        {
            let mut state = lock(&self.state);
            if state.flushing {
                return Err(gst::FlowError::Flushing);
            }
            state.wait = Some(id.clone());
        }
        let (waited, _jitter) = id.wait();
        let mut state = lock(&self.state);
        state.wait = None;
        if state.flushing || waited == Err(gst::ClockError::Unscheduled) {
            return Err(gst::FlowError::Flushing);
        }
        Ok(())
    }
}

#[glib::object_subclass]
impl ObjectSubclass for TerminalSrc {
    const NAME: &'static str = "GstTerminalSrc";
    type Type = super::TerminalSrc;
    type ParentType = gst_base::PushSrc;
}

impl ObjectImpl for TerminalSrc {
    fn constructed(&self) {
        self.parent_constructed();
        let element = self.obj();
        element.set_live(true);
        element.set_format(gst::Format::Time);
    }

    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecEnum::builder::<ProviderKind>("provider")
                    .nick("Provider")
                    .blurb("The terminal host")
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("endpoint")
                    .nick("Endpoint")
                    .blurb(
                        "Herdr: empty or \"default\" for this session's socket, or an \
                         absolute socket path. Herdr Core: empty or \"default\" for HC_SOCKET \
                         or the socket of HC_SESSION, or an absolute socket path. Rex: empty or \
                         \"default\" for REX_SERVER or \
                         the user's server, an absolute socket path or a unix:// URL. \
                         Fixture: a built-in script (demo, idle, flaky) or an absolute \
                         path to a script",
                    )
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("terminal-id")
                    .nick("Terminal ID")
                    .blurb(
                        "The opaque ID of the terminal to show, such as a Herdr pane ID, a \
                         Herdr Core terminal (t7 or a name) or a Rex block ID",
                    )
                    .mutable_ready()
                    .build(),
                glib::ParamSpecDouble::builder("capture-rate")
                    .nick("Capture rate")
                    .blurb("Most reads of the terminal per second")
                    .minimum(0.1)
                    .maximum(30.0)
                    .default_value(DEFAULT_CAPTURE_RATE)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecString::builder("font")
                    .nick("Font")
                    .blurb(
                        "Monospace font file, with #N for a face of a collection; empty \
                         finds a system font",
                    )
                    .mutable_ready()
                    .build(),
                glib::ParamSpecUInt::builder("font-size")
                    .nick("Font size")
                    .blurb("Largest line height in pixels; 0 fits the terminal to the frame")
                    .maximum(512)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecUInt::builder("background")
                    .nick("Background")
                    .blurb(
                        "Colour of the padding, the default background and the slate, \
                         as big-endian ARGB (0xAARRGGBB); alpha is ignored",
                    )
                    .default_value(DEFAULT_BACKGROUND)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecUInt::builder("disconnect-grace-ms")
                    .nick("Disconnect grace")
                    .blurb(
                        "How long the last screen stays shown after the connection to the \
                         host is lost, in milliseconds; 0 shows the slate at once",
                    )
                    .maximum(MAX_DISCONNECT_GRACE_MS)
                    .default_value(DEFAULT_DISCONNECT_GRACE_MS)
                    .mutable_ready()
                    .build(),
                glib::ParamSpecBoxed::builder::<gst::Structure>("stats")
                    .nick("Statistics")
                    .blurb(
                        "Reads (captures), screen changes (revisions), renders (redraws), \
                         frames sent, frames skipped, holds begun and holds that ended in \
                         the slate (hold-expiries), connection generation and state, and \
                         the font in use",
                    )
                    .read_only()
                    .build(),
            ]
        });
        PROPERTIES.as_ref()
    }

    fn signals() -> &'static [glib::subclass::Signal] {
        static SIGNALS: LazyLock<Vec<glib::subclass::Signal>> = LazyLock::new(|| {
            vec![
                glib::subclass::Signal::builder("list-terminals")
                    .param_types([u32::static_type()])
                    .return_type::<gst::Structure>()
                    .action()
                    .class_handler(|args| {
                        let element = args.first()?.get::<super::TerminalSrc>().ok()?;
                        let timeout = args.get(1).and_then(|value| value.get::<u32>().ok());
                        Some(
                            element
                                .imp()
                                .list_terminals(timeout.unwrap_or(0))
                                .to_value(),
                        )
                    })
                    .build(),
            ]
        });
        SIGNALS.as_ref()
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        let mut settings = lock(&self.settings);
        match pspec.name() {
            "provider" => settings.provider = value.get().unwrap_or_default(),
            "endpoint" => {
                settings.endpoint = value
                    .get::<Option<String>>()
                    .ok()
                    .flatten()
                    .unwrap_or_default();
            }
            "terminal-id" => {
                settings.terminal_id = value
                    .get::<Option<String>>()
                    .ok()
                    .flatten()
                    .unwrap_or_default();
            }
            "capture-rate" => settings.capture_rate = value.get().unwrap_or(DEFAULT_CAPTURE_RATE),
            "font" => {
                settings.font = value
                    .get::<Option<String>>()
                    .ok()
                    .flatten()
                    .unwrap_or_default();
            }
            "font-size" => settings.font_size = value.get().unwrap_or(0),
            "background" => settings.background = value.get().unwrap_or(DEFAULT_BACKGROUND),
            "disconnect-grace-ms" => {
                settings.disconnect_grace_ms = value.get().unwrap_or(DEFAULT_DISCONNECT_GRACE_MS);
            }
            _ => {}
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        let settings = lock(&self.settings);
        match pspec.name() {
            "provider" => settings.provider.to_value(),
            "endpoint" => settings.endpoint.to_value(),
            "terminal-id" => settings.terminal_id.to_value(),
            "capture-rate" => settings.capture_rate.to_value(),
            "font" => settings.font.to_value(),
            "font-size" => settings.font_size.to_value(),
            "background" => settings.background.to_value(),
            "disconnect-grace-ms" => settings.disconnect_grace_ms.to_value(),
            "stats" => {
                drop(settings);
                self.stats().to_value()
            }
            _ => glib::Value::from_type(pspec.value_type()),
        }
    }
}

impl GstObjectImpl for TerminalSrc {}

impl ElementImpl for TerminalSrc {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Terminal video source",
                "Source/Video",
                "Live, read-only video of a selected terminal",
                env!("CARGO_PKG_AUTHORS"),
            )
        });
        Some(&METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let caps = gst_video::VideoCapsBuilder::new()
                .format(gst_video::VideoFormat::Bgra)
                .width_range(16..=MAX_DIMENSION)
                .height_range(16..=MAX_DIMENSION)
                .framerate_range(gst::Fraction::new(1, 1)..=gst::Fraction::new(60, 1))
                .pixel_aspect_ratio(gst::Fraction::new(1, 1))
                .build();
            gst::PadTemplate::new(
                "src",
                gst::PadDirection::Src,
                gst::PadPresence::Always,
                &caps,
            )
            .into_iter()
            .collect()
        });
        TEMPLATES.as_ref()
    }
}

impl BaseSrcImpl for TerminalSrc {
    fn start(&self) -> Result<(), gst::ErrorMessage> {
        let settings = lock(&self.settings).clone();
        let config = |message: String| gst::error_msg!(gst::ResourceError::Settings, ["{message}"]);
        let fonts = Fonts::load(Some(settings.font.as_str())).map_err(config)?;
        let font = fonts.as_ref().map(|fonts| fonts.name().to_owned());
        match &font {
            Some(font) => gst::info!(CAT, imp = self, "font {font}"),
            None => gst::warning!(CAT, imp = self, "no monospace font found: drawing boxes"),
        }
        if matches!(
            settings.provider,
            ProviderKind::Herdr | ProviderKind::HerdrCore | ProviderKind::Rex
        ) && settings.terminal_id.is_empty()
        {
            return Err(config("select a terminal with terminal-id".to_owned()));
        }
        let provider = provider(&settings).map_err(|error| config(error.to_string()))?;
        let interval = Duration::from_secs_f64(1.0 / settings.capture_rate.clamp(0.1, 30.0));
        let weak = self.obj().downgrade();
        let grace = Duration::from_millis(u64::from(
            settings.disconnect_grace_ms.min(MAX_DISCONNECT_GRACE_MS),
        ));
        let worker = Worker::spawn(
            provider,
            interval,
            grace,
            Box::new(move |report| {
                if let Some(element) = weak.upgrade() {
                    Self::report(&element, report);
                }
            }),
        )
        .map_err(|err| {
            gst::error_msg!(
                gst::CoreError::Failed,
                ["cannot start the capture thread: {err}"]
            )
        })?;
        let [red, green, blue] = [16, 8, 0]
            .map(|shift| u8::try_from((settings.background >> shift) & 0xff).unwrap_or(u8::MAX));
        let size = f32::from(u16::try_from(settings.font_size).unwrap_or(u16::MAX));
        *lock(&self.state) = State {
            worker: Some(worker),
            renderer: Some(Renderer::new(fonts, size, [red, green, blue])),
            font,
            ..State::default()
        };
        Ok(())
    }

    fn stop(&self) -> Result<(), gst::ErrorMessage> {
        let worker = lock(&self.state).worker.take();
        if let Some(mut worker) = worker {
            worker.stop();
        }
        let mut state = lock(&self.state);
        state.renderer = None;
        state.cached = None;
        state.info = None;
        Ok(())
    }

    fn is_seekable(&self) -> bool {
        false
    }

    fn unlock(&self) -> Result<(), gst::ErrorMessage> {
        let mut state = lock(&self.state);
        state.flushing = true;
        if let Some(wait) = &state.wait {
            wait.unschedule();
        }
        Ok(())
    }

    fn unlock_stop(&self) -> Result<(), gst::ErrorMessage> {
        lock(&self.state).flushing = false;
        Ok(())
    }

    fn fixate(&self, mut caps: gst::Caps) -> gst::Caps {
        caps.truncate();
        if let Some(structure) = caps.make_mut().structure_mut(0) {
            structure.fixate_field_nearest_int("width", 1280);
            structure.fixate_field_nearest_int("height", 720);
            structure.fixate_field_nearest_fraction("framerate", gst::Fraction::new(15, 1));
        }
        self.parent_fixate(caps)
    }

    fn set_caps(&self, caps: &gst::Caps) -> Result<(), gst::LoggableError> {
        let info = gst_video::VideoInfo::from_caps(caps)
            .map_err(|_unparsed| gst::loggable_error!(CAT, "invalid caps {caps}"))?;
        if info.format() != gst_video::VideoFormat::Bgra || info.fps().numer() <= 0 {
            return Err(gst::loggable_error!(CAT, "unsupported caps {caps}"));
        }
        let mut state = lock(&self.state);
        state.info = Some(info);
        state.cached = None;
        drop(state);
        if self
            .obj()
            .post_message(gst::message::Latency::builder().src(&*self.obj()).build())
            .is_err()
        {
            gst::debug!(CAT, imp = self, "no bus for the latency change");
        }
        Ok(())
    }

    fn query(&self, query: &mut gst::QueryRef) -> bool {
        if let gst::QueryViewMut::Latency(query) = query.view_mut() {
            let rate = lock(&self.state)
                .info
                .as_ref()
                .map(gst_video::VideoInfo::fps);
            if let Some(rate) = rate {
                let frame = frame_time(1, rate);
                query.set(true, frame, Some(frame));
                return true;
            }
            return false;
        }
        BaseSrcImplExt::parent_query(self, query)
    }
}

impl PushSrcImpl for TerminalSrc {
    fn create(
        &self,
        _buffer: Option<&mut gst::BufferRef>,
    ) -> Result<CreateSuccess, gst::FlowError> {
        let (info, index, skipped) = {
            let state = lock(&self.state);
            let info = state.info.clone().ok_or(gst::FlowError::NotNegotiated)?;
            let (index, skipped) = self.timing(&state, info.fps());
            (info, index, skipped)
        };
        let rate = info.fps();
        let pts = frame_time(index, rate);
        // Wait first, then take the newest screen: an end announced while
        // waiting is never followed by the old screen, nor is a hold that
        // ran out.
        self.wait_until(pts)?;
        let mut guard = lock(&self.state);
        let state = &mut *guard;
        let shared = state
            .worker
            .as_ref()
            .map(|worker| Arc::clone(worker.shared()))
            .ok_or(gst::FlowError::Flushing)?;
        let mut latest = shared.latest();
        let frame = loop {
            let screen = latest.shown(Instant::now()).cloned();
            let key: FrameKey = screen
                .as_ref()
                .map(|_| (latest.screen_generation, latest.revision));
            let cached = state
                .cached
                .as_ref()
                .filter(|(cached, _)| *cached == key)
                .map(|(_, buffer)| buffer.clone());
            let frame = if let Some(frame) = cached {
                frame
            } else {
                let renderer = state.renderer.as_mut().ok_or(gst::FlowError::Flushing)?;
                let mut data = vec![0_u8; info.size()];
                let stride = info
                    .stride()
                    .first()
                    .and_then(|stride| usize::try_from(*stride).ok())
                    .ok_or(gst::FlowError::NotNegotiated)?;
                let mut canvas = Canvas {
                    data: &mut data,
                    width: info.width(),
                    height: info.height(),
                    stride,
                };
                match &screen {
                    Some(screen) => renderer.render(screen, &mut canvas),
                    None => renderer.slate(&mut canvas),
                }
                state.redraws += 1;
                let frame = gst::Buffer::from_mut_slice(data);
                state.cached = Some((key, frame.clone()));
                frame
            };
            // An end or a run-out hold while rendering voids the screen just
            // drawn, even when a new generation is already back; a hold
            // across a reconnect does not.
            let now = shared.latest();
            if key.is_none()
                || (now.shown(Instant::now()).is_some()
                    && now.screen_generation == latest.screen_generation)
            {
                break frame;
            }
            latest = now;
        };
        state.sent_until = Some(frame_time(index + 1, rate));
        state.skipped += skipped;
        state.frames += 1;
        drop(guard);
        // A new buffer sharing the frame's memory, with its own timing.
        let mut buffer = frame.copy();
        {
            let buffer = buffer.make_mut();
            buffer.set_pts(pts);
            buffer.set_duration(frame_time(index + 1, rate).saturating_sub(pts));
            buffer.set_offset(index);
            buffer.set_offset_end(index + 1);
        }
        Ok(CreateSuccess::NewBuffer(buffer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_boundaries_are_rational() {
        let rate = gst::Fraction::new(30_000, 1001);
        assert_eq!(frame_time(0, rate), gst::ClockTime::ZERO);
        assert_eq!(frame_time(30_000, rate), gst::ClockTime::from_seconds(1001));
        let fifteen = gst::Fraction::new(15, 1);
        assert_eq!(frame_at(gst::ClockTime::from_mseconds(999), fifteen), 14);
        assert_eq!(frame_at(gst::ClockTime::from_seconds(1), fifteen), 15);
        assert_eq!(frame_from(gst::ClockTime::from_seconds(1), fifteen), 15);
        assert_eq!(frame_from(gst::ClockTime::from_mseconds(1001), fifteen), 16);
        // The end of frame 15 at 15 fps is frame 3 at 2 fps.
        let two = gst::Fraction::new(2, 1);
        assert_eq!(frame_from(frame_time(16, fifteen), two), 3);
    }
}
