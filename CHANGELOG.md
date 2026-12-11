# Changelog

Notable changes to niox, newest first. Versions follow
[Semantic Versioning](https://semver.org/); while niox is 0.x, a minor
bump may break the wire protocol or config. The RPM spec's `%changelog`
and `debian/changelog` carry a one-line summary of each release.

## 0.4.0 — 2026-12-11

macOS keyboard/mouse client and turning niox off and on. The wire
protocol is unchanged (transport version 4), so 0.4.0 works with 0.3.x
and 0.2.2 machines.

- **macOS keyboard/mouse client** (`niox-mac` / `niox.app`): plays a
  Linux host's keyboard and mouse on macOS through Quartz Event Services
  (Alt→Command, Meta→Option, modifier flags, autorepeat, multi-clicks,
  drags, line scrolling, display-edge clamping, and held-input release on
  disconnect, signals, and after a crash). Keyboard and mouse playback
  only — audio, host-side capture, and login-screen use are not included.
  - **Menu bar item**: runs as an accessory app with the same four icon
    states as Linux (focused, connected, offline, disabled), per-host
    status lines, an Accessibility pane shortcut when posting isn't yet
    permitted, a "niox enabled" toggle (rereading the config when turned
    back on), Settings… (opening `niox.toml` in the default text editor),
    and Quit.
  - **CLI and LaunchAgent**: `pubkey`, `add-host`, `remove-host`, and
    `agent install|uninstall|restart` for starting at login.
  - **Packaging**: `./build.sh mac` builds a universal (`aarch64` +
    `x86_64`) `niox.app` and zip; `tools/dev/mac-signing-identity.sh`
    creates a stable self-signed identity so Accessibility and Local
    Network grants survive upgrades.
- **Turn niox off and on**: `[niox] enabled` (default `true`) shuts down
  keyboard/mouse grabs, virtual devices, peer sessions, and audio while
  `nioxd` keeps serving its control socket; turning it back on restarts
  from the last applied config. Exposed as a "niox enabled" checkmark
  with a disabled icon in the Linux tray applet, `nioxctl on`/`off` (and
  `set`/`unset niox.enabled`), and shown in `niox-settings` and
  `nioxctl status`/`config`.

## 0.3.2 — 2026-12-09

Audio reliability and security fixes. The wire protocol is unchanged
(transport version 4), so 0.3.2 works with 0.3.1, 0.3.0, and 0.2.2
machines.

- **Security**: snow 0.10.2 and curve25519-dalek 5 fix RUSTSEC-2026-0626
  (a failed Noise handshake step didn't roll back the cipher state,
  allowing an unauthenticated DoS and a possible leak of the encrypted
  static key) and RUSTSEC-2026-0620 (scalar multiplication bug in
  curve25519-dalek's AVX-512 backend).
  serde_json 1.0.157 fixes RUSTSEC-2026-0650 (parsing untrusted JSON on
  the control socket could overflow the stack), -0649, and -0659.
- **Real-time audio path**: PipeWire callbacks run on PipeWire's RT data
  thread behind lock-free ringbuffers and a dedicated audio worker, with
  no locks, allocations, or syscalls on the hot path.
- **Burst-loss recovery**: FEC blocks are sized to the latency target,
  and source and repair packets are paced out instead of sent in bursts,
  so short network fades stay recoverable.
- **Resampling**: both ends pin Roc's Speex resampler, which measures
  cleaner than Roc's builtin one at low latency targets.
- **Diagnostics**: xruns, IPC drops, and network/FEC loss are logged at
  warn, rate-limited, with drop counters.
- **Config**: `audio.latency_ms` now ranges from 50 to 2000 (was 10 to
  2000); below about 50ms streams underran constantly. A config with a
  lower value is refused as out of range.

## 0.3.1 — 2026-11-30

The wire protocol is unchanged (transport version 4), so 0.3.1 works
with 0.3.0 and 0.2.2 machines.

- **Skip a client in the focus cycle**: a per-peer `skip` option
  (`skip = true` on `[[peer]]`, default `false`) keeps a connected
  client out of the hotkey's focus cycle without disconnecting it.
  Audio keeps streaming, explicit focus from `nioxctl` or the tray
  still reaches it, and pressing the hotkey while focused on a skipped
  client moves on to the next unskipped target. Toggling `skip` applies
  live in place without resetting the peer's session.
  - **`nioxctl`**: `--skip` on `peer add`, `--skip` / `--no-skip` on
    `peer set`, and skipped state shown in `config`, `status`, and
    `watch`.
  - **Tray icon** (`niox-session`): a "Skip in focus cycle" submenu
    toggles `skip` live over the control socket, while skipped clients
    remain selectable in the focus menu (labelled `(skipped)`).
  - **Settings window** (`niox-settings`): an inline `Skip` checkbox
    in the peers table, a checkbox in the client peer form, and
    "connected, skipped" in the peer status badge.

## 0.3.0 — 2026-11-29

A desktop control surface: a tray icon, a settings window, and config
edits and hotkey capture over nioxd's control socket. The wire protocol
is unchanged (transport version 4), so 0.3.0 and 0.2.2 machines work
together.

- **Config edits over the control socket**: `nioxctl peer add|set|remove`,
  `nioxctl set <field> <value>`, and `nioxctl unset <field>` change
  nioxd's config without touching the file by hand, and apply at once
  with no restart. nioxd edits the file itself, keeping its comments and
  layout, and refuses an edit that fails validation (naming the field)
  or was made against a version of the file that has since changed.
  `nioxctl config` shows the editable settings and peers.
- **Set the hotkey by pressing it**: `nioxctl hotkey capture` waits for
  a key combination on the host's keyboards and prints its key codes,
  ready for `nioxctl set km.hotkey`. The keys pressed go nowhere else,
  and the current hotkey doesn't switch focus meanwhile.
- **Tray icon** (niox-session): fills in on the machine the keyboard
  and mouse are driving, says where focus is, and shows whether nioxd is
  running. Its menu switches focus, mutes a client's audio (until
  niox-session restarts), and toggles audio following focus. With no
  tray on the desktop, it appears once there is one.
- **Settings window** (the new `niox-settings` package): this machine's
  public key and port, its peers (add, change, remove), the hotkey (set
  by pressing it), and audio, in one window opened from the desktop's
  menu or the tray icon. nioxd checks each change, and its errors show
  next to the field; the window stays current while open, and a change
  started before someone else's edit of the config isn't saved over it.
  niox's app icon moves from niox-session to this package.
- `nioxctl status` on a client shows a host whose focus is on it ("has
  focus here"). Hosts now tell clients when focus moves to or away from
  them; an older client ignores this.

## 0.2.2 — 2026-11-28

Fixes and hardening from a whole-project review. The wire protocol
changed (transport version 4), so upgrade every machine together: a
0.2.2 machine won't connect to a 0.2.1 one, and logs the version
mismatch.

Keyboard and mouse:

- **Media keys follow focus**: the "Consumer Control" and "System
  Control" nodes a keyboard exposes next to its main one are captured
  with it, so volume, media, sleep, and power keys act on the focused
  client. Standalone nodes (the power button, the lid switch) stay with
  the host.
- **One virtual device per device class**: clients get separate
  `niox virtual keyboard`, `pointer`, and `absolute N` devices instead
  of one device with every capability, so a host's touchpad is a
  touchpad on the client and no longer makes libinput drop its keys and
  pointer motion.
- **Touchpads on clients**: absolute state (position, touches in
  progress) is synced to a client when focus moves to it, so a touch
  doesn't land at a stale coordinate and get taken for a palm.
- **Hotkey state**: a hotkey key held while nioxd starts or a keyboard
  is plugged in, or held on two keyboards at once, no longer inverts
  the hotkey for good.
- **Hot-plug** no longer stalls all input while the host's passthrough
  device is recreated.

Transport:

- **Rekeying**: sessions re-handshake every 2 minutes without
  dropping the connection.
- **Handshake hardening**: handshake initiations carry a per-peer MAC
  checked before any key exchange, and answering them is rate limited.
- Replies no longer follow the source address of an old, replayed
  datagram, and a peer's new address can't be overwritten by a stale
  DNS lookup.
- Less CPU per received datagram on a busy client.

Audio:

- A host with no output device waits for one instead of remaking each
  client's player every few seconds.
- After a PipeWire restart, a client's previous default output is still
  put back when the niox output goes away.
- Clients with a large PipeWire quantum (8192 frames, a common
  power-saving setting) are heard again.
- A latency change no longer leaves a client silent until it
  reconnects.

Config and control:

- A reload of a config without `[identity]` is refused instead of
  generating a new keypair; the first-run write follows a symlinked
  `niox.toml`.
- Peer names longer than 255 bytes, and low-order peer public keys,
  are rejected.
- One user can hold at most 16 of the control socket's 64 connections.
- **Sandboxing**: niox-session's user unit is sandboxed, and nioxd's
  tightened (`ProtectProc`, `PrivateIPC`, `UMask=0077`).

## 0.2.1 — 2026-11-27

- **Lip sync on clients**: the "niox → host" output now reports the
  delay its audio picks up on the way to the host, so video players
  (mpv, VLC, Firefox, Chromium, and others that ask the sound server)
  hold video back to match, instead of showing it about 200ms before
  the sound. It starts at the latency target and follows the measured
  latency once the host reports it, including the host's own output
  path (its sound server's buffering and the output device, which is
  tens of milliseconds, and more on Bluetooth).

## 0.2.0 — 2026-11-27

Audio: clients' system audio plays on the host.

- **niox-session**, a new per-user service (`systemctl --user`) in its
  own package, `niox-session`, so keyboard/mouse-only installs don't
  need libroc or libpipewire. It's enabled for every user on install and
  starts for members of the `niox` group. It needs PipeWire as the
  user's sound server (with WirePlumber), and depends on it, so on a
  machine running PulseAudio, installing it switches that to PipeWire.
- **Audio from clients to the host**: on a client, a "niox → host"
  output becomes the default while the host is connected, so it works
  with no speakers attached. Its audio is encoded with Roc (with
  forward error correction) and carried over nioxd's encrypted session
  with the host, which plays it to its default output. If niox-session
  stops or crashes, the client's audio goes back to its own output.
- **Mixing**: a host plays every client at once (`always-mix`), or only
  the one with keyboard/mouse focus (`follow-focus`).
- **Config**: an `[audio]` table in `niox.toml` (`enabled`, `mode`,
  `latency_ms`), applied by reload like the rest.
- **Active seat**: with more than one user running niox-session, the
  user active at the machine's seat gets the audio.
- **Headless hosts** run niox-session under a lingering user in the
  `niox` and `audio` groups (see the README).

## 0.1.0 — 2026-11-26

First release: keyboard/mouse sharing between Linux machines on a LAN.

- **nioxd**, a system service that runs from boot, so it works at the
  login screen and on a host with nobody logged in. The host captures
  its keyboards and mice from evdev and forwards them to the focused
  client, which replays them through a uinput virtual device.
- **Encrypted transport**: Noise KK (X25519, ChaChaPoly, BLAKE2s) over a
  single UDP port (4777), with anti-replay, keepalives, and automatic
  re-handshake when either side restarts or the network drops.
- **Multiple clients**, with focus cycled by hotkey (NKMS's defaults,
  Left Meta + Grave. Held keys are released on focus change and disconnect, so
  nothing gets stuck down.
- **Hot-plug**: input devices added or removed mid-session are picked up
  without a restart.
- **Config** in `/etc/niox/niox.toml`, with peers paired by hand by
  public key. The keypair is generated on first start. `systemctl reload
  nioxd` or `nioxctl reload` applies hotkey and peer changes live.
- **nioxctl**: `status`, `pubkey`, `focus <target>`, `reload`, and `watch`
  over nioxd's control socket (`/run/niox/niox.sock`, group `niox`).
- **Packaging**: an RPM for Fedora (with a firewalld service) and a
  `.deb` for Debian, both built by `./build.sh`. Installing enables
  and starts nioxd, and upgrades keep the config and keypair.
