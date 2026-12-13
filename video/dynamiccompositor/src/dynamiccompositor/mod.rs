use std::sync::LazyLock;

use gst::glib;
use gst::prelude::*;

mod imp;
mod pad;

pub use crate::layout::{Availability, Policy};
pub use pad::DynamicCompositorPad;

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "dynamiccompositor",
        gst::DebugColorFlags::empty(),
        Some("Live video compositor with changing inputs and layout"),
    )
});

glib::wrapper! {
    pub struct DynamicCompositor(ObjectSubclass<imp::DynamicCompositor>)
        @extends gst::Bin, gst::Element, gst::Object,
        @implements gst::ChildProxy;
}

/// The `layout` property: a preset, or what an applied layout is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, glib::Enum)]
#[enum_type(name = "GstDynamicCompositorLayout")]
pub enum LayoutKind {
    #[default]
    #[enum_value(name = "Rows of equal cells", nick = "grid")]
    Grid,
    #[enum_value(name = "Side by side, widths by weight", nick = "row")]
    Row,
    #[enum_value(name = "Top to bottom, heights by weight", nick = "column")]
    Column,
    #[enum_value(name = "The first input large, the rest beside it", nick = "spotlight")]
    Spotlight,
    #[enum_value(name = "The first input full, the rest inset", nick = "pip")]
    PictureInPicture,
    #[enum_value(name = "Each pad's placement properties", nick = "manual")]
    Manual,
    #[enum_value(name = "Slots applied with apply-layout (read only)", nick = "slots")]
    Slots,
}

pub fn register(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    gst::Element::register(
        Some(plugin),
        "dynamiccompositor",
        gst::Rank::NONE,
        DynamicCompositor::static_type(),
    )
}
