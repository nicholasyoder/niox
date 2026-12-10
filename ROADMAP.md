# niox Roadmap

Working order for building niox out, one verifiable step at a time. Items
are listed in the order to tackle them: the first unchecked item is
what's next. Steps are deliberately unnumbered so they can be added,
split, or reordered without renumbering anything; refer to a step by its
name. Each step should fit in roughly one working session; split any
that turn out bigger. See [ARCHITECTURE.md](ARCHITECTURE.md) for the
design each step implements.

**Current priority: a macOS KM-only client, then clipboard sharing.**
Keyboard/mouse reached Linux parity with NKMS and replaced it, and
audio, the code review's follow-ups, and the tray icon and settings
window shipped in 0.3.0. A Mac is available for development, so the
macOS client comes next: keyboard/mouse playback only (no audio,
clipboard, or host-side capture). Clipboard sharing follows it.
Fedora is the primary target OS, with `.deb` packages kept as a
secondary target.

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

## Steps

- [x] **Go prototype** — config, a Noise KK transport spike, IPC, and single-client KM in Go; kept as the `go-prototype` tag.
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
- [x] **Audio transport spike** — libroc's networkless encoder and decoder inside the transport.
- [x] **niox-session skeleton** — the user-session binary and its user unit.
- [x] **Audio channel through nioxd** — a socketpair per control connection, given to the active seat's user.
- [x] **Audio: one client → host** — the niox sink on the client, played on the host.
- [x] **Audio: multi-client mixing + focus-follow** — one player per client, muted by focus when asked.
- [x] **Audio packaging** — the `niox-session` subpackage, kept apart from KM-only installs.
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
- [x] **Control API: config edits** — `config` and `edit` on the control socket, applied with `toml_edit` and refused when stale or invalid; `nioxctl config`, `peer`, `set`, `unset`.
- [x] **Control API: hotkey capture** — `capture_hotkey` reports the next combination pressed on the host; `nioxctl hotkey capture`.
- [x] **KM: clients know when they have focus** — the host tells clients when focus moves to or away from them.
- [x] **Tray icon** — a `ksni` StatusNotifierItem in niox-session showing focus and nioxd's state, with focus, mute, and follow-focus in its menu.
- [x] **Settings window** — `niox-settings` (egui), its own subpackage: this machine's key, peers, hotkey by capture, and audio.
- [x] **KM: skip a client in the focus cycle** — per-peer `skip` flag in config, status, `nioxctl`, the tray menu, and `niox-settings`, keeping skipped clients out of hotkey cycling while keeping them connected and explicitly focusable.
- [x] **Audio: diagnostics and drop logging** — rate-limited warnings with drop/xrun counters for Roc late-packet, unrecovered FEC, latency-tuner, and watchdog events, `nioxd`/`niox-session` IPC drops, and PipeWire xruns/overruns.
- [x] **Audio: real-time PipeWire path** — `niox_sink` and host players run `process()` on PipeWire's RT thread (`StreamFlags::RT_PROCESS`) behind lock-free SPSC stereo ringbuffers (`StereoRing`) to an audio worker thread, with zero-alloc `sendmsg` in `AudioChannel::try_send`, verified glitch-free under CPU load on the test VMs.
- [x] **Audio: Roc packet interleaving and FEC tuning** — exposed `packet_interleaving` in `niox-roc` (kept off for RS8M after measuring libroc 0.4's within-block burst flush), added latency-scaled `RS8M` FEC sizing and a per-peer source/repair `Pacer` in `niox-audio` that interleaves block `k`'s repairs across block `k+1` with zero dropouts under 40ms blackouts and Gilbert-Elliott burst loss on the test VMs.
- [x] **Audio: native 48 kHz wire format and resampler quality** — `niox-roc` registers a 48 kHz wire that decoders accept, but senders stay on 44.1 kHz (libroc 0.4's Speex resampler glitches near 1:1); both ends' resamplers are pinned to Speex/medium (85–88 dB vs. ~50 dB for Roc's builtin pick at low latency; `HIGH` bought nothing for 4× CPU); transport version unchanged.
- [x] **Turn niox off and on from the tray applet** — `[niox] enabled` in the config, status, and protocol (default on): off shuts KM down (grabs, virtual devices, sessions, the audio relay) while nioxd keeps serving the control socket to turn it back on, which restarts KM from the last applied config; tray checkmark with a disabled icon, `nioxctl on`/`off`, verified on the test VMs (grabs and virtual devices to zero and back, off surviving a nioxd restart).
- [ ] **macOS desktop spike** — the target is parity with NKMS's macOS
  client (`nkms/core/virtual_input_macos.py`, `nkms/macos_applet.py`),
  not more. On the Mac, set up the toolchain (`rustup` honouring
  `rust-toolchain.toml`; the full workspace won't build there, since
  the audio crates need libroc and libpipewire, so build with `-p`)
  and verify posting from Rust (`objc2-core-graphics` or
  `core-graphics`) everything NKMS posts: keys, modifiers as
  `FlagsChanged` with flags set explicitly on every key event, one
  persistent `HIDSystemState` `CGEventSource` for drag continuity,
  left/right/other buttons with click counts from
  `NSEvent.doubleClickInterval`, drags, line scrolling, and motion
  clamped to the active displays' bounding box (refreshed on display
  reconfiguration). Also check: forwarded autorepeats (`value 2`) play
  as repeats in apps; the permission check
  (`CGPreflightPostEventAccess` vs `AXIsProcessTrusted`) and whether a
  grant takes effect without restarting; that UDP to the host works
  from a LaunchAgent (macOS's Local Network permission) and isn't
  blocked by the application firewall; and behaviour on a locked
  screen and across sleep/wake. Development runs from Terminal, which
  holds the Accessibility grant, as NKMS does. Record verified
  adjustments in `ARCHITECTURE.md`.
- [ ] **KM: macOS Quartz playback** — split client playback behind a
  small trait in `niox-km` so nioxd's client loop
  (`nioxd/src/km/client.rs`) drives uinput and Quartz alike. Put the
  translation in platform-independent code that's unit-tested on
  Linux: NKMS's evdev→`kVK` map and modifier flags (Alt→Command,
  Meta→Option, as NKMS has it), modifier repeats dropped, button click
  counts, motion accumulated per frame and flushed before a button
  lands, `REL_WHEEL`/`REL_HWHEEL` as line scrolling (the `_HI_RES`
  axes ignored so a scroll isn't counted twice), and held-key
  releases, all producing plain Quartz actions. Only posting them is
  `cfg(target_os = "macos")`. Keys with no `kVK` (media keys) are
  dropped, as in NKMS. The absolute class is acknowledged and its
  frames discarded: the host makes a client ready only once it has
  acknowledged every class, so refusing it would keep the Mac out of
  the focus cycle whenever the host has a touchpad. Device creation
  fails while posting isn't permitted, which leaves the capabilities
  unacknowledged and the Mac out of the cycle until the host's next
  resend after the grant. Add
  `cargo clippy --target aarch64-apple-darwin` for the macOS crates to
  the checks, so Linux catches what it can't otherwise compile.
- [ ] **macOS KM client** — a new binary crate, a single user-level
  process (no root service, no `niox-ipc`, no `niox-session`):
  `niox-config` with a macOS path
  (`~/Library/Application Support/niox/niox.toml`), a CLI to create
  this machine's key, print its public key, and add the host peer
  (there's no `niox-settings` here), `niox-transport` wired to the
  shared client loop, held keys and buttons released on host
  disconnect, `SIGTERM`, and on startup (after a crash), logging to
  stderr, and a LaunchAgent (`RunAtLoad`, `KeepAlive`,
  `ProcessType=Interactive`) for login autostart. Untrusted at
  startup, it says which binary to add in the Accessibility pane.
  Config changes apply on restart (`launchctl kickstart -k`). Verify
  end-to-end from a Linux host: typing, modifiers, autorepeat, clicks,
  drags, double-clicks, scroll, clamping at the screen edges, a host
  touchpad not blocking focus, and release on host disconnect.
- [ ] **macOS menu bar item** — NKMS parity for its applet: an
  accessory-policy status item showing whether the host is connected
  and focused, with on/off (`[niox] enabled`), a Settings item that
  opens the config, and Quit.
- [ ] **macOS packaging** — an installable `.app` bundle (binary,
  LaunchAgent, `Info.plist` with a stable bundle id and, if the spike
  needs it, `NSLocalNetworkUsageDescription`) signed with a stable
  identity, so the Accessibility grant survives upgrades; a universal
  binary; and install and permission instructions in `README.md`.
  Verify a fresh install, grant persistence across an upgrade, and
  autostart at login.
- [ ] **Clipboard desktop spike** — verify desktop clipboard watch and
  paste injection on the Fedora GNOME (`niox-host`: `org.freedesktop.portal.Clipboard`
  via `RemoteDesktop`, `SelectDevices` options, `persist_mode`/`restore_token`
  persistence, top-bar indicator, and screen-lock recovery) and Fedora KDE
  (`niox-client-b`: Wayland `ext-data-control-v1` alongside Klipper
  re-ownership) test VMs, plus `niox-session.service` display environment
  discovery (`WAYLAND_DISPLAY`/`DISPLAY` from `systemd --user`). Record any
  verified adjustments in `ARCHITECTURE.md`.
- [ ] **Clipboard channel through nioxd + config** — add
  `Subsystem::Clipboard` to `niox-transport` (keeping protocol version 4),
  `[clipboard]` (`enabled`, `max_size_mb`) to `niox-config`, `niox-ipc`
  (`Status`, `ConfigView`, `Edit`/`Setting`), and `nioxctl`, and
  generalize the socketpair channel / active-seat arbiter in `niox-ipc`
  and relay in `nioxd` so `niox-session` gets a dedicated clipboard
  socketpair separate from audio.
- [ ] **Clipboard: protocol + reliable transfer** — create the
  `niox-clipboard` crate with its socket-free core: wire framing for
  offers, clears, requests, cancellations, and aborts; MIME allowlist and
  `max_size_mb` caps; bounded-window SACK chunk transfer (1200-byte chunks,
  32-chunk window, 64-bit SACK bitmap, RTO/tombstones); star-relay and
  active-offer cache state machine; and Klipper loop-prevention digests,
  unit-tested under simulated loss, reordering, duplication, disconnects,
  and multi-client relay.
- [ ] **Clipboard: Wayland data-control + niox-session wiring** —
  implement the pure-Rust Wayland `ext-data-control-v1` (with
  `zwlr-data-control-manager-v1` fallback) backend in `niox-clipboard`,
  wire the clipboard engine into `niox-session` (with `systemd --user`
  display environment discovery, headless relay fallback, and reconnect
  backoff), and verify text, HTML, and image copy-paste (including
  Klipper loop resistance) on `niox-client-b`.
- [ ] **Clipboard: GNOME portal backend** — implement the
  `org.freedesktop.portal.Clipboard` (`RemoteDesktop` + persisted
  `restore_token` in `$XDG_STATE_HOME/niox/`) backend over `zbus` in
  `niox-clipboard` with screen-lock recovery and denial backoff, and
  verify end-to-end 3-machine star relay (text, HTML, and images across
  GNOME host ↔ GNOME client ↔ KDE client, plus token restore across
  restarts) on `niox-host`, `niox-client-a`, and `niox-client-b`.
- [ ] **Clipboard: X11 backend** — implement the pure-Rust X11 backend
  (`x11rb` + `XFixes` + ICCCM `SelectionRequest`/`SelectionNotify`/`INCR`)
  in `niox-clipboard` for non-Wayland sessions, verified with automated
  `Xvfb` tests covering small and multi-megabyte (`INCR`) transfers.
- [ ] **Clipboard UI + packaging** — add a clipboard toggle to the tray
  menu, a Clipboard section (`enabled`, `max_size_mb`) to `niox-settings`,
  update `README.md`, `rpm/niox.spec`, and `debian/control` descriptions,
  and verify the packaged RPM and `.deb` builds.

## Explicitly deferred

Tracked as future work, not scheduled into the items above:

- **macOS beyond the KM client.** The scheduled macOS steps cover only
  the client receiving keyboard/mouse. Host-side capture, audio,
  clipboard, and working at the login screen remain deferred; macOS
  doesn't fit the Linux root-service/user-session split, so the client
  is a single user-level process with the Accessibility permission.
- Video/graphics subsystem (needs its own design pass first — capture
  API, encode, latency budget).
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