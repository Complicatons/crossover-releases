use std::collections::HashMap;
use std::time::Duration;

use zbus::blocking::{Connection, Proxy, connection};
use zbus::zvariant::Value;

const NOTICE_TIMEOUT: Duration = Duration::from_secs(4);
const DBUS_TIMEOUT: Duration = Duration::from_millis(500);

fn session() -> zbus::Result<Connection> {
    connection::Builder::session()?
        .method_timeout(DBUS_TIMEOUT)
        .build()
}

pub fn has_tray_host() -> bool {
    fn registered() -> zbus::Result<bool> {
        let bus = session()?;
        let watcher = Proxy::new(
            &bus,
            "org.kde.StatusNotifierWatcher",
            "/StatusNotifierWatcher",
            "org.kde.StatusNotifierWatcher",
        )?;
        watcher.get_property("IsStatusNotifierHostRegistered")
    }
    registered().unwrap_or(false)
}

pub fn show_hidden_notice() {
    std::thread::spawn(|| {
        if let Err(error) = notify() {
            log::debug!("could not display the Crossover tray notice: {error}");
        }
    });
}

fn notify() -> zbus::Result<()> {
    let bus = session()?;
    let notifications = Proxy::new(
        &bus,
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
    )?;
    let id: u32 = notifications.call(
        "Notify",
        &(
            "Crossover",
            0_u32,
            "crossover-ui",
            "Crossover",
            "Still open here",
            Vec::<&str>::new(),
            HashMap::<&str, Value<'_>>::new(),
            NOTICE_TIMEOUT.as_millis() as i32,
        ),
    )?;
    // Some desktops ignore the requested expiry, so also close it explicitly.
    std::thread::sleep(NOTICE_TIMEOUT);
    notifications.call("CloseNotification", &(id,))
}
