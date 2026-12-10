# niox — Network I/O Exchange

niox shares one machine's keyboard and mouse with the other machines
on your LAN, and plays their audio on it. You sit at the **host**, press
a hotkey to move input focus to a **client**, and the clients' audio
plays on the host's speakers. Video is planned later.

It works at the evdev/uinput layer rather than inside the desktop, so
it doesn't care about X11 vs. Wayland or which desktop a machine runs,
and keyboard/mouse work at the login screen before anyone has logged
in. Traffic is encrypted (Noise), peers are configured by hand by
address and public key, and there's no discovery, cloud service, or
virtual network interface.

niox replaces [NKMS](https://github.com/nicholasyoder/nkms)
(keyboard/mouse switching) and an earlier audio-switcher project.

**Status:** keyboard/mouse (multiple clients, device hot-plug, login
screen) and audio (each client's output mixed on the host, optionally
following focus) are done, packaged as RPMs and
`.deb`s, with a tray icon for switching focus and muting clients and a
settings window for pairing and setup (or `nioxctl`, on a machine with
no desktop). Linux only: Fedora is the primary target,
Debian secondary, and macOS is deferred. See
[ARCHITECTURE.md](ARCHITECTURE.md) for the design and
[ROADMAP.md](ROADMAP.md) for progress.

## Layout

A Cargo workspace; crates are added as the roadmap reaches them.

- `crates/nioxd` -- privileged system service: config owner, KM capture/send/receive, virtual input
- `crates/niox-session` -- optional user-session binary: audio, tray icon
- `crates/nioxctl` -- CLI over the nioxd control socket
- `crates/niox-km`, `crates/niox-audio` -- per-subsystem logic
- `crates/niox-roc` -- bindings to libroc (Roc's audio encoder/decoder)
- `crates/niox-transport` -- encrypted UDP transport shared by subsystems
- `crates/niox-ipc` -- local control channel (nioxd listens; niox-session and nioxctl connect)
- `crates/niox-settings` -- egui settings window over the nioxd control socket
- `crates/niox-config` -- shared TOML config

## Development

`cargo test` across the workspace needs libroc and libclang, for the
audio crates: `sudo dnf install roc-toolkit-devel pipewire-devel clang-devel` (Debian:
`libroc-dev libpipewire-0.3-dev libclang-dev`).

## Building and installing

`./build.sh` builds the RPMs (with rpmbuild) and `.deb`s (in a Debian
container, with podman) into `target/dist/`; `./build.sh rpm` or
`./build.sh deb` builds just one. Installing the `niox` package enables and
starts `nioxd`, which writes `/etc/niox/niox.toml` with a fresh keypair.
Then, on each machine:

1. `sudo usermod -aG niox $USER` (log in again) to use `nioxctl` without
   sudo, and `nioxctl pubkey` to get this machine's public key.
2. Add the other machines as peers, each with its address and public
   key: on the host, each client with
   `nioxctl peer add laptop --address 192.168.1.21 --key <its key> --role client`;
   on a client, the host with `--role host`. nioxd edits
   `/etc/niox/niox.toml` and applies the change right away;
   `nioxctl status` shows the peers connect.
3. Other settings work the same way: `nioxctl config` lists them, and
   e.g. `nioxctl set audio.mode follow-focus` or
   `nioxctl set km.hotkey 125,41` changes one (`nioxctl hotkey capture`
   prints the codes of a combination you press). Editing
   `/etc/niox/niox.toml` by hand works too (see ARCHITECTURE.md's Config
   section), followed by `sudo systemctl reload nioxd` (or
   `nioxctl reload`).
4. Fedora: `sudo firewall-cmd --permanent --add-service=niox && sudo firewall-cmd --reload`
   to open UDP 4777.

### Settings window

On a desktop, the `niox-settings` package (`sudo dnf install
niox-settings-*.rpm`, or `sudo apt install ./niox-settings_*.deb`) does
steps 2 and 3 in a window: "niox Settings" in the desktop's menu, or
"Settings…" in the tray icon's. It shows this machine's public key (with
a button to copy it), adds, changes, and removes peers, sets the hotkey
by pressing it, and changes the audio settings. Like `nioxctl`, it needs
its user in the `niox` group, and nioxd checks every change, so an
invalid one is shown next to its field and not saved. It stays current
while open, including after a hand edit of the file; a change started
before a hand edit isn't saved over it. It's a separate package so that
machines without a desktop don't need its graphics libraries.

### Audio

Audio is the separate `niox-session` package (`sudo dnf install
niox-session-*.rpm`, or `sudo apt install ./niox-session_*.deb`), so
keyboard/mouse-only installs don't need libroc or libpipewire. Install
it on the host and on each client whose audio should play on the host.
It needs PipeWire as the sound server and depends on it (with
WirePlumber and PipeWire's PulseAudio replacement), so on a machine still
running PulseAudio, installing it switches that machine to PipeWire.
Its user unit is enabled for every user on install and starts at login
for members of the `niox` group (step 1 above). On a client, it makes a
"niox → host" output the default while the host is connected; on the
host, each client's audio plays to the default output. `[audio]` in
`niox.toml` turns it off or switches it to follow keyboard/mouse focus
(see ARCHITECTURE.md's Config section).

niox-session also shows a tray icon (where the desktop has a tray: KDE
Plasma, or GNOME with the AppIndicator extension). It shows where
keyboard/mouse focus is, and its menu switches focus, mutes a client's
audio until niox-session restarts, toggles audio following focus, and
turns niox itself off and on. Turning it off releases its input
devices, drops its peer sessions, and stops its audio without stopping
`nioxd`, so it can be turned back on from the same menu; `nioxctl off`
and `nioxctl on` do the same from the command line (the setting is
`niox.enabled` in the config, so off stays off across restarts).

A headless host, where nobody logs in, needs a user to run it:

    sudo useradd -m niox-audio          # or any existing user
    sudo usermod -aG niox,audio niox-audio
    sudo loginctl enable-linger niox-audio

Lingering starts that user's service manager (and PipeWire) at boot,
without a login. The `audio` group gives it the sound card, which
logind otherwise only gives the user logged in at the seat. If someone
does log in at the host with niox-session running, the audio follows
the active user.

## License

niox is licensed under the [Mozilla Public License 2.0](LICENSE).
