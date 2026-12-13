//! The request sink pad: a ghost pad carrying one input's identity and
//! placement.

use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use gst::glib;
use gst::prelude::*;
use gst::subclass::prelude::*;

use super::{Availability, CAT};
use crate::layout::{MAX_ID_LEN, Placement};

glib::wrapper! {
    pub struct DynamicCompositorPad(ObjectSubclass<imp::DynamicCompositorPad>)
        @extends gst::GhostPad, gst::ProxyPad, gst::Pad, gst::Object;
}

/// What the application sets on a pad.
#[derive(Clone, Debug)]
pub struct PadSettings {
    pub input_id: Option<String>,
    /// Once linked, the input ID no longer changes.
    pub fixed: bool,
    pub label: Option<String>,
    pub enabled: bool,
    pub priority: i32,
    pub weight: f64,
    pub placement: Placement,
    pub availability: Availability,
}

impl Default for PadSettings {
    fn default() -> Self {
        Self {
            input_id: None,
            fixed: false,
            label: None,
            enabled: true,
            priority: 0,
            weight: 1.0,
            placement: Placement {
                alpha: 1.0,
                ..Placement::default()
            },
            availability: Availability::Waiting,
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl DynamicCompositorPad {
    pub fn settings(&self) -> PadSettings {
        lock(&self.imp().settings).clone()
    }

    /// The input ID: the one set, or else the pad's name.
    pub fn input_id(&self) -> String {
        lock(&self.imp().settings)
            .input_id
            .clone()
            .unwrap_or_else(|| self.name().to_string())
    }

    /// Fix the input ID to `id`, the one checked, for good.
    pub fn fix(&self, id: &str) {
        let mut settings = lock(&self.imp().settings);
        settings.input_id = Some(id.to_owned());
        settings.fixed = true;
    }

    pub fn set_availability(&self, availability: Availability) {
        let changed = {
            let mut settings = lock(&self.imp().settings);
            let changed = settings.availability != availability;
            settings.availability = availability;
            changed
        };
        if changed {
            self.notify("availability");
        }
    }
}

mod imp {
    use super::{
        Availability, CAT, DynamicCompositorPad as Wrapper, LazyLock, MAX_ID_LEN, Mutex,
        PadSettings, glib, lock,
    };
    use gst::prelude::*;
    use gst::subclass::prelude::*;

    #[derive(Default)]
    pub struct DynamicCompositorPad {
        pub(super) settings: Mutex<PadSettings>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for DynamicCompositorPad {
        const NAME: &'static str = "GstDynamicCompositorPad";
        type Type = Wrapper;
        type ParentType = gst::GhostPad;
    }

    impl DynamicCompositorPad {
        /// Tell the element the input changed, with no lock held.
        fn changed(&self) {
            if let Some(element) = self
                .obj()
                .parent()
                .and_then(|parent| parent.downcast::<super::super::DynamicCompositor>().ok())
            {
                element.imp().input_changed();
            }
        }

        fn set_input_id(&self, id: Option<String>) {
            let mut settings = lock(&self.settings);
            if settings.fixed {
                gst::warning!(
                    CAT,
                    imp = self,
                    "input-id is set before the pad is linked; keeping {:?}",
                    settings.input_id
                );
                return;
            }
            match id {
                Some(id) if id.is_empty() || id.len() > MAX_ID_LEN => gst::warning!(
                    CAT,
                    imp = self,
                    "an input ID has 1 to {MAX_ID_LEN} bytes; ignoring {id:?}"
                ),
                id => settings.input_id = id,
            }
        }
    }

    impl ObjectImpl for DynamicCompositorPad {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
                vec![
                    glib::ParamSpecString::builder("input-id")
                        .nick("Input ID")
                        .blurb(
                            "The input this pad carries, stable across reconnects; set it \
                             before linking. Unset, it is the pad's name",
                        )
                        .build(),
                    glib::ParamSpecString::builder("label")
                        .nick("Label")
                        .blurb("Display text for the input")
                        .mutable_playing()
                        .build(),
                    glib::ParamSpecBoolean::builder("enabled")
                        .nick("Enabled")
                        .blurb("Whether the input may be drawn; disabled it still receives frames")
                        .default_value(true)
                        .mutable_playing()
                        .build(),
                    glib::ParamSpecInt::builder("priority")
                        .nick("Priority")
                        .blurb("Presets place inputs of higher priority first, then by input ID")
                        .default_value(0)
                        .mutable_playing()
                        .build(),
                    glib::ParamSpecDouble::builder("weight")
                        .nick("Weight")
                        .blurb("The input's share of a row or column preset")
                        .minimum(0.001)
                        .maximum(1000.0)
                        .default_value(1.0)
                        .mutable_playing()
                        .build(),
                    glib::ParamSpecEnum::builder_with_default(
                        "availability",
                        Availability::Waiting,
                    )
                    .nick("Availability")
                    .blurb("How the input's frames are arriving")
                    .read_only()
                    .build(),
                    glib::ParamSpecInt::builder("xpos")
                        .nick("X position")
                        .blurb("Left edge in the manual layout, in pixels")
                        .default_value(0)
                        .mutable_playing()
                        .build(),
                    glib::ParamSpecInt::builder("ypos")
                        .nick("Y position")
                        .blurb("Top edge in the manual layout, in pixels")
                        .default_value(0)
                        .mutable_playing()
                        .build(),
                    glib::ParamSpecInt::builder("width")
                        .nick("Width")
                        .blurb("Width in the manual layout, in pixels; 0 for the input's own")
                        .minimum(0)
                        .default_value(0)
                        .mutable_playing()
                        .build(),
                    glib::ParamSpecInt::builder("height")
                        .nick("Height")
                        .blurb("Height in the manual layout, in pixels; 0 for the input's own")
                        .minimum(0)
                        .default_value(0)
                        .mutable_playing()
                        .build(),
                    glib::ParamSpecDouble::builder("alpha")
                        .nick("Alpha")
                        .blurb("Opacity in the manual layout")
                        .minimum(0.0)
                        .maximum(1.0)
                        .default_value(1.0)
                        .mutable_playing()
                        .build(),
                    glib::ParamSpecUInt::builder("zorder")
                        .nick("Z order")
                        .blurb("Stacking in the manual layout, higher on top")
                        .default_value(0)
                        .mutable_playing()
                        .build(),
                ]
            });
            PROPERTIES.as_ref()
        }

        fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
            if pspec.name() == "input-id" {
                self.set_input_id(value.get::<Option<String>>().ok().flatten());
                return;
            }
            {
                let mut settings = lock(&self.settings);
                match pspec.name() {
                    "label" => settings.label = value.get().ok().flatten(),
                    "enabled" => settings.enabled = value.get().unwrap_or(true),
                    "priority" => settings.priority = value.get().unwrap_or_default(),
                    "weight" => settings.weight = value.get().unwrap_or(1.0),
                    "xpos" => settings.placement.x = value.get::<i32>().unwrap_or_default().into(),
                    "ypos" => settings.placement.y = value.get::<i32>().unwrap_or_default().into(),
                    "width" => {
                        settings.placement.width = value.get::<i32>().unwrap_or_default().into();
                    }
                    "height" => {
                        settings.placement.height = value.get::<i32>().unwrap_or_default().into();
                    }
                    "alpha" => settings.placement.alpha = value.get().unwrap_or(1.0),
                    "zorder" => settings.placement.zorder = value.get().unwrap_or_default(),
                    other => {
                        gst::error!(CAT, imp = self, "unknown property {other}");
                        return;
                    }
                }
            }
            if pspec.name() != "label" {
                self.changed();
            }
        }

        fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
            let settings = lock(&self.settings);
            match pspec.name() {
                "input-id" => settings
                    .input_id
                    .clone()
                    .unwrap_or_else(|| self.obj().name().to_string())
                    .to_value(),
                "label" => settings.label.to_value(),
                "enabled" => settings.enabled.to_value(),
                "priority" => settings.priority.to_value(),
                "weight" => settings.weight.to_value(),
                "availability" => settings.availability.to_value(),
                "xpos" => i32::try_from(settings.placement.x)
                    .unwrap_or_default()
                    .to_value(),
                "ypos" => i32::try_from(settings.placement.y)
                    .unwrap_or_default()
                    .to_value(),
                "width" => i32::try_from(settings.placement.width)
                    .unwrap_or_default()
                    .to_value(),
                "height" => i32::try_from(settings.placement.height)
                    .unwrap_or_default()
                    .to_value(),
                "alpha" => settings.placement.alpha.to_value(),
                "zorder" => settings.placement.zorder.to_value(),
                other => {
                    gst::error!(CAT, imp = self, "unknown property {other}");
                    glib::Value::from_type(pspec.value_type())
                }
            }
        }
    }

    impl GstObjectImpl for DynamicCompositorPad {}
    impl PadImpl for DynamicCompositorPad {}
    impl ProxyPadImpl for DynamicCompositorPad {}
    impl GhostPadImpl for DynamicCompositorPad {}
}
