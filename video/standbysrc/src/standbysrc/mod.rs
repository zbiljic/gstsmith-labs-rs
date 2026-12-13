use gst::glib;
use gst::prelude::*;

mod art;
mod imp;

glib::wrapper! {
    pub struct StandbySrc(ObjectSubclass<imp::StandbySrc>)
        @extends gst_base::PushSrc, gst_base::BaseSrc, gst::Element, gst::Object;
}

/// Animated standby scene.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, glib::Enum)]
#[enum_type(name = "GstStandbySrcPattern")]
pub enum Pattern {
    #[default]
    Globe,
    Sunset,
    Aurora,
    Prism,
    Singularity,
}

/// The status message, in the order stored by scripts/render.py.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, glib::Enum)]
#[enum_type(name = "GstStandbySrcStatus")]
pub enum Status {
    #[default]
    Connecting,
    Reconnecting,
    #[enum_value(name = "Signal lost", nick = "signal-lost")]
    SignalLost,
}

pub fn register(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    gst::Element::register(
        Some(plugin),
        "standbysrc",
        gst::Rank::NONE,
        StandbySrc::static_type(),
    )
}
