//! `GStreamer` speech to text with Cohere Transcribe 2.0 models, which run
//! in the element's process.

use gst::glib;

mod coheretranscriber;

fn plugin_init(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    coheretranscriber::register(plugin)
}

gst::plugin_define!(
    cohere,
    env!("CARGO_PKG_DESCRIPTION"),
    plugin_init,
    concat!(env!("CARGO_PKG_VERSION"), "-", env!("COMMIT_ID")),
    "Apache-2.0",
    env!("CARGO_PKG_NAME"),
    env!("CARGO_PKG_NAME"),
    env!("CARGO_PKG_REPOSITORY"),
    env!("BUILD_REL_DATE")
);
