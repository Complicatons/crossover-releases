//! System tray icon (via `tray-icon`) with graceful fallback.
//!
//! The tray is *best effort*: on GNOME without an AppIndicator
//! extension (or any other desktop where the tray cannot be created)
//! the app stays fully functional as a plain window. Every tray
//! action therefore has an equivalent control inside the window.

use std::sync::OnceLock;
use std::sync::mpsc::Sender;

use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::daemon::UiEvent;

/// Actions the tray can request.
pub const MENU_SHOW: &str = "crossover-ui-show";
pub const MENU_QUIT: &str = "crossover-ui-quit";

/// The owned tray icon. Dropping it removes the icon from the tray.
pub struct Tray {
    #[cfg_attr(not(windows), allow(dead_code))]
    icon: TrayIcon,
    #[cfg(windows)]
    guid: u128,
    _menu: Menu,
}

impl Tray {
    pub fn can_hide(&self) -> bool {
        #[cfg(target_os = "linux")]
        return linux::has_tray_host();
        #[cfg(not(target_os = "linux"))]
        true
    }

    pub fn show_hidden_notice(&self) {
        #[cfg(windows)]
        windows::show_hidden_notice(&self.icon, self.guid);
        #[cfg(target_os = "linux")]
        linux::show_hidden_notice();
    }
}

#[cfg(windows)]
mod windows;
#[cfg(target_os = "linux")]
mod linux;

/// Receiver handles shared with the egui loop.
pub struct TrayHandles {
    pub menu_events: &'static MenuEventReceiver,
    pub show_id: MenuId,
    pub quit_id: MenuId,
}

type MenuEventReceiver = tray_icon::menu::MenuEventReceiver;

static SHOW_ID: OnceLock<MenuId> = OnceLock::new();
static QUIT_ID: OnceLock<MenuId> = OnceLock::new();

/// Try to create the tray icon. Returns `None` (and logs) when the
/// desktop has no usable tray, so the app continues window-only.
///
/// Must be called after the event loop is running (Windows/macOS
/// requirement) — the app creates it on the first egui pass.
pub fn create(events: Sender<UiEvent>) -> Option<Tray> {
    let icon = draw_icon()?;
    let menu = Menu::new();
    let show_item = MenuItem::with_id(MENU_SHOW, "Show Crossover", true, None);
    let quit_item = MenuItem::with_id(MENU_QUIT, "Quit Crossover", true, None);
    if let Err(e) = menu.append(&show_item) {
        log::warn!("tray menu item failed: {e}");
        return None;
    }
    if let Err(e) = menu.append(&quit_item) {
        log::warn!("tray menu item failed: {e}");
        return None;
    }
    let builder = TrayIconBuilder::new()
        .with_menu(Box::new(menu.clone()))
        .with_tooltip("Crossover")
        .with_menu_on_left_click(false)
        .with_icon(icon);
    #[cfg(windows)]
    let (builder, guid) = {
        use std::hash::{DefaultHasher, Hash, Hasher};

        // The shell associates an unsigned application's GUID with its path.
        // Give installed and portable copies separate tray identities.
        let mut path = DefaultHasher::new();
        std::env::current_exe().ok().hash(&mut path);
        let guid = 0x86039282_7932_439e_0000_000000000000 | u128::from(path.finish());
        (builder.with_guid(guid), guid)
    };
    let tray = match builder.build() {
        Ok(tray) => tray,
        Err(e) => {
            log::info!("no system tray available ({e}); running window-only");
            return None;
        }
    };
    let show_id = show_item.id().clone();
    let quit_id = quit_item.id().clone();
    let _ = SHOW_ID.set(show_id);
    let _ = QUIT_ID.set(quit_id);
    // Tray clicks (no menu) also just show the window.
    TrayIconEvent::set_event_handler(Some(move |event| {
        if matches!(
            event,
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
        ) {
            let _ = events.send(UiEvent::Focus);
        }
    }));
    Some(Tray {
        icon: tray,
        #[cfg(windows)]
        guid,
        _menu: menu,
    })
}

/// Handle bundle for the egui loop.
pub fn handles() -> TrayHandles {
    TrayHandles {
        menu_events: MenuEvent::receiver(),
        show_id: SHOW_ID
            .get()
            .cloned()
            .unwrap_or_else(|| MenuId::new(MENU_SHOW)),
        quit_id: QUIT_ID
            .get()
            .cloned()
            .unwrap_or_else(|| MenuId::new(MENU_QUIT)),
    }
}

/// Poll the tray menu for clicks. Call once per frame from egui.
pub fn poll(handles: &TrayHandles, events: &Sender<UiEvent>) {
    while let Ok(ev) = handles.menu_events.try_recv() {
        if ev.id == handles.show_id {
            let _ = events.send(UiEvent::Focus);
        } else if ev.id == handles.quit_id {
            let _ = events.send(UiEvent::Quit);
        }
    }
}

/// Tray icon built from the same artwork as the desktop shortcut.
///
/// Returns `None` if the icon cannot be constructed (never panics);
/// the tray is then skipped and the app stays window-only.
fn draw_icon() -> Option<Icon> {
    let icon = icon_data();
    match Icon::from_rgba(icon.rgba, icon.width, icon.height) {
        Ok(icon) => Some(icon),
        Err(e) => {
            log::warn!("tray icon construction failed: {e}");
            None
        }
    }
}

pub fn icon_data() -> eframe::egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("../assets/crossover.png"))
        .expect("invalid bundled Crossover icon")
}
