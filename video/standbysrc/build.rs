use std::{env, path::Path, process::Command};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    gst_plugin_version_helper::info();
    println!("cargo:rerun-if-env-changed=STANDBYSRC_PYTHON");
    println!("cargo:rerun-if-changed=scripts/render.py");
    println!("cargo:rerun-if-changed=scripts/scenes.py");
    for entry in std::fs::read_dir("assets")? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "svg") {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }

    // Homebrew installs the GStreamer bindings for its own Python.
    let python = env::var_os("STANDBYSRC_PYTHON").unwrap_or_else(|| {
        let brew = Path::new("/opt/homebrew/bin/python3");
        if cfg!(target_os = "macos") && brew.is_file() {
            brew.into()
        } else {
            "python3".into()
        }
    });
    let hint = "See video/standbysrc/README.md for build dependencies.";
    let status = Command::new(&python)
        .args(["-B", "scripts/render.py"])
        .arg(env::var("OUT_DIR")?)
        .status()
        .map_err(|err| format!("Cannot run {}: {err}. {hint}", python.display()))?;
    if !status.success() {
        return Err(format!("standbysrc artwork generation failed. {hint}").into());
    }
    Ok(())
}
