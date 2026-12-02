# General Software Architecture

## Events

Each instance of lan-mouse can emit and receive events, where
an event is either a mouse or keyboard event for now.

The general Architecture is shown in the following flow chart:
```mermaid
graph TD
    A[Wayland Backend] -->|WaylandEvent| D{Input}
    B[X11 Backend] -->|X11Event| D{Input}
    C[Windows Backend] -->|WindowsEvent| D{Input}
    D -->|Abstract Event| E[Emitter]
    E -->|Framed Tls Event| F[Receiver]
    F -->|Abstract Event| G{Dispatcher}
    G -->|Wayland Event| H[Wayland Backend]
    G -->|X11 Event| I[X11 Backend]
    G -->|Windows Event| J[Windows Backend]
```

### Input
The input component is responsible for translating inputs from a given backend
to a standardized format and passing them to the event emitter.

### Emitter
The event emitter serializes events and sends them over the network
to the correct client.

### Receiver
The receiver receives events over the network and deserializes them into
the standardized event format.

### Dispatcher
The dispatcher component takes events from the event receiver and passes them
to the correct backend corresponding to the type of client.


## Requests

// TODO this currently works differently

Aside from events, requests can be sent via a simple protocol.
For this, the same tcp server that receives the (now TCP based) events
accepts requests for connecting to a device or to
request the keymap of a device.

```mermaid
sequenceDiagram
    Alice->>+Bob: Request Connection (secret)
    Bob-->>-Alice: Ack (Keyboard Layout)
```

## Problems
The general Idea is to have a bidirectional connection by default, meaning
any connected device can not only receive events but also send events back.

This way when connecting e.g. a PC to a Laptop, either device can be used
to control the other.

It needs to be ensured, that whenever a device is controlled the controlled
device does not transmit the events back to the original sender.
Otherwise events are multiplied and either one of the instances crashes.

To keep the implementation of input backends simple this needs to be handled
on the server level.

## Clipboard text sync (v1)

Peers that negotiate the clipboard capability sync their text clipboard:
the daemon watches the local clipboard (1 s poll on a dedicated OS
thread), and on a change it grabs and streams the payload to every
reachable peer that advertised the capability. Inbound clipboard
forwarding is decoupled from capture sessions: clipboard frames are
applied immediately even while capture is down (while capture is down,
non-clipboard frames — Ack/Leave/Input — are dropped: no Enter can be
outstanding, so an Ack has nothing to complete, a Leave describes an
already-done release, and input replayed from the teardown window
would be stale).

- **Capability negotiation**: the `Hello` event (sent by both sides
  right after the TLS handshake) carries a 1-byte capability bitmask
  appended after the 8-byte commit hash; bit 0 = clipboard text sync.
  Legacy peers without the byte advertise nothing and never receive
  clipboard events; legacy peers also decode the extended Hello
  unchanged because they stop reading after the commit. Decoding
  always operates on exactly the received frame payload (receive
  loops slice the buffer to the frame length), so stale bytes from
  previously decoded frames can never be misread as the capability
  byte, and truncated frame payloads are rejected as undecodable
  instead of panicking.
- **Wire format**: `ClipboardGrab { len }` → `ClipboardChunk { seq,
  len, data }` (fixed 2048-byte data arrays, zero-padded; chunk
  boundaries fall on UTF-8 code point boundaries) → `ClipboardDone {
  crc32 }` with a CRC-32 (IEEE) of the complete payload. The event
  type discriminants are appended after all pre-existing ones, so old
  peers skip the unknown frames instead of dropping the connection.
- **Limits and failure behavior**: payloads beyond 1 MiB are refused
  with a log line, never truncated; a lost chunk mid-stream discards
  only the partial payload while the link stays up; the receiver
  verifies the byte count and CRC before applying and dedupes
  identical consecutive claims; the daemon never re-broadcasts a
  clipboard it just applied (echo suppression).
- **Platform support**: Windows (native clipboard, always on) and
  Linux/BSD (`x11_clipboard` feature, X11 via XWayland on Wayland
  compositors); macOS has no backend in v1 and advertises no
  capabilities.
- **Recovery**: clipboard desync is expected to happen occasionally;
  the crossover-ui header has a "Resync clipboard" button that
  re-pushes the local clipboard to all capable peers
  (`FrontendRequest::ResyncClipboard`).

## File transfer — beam a file (v1)

