# Crossover UI packaging

The old tool's biggest practical problem was that it was *invisible*:
no launcher entry, no window you could find. `crossover-ui` fixes that
by being a real desktop application, and by shipping the files below.

## Files

- `crossover-ui.desktop` — freedesktop launcher entry (visible in
  GNOME/KDE application menus and launchers such as rofi/fuzzel).
- `crossover-ui.svg` — application icon used by the desktop entry.

## Linux install (user-level)

```sh
# binary
install -Dm755 target/release/crossover-ui ~/.local/bin/crossover-ui
# icon
install -Dm644 crossover-ui/packaging/crossover-ui.svg \
  ~/.local/share/icons/hicolor/scalable/apps/crossover-ui.svg
# desktop entry
install -Dm644 crossover-ui/packaging/crossover-ui.desktop \
  ~/.local/share/applications/crossover-ui.desktop
update-desktop-database ~/.local/share/applications 2>/dev/null || true
```

After this, "Crossover" appears in the application menu; launching it
spawns the `lan-mouse` daemon automatically if it is not running.

## System-level

Distribution packagers install the same two files into
`/usr/share/applications` and `/usr/share/icons/hicolor/scalable/apps`,
with the binary in `/usr/bin`.

## Windows (implemented in Task 9, shipped via packaging/windows/)

Design hooks already in place; the Inno Setup script
(`packaging/windows/crossover.iss`) points the Start Menu shortcut
directly at `crossover-ui.exe`:

- the window sets the title "Crossover" and a drawn app icon, so a
  Start Menu shortcut (`.lnk`) to `crossover-ui.exe` is enough;
  **point the shortcut directly at the executable** — never at a
  PowerShell/CMD wrapper, which would open a console window whose
  closure kills the spawned daemon;
- the UI spawns the daemon with `CREATE_NO_WINDOW`, so no terminal
  flashes or console window appears alongside the app;
- single-instance enforcement is active, so repeated launches focus
  the existing window instead of spawning a second daemon;
- the tray icon provides Show/Quit when the tray exists, and the app
  runs fully as a window when it does not.
