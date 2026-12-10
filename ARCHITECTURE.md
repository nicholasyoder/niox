# niox — Network I/O Exchange

## Purpose

niox lets a single **host** machine — the one with your keyboard, mouse, and
(eventually) other physical I/O plugged in — control and exchange input,
audio, and eventually video with one or more **client** machines over the
LAN. It's the successor to two earlier projects:

- **[NKMS](https://github.com/nicholasyoder/nkms)** (Python) — one host drives many
  clients' keyboard and mouse, cycling focus between them on a hotkey.
- **audio-switcher** (Go, never published) — many clients' audio mixes
  together onto one hub's speakers.

niox unifies these into one system, in one language, with a shared security
and control model, and leaves room to add video/graphics later without
another rewrite.

Unlike compositor-level KVM tools (Deskflow/Input Leap, lan-mouse), niox
works at the evdev/uinput layer. That makes it independent of X11 vs.
Wayland and of the desktop environment, and lets it work at the login
screen before anyone has logged in.

## Terminology

- **Host** — the machine with the physical keyboard/mouse (and later,
  screen) attached; the thing you're actually sitting at.
- **Client** — a machine being controlled/fed by the host.
- **Focus** — which client (or the host itself) currently owns the
  keyboard/mouse, cycled via hotkey exactly as in NKMS today.
- **Subsystem** — one data type niox moves across the network: `km`
  (keyboard/mouse), `audio`, `clipboard`, and later `video`.

## Design principles carried forward

- **Manual configuration, no discovery/signaling machinery.** Both old
  projects deliberately chose manual IP config over mDNS/auto-discovery, and
  audio-switcher's cross-platform research explicitly favored
  per-platform custom transports over WebRTC to avoid ICE/SDP complexity.
  niox keeps that bias: config files list peers by address, nothing is
  auto-discovered.
- **The input hot path never crosses a privilege or IPC boundary.** NKMS
  already gets this right by running capture-and-send in one root process;
  niox preserves it explicitly (see "Privilege model" below) even as more
  subsystems and an IPC layer are added.
- **KM never depends on a user session.** Keyboard/mouse must work at the
  login screen and on a headless host with nobody logged in, as NKMS's
  system service does today. Anything that needs a user session (audio,
  clipboard, later video) is layered on top and optional.
- **No infrastructure beyond the niox binaries themselves.** Encryption,
  control, and UI are all embedded rather than depending on an external
  daemon, tunnel, or virtual network interface — important for headless
  hosts.

## Components

```
┌─────────────────────────── host machine ────────────────────────────┐
│                                                                      │
│  ┌─────────────────────┐   control + data    ┌─────────────────────┐ │
│  │  nioxd              │  (UDS, socketpairs) │  niox-session       │ │
│  │  (root, system unit)│◄───────────────────►│  (user session,     │ │
│  │                     │  session connects;  │   optional)         │ │
│  │  - owns config      │  nioxd runs fine    │                     │ │
│  │  - evdev capture    │  without it         │  - audio capture/   │ │
│  │  - hotkey/focus     │                     │    mix/mux          │ │
│  │    detection        │                     │  - clipboard sync   │ │
│  │  - Noise-encrypted  │                     │  - reacts to focus  │ │
│  │    UDP send         │                     │    events           │ │
│  │    (KM hot path)    │                     │  - tray icon        │ │
│  └─────────┬───────────┘                     └─────────────────────┘ │
└────────────┼─────────────────────────────────────────────────────────┘
             ▲ KM, audio, clipboard (all Noise/UDP via nioxd)
             ▼
┌─────────────────────────── client machine ───────────────────────────┐
│  ┌─────────────────────┐   control + data    ┌─────────────────────┐ │
│  │  nioxd              │◄───────────────────►│  niox-session       │ │
│  │  (root, system unit)│                     │  (user session,     │ │
│  │  - owns config      │                     │   optional)         │ │
│  │  - Noise-encrypted  │                     │  - audio capture    │ │
│  │    UDP receive      │                     │  - clipboard sync   │ │
│  │  - uinput write     │                     │  - tray icon        │ │
│  │    (KM hot path)    │                     │                     │ │
│  └─────────────────────┘                     └─────────────────────┘ │
└──────────────────────────────────────────────────────────────────────┘
```

Every machine runs `nioxd`. Role is config/runtime state, not a
build-time distinction, matching NKMS's existing `Mode: Server|Client`
approach. `niox-session` is only needed for the features that require a
user session.

### Privilege model (Linux)

- `nioxd` runs as root under a **system** systemd unit, started at
  boot, so KM works before login (typing the password on a client's login
  screen) and on headless hosts.
- `niox-session` runs unprivileged under a `systemctl --user` unit, because
  audio needs the logged-in user's PipeWire session. On a headless host
  that wants niox-session features, it runs under a lingering user
  (`loginctl enable-linger`).
- nioxd never depends on niox-session. If niox-session is missing,
  crashed, or restarting, KM is unaffected.

### `nioxd` (privileged)

- The only component that needs elevated privileges: `evdev` device access
  and `uinput` device creation.
- **Owns the config file** (`/etc/niox/niox.toml`, root-owned `0600`),
  including the machine's identity keypair. Applies changes on reload
  (SIGHUP / `systemctl reload`) without dropping sessions unnecessarily.
- On the sending side (host, KM-focused on some client): grabs input
  devices, detects the switch hotkey, and **sends the resulting event
  stream directly** over an encrypted UDP socket. On the receiving side
  (client): receives that stream and writes it to a local `uinput` device.
- Deliberately fat: capture/receive, encryption, and network I/O all live
  in this one process so the KM hot path never makes a local IPC hop.
- Serves the local control socket: publishes focus changes and status to
  any connected niox-session or nioxctl, and accepts low-frequency control requests
  (switch focus, reload, config edits).

### `niox-session` (user session, optional)

- Owns everything that needs the user's desktop/audio session rather than
  root: audio capture/playback (PipeWire/PulseAudio), clipboard sharing
  (Wayland/portal/X11), and later video capture/encode.
- Subscribes to nioxd's **focus events** and reacts by adjusting the
  audio mixer (mute non-focused clients in "follow focus" mode, or leave
  everything mixed in "always mix" mode — selected in config).
- Shows the tray icon (see "Control plane" below). Config edits are
  sent to nioxd over IPC rather than written directly.
- Learns everything from nioxd: it subscribes on the control socket and
  keeps a view of focus and each peer's name, role, and connection, which
  is the config slice it needs (nioxd's config file is root-only, and
  niox-session never reads it). Subsystems add their settings to the
  status nioxd publishes: `[audio]` and `[clipboard]` live there, and a
  reload that changes either reaches niox-session as a status event.
- When nioxd isn't there (stopped, restarting, not yet started), it
  retries with backoff (250ms doubling to 5s), logging an outage once,
  and reports whatever changed while it was away when the new snapshot
  arrives. A user outside the `niox` group can't use the socket, so its
  user unit only starts for members (`ConditionGroup=niox`).
- **Audio and clipboard go through nioxd.** niox-session never holds a
  Noise session or key: the identity key stays root-only, each peer still
  has exactly one key, port, and session, and user-session subsystems
  inherit KM's liveness and re-handshakes. niox-session asks for an audio
  channel and a clipboard channel on its control connection, and nioxd
  answers each by passing one end of a `SOCK_SEQPACKET` socketpair
  (`SCM_RIGHTS`); each packet on it is one subsystem body behind the
  peer's configured name (naming the destination going out and the source
  coming in). Audio and clipboard use separate socketpairs (built from the
  same channel type in `niox-ipc` and generic relay in `nioxd`), so a
  large clipboard transfer never fills audio's buffer or delays real-time
  audio, and the two engines run on independent threads. Each channel
  lasts exactly as long as that control connection, so a crashed
  niox-session frees it with nothing left in `/run/niox`. nioxd forwards
  both ways without ever blocking: outbound packets are sealed and sent as
  `Subsystem::Audio` or `Subsystem::Clipboard`, and inbound ones are
  written to the channel from the transport's driver thread with a
  non-blocking send, dropped if niox-session has fallen behind (Roc
  conceals audio loss; clipboard's reliable layer retransmits). Outbound
  packets are read on a thread of nioxd's own per channel and sent from
  there. The extra local hop costs microseconds.
- **One niox-session gets the session channels: the active seat's.** More
  than one can be connected (fast user switching, or a lingering user
  plus a desktop login). nioxd identifies each connection's user with
  `SO_PEERCRED` and grants the audio and clipboard channels to the user
  active on `seat0` (`ACTIVE_UID=` in `/run/systemd/seats/seat0`, no
  D-Bus needed), moving them when the active user changes. Only that
  user's session owns the active desktop and audio devices anyway, since
  logind gives device access to the active session. When the active user
  has no niox-session asking (nobody active, as on a headless host with a
  lingering user; a login screen, whose user runs none; or a user outside
  the `niox` group), the first to ask gets the channel and keeps it until
  it disconnects or the active user's niox-session asks. nioxd rereads
  the seat every half second while anyone is asking.

### Local IPC (nioxd ↔ niox-session / nioxctl)

- Unix domain socket at `/run/niox/niox.sock`. **nioxd listens**;
  `niox-session` and the `nioxctl` CLI connect as clients.
- Access is restricted by file permissions: root-owned, group `niox`,
  mode `0660`. Membership in the `niox` group is the access boundary.
  Peer credentials (`SO_PEERCRED`) can further restrict which requests a
  given caller may make. nioxd serves at most 64 connections, and at
  most 16 for any one uid but root, so one group member can't take
  them all and lock out `nioxctl` or a restarting niox-session.
- Protocol: newline-delimited JSON, matching the style NKMS already uses
  for its network protocol. Message volume is low (focus changes, config
  reloads, status) so there's no reason to reach for a binary format or
  protobuf here. Details are in `niox_ipc::protocol`:
  - Requests carry a `cmd` (`status`, `focus`, `subscribe`, `reload`,
    `audio`, `clipboard`, `config`, `edit`, `capture_hotkey`), and each
    gets exactly one reply, in order (`status`, `ok`, `reloaded` listing
    what changed, `config`, `edited`, `hotkey`, or `error` with a message).
  - `config` returns the config file's editable part (everything but
    the private key) and its revision, a hash of the file. `edit`
    carries a list of changes (add, change, or remove a peer; set or
    unset a `[niox]`, `[transport]`, `[km]`, `[audio]`, or `[clipboard]`
    field),
    applied all or none, and the revision they were made against. A stale
    revision, or a result that fails validation, is refused with the file
    untouched; the error names the field (`field`) or says it was stale
    (`stale`). Otherwise the reply is `edited`, with the new revision and
    what the reload changed (see "Control plane").
  - `capture_hotkey` is answered `hotkey`, with the evdev codes of the
    next key combination pressed on the host's keyboards, once all its
    keys are up; or an error after its timeout (10s by default, at most
    60s) or on a machine that hosts no clients. The capture is
    cancelled if the connection closes first.
  - `audio` and `clipboard` ask for the audio or clipboard channel and are
    answered `ok`. Then, for as long as the connection is open, an `audio`
    or `clipboard` event says whenever it gets that channel (the fd comes
    with that line) or loses it.
  - `subscribe` replies with a status snapshot, then sends an `event`
    line for every change: `focus` (where focus moved), `peer` (one
    peer's new status), or `status` (the full status, when something
    structural such as the peer list changed). Events and replies share
    the connection; anything that isn't an `event` is a reply. A focus
    target is `"host"` or `{"client": "<name>"}`.
  - Readers ignore fields they don't know, so fields can be added freely;
    the status carries a protocol version for breaking changes.
