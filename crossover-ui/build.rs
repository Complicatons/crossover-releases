//! Build script: embed the Windows application manifest.
//!
//! The manifest declares the Common-Controls v6 side-by-side
//! dependency (the tray/menu stack resolves `TaskDialogIndirect`
//! from `comctl32` v6), PerMonitorV2 DPI awareness, and
//! `asInvoker` execution level. Without it, the freshly linked exe
//! fails at load time with STATUS_ENTRYPOINT_NOT_FOUND
//! ("procedure entry point TaskDialogIndirect could not be located").
//!
//! Gated to Windows targets; no-op elsewhere.

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest = "assets/app.manifest";
    let icon = "../packaging/windows/crossover.ico";
    println!("cargo:rerun-if-changed={manifest}");
    println!("cargo:rerun-if-changed={icon}");
    let mut res = winresource::WindowsResource::new();
    res.set_manifest_file(manifest).set_icon(icon);
    if let Err(e) = res.compile() {
        panic!("failed to embed Windows application resources: {e}");
    }
}
