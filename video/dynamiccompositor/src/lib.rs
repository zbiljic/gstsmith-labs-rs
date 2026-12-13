//! `dynamiccompositor`, a live video canvas whose inputs and layout change
//! while it plays.

use gst::glib;

mod dynamiccompositor;
mod layout;
mod structure;

fn plugin_init(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    dynamiccompositor::register(plugin)
}

gst::plugin_define!(
    dynamiccompositor,
    env!("CARGO_PKG_DESCRIPTION"),
    plugin_init,
    concat!(env!("CARGO_PKG_VERSION"), "-", env!("COMMIT_ID")),
    "Apache-2.0",
    env!("CARGO_PKG_NAME"),
    env!("CARGO_PKG_NAME"),
    env!("CARGO_PKG_REPOSITORY"),
    env!("BUILD_REL_DATE")
);
