Crossover — portable (Windows)
==============================

Unpack anywhere and run `crossover-ui.exe`. That's it.

What's in here
--------------
- crossover.exe        — the daemon (windowless; the UI starts and stops it)
- crossover-ui.exe     — the app: pair peers, pick screen edges, transfers
- firewall\            — one-shot script to open inbound TCP 4242 (run once,
                         from an ELEVATED PowerShell; see below)
- README.txt, LICENSE.txt — this file and the GPLv3

Nothing autostarts. No registry entries, no services, no startup entries —
to remove Crossover, delete this folder.

First run
---------
1. (Once) open inbound TCP 4242 so peers can reach this machine:

      powershell -ExecutionPolicy Bypass -File firewall\crossover-firewall.ps1

   Run that from an elevated PowerShell (right-click → Run as administrator).
   The rule is scoped to the daemon binary in this folder and named
   "Crossover"; delete it any time with:

      netsh advfirewall firewall delete rule name="Crossover"

2. Run `crossover-ui.exe`. The X hides it in the notification area and
   keeps sharing active. Choose Quit Crossover from its tray menu or
   from Settings > Support to close the app and stop the daemon.
3. Launch Crossover on both PCs, approve each other's fingerprint (they
   must match), pick which screen edge the other machine sits on, and
   push your mouse against that edge.

Tip — full input coverage
-------------------------
To reach elevated windows and UAC prompts on this PC, run the daemon
elevated instead: right-click `crossover.exe` → Run as administrator,
then start `crossover-ui.exe`. The UI will tell you when this matters.

Configuration lives in %LOCALAPPDATA%\lan-mouse\config.toml.

Crossover is a fork of Lan Mouse, GPLv3-or-later. See LICENSE.txt.
