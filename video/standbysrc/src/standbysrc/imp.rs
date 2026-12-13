use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use gst::glib;
use gst_base::prelude::*;
use gst_base::subclass::base_src::CreateSuccess;
use gst_base::subclass::prelude::*;

use super::art::{Artwork, VIEWS};
use super::{Pattern, Status};

const PERIOD: Duration = Duration::from_nanos(1_000_000_000 / 12);

struct State {
    pattern: Pattern,
    art: Option<Arc<Artwork>>,
    status: Status,
    animate: bool,
    flushing: bool,
    view: usize,
    shown: Option<(Pattern, Status)>,
    next: Option<Instant>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            pattern: Pattern::default(),
            art: None,
            status: Status::default(),
            animate: true,
            flushing: false,
            view: 0,
            shown: None,
            next: None,
        }
    }
}

#[derive(Default)]
pub struct StandbySrc {
    state: Mutex<State>,
    wake: Condvar,
}

impl StandbySrc {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn load_artwork(&self, pattern: Pattern) -> Result<(), gst::ErrorMessage> {
        // Inflation can take longer than a frame. Keep properties and unlock responsive.
        let art = Artwork::load(pattern).ok_or_else(|| {
            gst::error_msg!(
                gst::ResourceError::Read,
                ["Invalid standby artwork for {pattern:?}"]
            )
        })?;
        let mut state = self.state();
        if state.pattern == pattern {
            state.art = Some(art);
        }
        Ok(())
    }

    fn next_frame(&self) -> Result<(Arc<Artwork>, Status, usize), gst::FlowError> {
        let mut state = self.state();
        while !state.flushing {
            let scene = (state.pattern, state.status);
            if !state.animate && state.shown == Some(scene) {
                state = self
                    .wake
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            let Some(art) = state.art.clone() else {
                drop(state);
                self.load_artwork(scene.0).map_err(|err| {
                    self.obj().post_error_message(err);
                    gst::FlowError::Error
                })?;
                state = self.state();
                continue;
            };
            if state.animate
                && let Some(delay) = state
                    .next
                    .and_then(|next| next.checked_duration_since(Instant::now()))
            {
                state = self
                    .wake
                    .wait_timeout(state, delay)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
                continue;
            }
            let frame = (art, state.status, state.view);
            state.shown = Some(scene);
            // Keep the cadence across scheduler jitter, but never replay an idle backlog.
            let now = Instant::now();
            let next = state.next.filter(|_| state.animate).unwrap_or(now) + PERIOD;
            state.next = Some(if next > now { next } else { now + PERIOD });
            if state.animate {
                state.view = (state.view + 1) % VIEWS;
            }
            return Ok(frame);
        }
        Err(gst::FlowError::Flushing)
    }
}

#[glib::object_subclass]
impl ObjectSubclass for StandbySrc {
    const NAME: &'static str = "GstStandbySrc";
    type Type = super::StandbySrc;
    type ParentType = gst_base::PushSrc;
}

impl ObjectImpl for StandbySrc {
    fn constructed(&self) {
        self.parent_constructed();
        self.obj().set_live(true);
        self.obj().set_format(gst::Format::Time);
        self.obj().set_do_timestamp(true);
    }

    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecEnum::builder::<Pattern>("pattern")
                    .blurb("Animated scene")
                    .mutable_playing()
                    .build(),
                glib::ParamSpecBoolean::builder("animate")
                    .blurb("Animate the scene, or send one still per change")
                    .default_value(true)
                    .mutable_playing()
                    .build(),
                glib::ParamSpecEnum::builder::<Status>("status")
                    .blurb("Standby message")
                    .mutable_playing()
                    .build(),
            ]
        });
        &PROPERTIES
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        let mut state = self.state();
        let previous = state.pattern;
        match pspec.name() {
            "animate" => state.animate = value.get().unwrap_or(true),
            "pattern" => state.pattern = value.get().unwrap_or_default(),
            "status" => state.status = value.get().unwrap_or_default(),
            _ => return,
        }
        if previous != state.pattern {
            state.art = None;
            state.view = 0;
        }
        self.wake.notify_one();
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        match pspec.name() {
            "animate" => self.state().animate.to_value(),
            "pattern" => self.state().pattern.to_value(),
            "status" => self.state().status.to_value(),
            _ => glib::Value::from_type(pspec.value_type()),
        }
    }
}

impl GstObjectImpl for StandbySrc {}

impl ElementImpl for StandbySrc {
    fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
        static METADATA: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
            gst::subclass::ElementMetadata::new(
                "Standby video source",
                "Source/Video",
                "Live standby video with selectable animated scenes",
                env!("CARGO_PKG_AUTHORS"),
            )
        });
        Some(&METADATA)
    }

    fn pad_templates() -> &'static [gst::PadTemplate] {
        static TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
            let caps = gst::Caps::builder("video/x-raw")
                .field("format", "I420")
                .field("width", 1280)
                .field("height", 720)
                .field("framerate", gst::Fraction::new(12, 1))
                .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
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
        &TEMPLATES
    }
}

impl BaseSrcImpl for StandbySrc {
    fn start(&self) -> Result<(), gst::ErrorMessage> {
        let pattern = self.state().pattern;
        self.load_artwork(pattern)?;
        let mut state = self.state();
        state.shown = None;
        state.next = None;
        state.view = 0;
        state.flushing = false;
        Ok(())
    }

    fn stop(&self) -> Result<(), gst::ErrorMessage> {
        self.state().art = None;
        Ok(())
    }

    fn unlock(&self) -> Result<(), gst::ErrorMessage> {
        self.state().flushing = true;
        self.wake.notify_one();
        Ok(())
    }

    fn unlock_stop(&self) -> Result<(), gst::ErrorMessage> {
        let mut state = self.state();
        state.flushing = false;
        state.shown = None;
        state.next = None;
        Ok(())
    }
}

impl PushSrcImpl for StandbySrc {
    fn create(
        &self,
        _buffer: Option<&mut gst::BufferRef>,
    ) -> Result<CreateSuccess, gst::FlowError> {
        let (art, status, view) = self.next_frame()?;
        let mut buffer =
            gst::Buffer::from_mut_slice(art.render(status, view).ok_or(gst::FlowError::Error)?);
        buffer.make_mut().set_duration(gst::ClockTime::SECOND / 12);
        Ok(CreateSuccess::NewBuffer(buffer))
    }
}
