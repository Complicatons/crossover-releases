//! Crossover UI — the egui frontend for Crossover (fork of LAN Mouse).
//!
//! Launch experience: `crossover-ui` checks for a running `lan-mouse`
//! daemon, spawns one if needed, connects over the IPC socket and
//! renders live state. A second launch focuses the existing window
//! instead of starting a second daemon-spawning instance.
//!
//! Termination discipline (user policy: quitting must stop the daemon
//! in EVERY scenario): the normal quit paths run
//! [`daemon::shutdown_daemon_and_report`] after the event loop; hard
//! termination from outside is bridged to that same path via
//! [`install_signal_handlers`]. An ordinary window close hides
//! Crossover when the desktop has a working tray.

// Windowless GUI on Windows release builds (the daemon fix in
// src/main.rs only covered the daemon; the UI binary was still a
// console-subsystem exe and opened a console window when launched
// from Explorer). Debug builds keep the console for dev logging.
#![cfg_attr(all(not(debug_assertions), windows), windows_subsystem = "windows")]

mod config_hint;
mod daemon;
mod device_form;
mod dialogs;
mod overview;
mod panel;
mod state;
mod theme;
mod tray;

use std::sync::mpsc::Sender;
use std::time::Duration;

use daemon::UiEvent;
use eframe::egui::{self, ViewportCommand};
use panel::PanelBuffers;
use state::{DaemonLink, UiState};

