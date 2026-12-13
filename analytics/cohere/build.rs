fn main() {
    println!("cargo::rustc-check-cfg=cfg(cohere)");
    gst_plugin_version_helper::info();
}
