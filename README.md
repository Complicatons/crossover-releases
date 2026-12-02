# Crossover

**Share one mouse & keyboard across two PCs over your LAN — reliably.**

Crossover is a software KVM: move your cursor to the edge of your screen and it
appears on the next PC, with your keyboard (and clipboard) following you. Built
for one specific promise the alternatives keep breaking:

> **The connection holds.** A slow or lossy network degrades responsiveness —
> it never drops the link, never drops your keystrokes, and never leaves your
> mouse trapped.

---

## Why we built it

Tools in this family (Input Leap, Barrier, LAN Mouse) all share the same failure
mode on real home networks: sometimes they connect, sometimes they don't, and a
Wi-Fi hiccup mid-session loses your keys or strands your cursor.

Crossover started as a reverse-engineering exercise of exactly why those tools
lose connections, then rebuilt the fragile parts:

| Part | The old way | Crossover |
|------|-------------|-----------|
| Transport | UDP/DTLS or legacy TCP with hair-trigger watchdogs | **TCP + TLS 1.3**, length-prefixed frames |
| Disconnects | Ping missed → dead in 1–2 s | **30 s of total silence** — latency never kills a link |
| Reconnect | Flat retry hammer or nothing | Jittered exponential backoff, proactive background redial, seamless session resume |
| Keys | Stuck modifiers after blips | Pressed-key reconciliation on every state transition |
| Lock screens | Cursor hostage-takers | Capture releases on lock/suspend; remote-lock chord built in |
| Crashes | `panic` kills the daemon holding your mouse | Contained per-connection errors, no abort paths |

Works in **both directions**: Windows → Linux and Linux → Windows, with either
machine as the sharer or the controlled one.

## Features

- **Mouse & keyboard sharing** with edge-based switching, both directions (Windows ↔ Linux)
- **Clipboard text sync** — copy on one machine, paste on the other (1 MiB cap, CRC-verified transfer)
- **Beam files** — drag a file onto the window, it lands in `~/Downloads/crossover/` on the other PC (resumes after network blips)
- **Remote lock** — `Ctrl+Shift+L` or the UI button locks the other PC when you step away
- **Encrypted & authenticated** — TLS 1.3 with pinned peer fingerprints, both directions
- **Zero config** — no accounts, no cloud, no internet needed; it's your LAN
- **Clean lifecycle** — no autostart, daemon stops when you quit the app

## Screenshots

*(coming with the v1.0 release)*

## Download

Grab the latest build from the [Releases](https://github.com/Complicatons/crossover-releases/releases) page:

| Package | For |
|---------|-----|
| `Crossover-Setup.exe` | Windows — installs daemon + UI + firewall rule |
| `Crossover-Portable.zip` | Windows — unpack and run, nothing installed |
| `crossover_x.y.z_amd64.deb` | Linux — Kali, Debian, Ubuntu, Mint |

Install instructions: see the [Install guide](INSTALL.md).

## Requirements

- Windows 10/11 (run the daemon "as administrator" for input to reach UAC prompts and elevated apps)
- Linux with an X11 session (GNOME/KDE Wayland sessions use the built-in portal backends)
- Both machines on the same LAN (Mullvad/VPNs: enable LAN sharing)
- The remote peer's fingerprint is approved once at first connect (pairing)

## Privacy & security

- Everything stays on your LAN. No cloud, no telemetry, no accounts.
- Peers authenticate by SHA-256 certificate fingerprint — an unknown device
  cannot connect or inject input until you approve it.
- File transfer names are sanitized and confined to the download folder.

## License & credits

Crossover is a fork of [LAN Mouse](https://github.com/feschber/lan-mouse) by
Ferdinand Schber and contributors — thank you for the excellent foundation.
Protocol design also studied from [Input Leap](https://github.com/input-leap/input-leap)
(Barrier lineage). Crossover is released under **GPLv3**, as they are.

The source-complete repository is published in accordance with the GPLv3; the
development history is maintained by the project owner.