/// How often the app wakes itself to poll background channels.
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Set by the OS signal handlers when the process is asked to
/// terminate from outside (SIGTERM/SIGINT on Unix, console control
/// events on Windows). The egui loop polls this and routes through the
/// NORMAL quit path (viewport close → `run_native` returns →
/// `shutdown_daemon_and_report`), so a hard kill from outside stops
/// the daemon exactly like an in-app quit. Signal-handler-safe: only
/// an atomic store happens inside the handler.
static HARD_TERMINATION: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Install the external-termination bridge (see [`HARD_TERMINATION`]).
/// Unix: SIGTERM + SIGINT handlers. Windows: a console control handler
/// for console-attached builds.
fn install_signal_handlers() {
    #[cfg(unix)]
    unsafe {
        extern "C" fn on_signal(_sig: libc::c_int) {
            HARD_TERMINATION.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        // SAFETY: the handler only touches an atomic; installing over
        // the default-terminating disposition is the point
        libc::signal(libc::SIGTERM, on_signal as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as libc::sighandler_t);
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
        use windows_sys::core::BOOL;
        unsafe extern "system" fn on_console_event(_event: u32) -> BOOL {
            HARD_TERMINATION.store(true, std::sync::atomic::Ordering::Relaxed);
            // FALSE (0): the default handling also runs, so a real
            // close still terminates; our flag routes the shutdown
            // through the daemon-stopping path first
            0
        }
        // SAFETY: the handler only touches an atomic
        SetConsoleCtrlHandler(Some(on_console_event), 1);
    }
}

fn main() {
    // logging: reuse the daemon's env knob so one variable tunes both
    init_logging();
    // external termination (SIGTERM/SIGINT/console close) routes
    // through the normal quit path so the daemon is stopped there too
    install_signal_handlers();

    // UI SIZING (user calibration, Linux/X11): winit's X11 DPI
    // heuristic reads the panel's PHYSICAL size and reports a scale
    // factor of ~1.333 on the 1600x900 reference laptop (no Xft.dpi is
    // configured), so a 716x600 design window opens as 955x800 —
    // "massive, stretched" per the user. The Windows rendering (the
    // reference target) is 716x600 at scale 1.0. Forcing the winit X11
    // scale factor to 1.0 makes logical == physical on an unscaled
    // desktop: the window opens at the design size AND egui's native
    // pixels_per_point lands on 1.0 (the in-loop pin stays as
    // defense). Wayland (compositor-managed scale) is unaffected.
    #[cfg(target_os = "linux")]
    if std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_some() {
        std::env::set_var("WINIT_X11_SCALE_FACTOR", "1");
    }

    let (events_tx, events_rx) = std::sync::mpsc::channel::<UiEvent>();

    // single instance: a second launch asks the first to focus, then exits
    let instance = match daemon::acquire_single_instance(events_tx.clone()) {
        Ok(instance) => instance,
        Err(e) => {
            log::error!("{e}");
            daemon::show_error_dialog("Crossover", &format!("Crossover failed to start: {e}"));
            std::process::exit(1);
        }
    };
    match instance {
        daemon::Instance::Secondary => return,
        daemon::Instance::PortConflict => {
            // loud, named conflict surfaced by acquire_single_instance;
            // make sure the user sees it, then exit non-zero
            let msg = daemon::port_conflict_message();
            daemon::show_error_dialog("Crossover", &msg);
            std::process::exit(1);
        }
        daemon::Instance::Primary => {}
    }

    // requests: UI -> ipc worker
    let (req_tx, req_rx) = async_channel::unbounded::<lan_mouse_ipc::FrontendRequest>();
    // manual daemon-stop control (panel footer)
    let (stop_tx, stop_rx) = async_channel::unbounded::<()>();

    // window options: dark chrome, compact card size, app icon
    let icon = tray::icon_data();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Crossover")
            .with_inner_size([716.0, 600.0])
            .with_min_inner_size([320.0, 420.0])
            .with_icon(icon),
        // UI SIZING (user calibration): always open at the design
        // size. A persisted window rect from an era with the
        // over-estimated winit X11 scale (955x800) would otherwise
        // restore the oversized geometry forever.
        persist_window: false,
        ..Default::default()
    };

    let app_tx = events_tx.clone();
    let result = eframe::run_native(
        "Crossover",
        options,
        Box::new(move |cc| {
            theme::apply(&cc.egui_ctx);
            // UI SIZING (user calibration, Linux): pin the scale to
            // 1.0 BEFORE the first frame, so the very first layout is
            // the design density (the in-loop pin below keeps it
            // pinned if eframe re-asserts its own estimate).
            #[cfg(target_os = "linux")]
            cc.egui_ctx.set_pixels_per_point(1.0);
            daemon::spawn_ipc_worker(events_tx, req_rx, cc.egui_ctx.clone());
            Ok(Box::new(App {
                state: UiState::default(),
                events: events_rx,
                events_tx: app_tx,
                req_tx,
                stop: stop_rx,
                stop_tx,
                buffers: PanelBuffers::default(),
                stopping: false,
                tray: None,
                tray_tried: false,
                quit_requested: false,
                tray_handles: tray::handles(),
            }))
        }),
    );
    if let Err(e) = result {
        log::error!("crossover-ui exited with error: {e}");
    }

    // stop the daemon on quit regardless of who started it; surface the
    // manual-stop instructions when it cannot be stopped from here
    if let Some(notice) = daemon::shutdown_daemon_and_report() {
        log::error!("{notice}");
        daemon::show_error_dialog("Crossover", &notice);
    }
}

fn init_logging() {
    let env = env_logger::Env::default().filter_or("LAN_MOUSE_LOG_LEVEL", "info");
    let _ = env_logger::try_init_from_env(env);
}

struct App {
    state: UiState,
    events: std::sync::mpsc::Receiver<UiEvent>,
    events_tx: Sender<UiEvent>,
    req_tx: async_channel::Sender<lan_mouse_ipc::FrontendRequest>,
    /// manual daemon-stop control (panel footer)
    stop: async_channel::Receiver<()>,
    stop_tx: async_channel::Sender<()>,
    buffers: PanelBuffers,
    stopping: bool,
    tray: Option<tray::Tray>,
    tray_tried: bool,
    quit_requested: bool,
    tray_handles: tray::TrayHandles,
}