- nioxd mirrors its status in a `niox_ipc::Publisher` and updates it as
  things happen; the socket answers from that mirror and turns its
  changes into events, so serving it never takes the KM locks. Publishing
  never blocks: a subscriber that falls behind is disconnected. The
  socket is bound under a temporary name and renamed into place once its
  group and mode are set. If the `niox` group doesn't exist it's
  root-only, and if the socket can't be served at all nioxd logs it and
  runs KM anyway.
- **Never carries per-event KM data.** If a future change would put
  individual mouse/key events on this channel, that's a sign the design
  has drifted from the "hot path stays inside the privileged process"
  principle and should be reconsidered.

## Network protocol & security

- **Transport**: UDP for KM (unreliable, low-latency — a dropped or
  stale mouse-move should never be retransmitted). Audio uses Roc
  (FEC, clock-drift correction) for encoding/decoding, with its packets
  carried over niox's own encrypted transport rather than Roc's built-in
  sockets (see "Audio protocol" below). Clipboard uses a bounded-window
  reliable chunk protocol over the same encrypted UDP transport (see
  "Clipboard protocol" below), avoiding a second socket, key, or firewall
  port. Video, when it exists, will pick per-platform based on
  capture/encode constraints.
- **Encryption/auth**: a Noise protocol handshake (via a vetted library,
  `snow` — not hand-rolled crypto primitives) performed per
  host↔client session, followed by per-packet ChaCha20-Poly1305 AEAD
  encryption. This is the same class of scheme WireGuard/Tailscale/syncthing
  use, but embedded directly in niox's own sockets rather than requiring an
  external tunnel, virtual network interface, or separate daemon.
  Per-packet cost is microseconds of CPU time with zero added round-trips.
