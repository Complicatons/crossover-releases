# Installing Crossover

## Windows

### Option A — Installer (recommended)
1. Download `Crossover-Setup-1.0.0.exe` from the [Releases](https://github.com/Complicatons/crossover-releases/releases) page.
2. Run it (Windows SmartScreen may ask — *More info → Run anyway*; the binary is unsigned for now).
3. The installer sets up:
   - the **Crossover** daemon and **Crossover** UI in `%ProgramFiles%\Crossover`
   - a Start Menu shortcut and an optional shortcut on your Desktop
   - the Windows Firewall rule for the sharing port (TCP 4242)
   - nothing autostarts — start Crossover from the Start Menu when you want it.

### Option B — Portable
1. Download `Crossover-Portable.zip` and unpack anywhere.
2. Run `crossover-ui.exe` (the UI starts the daemon itself, and stops it when you quit).

### First connect
1. Launch **Crossover** on both PCs.
2. Each PC lists the other — the first connection asks you to **approve the peer's fingerprint** (shown on both screens; they must match).
3. In the peer settings pick which **screen edge** the other machine sits on (left/right/top/bottom).
4. Move your mouse against that edge — your cursor appears on the other PC.

### Tip — full input coverage
Run the **Crossover daemon** as administrator (right-click → *Run as administrator*) if you
want your shared keyboard/mouse to reach elevated windows and UAC prompts on that PC.
The UI will tell you when this matters.

## Linux (Kali / Debian / Ubuntu / Mint)

1. Download `crossover_<version>_amd64.deb` from the [Releases](https://github.com/Complicatons/crossover-releases/releases) page.
2. `sudo apt install ./crossover_<version>_amd64.deb`
3. Launch **Crossover** from your applications menu (or `crossover-ui`).
4. Same pairing flow as above.

Notes:
- **X11 sessions** work out of the box (Kali Xfce, Mint Cinnamon).
- **Wayland** (GNOME/KDE): the portal backends are built in; approve the portal prompts on first use.
- If you run a VPN (Mullvad, etc.), enable **LAN sharing** so the two PCs can reach each other.
- Your machine's **screen lock** releases the shared cursor automatically — you'll never be locked out mid-session.

## Pairing & security

- Connections are TLS 1.3 encrypted; each device has a self-signed certificate.
- First contact shows the peer's **SHA-256 fingerprint** — verify it matches the one
  displayed on the other machine, then approve. Unauthorized devices are rejected.
- Approve/revoke peers any time from the UI.

## Notification area

Closing the window with X keeps sharing active when a system tray is available. Open Crossover again from the tray, or choose **Quit Crossover** to exit and stop sharing.

## Troubleshooting

- **Peer shows "unreachable"** — check both machines are on the same LAN and the
  Windows firewall rule exists; VPNs need LAN sharing enabled.
- **Input stops at UAC/admin windows** — the Windows daemon needs to run elevated (see Tip above).
- **Clipboard stops syncing after a network blip** — use *Resync clipboard* in the UI.
