# niox Roadmap

Working order for building niox out, one verifiable step at a time. Items
are listed in the order to tackle them: the first unchecked item is
what's next. Steps are deliberately unnumbered so they can be added,
split, or reordered without renumbering anything; refer to a step by its
name. Each step should fit in roughly one working session; split any
that turn out bigger. See [ARCHITECTURE.md](ARCHITECTURE.md) for the
design each step implements.

**Current priority: keyboard/mouse follow-ups.** Keyboard/mouse
reached Linux parity with NKMS and replaced it, and audio, the code
review's follow-ups, and the tray icon and settings window shipped in
0.3.0. Further steps come from *Explicitly deferred* below. Fedora is the primary target OS, with `.deb` packages kept as a
secondary target. macOS is deferred (see below).

## Ground rules

- niox is written in Rust as a single Cargo workspace (layout in
  ARCHITECTURE.md). Crates are created when a step first needs them.
- Every step leaves the workspace passing `cargo fmt --check`,
  `cargo clippy --all-targets -- -D warnings`, and `cargo test`.
- Verification that needs real machines ("two machines", "3-machine
  test", login-screen checks) runs on the libvirt test VMs in
  `tools/testvm/` (host + two clients, GNOME and KDE, plus a Debian VM
  for `.deb` checks), without waiting
  to be asked. Build on the workstation, copy the binaries over, and drive
  input with `virsh send-key` / `mouse_move`. Boot only the VMs a test
  needs, revert to `clean` when a run leaves them in a bad state, and shut
  them down afterward. Steps that need physical hardware still need the
  real machines; say so rather than counting a VM run as covering them.
- A finished step is checked off where it is and condensed to one line
  naming what it built. Its detail, verification included, is in the
  commit that checked it off.
- Design for the final shape up front where it's cheap: multiple peers,
  nioxd owning its config, and a transport that recovers on its own. No
  step should knowingly build something a later step has to tear out.

## Groundwork

Work that predates this roadmap.

- [x] **Go prototype** — config, a Noise KK transport spike, IPC, and single-client KM in Go; kept as the `go-prototype` tag.

## Keyboard/mouse: road to NKMS parity (Linux)

- [x] **Workspace scaffolding + config** — the workspace, its conventions, and `niox-config`.
- [x] **Transport: handshake + packet layer** — Noise KK via `snow`, datagram formats, and anti-replay.
- [x] **Transport: peer sessions + liveness** — one UDP socket for every peer, with automatic re-handshakes.
- [x] **KM: protocol + focus logic** — wire encoding, the caps exchange, hotkey, focus, and held keys.
- [x] **KM: local devices** — discovery, grabs, capture, and uinput playback.
- [x] **KM end-to-end, single client** — `nioxd` as a root service, working at the login screen.
- [x] **Multi-client + hot-plug** — N clients in the focus cycle, and devices plugged in live.
- [x] **Local control channel + nioxctl** — `niox-ipc` on `/run/niox/niox.sock`, and `nioxctl`.
- [x] **Live config + clean lifecycle** — reload in place, and no leftovers across restarts.
- [x] **Packaging (RPM first, `.deb` second)** — `build.sh`, the spec, `debian/`, and the sandboxed unit.
- [x] ★ **Parity checkpoint: retire NKMS.** niox replaced NKMS on every Linux machine.

## Audio

- [x] **Audio transport spike** — libroc's networkless encoder and decoder inside the transport.
- [x] **niox-session skeleton** — the user-session binary and its user unit.
- [x] **Audio channel through nioxd** — a socketpair per control connection, given to the active seat's user.
- [x] **Audio: one client → host** — the niox sink on the client, played on the host.
- [x] **Audio: multi-client mixing + focus-follow** — one player per client, muted by focus when asked.
- [x] **Audio packaging** — the `niox-session` subpackage, kept apart from KM-only installs.

## Review follow-ups

Everything the whole-project code review
([docs/review/](docs/review/PLAN.md)) found, bugs and larger items
alike, ordered by severity and by what each one unblocks. All of it
comes before the tray and settings window. The review finding each item
came from is named in parentheses.

- [x] **Reload without `[identity]` re-keys a running nioxd** — reload never writes the config, and reloads are serialized. (CP-1.)
- [x] **Hot-plug stalls all input while the passthrough device is recreated** — the passthrough device is rebuilt outside the state lock. (KM-2.)
- [x] **nioxd: reload tests** — the reload diff is a pure, unit-tested function, plus a loopback test. (XC-1.)
- [x] **Verify the unioned virtual device on a touchpad host** — confirmed with a fake clickpad that libinput drops the union's keys and motion. (KM-1, high.)
- [x] **KM: one virtual device per device class** — separate keyboard, pointer, and absolute virtual devices; transport version 2. (KM-1.)
- [x] **Transport: init MAC and rate limit** — a per-peer MAC on inits checked before any DH, and a global rate limit; transport version 3. (TR-1.)
- [x] **Media keys on separate evdev nodes aren't captured** — companion key nodes are captured with the keyboard sharing their `phys` and `uniq`. (KM-4, medium.)
- [x] **Measure KM latency under CPU load** — p99 under 0.75ms under full CPU load; the unit is unchanged. (KM-3, low.)
- [x] **Transport: rekeying** — sessions re-handshake every 2 minutes with no `Down`/`Up`; transport version 4. (TR-2, TR-3.)
- [x] **Audio: a PipeWire restart loses the default output to put back** — the replaced default is carried across PipeWire connections. (AU-1.)
- [x] **Audio: a host with no output remakes its player every few seconds** — a player waits for an output instead of being removed. (AU-2.)
- [x] **Transport: replies follow an old datagram's source** — the route moves only on a session's newest counter. (TR-4.)
- [x] **One user can take every control connection** — 16 control connections per uid, root exempt. (CP-2.)
- [x] **Sandbox niox-session's user unit** — systemd hardening, exposure 9.4 to 7.4. (XC-2.)
- [x] **Review cleanups** — the KM timer thread sleeps until needed, one `Status` constructor, deduplicated crypto deps; KM-5 deferred. (KM-6, KM-7, XC-3.)

## Tray + settings window

The desktop control surface replacing NKMS's applet and settings
window: a tray icon in niox-session and an egui settings window, both
built on nioxd's control socket (see ARCHITECTURE.md "Control plane").
There's no network-facing control. A headless machine, or one at the
login screen, is configured with `nioxctl` (over SSH if need be) or by
editing the config file.

- [x] **Control API: config edits** — `config` and `edit` on the control socket, applied with `toml_edit` and refused when stale or invalid; `nioxctl config`, `peer`, `set`, `unset`.
- [x] **Control API: hotkey capture** — `capture_hotkey` reports the next combination pressed on the host; `nioxctl hotkey capture`.
- [x] **KM: clients know when they have focus** — the host tells clients when focus moves to or away from them.
- [x] **Tray icon** — a `ksni` StatusNotifierItem in niox-session showing focus and nioxd's state, with focus, mute, and follow-focus in its menu.
- [x] **Settings window** — `niox-settings` (egui), its own subpackage: this machine's key, peers, hotkey by capture, and audio.

## Keyboard/mouse follow-ups

- [ ] **KM: skip a client in the focus cycle** — a per-peer `skip` flag
  that keeps a connected client out of the hotkey's cycle while it
  stays connected (audio and explicit focus from `nioxctl` or the tray
  still reach it). Set in the config, toggled live over the control
  socket (`nioxctl`, the tray menu, and the settings window), and shown
  in status.

## Explicitly deferred

Tracked as future work, not scheduled into the items above:

- **macOS support.** Not a current focus. If it returns, NKMS already has
  a working macOS client to port
  ([`virtual_input_macos.py`](https://github.com/nicholasyoder/nkms/blob/6f889581396030e5839d5aef255ad018a72ea41c/nkms/core/virtual_input_macos.py):
  Quartz event posting, drag and double-click handling, and
  multi-display edge clamping, plus a LaunchAgent and menu-bar applet).
  macOS doesn't fit the Linux root-service/user-session split. It would be
  a single user-level process with the Accessibility permission.
- Video/graphics subsystem (needs its own design pass first — capture
  API, encode, latency budget).
- Clipboard sharing between host and clients.
- Windows support (Roc has no Windows support today).
- Mobile clients.
- Per-client audio volume beyond mute.
- Per-frame allocations on the host's capture → send path (three Vecs
  a frame: `current`, the `HostOutput`, `chunk.to_vec()`), a few hundred
  ns against a ~50µs round trip. Only if profiling ever shows it. (KM-5.)
- Network-facing control (an HTTP API or web UI for a phone or a
  headless host). Config edits can add peers, which hands that peer
  this machine's input, so a LAN listener needs real auth and TLS, not
  just a token. If it returns, consider limiting it to status, focus,
  and mute.

## Bugfixes

Known bugs that aren't part of a step above. Fixes land on develop like
everything else. Pick these up between steps.

- [x] **Flaky transport endpoint tests: port reuse race** — tests keep the socket they bound instead of rebinding its port.
- [x] **Audio: lip sync on clients** — the niox sink reports its latency so players can hold video back.
- [x] **Audio: lip sync counts the host's output** — the host sends back its playback delay, and the sink adds it.
- [x] **KM: absolute state isn't synced to a client on focus switch** — the host sends each absolute class's state before a target's first frame.