- **Wire format** (`niox-transport`; full table in its crate docs):
  datagrams of at most 1280 bytes (the IPv6 minimum MTU) with a
  version/type prefix. The version (also in the handshake's prologue)
  covers the subsystems' bodies too, so it's bumped when KM's or audio's
  messages change incompatibly, and mismatched peers never get a
  session (the receiver warns, rate-limited, once per source). A
  two-message KK handshake exchanges each side's
  session index; the init also carries a timestamp, and a responder only
  accepts an init newer than the last one it accepted from that peer, so
  a captured init can't be replayed. The init names no peer, so it ends
  in a MAC keyed per peer pair from the static-static DH
  (`BLAKE2s("niox mac" || DH(s_local, s_peer))`, computed when the peer
  is added), as WireGuard's `mac1`: only the two peers can make it, it
  names the sender, and checking it needs no DH, so forged inits cost a
  few keyed hashes instead of two DHs per peer. Inits that pass are
  answered at most 20 a second (burst 20) across all peers, which bounds
  what replayed genuine inits can cost. Data datagrams carry the receiver's
  index and an explicit counter (the AEAD nonce), so each decrypts on its
  own whatever was lost or reordered, and a 1984-counter sliding window
  drops duplicates. As in WireGuard, the cleartext header isn't AEAD
  associated data (snow's stateless mode has none); every field is still
  bound, because the counter is the nonce and a changed index selects
  keys that won't open the datagram. The first plaintext byte names the
  subsystem (`km`, `audio`, `clipboard`), so all subsystems share one
  session per peer; an empty payload is a keepalive. Adding a new
  subsystem byte doesn't bump the transport version: an older peer drops
  unknown subsystem bytes without breaking KM or audio.
- **Sessions and liveness** (`niox_transport::Endpoint`): one UDP socket
  per nioxd (dual-stack) serves every configured peer, and a driver
  thread owns all handshake and timer state. Senders on any thread
  encrypt and send directly on the shared socket; received datagrams are
  decrypted and handed to a handler on the driver thread, with no channel
  hop. Each side sends a keepalive after 1s without sending anything, and
  declares a peer down after 3.5s without hearing from it. While a peer
  is down, both sides send handshake inits with backoff (250ms doubling
  to 2s), so either side restarting, or a network drop, recovers on its
  own using the same configured keys; no re-pairing is needed, since
  trust lives in config, not in session state. A restarted peer
  handshakes on startup, so the other side replaces its stale session
  without waiting for it to time out. The responder treats a new session
  as unconfirmed until the first authenticated datagram arrives on it.
  If both sides initiate at once, the lower public key's init wins.
  While down, answering the peer's init doesn't abandon this side's own
  handshake; whichever completes first is taken, so a replayed init
  (which never confirms) doesn't delay reconnecting. Sessions rekey
  every 2 minutes, as in WireGuard, so one session key read from memory
  only decrypts that much recorded traffic: the session's initiator
  sends an init naming the session it replaces, and if the responder
  still has it, the response says so and both sides swap the new session
  in without reporting the peer down and up (KM sees nothing). The old
  session keeps receiving until shortly after the peer is first heard on
  the new one. A handshake naming a session the other side no longer
  has is from (or to) a restarted peer, and is reported as down then
  up.
  Replies follow the source of a peer's newest authenticated datagram,
  so a peer whose IP changed keeps working. One arriving behind a newer
  one, or on a replaced session after the peer was heard on the new
  one, moves nothing: it may be a captured datagram resent from
  elsewhere. Subsystems get per-peer up/down events.
  Peers can be added, removed, and updated (name, address) while the
  endpoint runs, for config reloads, leaving every other session
  untouched. Peer ids are never reused, so a stale id can't reach a
  different peer. On the test VMs, round trips take about 50µs (p50), and one sending
  thread manages about 1 Gbit/s.
- **KM protocol** (`niox-km`; message layout in its `wire` module):
  - *Ordering.* Each evdev frame (the events up to a `SYN_REPORT`) is
    one datagram, so a frame is never split or reordered internally; the
    receiver appends the `SYN_REPORT`. Frames also carry a per-session
    sequence number. LAN reordering is rare, but when a frame arrives
    after a newer one, the client plays only its key releases: replaying
    a stale press could leave a key stuck down, and a stale motion is
    worthless, while a release can only un-stick a key. Lost frames are
    never resent.
  - *Device classes.* Input plays into one virtual device per class:
    every keyboard shares one, every relative pointer shares one, and
    each absolute device (touchpad, tablet, touchscreen, a VM's absolute
    mouse) gets its own, up to 16 (identical ones, like the same device
    plugged back in, share one). Anything with an absolute position
    (`ABS_X`, `ABS_Y`, or their multitouch counterparts) is absolute,
    then anything with relative motion (`REL_X`, `REL_Y`) or a mouse
    button is a pointer, and the rest are keyboards; other axes, like a
    media-key node's `ABS_VOLUME` and `REL_HWHEEL`, don't decide it.
    Capabilities are unioned only
    within a class: one device carrying a touchpad's `ABS_MT_*`,
    `BTN_TOOL_FINGER`, and `INPUT_PROP_BUTTONPAD` alongside a keyboard
    and mouse is classified by libinput as a touchpad, which then drops
    its keys and relative motion, and absolute ranges from different
    devices would widen each other. Every KM message names its class.
  - *Capabilities.* The host sends each class's union of its captured
    devices' capabilities (event codes as bitmaps, absolute-axis ranges,
    input properties) to each client when its session comes up and
    whenever they change, resending with backoff (250ms doubling to 2s)
    until acknowledged; each class has its own generation and
    acknowledgment. The keyboard and pointer classes are always sent,
    even empty. A client recreates a class's virtual device only if its
    capabilities grew, and keeps the union. A client joins the focus
    cycle once it has acknowledged every class in the current session; a
    class added later (a touchpad plugged in) doesn't take it out.
  - *Focus.* The hotkey state machine is NKMS's, with two fixes (see
    `niox_km::Switcher`). Focus cycles host → each ready, unskipped
    client in config order → host, tracked by identity so clients
    joining and leaving never move it to a different machine. A client
    with `skip = true` stays connected (audio and explicit focus still
    reach it, and pressing the hotkey leaves it for the next unskipped
    target) without being visited by the hotkey. If the focused client
    drops, focus returns to the host. A client is told when focus moves
    to it or away from it (a numbered focus message, resent like
    capabilities until acknowledged, so a late resend can't undo a
    newer one), and its status shows which hosts have their focus on
    it; a new session starts without focus. A client that predates
    these messages drops them and never acknowledges, which costs one
    small resend every 2s and nothing else, so the transport version
    is unchanged.
  - *Held keys.* The host tracks which keys are down on each target.
    When focus leaves a target, everything held there is released, and
    a key's later repeats and release never reach a target that didn't
    see its press. A client releases everything its host left held when
    the session drops.
  - *Absolute state.* The kernel drops an `EV_ABS` value that hasn't
    changed (per slot, for multitouch), relative to the host's own
    device, so a target that missed earlier frames would keep stale
    values. The host keeps each absolute class's axis and slot values
    (`niox_km::AbsoluteState`), seeded at grab from `EVIOCGABS` and
    `EVIOCGMTSLOTS`, and sends the focused target a frame setting them
    all before its first frame in that class: when focus moves to it,
    and when its device may be new (a capabilities ack, a recreated
    passthrough device, a newly grabbed device). The sync leaves every
    slot empty, as a held key isn't pressed on the new target, and a
    target losing focus has its touches in progress ended.
  - *Devices* (`niox_km::device`). Keyboards and mice are found by
    NKMS's heuristic (`BTN_LEFT`, or both `KEY_A` and `KEY_Z`), skipping
    niox's own `niox virtual …` devices. Other nodes of the same
    physical device that have keys are captured with them: the
    "Consumer Control" and "System Control" nodes carrying a USB
    keyboard's media and power keys. A physical device is the node's
    `phys` without its trailing `/inputN`, plus its `uniq` (Bluetooth
    devices share the adapter's `phys`); the sysfs parent can't serve,
    since a keyboard's interfaces have different ones and every uinput
    device has the same. Standalone nodes such as the power button and
    lid switch share no `phys` with a keyboard and stay with the host.
    A keyboard plugged in after its companion nodes picks them up then.
    Each is grabbed
    exclusively with its own capture thread, which tags its frames with
    the device's class. Before grabbing, capture
    waits (bounded) for held keys to be released, since a grab swallows
    their releases and would leave them stuck down locally. Capabilities
    cover only what uinput replays: keys, relative and absolute axes,
    `EV_MSC`, switches, and input properties; never `EV_REP`, since the
    source's repeats are forwarded and the virtual device would add its
    own. After a `SYN_DROPPED`, capture discards through the next
    `SYN_REPORT` and emits whatever releases and presses bring its key
    state in line with the kernel's, then its axis values; an unplugged device ends with
    releases for everything it had down. New devices are found by
    listening to the kernel's uevents (`NETLINK_KOBJECT_UEVENT`, the
    stream udevd itself reads), so hot-plug needs neither libudev nor
    udevd; by the time the kernel announces an input device, devtmpfs
    has created its node.
  - *In nioxd* (`crates/nioxd/src/km`). Each peer is handled by its
    configured role: for `client` peers this machine is the host, and
    grabs its keyboards and mice (playing them on a local passthrough
    device while focus is home). A devices thread grabs each at startup
    and as it's plugged in, starting it with no devices at all if need
    be. Each class's capabilities, sent to clients and used for that
    class's passthrough device, are the union of every device in the
    class seen since startup, so they only grow; a device that adds
    something recreates its class's passthrough device and resends that
    class's capabilities, and an unplugged device changes nothing. The
    new passthrough device is built, and the old one destroyed, outside
    the lock the capture threads share, so input keeps flowing while it's
    replaced. For
    `host` peers it creates
    a virtual device per host and class once that class's capabilities
    arrive. A
    machine can be both. On the host, each capture thread runs read →
    hotkey/focus → encrypt → send under one lock shared with the
    transport handler and a timer thread (capabilities resends; it
    sleeps until one is due), so
    frames reach a client in sequence order. On the client, the transport
    driver thread runs receive → decrypt → uinput write. That write goes
    through `niox-km`'s `Playback` trait (create, remove, and play into
    one class's device), so the same client loop (`niox-km`'s `Hosts`)
    drives uinput in nioxd (`UinputPlayback`) and Quartz in niox-mac
    (`QuartzPlayback`). On an orderly
    stop the host first releases whatever is held on the focused client.
  - *Cleanup.* The kernel drops a grab and destroys a uinput device
    when its descriptor closes, so any process exit (even `SIGKILL`)
    cleans up. Within a running process, device threads share a
    `Stop`; a guard triggers it if a thread panics, so a panic never
    leaves other threads holding grabs with nothing replaying them.
