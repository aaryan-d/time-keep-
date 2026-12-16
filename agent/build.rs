//! Build script: embeds the branded icon (agent/icon.ico) as a Windows icon
//! resource so Explorer / shortcuts / autostart show the Activity Timer mark
//! instead of the generic default app icon.
//!
//! Resource id 101 — src/tray.rs loads the same id at runtime via
//! LoadIconW(MAKEINTRESOURCE(101)). winresource is build-time only; it adds
//! nothing to the runtime dependency graph.

fn main() {
    // Re-embed the icon whenever it changes (build.rs itself is always watched).
    println!("cargo:rerun-if-changed=icon.ico");

    // The agent is Windows-only by design, but guard anyway so a non-Windows
    // build (e.g. cargo check on another host) doesn't fail on the resource step.
    if std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default() != "windows" {
        return;
    }

    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set by cargo");
    let icon = std::path::Path::new(&manifest_dir).join("icon.ico");

    let mut res = winresource::WindowsResource::new();
    res.set_icon_with_id(icon.to_str().expect("icon path is not valid UTF-8"), "101");
    res.compile().expect("failed to embed icon.ico as a Windows icon resource");
}