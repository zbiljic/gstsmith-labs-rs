use gst::glib;

mod standbysrc;
pub use standbysrc::{Pattern, Status};

fn plugin_init(plugin: &gst::Plugin) -> Result<(), glib::BoolError> {
    standbysrc::register(plugin)
}

gst::plugin_define!(
    standbysrc,
    env!("CARGO_PKG_DESCRIPTION"),
    plugin_init,
    concat!(env!("CARGO_PKG_VERSION"), "-", env!("COMMIT_ID")),
    "Apache-2.0",
    env!("CARGO_PKG_NAME"),
    env!("CARGO_PKG_NAME"),
    env!("CARGO_PKG_REPOSITORY"),
    env!("BUILD_REL_DATE")
);