A file can be "beamed" to a configured peer: drag it onto the peer's
row in the crossover-ui panel (or use the peer's "Send file…" button).
The receiver auto-accepts into `~/Downloads/crossover/`.

- **Capability negotiation**: bit 1 of the `Hello` capability bitmask
  = file transfer. A peer without the bit never receives file events.
- **Wire format**: `FileOffer { id, size, name }` →
  `FileChunk { id, seq, len, data }` (fixed 16 KiB data arrays,
  zero-padded, `seq` starting at 0) → `FileDone { id, crc32 }` with a
  CRC-32 (IEEE) of the complete file, plus `FileResume { id, next_seq }`
  re-requests. Like the clipboard events, the file event types are
  appended after all pre-existing ones so old peers skip them.
- **Limits**: files beyond 2 GiB and names beyond 255 bytes are
  refused, never truncated; at most 4 inbound and 4 outbound transfers
  run concurrently (FIFO).
- **Atomic delivery**: the receiver appends chunks to a temporary file
  in the target directory and renames it into place only after the
  byte count and CRC verify — a partially written final file can never
  exist. A CRC mismatch or truncation discards the partial file while
  the link stays up.
- **Never drop**: a link blip PAUSES a transfer — it never kills it.
  The receiver re-requests the missing chunks (`FileResume`) when the
  link returns or a gap is detected; the sender rewinds and re-streams
  (duplicates are ignored idempotently). A transfer that stays silent
  for 120 s (sender genuinely gone) is aborted and its partial file
  deleted, on both sides.
- **Input first**: chunks share the peer connection with input frames
  through a bounded (8-slot) queue — the sender blocks when full, so a
  fast disk can never queue an unbounded number of chunks behind a
  slow link and input frames always interleave between chunks.

## Remote lock (v1)

A controlled device can be locked remotely, either by the **Ctrl+Shift+L
chord** on the controller while capture is active, or by the **"Lock
device" button** on a peer card in the crossover-ui panel.

- **Chord decision**: the chord is evaluated in the capture task's event
  path BEFORE the release-bind verdict, so it can never misfire into a
  release: the decision is a pure, unit-tested function
  (`chord_decision`) that fires the lock only on the L key-down with
  exactly Ctrl+Shift+L held (no other key) and an active peer; a pure
  two-modifier hold still releases exactly as before, and the chord
  consumes the L keystroke instead of forwarding it. Because the check
  lives in the shared capture layer (not in a per-OS hook), it works
  for every capture backend and in both directions (Windows
  controller → Linux peer, Linux controller → Windows peer).
- **Wire format**: a single payload-less `LockPeer` event, discriminant
  19, appended after the file-transfer events so old peers skip it
  (forward-compat).
- **Capability negotiation**: bit 2 of the `Hello` capability bitmask =
  remote lock. A peer without the bit never receives lock requests
  from the UI button (refused with "peer too old for remote lock"); a
  lock request that still reaches a legacy peer (e.g. via the chord)
  is silently skipped by its receive loop.
- **Peer side**: on receiving `LockPeer` the daemon releases its local
  capture state cleanly (ungrab + key flush + Leave, the same flow the
  screensaver path runs) and then runs its per-OS lock command
  asynchronously on a spawned task — the service loop is never blocked
  by the command.
- **Configuration**: the lock command defaults per OS (`xflock4` on
  Linux, `rundll32.exe user32.dll,LockWorkStation` on Windows,
  `CGSession -suspend` on macOS) and can be overridden with
  `lock_command` in config.toml.
- **Controller release**: after the lock request is accepted for
  delivery, the controller releases its capture (key flush + Leave);
  the peer locks with a clean modifier state and the controller is
  not left captured behind the user's back.

## Screen shape sync (v1)

The daemon announces the physical-pixel shape of its display topology
to every live peer via a `ScreenSize { width, height }` event
(discriminant 20, appended after the remote-lock event — old peers
skip the unknown frame per forward-compat). The announcement fires
when the topology changes while a session is active
(WM_DISPLAYCHANGE / WM_DPICHANGED on Windows) and carries freshly
queried geometry, never cached values. v1 consumes it as a support
diagnostic: motion is relative, so no peer geometry is needed — the
wire hook exists so geometry-aware features can build on it without
another format change.

## Panic release chord

If capture ever gets stuck (protocol state lost, async side hung), the
user can always regain the local machine with a hard-coded chord: hold
**all four** left-hand release modifiers (Ctrl+Shift+Alt+Meta) and
press **Escape**. The chord is detected entirely inside the capture
backend's event/hook thread — no protocol state, no async consumer, no
peer involved: both low-level hooks are removed (Windows) or all grabs
released (X11) and the daemon exits. Restart Crossover to share again.

## Secure desktop (UAC) — known limitation, loudly surfaced

A user-privilege daemon deliberately cannot send input to the Windows
secure desktop (UAC prompt, lock screen) — no service mode is offered
(privilege-escalation hardening). Crossover detects the secure desktop
(1 s `OpenInputDesktop` probe) and surfaces a loud, named notice:
"UAC prompt active — Crossover input cannot reach the secure desktop.
Use local keyboard." The user is never left in silent blindness; local
keyboard/mouse work normally on the secure desktop itself.

## Stuck-key safety

Held keys are released on EVERY session transition, from both sides:

- **Capture side**: every release path (release bind, peer Leave,
  send failure, backend release, session teardown through an error,
  daemon shutdown) synthesizes key-ups for every key still held plus a
  modifier-mask reset, strictly BEFORE the Leave event (LM #371
  semantics); OS auto-repeat is debounced at the capture layer.
- **Emulation side**: held keys are tracked per peer and released on
  disconnect, on the 3 s peer-silence watchdog, and on every fresh TLS
  accept (a reconnect flushes the stale bitmap and trusts the peer's
  release-all).

## Edge hysteresis

Barrier activation is hysteresis-gated on both backends: a trigger
within 250 ms of the last release (or of the last activation) is
treated as an edge-crossing artifact and ignored, and a peer Leave
within 250 ms of the entry is deferred (never dropped) — an
enter/leave storm collapses instead of ping-ponging. X11 additionally
warps the cursor to an entry-inset position on activation (never at
the shared edge pixel, never the screen center).

## Frontends

### crossover-ui (egui, default)

`crossover-ui` is the Crossover frontend: a dark egui/eframe desktop app
(replaces the GTK frontend as the default frontend feature).

- **Daemon lifecycle**: on launch it checks whether the `crossover`
  daemon is running (`lan_mouse_ipc::is_service_running`), spawns it
  next to the UI binary (or from `$PATH`) with `daemon` as argument if
  not, and health-probes it once per second until the IPC socket
  answers. The daemon is terminated on UI exit if the UI spawned it.
- **Single instance**: a second `crossover-ui` launch asks the running
  instance (loopback `127.0.0.1:5253`) to focus its window and exits.
- **State model**: all daemon events are folded through the pure
  `state::reduce(&mut UiState, FrontendEvent)` function, which is unit
  tested without any GUI dependencies.
- **Tray**: best-effort `tray-icon` icon (KSNI backend on Linux, so no
  GTK is involved). Where no tray exists (e.g. plain GNOME), the app
  runs fully functional as a plain window.
- **Packaging**: `crossover-ui/packaging/` ships a freedesktop desktop
  entry and icon so the app is visible in launcher menus; see
  `crossover-ui/packaging/README.md`.

## Capture & Emulation Backends (new in this fork)

### X11 capture (`x11_capture`)

Historically X11 could only *emulate* input. Crossover adds an X11
**capture** backend so an X11 desktop can act as the sending side:

- A 1-px input-only barrier window on each screen edge detects cursor
  crossing (`EnterNotify`); on activation the backend takes an
  **unconfined XI device grab** on the master pointer (`XIGrabDevice`,
  raw deltas survive the grab — a core grab suppresses them) plus a
  core keyboard grab (`XGrabKeyboard`); without XI2 it falls back to an
  unconfined core `XGrabPointer`.
- While active, motion deltas are read from **XI2 raw motion**
  (`XI_RawMotion`, unaccelerated valuator 0/1 deltas) on
  `XIAllMasterDevices`; buttons arrive as XI button events from the
  device grab, keys from the core keyboard grab.
- A lock screen taking a server-wide grab is handled by a DBus
  screensaver watcher plus an in-thread NotifyUngrab handler: capture is
  released on lock and re-arms after unlock.
- On servers without a usable XInput2 extension the backend degrades to
  chained core `MotionNotify` deltas (functional but accelerated).
- A dedicated thread owns the X connection; the async side only sees a
  stream, with the same motion-coalescing/backpressure discipline as the
  Windows backend.

### Windows capture

The low-level mouse/keyboard hook thread is non-blocking, coalesces
motion into batched deltas, and is guarded by a re-arm watchdog so a
wedged hook recovers instead of freezing input.

### Emulation key flush

Receivers release held keys after 3 s of inbound silence from the peer
(never-drop policy keeps the link itself alive; see liveness below).


## Connection Liveness

Crossover is designed for imperfect links (Wi-Fi, VPN, cross-WAN): **a slow
link must never terminate the connection** — high latency or packet loss only
degrades responsiveness, it never drops the link.

- **Heartbeat pings** are sent every 250 ms. They keep the NAT mapping alive
  and provide latency visibility, but *missed pings never disconnect a peer*.
- **Total inbound silence** is the only death signal: if no inbound frame of
  any kind (Pong, input event, Hello, ...) arrives for **30 seconds**, the
  peer is considered gone and the connection is closed.
- **Reconnect**: after such a close the app re-dials in the background using
  the existing jittered exponential backoff. The session itself is never torn
  down; on recovery the Hello exchange, Enter/Ack replay and state re-sync
  resume it seamlessly.
- **Hard TCP errors** (send failure, connection reset, EOF) still close the
  connection immediately and trigger the same background reconnect — they are
  real failures, not latency.
- **Key flush** on the emulation side stays separate: held keys are released
  after 3 s without a response from the peer (grace period), but that only
  flushes keys; the link itself survives.


## Device State - Active and Inactive
To solve this problem, each device can be in exactly two states:

Either events are sent or received.

This ensures that
- a) Events can never result in a feedback loop.
- b) As soon as a virtual input enters another client, lan-mouse will stop receiving events,
which ensures clients can only be controlled directly and not indirectly through other clients.

