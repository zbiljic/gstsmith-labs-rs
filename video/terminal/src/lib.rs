//! Live video of a selected terminal, read through its terminal host.

use gst::glib;

pub mod provider;
pub mod render;
pub mod screen;
mod terminalsrc;
pub mod worker;

pub use terminalsrc::ProviderKind;

fn plugin_init(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    terminalsrc::register(plugin)
}

gst::plugin_define!(
    terminal,
    env!("CARGO_PKG_DESCRIPTION"),
    plugin_init,
    concat!(env!("CARGO_PKG_VERSION"), "-", env!("COMMIT_ID")),
    "Apache-2.0",
    env!("CARGO_PKG_NAME"),
    env!("CARGO_PKG_NAME"),
    env!("CARGO_PKG_REPOSITORY"),
    env!("BUILD_REL_DATE")
);
