# Crossover

**Crossover is a fork of [Lan Mouse](https://github.com/feschber/lan-mouse)** by feschber (GPL-3.0-or-later), rebuilt around one goal: **rock-solid mouse & keyboard sharing over LAN** — a connection you never have to think about.

All credit for the original design and implementation goes to the Lan Mouse project and its contributors. This fork keeps the upstream crate names and wire format and focuses on transport reliability, Windows capture robustness and X11 support.

## Install

Release artifacts live on the [Releases](https://github.com/Complicatons/crossover-releases/releases) page.

### Windows — installer (recommended)

1. Download and run `Crossover-Setup-<version>.exe` (SmartScreen may ask — *More info → Run anyway*; binaries are unsigned).
2. The installer sets up: the daemon + UI in `%ProgramFiles%\Crossover`, a Start Menu shortcut to `crossover-ui.exe`, the inbound TCP 4242 firewall rule for the daemon, and shows the GPLv3 license. A desktop icon is an optional checkbox.
3. **Nothing autostarts** — start Crossover from the Start Menu when you want it. Uninstall reverses all of the above, including the firewall rule (your `%APPDATA%\lan-mouse` config is kept).

### Windows — portable

1. Download `crossover-portable-<version>.zip`, unpack anywhere.
2. Run `crossover-ui.exe` — it starts the daemon and stops it when you quit.
3. (Once, elevated PowerShell) open the firewall: `powershell -ExecutionPolicy Bypass -File firewall\crossover-firewall.ps1` — the script scopes the rule to the daemon binary in the unpacked folder.

### Linux (Debian / Kali / Mint)

1. Download `crossover_<version>_amd64.deb` and install it:

   ```sh
   sudo apt install ./crossover_<version>_amd64.deb
   ```

2. Launch **Crossover** from the applications menu (the `.deb` ships a freedesktop launcher entry and icon; or run `crossover-ui`).
3. Nothing autostarts on Linux either. Uninstall with `sudo apt remove crossover`.

### First connect

1. Launch **Crossover** on both PCs.
2. Each PC lists the other — the first connection asks you to **approve the peer's fingerprint** (shown on both screens; they must match).
3. In the peer settings pick which **screen edge** the other machine sits on (left/right/top/bottom).
4. Move your mouse against that edge — your cursor appears on the other PC.

### Tips

- **Windows, full input coverage:** run the daemon as administrator (right-click `crossover.exe` → *Run as administrator*) so shared input reaches elevated windows and UAC prompts on that PC. The UI tells you when this matters.
- **Linux sessions:** X11 works out of the box (Kali Xfce, Mint Cinnamon); on Wayland (GNOME/KDE) the portal backends are built in — approve the portal prompts on first use.
- **VPNs (Mullvad etc.):** enable **LAN sharing** so the two PCs can reach each other.
- **Laptop DHCP:** prefer a `hostname` peer entry or a static lease; IP-only entries break silently when the lease renews.

## What changed vs upstream

- **TCP + TLS transport**: all events flow over a framed TLS connection (rustls) on TCP port 4242, with mutual authentication by pinning the SHA-256 fingerprint of each peer's self-signed certificate.
- **Never-drop connection policy**: heartbeat pings never disconnect a link; a peer is only considered dead after **30 s of total inbound silence**, after which the link closes and a background reconnect (jittered exponential backoff) re-establishes it. TCP hard errors (RST, send failure) still close immediately. Emulation-side key flush stays at 3 s of inbound silence, so keys are never orphaned on a dead link.
- **Hardened Windows hooks**: non-blocking low-level hook boundary, motion batching/coalescing, re-arm watchdog.
- **X11 capture backend** (new): edge capture via an unconfined XI device grab (core fallback) with XI2 raw-motion deltas; core `MotionNotify` fallback on ancient servers. Lock screens release capture cleanly and it re-arms after unlock.
- **`crossover-ui`**: a dark egui frontend with daemon lifecycle management (spawns/watches the `crossover` daemon, single-instance enforcement, tray fallback, loud port-conflict dialog).

## Pairing (Windows ↔ Linux, the tested setup)

1. Build (or download) the daemon binary `crossover` / `crossover.exe` and the frontend `crossover-ui`.
2. **Run the daemon elevated on Windows**: right-click `crossover.exe` → *Run as administrator*, or launch from an admin terminal: `crossover.exe daemon`. (Raw input capture/emulation needs elevation; Crossover deliberately does **not** install a service — you launch it manually.)
3. Open `crossover-ui` alongside (non-elevated is fine) to see daemon state and add peers.
4. Each side adds a client entry pointing at the other (`hostname` or `ips` in the config, see below) and authorizes the other side's fingerprint.
   Fingerprints are shown in the UI / logged by the daemon at startup; they can also be pre-seeded in `config.toml` under `[authorized_fingerprints]`.

With edge switching enabled, the daemon connects and reconnects to the peer in the background, including when the app window is minimized or hidden. **Input ready** means the peer can receive input and its edge is enabled. **Connected · Incoming** means the peer has connected to this device and an outbound input path is still unavailable.

### Daemon lifecycle

- **No autostart, ever.** Crossover never starts the daemon at boot — no Run key, Startup folder or scheduled task is installed. Start it from the app (or manually). If a "launch on login" option is ever added, it will default **off**.
- **App-spawned daemon**: when `crossover-ui` starts the daemon itself, it is **stopped automatically when the app quits**.
- **Close to tray**: with an available system tray, the window's X hides Crossover and shows a short **Still open here** notification. Sharing stays active. Use **Show Crossover** in the tray to reopen the window and **Quit Crossover** to exit and stop the daemon. **Settings → Support** also has a Quit button.
- **Externally started (elevated) daemon**: the UI's **Stop daemon** control (panel footer) stops it too; if the UI cannot stop it because it runs elevated, the UI shows the manual command (`taskkill /F /IM crossover.exe`), and the same notice appears when quitting. After a manual stop the app will not respawn the daemon — reopen Crossover to start it again.

### Laptop DHCP note

If the peer's IP is DHCP-dynamic, prefer a `hostname` entry (resolved via `src/dns.rs` / mDNS-style lookup) or give the laptop a static lease in the router. IP-only entries break silently when the lease renews.

## Firewall

Inbound TCP **4242** must be allowed for the daemon on the machine that receives connections.

- **Windows (elevated PowerShell):**

```powershell
powershell -ExecutionPolicy Bypass -File firewall\crossover-firewall.ps1
```

- **firewalld (Linux):** install the service definition and enable it:

```sh
sudo cp firewall/crossover.xml /etc/firewalld/services/
# -> enable the "Crossover" service in firewalld settings
```

## Building from source

```sh
# frontend (dark egui UI, spawns the daemon)
cargo build --release -p crossover-ui

# daemon — upstream kept the workspace member path `src/` and the crate
# structure, but this fork renamed the root package; the daemon binary is
# `crossover` (`crossover.exe` on Windows)
cargo build --release -p crossover --no-default-features --features layer_shell_capture,x11_capture,libei_capture,libei_emulation,wlroots_emulation,x11_emulation,rdp_emulation
```

> [!NOTE]
> The root package was renamed `lan-mouse` → `crossover` in this fork, so
> `-p lan-mouse` no longer resolves. Upstream member crates keep their
> names (`input-capture`, `lan-mouse-ipc`, `lan-mouse-cli`, …) and the
> config directory stays `~/.config/lan-mouse/` for compatibility.

Linux build prerequisites (X11): `sudo apt install libx11-dev libxtst-dev libxi-dev` (or the Kali/Fedora equivalent).

### Packaging

- **Windows installer and portable ZIP**. Run `packaging\windows\build-installer.ps1` with Inno Setup 6 installed. The installer offers a shortcut in the installing user's Desktop folder. The build writes both packages to `dist` by default.
- **Linux Debian package**. Install `cargo-deb` and run `bash packaging/linux/build-package.sh`. The script builds and tests the frontend, then writes the Debian package to `dist`.
- **Linux .deb:** `cargo install cargo-deb`, then `cargo deb` on a Linux host (config in root `Cargo.toml` `[package.metadata.deb]`; maintainer scripts in `packaging/linux/`).

Build and run the frontend and daemon from the same checkout. The desktop
device editor applies a complete draft through the local IPC connection.
On Windows, build and launch the matching executables with:

    cargo build --release --no-default-features -p crossover-ui -p crossover
    .\target\release\crossover-ui.exe

Overview shows the selected device's screen edge and input status. Remote
devices use their configured hostname or IP address. Add and edit devices
from Overview, approve pairing in Settings → Trusted devices, and send or
track files from Transfers. Settings also holds the local input controls,
listen port, and release and emergency shortcuts.

### Linux desktop entry (user-level)

```sh
install -Dm755 target/release/crossover-ui ~/.local/bin/crossover-ui
install -Dm644 crossover-ui/packaging/crossover-ui.svg \
  ~/.local/share/icons/hicolor/scalable/apps/crossover-ui.svg
install -Dm644 crossover-ui/packaging/crossover-ui.desktop \
  ~/.local/share/applications/crossover-ui.desktop
update-desktop-database ~/.local/share/applications 2>/dev/null || true
```

## Configuration

To automatically load clients on startup, the file `$XDG_CONFIG_HOME/lan-mouse/config.toml` is parsed.
`$XDG_CONFIG_HOME` defaults to `~/.config/` (on Windows: `%APPDATA%\lan-mouse\config.toml`).

### Example config

> [!TIP]
> key symbols in the release bind are named according
> to their names in [input-event/src/scancode.rs](input-event/src/scancode.rs).
> This is bound to change

```toml
# example configuration

# configure release bind
release_bind = [ "KeyA", "KeyS", "KeyD", "KeyF" ]

# optional port (defaults to 4242)
port = 4242

# list of authorized tls certificate fingerprints that
# are accepted for incoming traffic
[authorized_fingerprints]
"bc:05:ab:7a:a4:de:88:8c:2f:92:ac:bc:b8:49:b8:24:0d:44:b3:e6:a4:ef:d7:0b:6c:69:6d:77:53:0b:14:80" = "iridium"

# define a client on the right side with host name "iridium"
[[clients]]
# position (left | right | top | bottom)
position = "right"
# hostname
hostname = "iridium"
# activate this client immediately when lan-mouse is started
activate_on_startup = true
# optional list of (known) ip addresses
ips = ["192.168.178.156"]

# define a client on the left side with IP address 192.168.178.189
[[clients]]
position = "left"
# The hostname is optional: When no hostname is specified,
# at least one ip address needs to be specified.
hostname = "thorium"
# ips for ethernet and wifi
ips = ["192.168.178.189", "192.168.178.172"]
# optional port
port = 4242
```

Where `left` can be either `left`, `right`, `top` or `bottom`.

## Known limits / follow-up tickets

- Client-side `Unauthorized { fingerprint }` dialer rejections are currently log-only (`src/connect.rs`); the daemon does not yet surface them to the frontend as an error event. Follow-up ticket: wire client-side rejections into `FrontendEvent::Error`.
- X11 capture supports a single display only (no Xinerama/XRandR multi-monitor regions).
- If a peer's TLS fingerprint is not yet authorized, connections are rejected and only visible in the daemon log.

## Troubleshooting

- **Input stops crossing / sharing seems stuck (no daemon restart needed):** open the UI's *Settings → Input* and press **Reload** ("Reload session"). It releases capture and input emulation through the normal safe teardown (ungrab, key flush) and rebuilds both backends with fresh hook/barrier registration — the same recovery a daemon restart performs, without the restart.

## Encryption

Crossover encrypts all network traffic using the TLS implementation provided by [rustls](https://github.com/rustls/rustls) over TCP.
Peers are mutually authenticated by pinning the SHA-256 fingerprint of each
other's self-signed certificate.
There are currently no mitigations in place for timing side-channel attacks.

## License

GPL-3.0-or-later, same as upstream Lan Mouse.
