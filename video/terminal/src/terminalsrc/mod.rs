use gst::glib;
use gst::prelude::*;

mod imp;

glib::wrapper! {
    pub struct TerminalSrc(ObjectSubclass<imp::TerminalSrc>)
        @extends gst_base::PushSrc, gst_base::BaseSrc, gst::Element, gst::Object;
}

/// Where the terminal comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, glib::Enum)]
#[enum_type(name = "GstTerminalSrcProvider")]
pub enum ProviderKind {
    /// None chosen: starting fails until one is set.
    #[default]
    None,
    /// A scripted replay.
    Fixture,
    /// The Herdr TUI server.
    Herdr,
    /// A Herdr Core server.
    HerdrCore,
    /// A Rex server.
    Rex,
}

pub fn register(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    gst::Element::register(
        Some(plugin),
        "terminalsrc",
        gst::Rank::NONE,
        TerminalSrc::static_type(),
    )
}