- **Audio protocol** (`niox-audio`; the Roc bindings are `niox-roc`):
  - *Roc without its sockets.* Roc 0.4's networkless pipeline
    (`roc_sender_encoder` / `roc_receiver_decoder`), bound with bindgen
    against the system libroc (Fedora's `roc-toolkit`), does everything
    but the network: packetizing, FEC, resampling, clock-drift
    compensation, loss concealment, and latency tuning. Its packets
    travel as `Subsystem::Audio` bodies, so audio gets the transport's
    authentication, encryption, liveness, and re-handshakes, with no
    second socket or key.
  - *Framing.* Each body is one Roc packet behind a channel byte: source,
    repair (FEC), report (the sender's RTCP), or feedback (the
    receiver's RTCP). RTCP flows both ways on one Roc interface, so the
    byte also says which end of the stream a packet is for. One more
    channel, delay, is niox's own rather than Roc's: the receiver's
    playback delay (a `u32` of microseconds), sent back to the sender
    once a second (see *Latency* below). niox adds no
    ordering or retransmission of its own; Roc's RTP sequence numbers,
    jitter buffer, and FEC deal with loss and reordering.
  - *Format.* Frames are 32-bit float at any rate; on the wire Roc uses
    its built-in 16-bit PCM at 44.1 kHz and converts both ways. Both
    ends' resamplers are SpeexDSP at medium quality: through the round
    trip, under 300 ppm of clock drift, it measured 88 dB SNR on a 1 kHz
    tone and 78–81 dB on 12 kHz at latency targets from 50ms to 200ms.
    That's Roc's own default at those targets, but it's pinned: for
    lower ones Roc picks its builtin resampler, which measured about
    50 dB. The high profile bought 0–4 dB for four times the CPU. A 48 kHz wire, registered by `niox-roc` under
    payload types of its own (`roc_context_register_encoding`; libroc
    0.4 carries it as big-endian 16-bit PCM too), would skip the 44.1 kHz
    round trip and halve Roc's CPU, and decoders accept it, but senders
    don't use it: the decoder resamples anyway to follow clock drift,
    and Speex at a ratio near 1:1 glitches whenever the latency tuner
    moves it (a transient about 30 dB under the signal a few seconds into
    every stream and now and then after). A packet must fit one datagram
    (1246 bytes after the channel byte), which caps a stereo packet at
    about 6.7ms of audio; the default is 5ms (902-byte packets). libroc
    silently drops packets bigger than its context's maximum, so an
    encoder whose packets could exceed it is refused up front.
  - *FEC, pacing, and latency.* Reed-Solomon FEC (`RS8M`) sized to the
    configured latency target: `RS8M(18, 10)` at the default 200ms target
    (90ms block, 55.6% redundancy), scaling down through `(12, 8)`,
    `(8, 5)`, and `(6, 3)` for lower latency targets (down to the
    config's 50ms minimum) so repair packets always finish with headroom
    inside the budget (Roc's receiver
    auto-detects block dimensions from the FECFRAME headers, keeping this
    wire-compatible with older hosts). Outgoing packets pass through a
    per-peer pacer on the audio worker thread: source packets from
    multi-packet PipeWire capture quanta are smoothed to 5ms spacing
    (capped against large power-saving quanta), and each block's repair
    packets are separated from its source tail (15ms at 200ms latency) and
    paced 5ms apart across the start of the next block while RTCP reports
    go out immediately. This caps wire bursts at ~2 audio packets per tick
    and spreads LAN/Wi-Fi burst drops across adjacent FEC blocks (libroc
    0.4's `packet_interleaving` is exposed in `niox-roc` but left off for
    `RS8M`, since it only shuffles within one block and dumps the whole
    block in a single burst).
  - *Restarts.* A restarted sender starts a new RTP stream; the decoder
    drops the old session about 200ms after it goes quiet and picks up
    the new one by itself.
  - On the test VMs, a stereo stream with default FEC measures about
    198ms end to end at Roc's default latency target, and about 317
    datagrams/s (2.4 Mbit/s).
  - *In niox-session* (`niox_audio::Engine`, a PipeWire main loop on a
    thread of its own, via `pipewire-rs`). It runs a plan worked out
    from the view: while it holds the audio channel, niox is on, and
    `[audio]` is enabled, it sends to every *connected* host and plays
    every client; otherwise the plan is empty (so turning niox off
    takes the sink and the players down).
    - *The niox sink.* While there's a host to send to, niox-session
      connects a stereo 48 kHz `Audio/Sink` stream (`niox_sink`, "niox →
      host"). Apps play into it as into any output, so it works with no
      audio hardware at all. It's a stream of the process rather than a
      lingering `null-audio-sink` object, so it can't outlive
      niox-session. It becomes the default output through the `default`
      metadata's `default.configured.audio.sink`, the key `pactl
      set-default-sink` and desktop sound settings write. When the sink
      goes away cleanly (host gone, audio disabled, channel revoked,
      `SIGTERM`), the previous value is put back unless the user chose
      another output meanwhile. That value is kept across connections
      to PipeWire: after a PipeWire restart WirePlumber restores the key
      as the niox sink, and the sink, made again, still puts back what
      it first replaced (a key naming anything else then is the user's
      newer choice). After a crash of niox-session the key names a sink
      that no longer exists, so WirePlumber falls back to the best real
      output and moves playing streams there, and picks the niox sink
      again once niox-session restarts. A host that's down takes the
      sink with it, so a laptop away from its host plays locally.
    - *Latency.* Audio played into the sink is heard on the host about
      200ms later. To let players keep video in step (lip sync), the
      sink's input port carries a `Latency` param with that delay, as
      PipeWire's tunnel sinks do. PipeWire adds it to the delay every
      stream into the sink is told about (pipewire-pulse's
      `pa_stream_get_latency` included), and players hold video back by
      it. It starts at the latency target (the client's own, which
      matches the host's unless they're configured differently). Once
      Roc's feedback reports the measured end-to-end latency, it
      switches to that plus the host's playback delay, and follows it
      when it moves by 15ms or more (the longest of the hosts', with
      several). Roc's latency stops where the host's worker reads the
      decoder, so once a second each player on the host measures the
      rest of the way (`pw_stream_get_time_n`: the graph's delay to the
      output device, which counts its quantum, filters, and the device's
      own latency, a Bluetooth output's included, plus the frames in the
      stream's resampler and the player's playback ringbuffer) and sends
      it to its client on the delay channel. A measured value outside 1ms–5s is taken for clocks that
      disagree (Roc's measure assumes synced clocks) and ignored. Apps
      that ignore reported latency still hear the full delay.
    - *Pauses.* PipeWire only runs the sink while something plays into
      it, so captured audio comes in bursts. Sending stops in the gaps,
      and after a gap of more than 100ms each host gets a fresh encoder
      (a new RTP stream) rather than one that jumps ahead in time.
    - *Players.* On a host, the first audio from a client makes its
      receiver and a playback stream ("niox: <client>") into the default
      output, which PipeWire mixes with everything else. A player whose
      client has sent nothing for 5s is removed, so an idle client
      doesn't keep the host's output awake. With no output at all (no
      sound card, and no pipewire-pulse to add its "Dummy Output"), the
      player waits for one instead (`node.linger`, so WirePlumber doesn't
      fail the stream), dropping the client's audio until it's linked
      and logging one warning after 5s; it isn't idle while it waits, so
      the client's audio doesn't remake it every few seconds. A new
      latency target remakes the players.
    - *Mixing and focus-follow.* Each client has its own player, so
      PipeWire mixes them; niox's part is a gain per client, 1 or 0. In
      `always-mix` every client plays. In `follow-focus` the plan mutes
      every client but the one with keyboard/mouse focus (all of them
      while the host has it), recomputed on every focus event. A muted
      client's audio is still received and decoded, and its player keeps
      running silent, so unmuting is immediate, with no new stream for
      Roc to pick up. Gain changes fade over 20ms rather than clicking.
    - *Real-time PipeWire path.* Both `niox_sink` and host players run
      their `process()` callbacks on PipeWire's realtime data thread
      (`StreamFlags::RT_PROCESS`), decoupled from Roc and IPC by lock-free
      SPSC stereo ringbuffers (`StereoRing`). The RT callbacks take no
      locks, make no allocations or syscalls, and record xrun/overrun
      diagnostics atomically; players apply their 20ms mute fader right on
      the RT thread from an atomic mute flag so focus switches take effect
      immediately. A dedicated worker thread drains `niox_sink`'s capture
      ringbuffer into Roc encoders and keeps each streaming player's
      playback ringbuffer topped up (at least 30ms / two quanta) from its
      Roc decoder, sending outgoing packets through `AudioChannel::try_send`
      with scatter-gather `sendmsg` (zero per-packet allocation) and
      parking on a condvar when no stream is streaming. The PipeWire main
      loop thread handles only control work (plan changes, stream
      lifecycle, metadata, 1s timers, and polling RT diagnostics), so it
      never contends with `process()`. A reader thread passes the
      channel's incoming bodies to the streams. If PipeWire isn't running,
      or restarts, the engine reconnects with backoff (1s doubling to 10s)
      and reapplies the plan.
- **Clipboard protocol** (`niox-clipboard`, run inside `niox-session`):
  - *Scope and MIME types.* Shares the `CLIPBOARD` selection (Ctrl+C /
    Ctrl+V) only — not `PRIMARY` (middle-click), which `org.freedesktop.portal.Clipboard`
    does not expose and which is noisy to sync on every mouse highlight.
    Only a strict allowlist of portable MIME types is offered and
    accepted: `text/plain;charset=utf-8`, `text/plain`, `text/html`,
    `image/png`, `image/jpeg`, `image/webp`, `image/gif`, and
    `image/svg+xml` (X11 maps `UTF8_STRING` to `text/plain;charset=utf-8`,
    falling back to `STRING` on read). Everything else is dropped on both
    ends — including desktop-private hints, X11 meta-targets (`TARGETS`,
    `TIMESTAMP`, `MULTIPLE`, `SAVE_TARGETS`), uncompressed bitmaps
    (`image/bmp`, `image/tiff`), and local file lists (`text/uri-list`,
    `x-special/gnome-copied-files`, `application/x-kde-cutselection`),
    which would paste broken or wrong local paths on another machine.
    Payload size is capped by `[clipboard] max_size_mb` (default 16 MiB,
    range 1–64 MiB), enforced on both sender and receiver.
  - *Lazy pull and star relay.* Always synced across all connected peers
    regardless of KM focus, but **data is fetched only on paste**. When a
    local app takes the clipboard, `niox-session` filters its MIME types
    through the allowlist, assigns a new `offer_id`, and sends a tiny
    `Offer` message (metadata only, fits in one datagram) to its
    connected peers; no payload bytes cross the LAN until an app (or a
    local clipboard manager) asks to paste one MIME type. Clients talk to
    their connected host(s), and a host both claims its own clipboard and
    relays offers and clears to every other connected client (recording
    the source client). When Client B pastes an offer originated by
    Client A, Client B sends `Request` to the host, which serves from its
    cache if already fetched or forwards the request upstream to Client A
    (coalescing concurrent requests for the same `(offer_id, mime_type)`).
    Each machine caches fetched `(offer_id, mime_type)` payloads while
    that offer remains active (cleared as soon as a newer offer replaces
    it), so repeated pastes — or a clipboard manager pulling immediately
    followed by Ctrl+V — cost zero extra round trips. Nothing is pushed
    automatically when a peer connects, avoiding startup overwrite races;
    disconnecting a peer clears any active offer sourced from it and
    aborts its in-flight transfers.
  - *Loop prevention.* Two layers prevent ping-pong loops. First, each
    desktop backend suppresses selection-change events caused by our own
    selection ownership (Wayland source identity, portal
    `session_is_owner`, X11 owner window ID). Second, because desktop
    clipboard managers such as KDE Klipper may immediately read a remote
    offer and re-claim ownership with the exact same bytes, a local
    ownership change shortly after setting a remote offer with matching
    MIME types is checked against a BLAKE2s digest of the cached remote
    content and ignored if identical. Relayed offers are never echoed back
    to the peer that sent them.
  - *Wire format and reliable transfer.* All messages travel as
    `Subsystem::Clipboard` bodies (≤ 1247 bytes), driven by a pure,
    socket-free state machine in `niox-clipboard`:
    - *Control messages* (one datagram each): `Offer` (`offer_id`, MIME
      list), `Clear` (`offer_id`), `OfferAck` (`offer_id`), `Request`
      (`transfer_id`, `offer_id`, MIME type), `Cancel` (`transfer_id`),
      and `Abort` (`transfer_id`, reason: stale offer, unsupported MIME,
      too large, read failed, or cancelled). `Offer` and `Clear` retry
      with bounded backoff (100ms doubling to 1.6s, stopping after 5
      attempts / ~3.1s if unacknowledged), so a KM-only or older peer
      isn't spammed indefinitely.
    - *Bulk data* uses fixed 1200-byte chunks: `Data` (`transfer_id`,
      `total_len`, `chunk_index`, reserved `flags`, payload; carrying
      `total_len` in every chunk avoids a setup RTT and lets the receiver
      enforce `max_size` immediately) and `Ack` (`transfer_id`, cumulative
      `base`, 64-bit SACK bitmap for chunks `base + 1..=base + 64`;
      `base == total_chunks` completes the transfer). A 32-chunk sliding
      window (~38 KiB in flight) saturates LAN links in a few RTTs while
      keeping UDP buffers clear for KM and audio. The receiver ACKs every
      8 chunks, immediately on a gap or completion, or after a ~5ms
      delayed-ACK timer, and keeps a brief (~5s) tombstone for completed
      transfers so a lost final `Ack` is answered cleanly. The sender
      retransmits unacked chunks on a 50ms→500ms RTO and aborts after 5s
      without progress; concurrent transfers per peer and local pipe
      reads/writes are bounded (e.g. 2 per direction, 5s timeout).
  - *Desktop backends (in `niox-session`).* Chosen automatically and
    reconnected with backoff if the compositor or portal restarts. Since
    `niox-session.service` starts at `default.target` (so lingering
    headless users work too), it reads `WAYLAND_DISPLAY` / `DISPLAY` from
    its environment and, if absent, queries `systemd --user`'s imported
    environment (`org.freedesktop.systemd1.Manager.Environment`) to find
    a graphical session started after it:
    - *Wayland data-control*: Preferred when `WAYLAND_DISPLAY` is set and
      the compositor advertises `ext_data_control_manager_v1` (falling
      back to `zwlr_data_control_manager_v1`) — covers KDE Plasma / KWin,
      wlroots (Sway, Hyprland), and Smithay (Niri, COSMIC) with no
      permission dialogs or top-bar indicators. Pure Rust (`wayland-client`
      + `wayland-protocols` + `wayland-protocols-wlr`), no C libraries,
      `AF_UNIX` only.
    - *XDG Desktop Portal (GNOME Wayland)*: Used when `WAYLAND_DISPLAY` is
      set and the compositor does not advertise data-control (Mutter /
      GNOME Shell). Uses `org.freedesktop.portal.Clipboard` attached to
      `org.freedesktop.portal.RemoteDesktop` over the session D-Bus
      (`zbus`, already in `niox-session` via `ksni`), requesting
      `persist_mode = 2` and saving `restore_token` to
      `$XDG_STATE_HOME/niox/clipboard-portal-token` (`0600`) so the user
      only authorizes once. Listens for `Session.Closed` (e.g. screen
      lock) to restore quietly with the saved token, and backs off without
      repeating dialogs if the user denies access. Exact `SelectDevices`
      options, indicator behavior, and screen-lock recovery are confirmed
      in the desktop spike before implementation.
    - *X11*: Used when `WAYLAND_DISPLAY` is unset and `DISPLAY` is set.
      Pure Rust (`x11rb`) with `XFixes` (`SelectSelectionInput` on
      `CLIPBOARD`) and ICCCM `SelectionRequest` / `SelectionNotify` /
      `INCR` for large payloads, `AF_UNIX` only.
    - *Headless*: With no display, no desktop backend attaches; a headless
      host running a lingering `niox-session` can still relay clipboard
      offers and transfers between connected clients.
- **Reloading** (`SIGHUP`, i.e. `systemctl reload nioxd`, or `nioxctl
  reload`). nioxd re-reads its config; an invalid one is refused and the
  running config kept. Otherwise the change is applied in place. What
  changes is worked out first, without touching anything (a pure diff of
  the old config and ids against the new one, in `km/reload.rs`), and
  the reply lists it, one line per change:
  - Peers are matched by public key, the thing a session is with. A peer
    whose key is unchanged keeps its session through a rename, a new
    address, or a role change; a new key is a new peer.
  - KM changes come first, while removed peers' sessions are still up: a
    removed client that has focus is sent releases for everything held
    on it and focus returns to the host, and a removed host's virtual
    device is destroyed. New peers' events are routed (by the id they
    are about to get) before the transport adds them, so their first
    `Up` isn't missed. Then the transport removes, updates, and adds
    peers.
  - The host side starts when the first client is configured and stops
    (releasing its grabs) when the last one is removed. A machine that
    keeps hosting keeps its grabs and focus.
  - A hotkey change takes effect once the old hotkey's keys are both up,
    so a half-finished press is never judged by the new one.
  - A new identity or port can't be applied to a running endpoint, so
    those restart KM as a whole (a new port is bound first, so a taken
    port refuses the reload instead). If applying a reload fails partway,
    nioxd exits and systemd restarts it with the new config.
  - `[niox] enabled = false` turns niox off without stopping nioxd: the
    running KM is shut down (input grabs released, virtual devices
    destroyed, peer sessions dropped, the audio relay's handle cleared,
    so niox-session's plan goes empty and its sink and players are torn
    down), and the published status says so with every peer
    disconnected. nioxd keeps serving the control socket, which is how
    it is turned back on from the tray menu or `nioxctl on` — no root
    CLI needed. While off, reloads and config edits only update the
    stored config and the status (described with synthetic peer ids);
    turning it back on starts KM from that config with fresh sessions.
    The setting is in the config, so off stays off across restarts
    until turned on.
- **Control messages that must arrive** (the capabilities exchange,
  focus messages) are acknowledged and resent. Per-event KM traffic is not.
- Each machine has a keypair; a client trusts a host (and vice versa) by
  having its public key listed in the peer's config — manual trust,
  consistent with the "no auto-discovery" principle above.

## Control plane

- **The control socket is the control API.** Every front end
  (`nioxctl`, the tray icon, the settings window) is a client of
  `/run/niox/niox.sock`, and anything one can do, `nioxctl` can do too.
  niox is fully operable with no desktop at all: a headless machine, or
  one at the login screen, is controlled with `nioxctl` (over SSH if
  need be) or by editing the config file.
- **No network-facing control.** There's no HTTP listener. The control
  API can add peers, and a peer gets this machine's input, so exposing it
  on the LAN would need real auth and TLS to stay as strong as the
  Noise-protected wire protocol. Since the machine with the keyboard and
  mouse runs a desktop session, that isn't worth it (see "Explicitly
  deferred").
- **nioxd is the only writer of its config.** An edit request names the
  revision it was made against and is refused if the file changed since.
  nioxd applies it to the file as written (`toml_edit`, so comments and
  hand formatting survive), validates the result, writes it atomically,
  and reloads, all under the same lock as a `SIGHUP` reload. A new peer
  goes after the others, and a field whose table the file lacks gets the
  table, ahead of the peers. `nioxctl peer add|set|remove`, `nioxctl
  set`, and `nioxctl unset` are these edits from the command line. The private key never leaves nioxd. Any member of the
  `niox` group can send edits, and so add peers: treat membership as
  admin-equivalent for input.
- **Hotkey capture happens in nioxd**, which reports the next key
  combination from the real devices as evdev codes. Front ends never map
  toolkit key names to evdev codes, and the captured codes are exactly
  what the hotkey matcher sees. It runs on the capture path, ahead of
  the hotkey matcher (`niox_km::HotkeyCapture`): while it runs, keys
  pressed reach no target and can't trigger the current hotkey, and
  keys already held when it started pass as usual. Buttons don't count.
  Concurrent requests share one capture, and it's cancelled once none
  waits. Setting the result is an ordinary `km.hotkey` edit
  (`nioxctl hotkey capture`, then `nioxctl set km.hotkey`).
- **Tray icon** — in niox-session, a StatusNotifierItem via `ksni`
  (D-Bus only, no GUI toolkit, so niox-session still runs with no
  display), built from the same view of nioxd as audio. Its icon is
  `niox-symbolic`, `niox-focused-symbolic` (the arrows in the palette's
  highlight color, the stylesheet's `ColorScheme-Highlight`) while the
  keyboard and mouse in use drive this machine (its own, with focus here
  rather than on a client, or a host's with its focus here), and
  `niox-offline-symbolic` while nioxd can't be reached, and
  `niox-disabled-symbolic` (the arrows' shafts without their heads,
  faint) while niox is turned off (state icons, not overlays, since
  Plasma draws a themed
  icon without its overlay); the tooltip says where focus is, or that
  niox is off. Its menu switches focus, toggles per-client focus-cycle
  skip (a `set_peer` edit), mutes clients (runtime state in
  niox-session's mixer, lost when it restarts), toggles follow-focus
  (an `audio.mode` edit), toggles niox itself on and off (a
  `niox.enabled` edit; while off it's all the menu holds besides
  Settings, since nioxd still answers), toggles clipboard sharing
  (a `clipboard.enabled` edit), and, once
  `niox-settings` is installed, opens it as a transient unit of the
  user's service manager (`systemd-run --user`), outside niox-session's
  sandbox. Menu actions run on a thread of their own, each over a new
  control connection. With no tray host (stock GNOME, a lingering user)
  the item waits on the session bus and appears once a host does; a
  host that restarts gets it again.
- **Settings window** — `niox-settings`, a separate egui (`eframe`,
  glow backend) binary that the tray launches, in a subpackage of its
  own so headless machines don't pull in its graphics libraries.
  Keeping it out of niox-session means no GUI toolkit in the
  long-running audio process, and a crash in it can't touch audio. It
  talks to the socket directly from threads of its own, so the UI never
  blocks on it: one subscribes for status (reconnecting with backoff),
  one rereads the config after a reload event, after each edit, and
  every 2s (a hand edit changes the file with no event), and each
  request (an edit, a hotkey capture) runs over a connection of its own.
  A change being made keeps the config revision it started from and
  saves against it, so one started before a hand edit or another front
  end's is refused as stale rather than applied to a file the user
  hasn't seen; a save from the window itself moves its other changes on
  to the new revision. nioxd's errors are shown by the field they name.
  It opens at the height of its contents and follows them (the peer
  form opening, a peer added) until the user sizes it, asking again when
  a compositor drops the request. One instance runs at a time (an `flock` on
  `$XDG_RUNTIME_DIR/niox-settings.lock`; a second launch exits). Its
  Wayland app_id, `niox-settings`, matches its `.desktop` file, which
  carries niox's app icon; system fonts are loaded as a fallback so
  non-Latin peer names render.

## Repo structure

Single Rust Cargo workspace. niox was first prototyped in Go, through
single-client KM; that code survives as the `go-prototype` git tag.
Rust was chosen mainly for the audio and video ecosystems (PipeWire,
GStreamer, real-time audio with no GC).

```
niox/
  Cargo.toml           # workspace root
  crates/
    nioxd/             # bin: privileged system service — config owner, KM capture/send/receive/uinput
    niox-session/      # bin: user-session process — audio, clipboard, tray icon
    nioxctl/           # bin: CLI over the nioxd socket (status, focus, reload, watch, config edits, hotkey capture)
    niox-km/           # evdev/uinput capture + virtual input, Quartz playback, hotkey/focus logic, the client loop
    niox-mac/          # bin: macOS client — KM playback only, a menu bar item, its own config CLI and LaunchAgent
    niox-audio/        # capture, Roc encode/decode, mixer, focus-follow logic
    niox-clipboard/    # clipboard protocol, reliable SACK transfer, Wayland/portal/X11 backends
    niox-roc/          # bindgen bindings to libroc's encoder/decoder (the only FFI crate)
    niox-transport/    # Noise handshake + AEAD-wrapped UDP, shared by subsystems
    niox-ipc/          # UDS control channel (nioxd <-> niox-session/nioxctl)
    niox-settings/     # bin: egui settings window over the nioxd socket
    niox-config/       # shared TOML config loading
```

Crates are created when the roadmap reaches them; video gets a crate
once it has a design.

## Implementation conventions

- **Concurrency: plain OS threads and channels, no async runtime** in
  nioxd. The KM hot path is a handful of blocking loops (evdev read →
  encrypt → UDP send; UDP recv → decrypt → uinput write), each best served
  by a dedicated thread that blocks on its fd with no scheduler in
  between. Low-frequency work (the control socket, timers, signal
  handling) also gets threads, talking over `std::sync::mpsc` or
  crossbeam channels. An async runtime may be used where it earns its
  keep off the hot path, but never in nioxd's KM threads.
- **Errors**: library crates define typed errors with `thiserror`;
  binaries use `anyhow` and add context at each layer. Per the usual
  convention, an error's `Display` describes only its own layer and
  exposes the cause through `source()`, so `{:#}` prints each layer once.
  Library code doesn't `unwrap()` (a workspace clippy lint); tests may.
- **Logging**: `tracing`. Binaries log to the systemd journal (via
  `tracing-journald`, keeping structured fields and priorities) when
  `JOURNAL_STREAM` is set, and to stderr otherwise. `RUST_LOG` overrides
  the default `info` level.
- **Workspace hygiene**: shared lints and the release profile live in the
  root `Cargo.toml` (`unsafe_code` is denied; a crate that needs FFI
  allows it locally). The release profile keeps unwinding, since Drop
  guards are what release evdev grabs and uinput devices on panic.
  `rust-toolchain.toml` pins Fedora's packaged rustc so local and RPM
  builds match, and `Cargo.lock` is committed.
- **System libraries**: `niox-roc` links the system libroc 0.4 (found
  with pkg-config) and generates its bindings at build time, so building
  the workspace needs `roc-toolkit-devel` and `clang-devel` (Debian:
  `libroc-dev`, `libclang-dev`). `niox-audio` also links libpipewire
  through `pipewire-rs`, which needs `pipewire-devel` (Debian:
  `libpipewire-0.3-dev`). Only crates that use audio link either;
  nioxd doesn't.

## Config

- TOML, replacing NKMS's ini-style config and matching audio-switcher's
  existing choice. Loaded and validated by the `niox-config` crate; the
  rest of niox only ever sees a validated `Config`.
- One system config file per machine, `/etc/niox/niox.toml`, owned by
  nioxd (`--config` points it elsewhere, e.g. to run unprivileged against
  a local file during development). niox-session receives the slices it
  needs from nioxd over IPC.
- Layout:

  ```toml
  [identity]            # generated on first run; only the private key is stored
  private_key = "<base64 X25519>"

  [niox]
  enabled = true        # off: no devices, sessions, or audio (see Reloading)

  [transport]
  port = 4777           # UDP listen port; default port for peer addresses

  [km]
  hotkey = [125, 41]    # evdev codes: hold the first, press the second; one code = single-key

  [audio]               # applied by niox-session; all optional
  enabled = true
  mode = "always-mix"   # or "follow-focus": a host plays only the focused client
  latency_ms = 200      # a host's latency target for its clients' audio (50-2000)

  [clipboard]           # applied by niox-session; all optional
  enabled = true
  max_size_mb = 16      # largest clipboard item to transfer, in MiB (1-64)

  [[peer]]
  name = "desk"
  address = "192.168.1.20"    # IP or hostname, optional :port
  public_key = "<base64 X25519>"
  role = "client"             # the peer's role relative to this machine: "host" or "client"
  skip = false                # optional: keep a client out of the hotkey's focus cycle
  ```

  Later subsystems add their own tables.
- First run: if the file is missing, nioxd writes a commented default
  with a fresh keypair. If it exists without `[identity]` (e.g. a
  packaged template), one is appended and the rest is left as written.
  Writes are atomic, mode `0600`, go through a symlinked `niox.toml` to
  the file it points to, and happen only after the rest of the file has
  validated. Only startup writes: a reload never generates a keypair,
  and refuses a file without `[identity]`, keeping the running one,
  since a new key would cut this machine off from every peer.
- Validation is strict, so mistakes surface at load rather than at
  runtime: unknown fields are rejected, and errors name the field
  (`peer[1] ("desk").role: unknown role "server"; ...`). Peer names,
  public keys, and addresses must each be unique, and no peer may use
  this machine's own key.

## Packaging & deployment

- **Fedora/RPM is the primary target**; `.deb` is kept building as a
  secondary target. `./build.sh` builds both into `target/dist/` from one
  source tarball of the tree; the version comes from the workspace
  `Cargo.toml` (the newest `debian/changelog` and spec `%changelog`
  entries must match).
  - RPM (`rpm/niox.spec`): the crates.io dependencies are vendored into a
    second source tarball, so rpmbuild and mock build offline with Fedora's
    cargo.
  - `.deb` (`debian/`): built in a `debian:trixie` container with rustup's
    toolchain (from `rust-toolchain.toml`), since Debian's rustc is older
    than the workspace needs and binaries built on Fedora would need its
    newer glibc.
- Shared install pieces live in `dist/`:
  - `nioxd.service` — a system unit (root), enabled and started on
    install, ordered before the display manager. It's sandboxed
    (`ProtectSystem=strict`, a closed device policy allowing `/dev/uinput`
    and the input device class, so hot-plugged devices work, address
    families limited to `AF_UNIX`/`AF_INET`/`AF_INET6`/`AF_NETLINK`, and
    capabilities limited to `CAP_CHOWN` + `CAP_NET_BIND_SERVICE`).
    `/run/niox` and `/etc/niox` come from `RuntimeDirectory=` and
    `ConfigurationDirectory=`.
  - `niox.sysusers` — the `niox` group, created by rpm (Fedora's
    automatic sysusers handling) and `dh_installsysusers`.
  - `niox.firewalld.xml` — a firewalld service for UDP 4777. It isn't
    enabled automatically: `firewall-cmd --permanent --add-service=niox`.
- `/etc/niox/niox.toml` is not a packaged file: nioxd writes it with a
  fresh keypair on first start, so upgrades and removal never touch it.
  Only `apt purge` deletes it.
- SELinux: on Fedora the packaged nioxd runs as `unconfined_service_t`
  (`bin_t` started by systemd), so it needs no policy module for
  evdev/uinput access.
- `niox-session.service` — niox-session's `systemctl --user` unit
  (`ConditionGroup=niox`, `WantedBy=default.target`), shipped with
  niox-session in its own subpackage (`niox-session`, depending on the
  exact same `niox`), so KM-only installs don't pull in libroc or
  libpipewire. Installing it enables the unit globally (`systemctl
  --global enable`; the RPM's scriptlet, and `dh_installsystemduser`),
  regardless of presets, as nioxd is: installing it is the opt-in, and
  the group condition keeps it to niox users. Removal disables it and
  stops running instances, which gives each user's default output back.
  Since it feeds peers' audio to libroc's C decoder, it's sandboxed as
  far as a user manager allows without mount namespaces:
  `NoNewPrivileges=`, `LockPersonality=`, `RestrictSUIDSGID=`, native
  syscalls only, `AF_UNIX` only (the audio and clipboard channels,
  PipeWire, Wayland, session D-Bus, and local X11),
  `MemoryDenyWriteExecute=`, and `RestrictNamespaces=`. Not
  `RestrictRealtime=`, since PipeWire clients may take realtime
  scheduling. Clipboard's Wayland, portal, and X11 backends are pure Rust,
  so `niox-session` needs no extra system libraries beyond PipeWire and
  libroc. The tray's icons ship with it, in the hicolor theme
  (`dist/icons/`, generated by `tools/icons/gen-icons.py`).
  - A headless host runs it under a lingering user in the `niox` and
    `audio` groups: logind only grants the sound card to the user active
    on the seat, so a lingering user with no seat session needs the
    group for its PipeWire to see the card.
- Platform priority: Linux first, with a KM-only macOS client (see
  "macOS client"). Windows and mobile are deferred (see below).

## macOS client (KM only)

The target is parity with NKMS's macOS client: keyboard/mouse playback
only, with no audio, clipboard, or host-side capture. It's one user-level
process with no root service, `niox-ipc`, or `niox-session`, so it can't
work at the login screen. Only `niox-config`, `niox-transport`, and
`niox-km` build on macOS. The audio crates need libroc and libpipewire,
so macOS builds use `-p`. The toolchain comes from `rustup`
(Homebrew's `rustup` formula is keg-only:
`/opt/homebrew/opt/rustup/bin` goes on `PATH`), which honours
`rust-toolchain.toml`.

The client is `niox-mac`, run as the logged-in user. Its config lives
at `~/Library/Application Support/niox/niox.toml`, written on first run
with a fresh identity and only the settings it reads (`[niox] enabled`,
`[transport] port`, and its hosts). With no `niox-settings` or control
socket, the binary edits it itself: `niox-mac pubkey` prints this Mac's
public key (creating the config if there's none), and `add-host` and
`remove-host` change its hosts through `niox-config`'s `edit`, as nioxd
does. The config is read at startup and whenever niox is turned on
from the menu bar item, so a change applies then or on restart. Peers
with role `client` are ignored with a warning. `niox-mac run` wires
`niox-transport` to the same client loop nioxd uses (`niox-km`'s
`Hosts`), on the transport's driver thread, and logs to stderr. While
`[niox] enabled` is false it starts no transport.

`run` is an accessory app (no Dock icon or app menu): the main thread
runs `NSApplication`'s run loop with an `NSStatusItem`, through
`objc2-app-kit`, and owns the app's state. The driver thread, the
signal thread, and the panic hook reach it by queueing a closure on the
main dispatch queue; the driver thread queues one only when a host's
session or focus changes. The icon is niox-session's tray artwork (the
SVGs in `dist/icons`) in the same four states. Connected, offline
(faint: no host connected, or niox couldn't start), and disabled are
template images, filled black, so macOS draws them in the menu bar's
color. Focused (a host's focus is here) is drawn by hand each time it's
shown, as on Linux: the ring in the menu bar's text color (`labelColor`
in the menu bar's appearance) and the arrows in niox-session's
highlight blue. A template takes one color, and tinting the whole icon
with the accent color showed it black, since the accent can be gray. The menu starts with niox-session's status lines,
one per host ("Controlled from desk", "desk: connected, focus
elsewhere", "desk: disconnected"), which are also the tooltip, or why
niox couldn't start (a bad config, the port taken), and, while posting
isn't permitted, an item opening the Accessibility pane. Then "niox
enabled", which writes `[niox] enabled` through `edit` and stops the
transport or rereads the config and starts it; "Settings…", which opens
the config in the default text editor (`open -t`); and "Quit niox". The
menu is rebuilt each time it opens, so the Accessibility item follows
a grant without a restart. That status logic is platform-independent
and unit-tested on Linux.

Held keys and buttons are released when a host disconnects (by the
client loop), when niox is turned off, on Quit, `SIGTERM`, or `SIGINT`,
and when any thread panics (the run loop is stopped, the transport
stopped, then each host's playback dropped), and at
startup: whatever `HIDSystemState`'s `CGEventSourceKeyState` and
`ButtonState` report down (posted input shows there, since it's posted
through a source of that state) is released before the transport
starts, for what a killed or crashed run left held. A key
held on a real keyboard at that moment is released too. Untrusted at
startup, it warns with the path of the app (or binary) to allow in the
Accessibility pane, and keeps running: creating a class fails, so the
host keeps it out of the focus cycle. A grant reaches only a new
process, so niox is reopened after it, and the host's resend then
creates the classes.

`niox-mac agent install` writes a LaunchAgent
(`~/Library/LaunchAgents/io.github.nicholasyoder.niox.plist`) for the
running binary and its config, with `RunAtLoad`, `KeepAlive`, and
`ProcessType=Interactive` (no App Nap or background throttling on the
input path), logging to `~/Library/Logs/niox-mac.log`, and bootstraps it
into the user's GUI domain. `KeepAlive` is `SuccessfulExit = false`:
launchd restarts it after a failure or crash (at most every 10 seconds),
but Quit, `SIGTERM`, and `SIGINT` exit cleanly, and it stays stopped
until the next login. `agent restart` is `launchctl kickstart -k`,
which also starts it again after Quit, and `agent uninstall` boots it
out and removes the plist. Installed from niox.app, the plist names the
app's bundle id in `AssociatedBundleIdentifiers`, so Login Items shows
it as niox.

`./build.sh mac` packages it as `niox.app`, an accessory app
(`LSUIElement`) with bundle id `io.github.nicholasyoder.niox` (the
LaunchAgent's label), `NSLocalNetworkUsageDescription`, an icon
rendered from `niox.svg`, and `niox-mac` as a universal binary
(`lipo` of the aarch64 and x86_64 builds), zipped with `ditto`. With no
subcommand `niox-mac` runs, so opening the app from Finder starts it.
macOS ties the Accessibility and Local Network grants to the app's
designated requirement, so builds are signed with one stable identity
(`NIOX_SIGN_IDENTITY`): `tools/dev/mac-signing-identity.sh` makes a
self-signed one. It needn't be trusted: codesign signs with it, and
the requirement (`identifier … and certificate leaf = H"…"`) doesn't
involve a chain, so it needs no admin rights or trust settings. An
ad-hoc signature's requirement is its cdhash, which changes with every
build, losing the grants. Not yet permitted at startup, the app calls
`CGRequestPostEventAccess`, which lists it in the Accessibility pane.

Playback posts `CGEvent`s through `objc2-core-graphics` 0.3, behind the
same `Playback` trait nioxd's client loop drives uinput through.
`niox-km`'s `quartz` module does the translation in platform-independent
code, unit-tested on Linux: its `Translator` turns each class's frames
into plain actions (modifier, key, button, move, scroll, each carrying
the modifier flags held), and `DisplayBounds` decides when to re-read
the displays. Only `QuartzPlayback`, which posts those actions, is
`cfg(target_os = "macos")`. Its classes share one translator, so a
modifier held on the keyboard applies to the pointer's clicks
(Command-click), and removing a class, or dropping the playback,
releases what it held. Absolute classes are acknowledged and their
frames discarded: the host makes a client ready only once it has
acknowledged every class, so refusing one would keep the Mac out of the
focus cycle whenever the host has a touchpad. Creating a class fails
while posting isn't permitted, which leaves it unacknowledged until the
host's next resend after the grant. Linux checks the macOS code with
`tools/dev/check-macos.sh`: clippy for `aarch64-apple-darwin` on the
crates that build there, in a container, since Fedora's Rust has no
macOS target.

The desktop spike verified the following with `niox-km`'s `quartz-probe`
example, driven from Terminal on macOS 27 with two displays:

- **Source.** One persistent `HIDSystemState` `CGEventSource` for every
  event, posted at `kCGHIDEventTap`. Window drags and drag-selects track
  their button-down.
- **Keys.** NKMS's evdev→`kVK` map, with Alt→Command and Meta→Option.
  Modifiers are posted as `FlagsChanged` carrying the accumulated flags,
  and every key event sets the flags explicitly. Modifier repeats are
  dropped. Shifted punctuation, Cmd+A, and Cmd+Tab all land correctly.
- **Autorepeat.** A forwarded `value 2` is posted as another key-down
  *without* `kCGKeyboardEventAutorepeat`, and apps play it as a repeat
  (1 press + 48 repeats typed 49 characters, and arrow keys move per
  repeat). With the autorepeat field set, TextEdit dropped every repeat,
  so leave it unset.
- **Buttons.** Left and right buttons are verified. Other buttons map to
  `OtherMouseDown/Up` with the button number (`code - BTN_LEFT`), and
  `OtherMouseDragged` while held, but are untested. The click count goes
  in `kCGMouseEventClickState`. It increments while presses of the same
  button fall within `NSEvent.doubleClickInterval` (0.5s here), and the
  release repeats its press's count. Double-click selects a word and
  triple-click a line. Motion pending in the frame is flushed before a
  button lands.
- **Scrolling.** Line units, `REL_WHEEL × 5` on wheel 1 and
  `REL_HWHEEL × 5` on wheel 2, both passed through as NKMS does: about 50
  points per detent, and all four directions scroll. Posted scrolls
  arrive as non-continuous with no phase, unlike a trackpad's phased,
  continuous events, and apps scroll by them normally. The horizontal
  direction is NKMS's, which works as expected there, and end to end
  from a Linux host.
- **Motion and clamping.** Motion is accumulated per frame and posted as
  one `MouseMoved` (or `*MouseDragged` with a button held) at the
  current location plus the delta. The target is clamped to the active
  displays' bounding box: the pointer stops at exactly (2559,1439) and
  (−1512,0) for a 2560×1440 main display with a 1512×982 display to its
  left.
- **Display changes.** `CGDisplayRegisterReconfigurationCallback` never
  fired in a command-line process, with or without a `CFRunLoop` and
  even after `NSApplicationLoad`, though arranging the displays moved
  their reported origins, even moving a display to the other side. So
  the box is read at startup and re-read (`CGGetActiveDisplayList` +
  `CGDisplayBounds`, 50–100µs) only when a motion target falls outside
  it, at most about twice a second. Normal motion costs nothing, and a
  monitor plugged in or moved works once the pointer pushes toward it.
  A box left too large by an unplugged display just never clamps there.
  Retry the callback once the menu bar item brings a real AppKit run
  loop; if it fires there, it can replace the re-read.
- **Permission.** `CGPreflightPostEventAccess` and `AXIsProcessTrusted`
  agree: both are true under Terminal's Accessibility grant and both
  false in a process VS Code spawns. Use `CGPreflightPostEventAccess`,
  since it checks posting itself. A new grant doesn't reach a running
  process: niox.app stayed unpermitted until reopened. The development
  Mac is MDM-managed and shows no Accessibility pane: the switch that
  granted niox.app posting there is "Device control and Data access" in
  Privacy & Security. A grant made for one signing identity stayed
  switched on there for a build signed with another, without applying,
  until `tccutil reset All <bundle id>` cleared it.
- **Network.** Local Network privacy attributes a child process to its
  responsible app. Terminal is exempt, but VS Code's terminal isn't. A
  denied process's `send_to` succeeds, and the following `recv_from`
  fails with `EHOSTUNREACH` (a connected socket gets `EPIPE`), so the
  transport sees receive errors rather than silence. From Terminal, with
  the application firewall on, datagrams reach the host (a closed port
  answers `ECONNREFUSED`). On the managed Mac, a LaunchAgent was denied
  with no prompt, both as a bare ad-hoc-signed binary and as a minimal
  ad-hoc-signed `.app` with a bundle id and
  `NSLocalNetworkUsageDescription`. niox.app signed with a stable
  self-signed identity gets the Local Network prompt when opened, and
  once allowed it reaches the host opened from Finder, after an
  upgrade signed with the same identity, and as the LaunchAgent.
- **End to end.** `niox-mac run` from Terminal, driven by a Linux
  host: typing, modifiers, autorepeat, clicks, drags, double- and
  triple-clicks, scrolling both ways, clamping at every display edge, a
  host touchpad not blocking focus, Command-click and Control-scroll,
  Shift held while the other Shift key is released, and held input
  released on host disconnect and, after `kill -9`, at the next start.
  Every event is posted from the transport's driver thread, not the one
  that started the process.
- **Not verified:** a locked screen and sleep/wake (not needed for
  parity), and other-button drags.

## Explicitly deferred
- **Video/graphics.** Scope and constraints (capture API, encode,
  acceptable latency budget) aren't defined yet. The transport
  abstraction exists to leave room for it, but
  nothing further should be assumed until that design happens separately.
- Per-client audio volume controls beyond mute.
- Windows and mobile client support. Each platform has two separate
  problems, transport and capture, and the notes carried over from
  audio-switcher's research are:
  - **Windows**: Roc has no Windows support, so it needs a second
    transport (a small UDP + Opus sender is favored over WebRTC, whose
    ICE/SDP signaling cuts against manual config). WASAPI loopback only
    taps a real endpoint, which can vanish with nothing plugged in, so
    a correct client needs a signed virtual audio driver, set as default
    through the undocumented `IPolicyConfig` COM interface.
  - **Android**: no Roc either, same transport problem. Capture is easy:
    `AudioPlaybackCapture` (Android 10+) taps the system mixer, no root
    or virtual device needed.
  - **iOS**: no system-wide capture API and no third-party audio
    drivers. Only a user-started ReplayKit broadcast extension comes
    close, so it's likely out of scope.
  - **macOS** audio (KM is in "macOS client"): Roc builds via Homebrew.
    Capture is a ScreenCaptureKit tap (macOS 13+, needs real output) or
    a CoreAudio `AudioServerPlugin` virtual device (BlackHole-style,
    signed driver) for the no-speakers case.
- Network-facing control: an HTTP API or web UI for a phone or a
  headless host. It would need real auth and TLS (see "Control plane"),
  and could be limited to status, focus, and mute.

## Open questions to revisit

- None right now.
