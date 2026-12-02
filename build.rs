use shadow_rs::ShadowBuilder;

fn main() {
    // CROSSOVER_COMMIT is consumed via option_env! in src/config.rs
    // (N6 compile-time commit stamping); make a change of the value
    // trigger a rebuild of the root crate.
    println!("cargo:rerun-if-env-changed=CROSSOVER_COMMIT");

    ShadowBuilder::builder()
        .deny_const(Default::default())
        .build()
        .expect("shadow build");

    embed_windows_manifest();

    let unix = cfg!(unix);
    let macos = cfg!(target_os = "macos");

    let layer_shell_capture = cfg!(feature = "layer_shell_capture");
    let libei_capture = cfg!(feature = "libei_capture");
    let x11_capture = cfg!(feature = "x11_capture");
    let x11_clipboard = cfg!(feature = "x11_clipboard");

    let libei_emulation = cfg!(feature = "libei_emulation");
    let x11_emulation = cfg!(feature = "x11_emulation");
    let wlroots_emulation = cfg!(feature = "wlroots_emulation");
    let rdp_emulation = cfg!(feature = "rdp_emulation");

    let layer_shell_capture = unix && !macos && layer_shell_capture;
    let libei_capture = unix && !macos && libei_capture;
    let x11_capture = unix && !macos && x11_capture;

    let libei_emulation = unix && !macos && libei_emulation;
    let rdp_emulation = unix && !macos && rdp_emulation;
    let wlroots_emulation = unix && !macos && wlroots_emulation;
    let x11_emulation = unix && !macos && x11_emulation;

    let x11_clipboard = unix && !macos && x11_clipboard;

    println!("cargo::rustc-check-cfg=cfg(layer_shell_capture)");
    println!("cargo::rustc-check-cfg=cfg(libei_capture)");
    println!("cargo::rustc-check-cfg=cfg(x11_capture)");
    println!("cargo::rustc-check-cfg=cfg(x11_clipboard)");

    println!("cargo::rustc-check-cfg=cfg(libei_emulation)");
    println!("cargo::rustc-check-cfg=cfg(rdp_emulation)");
    println!("cargo::rustc-check-cfg=cfg(wlroots_emulation)");
    println!("cargo::rustc-check-cfg=cfg(x11_emulation)");

    if layer_shell_capture {
        println!("cargo::rustc-cfg=layer_shell_capture");
    }
    if libei_capture {
        println!("cargo::rustc-cfg=libei_capture");
    }
    if x11_capture {
        println!("cargo::rustc-cfg=x11_capture");
    }

    if x11_clipboard {
        println!("cargo::rustc-cfg=x11_clipboard");
    }

    if libei_emulation {
        println!("cargo::rustc-cfg=libei_emulation");
    }
    if rdp_emulation {
        println!("cargo::rustc-cfg=rdp_emulation");
    }
    if wlroots_emulation {
        println!("cargo::rustc-cfg=wlroots_emulation");
    }
    if x11_emulation {
        println!("cargo::rustc-cfg=x11_emulation");
    }
}

/// Embed the Windows application manifest into the daemon binary
/// (upstream ledger item 6): PerMonitorV2 DPI awareness is REQUIRED
/// for the low-level hook coordinates to be physical pixels — a
/// DPI-virtualized process receives scaled hook coordinates that do
/// not match the physical-pixel display rectangles, breaking barrier
/// geometry on scaled/mixed-DPI setups — plus the `asInvoker` run
/// level, pinned explicitly (the daemon is user-privilege by design).
///
/// Gated to Windows targets; no-op elsewhere.
fn embed_windows_manifest() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest = "assets/daemon.manifest";
    let icon = "packaging/windows/crossover.ico";
    println!("cargo:rerun-if-changed={manifest}");
    println!("cargo:rerun-if-changed={icon}");
    let mut res = winresource::WindowsResource::new();
    res.set_manifest_file(manifest).set_icon(icon);
    if let Err(e) = res.compile() {
        panic!("failed to embed Windows daemon resources: {e}");
    }
}
