//! `GStreamer` speech to text with `TinyASR` models, which run
//! in the element's process.

use gst::glib;

mod tinyasrtranscriber;

fn plugin_init(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    tinyasrtranscriber::register(plugin)
}

gst::plugin_define!(
    tinyasr,
    env!("CARGO_PKG_DESCRIPTION"),
    plugin_init,
    concat!(env!("CARGO_PKG_VERSION"), "-", env!("COMMIT_ID")),
    "GPL-3.0-or-later",
    env!("CARGO_PKG_NAME"),
    env!("CARGO_PKG_NAME"),
    env!("CARGO_PKG_REPOSITORY"),
    env!("BUILD_REL_DATE")
);