impl App {
    /// Drain background events; runs on every wake-up.
    fn pump_events(&mut self, ctx: &egui::Context) {
        // external hard termination (SIGTERM/SIGINT/console close):
        // route through the NORMAL quit path — the daemon is stopped
        // after the event loop exits, exactly like an in-app quit
        if HARD_TERMINATION.load(std::sync::atomic::Ordering::Relaxed) {
            self.quit_requested = true;
        }
        // The service stop may wait for a platform process command.
        while let Ok(()) = self.stop.try_recv() {
            if !self.stopping && self.state.link != DaemonLink::Stopped {
                let events = self.events_tx.clone();
                match std::thread::Builder::new()
                    .name("crossover-service-stop".into())
                    .spawn(move || {
                        let _ = events.send(UiEvent::StopCompleted(daemon::request_daemon_stop()));
                    }) {
                    Ok(_) => self.stopping = true,
                    Err(error) => {
                        self.state.last_error =
                            Some(format!("Could not stop the local service: {error}"))
                    }
                }
            }
        }
        while let Ok(ev) = self.events.try_recv() {
            match ev {
                UiEvent::Daemon(event) => state::reduce(&mut self.state, event),
                UiEvent::LinkUp => {
                    if self.state.link != DaemonLink::Stopped {
                        self.state.link = DaemonLink::Connected;
                        self.state.last_error = None;
                    }
                }
                UiEvent::LinkDown(reason) => {
                    self.state.active_screen = None;
                    if self.state.link != DaemonLink::Stopped {
                        self.state.link = DaemonLink::Reconnecting;
                        if self.state.last_error.is_none() {
                            self.state.last_error = Some(reason);
                        }
                    }
                }
                UiEvent::StopCompleted(outcome) => {
                    self.stopping = false;
                    if matches!(outcome, daemon::StopOutcome::NeedsElevation) {
                        self.state.last_error = Some(daemon::stop_failed_notice().to_owned());
                    } else {
                        self.state.link = DaemonLink::Stopped;
                        self.state.last_error = None;
                        self.state.active_screen = None;
                    }
                }
                UiEvent::Focus => {
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                }
                UiEvent::Quit => self.quit_requested = true,
            }
        }
        if self.quit_requested {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
    }

    fn hide_on_close(&self, ctx: &egui::Context) {
        if self.quit_requested || !ctx.input(|input| input.viewport().close_requested()) {
            return;
        }
        if let Some(tray) = self.tray.as_ref().filter(|tray| tray.can_hide()) {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            tray.show_hidden_notice();
        }
    }
}

impl eframe::App for App {
    /// Runs even while the window is hidden (as long as a repaint is
    /// scheduled) — keeps event polling and the tray alive.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // try to create the tray once, after the event loop is running
        // (a requirement on Windows and macOS)
        if !self.tray_tried {
            self.tray_tried = true;
            self.tray = tray::create(self.events_tx.clone());
        }
        // pin the scale on Linux: egui/winit over-estimate
        // pixels_per_point on X11 (~1.33 for a scale-1.0 screen), rendering
        // every token oversized. 1.0 = design px. Windows keeps the
        // winit/eframe monitor-DPI handling (1.0 at 100%, 1.5 at 150%).
        // main() also forces WINIT_X11_SCALE_FACTOR=1 so the WINDOW
        // itself opens at the design size; this pin keeps the content
        // density right even if that env override is unavailable.
        #[cfg(target_os = "linux")]
        ctx.set_pixels_per_point(1.0);
        self.pump_events(ctx);
        self.hide_on_close(ctx);
        if self.tray.is_some() {
            tray::poll(&self.tray_handles, &self.events_tx);
        }
        ctx.request_repaint_after(POLL_INTERVAL);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.pump_events(ui.ctx());
        panel::draw(
            &mut self.state,
            ui,
            &self.req_tx,
            &self.stop_tx,
            &mut self.buffers,
            self.stopping,
        );
        if self.buffers.take_quit_request() {
            self.quit_requested = true;
            ui.ctx().send_viewport_cmd(ViewportCommand::Close);
        }
        if self.tray.is_some() {
            tray::poll(&self.tray_handles, &self.events_tx);
        }
        ui.ctx().request_repaint_after(POLL_INTERVAL);
    }
}
