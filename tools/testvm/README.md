# niox test VMs

Three libvirt VMs (`qemu:///system`, visible in Cockpit) for multi-machine
niox testing. Built unattended from the Fedora 45 netinst ISO via kickstart.

| VM              | IP              | Desktop             | Role in tests                       |
|-----------------|-----------------|---------------------|-------------------------------------|
| `niox-host`     | 192.168.122.201 | Fedora Workstation  | KM host (has an extra virtio relative mouse) |
| `niox-client-a` | 192.168.122.202 | Fedora Workstation  | client, GDM login-screen tests      |
| `niox-client-b` | 192.168.122.203 | Fedora KDE Plasma   | client, Plasma Login (plasmalogin) / KWin |
| `niox-debian`   | 192.168.122.204 | Debian 13, GDM + GNOME Shell | `.deb` install tests             |

`niox-host` also has an emulated sound card (`ich9`) whose output QEMU
writes to `/var/lib/libvirt/qemu/niox-host-audio.wav` on the workstation
(readable without root; 44.1 kHz s16 stereo, appended while the VM runs),
so audio tests can check what the host actually played. The clients have
no sound hardware (their PipeWire shows only "Dummy Output"), like a
client with no speakers. The `clean` snapshot predates the sound card,
so reverting it removes the card; re-add it with `virsh edit niox-host`:

    <sound model='ich9'><audio id='1'/></sound>
    <audio id='1' type='file' path='/var/lib/libvirt/qemu/niox-host-audio.wav'/>

All: 2 vCPU, 4 GiB RAM, 30 GB qcow2, default NAT network (fixed DHCP
reservations), qemu-guest-agent. The Fedora VMs have UDP 4777 open in
firewalld (the RPM's `niox` firewalld service is the packaged way); the
Debian VM has no firewall.

VMs are kept shut off; boot them (`virsh start <vm>`) only for a test run
and shut them down after (`virsh shutdown <vm>`).

Login: user `dev`, password `devpass`, passwordless sudo. SSH with the
dedicated key: `ssh -i ~/.ssh/niox_testvm dev@192.168.122.201`.

## Rebuilding

    ./create-vm.sh niox-host     workstation 52:54:00:a1:0e:01 192.168.122.201 --input mouse,bus=virtio
    ./create-vm.sh niox-client-a workstation 52:54:00:a1:0e:02 192.168.122.202
    ./create-vm.sh niox-client-b kde         52:54:00:a1:0e:03 192.168.122.203

Each takes 15-30 minutes (packages come from the Fedora mirrors). The
Debian VM starts from Debian's generic cloud image and is set up by
cloud-init (about 10 minutes):

    ./create-debian-vm.sh debian-13-generic-amd64.qcow2

Then snapshot a clean state: `virsh snapshot-create-as <vm> clean`.

## Deploying nioxd

To test packages, `./build.sh` (repo root) and install the RPM/`.deb` from
`target/dist/`. For quicker iteration,
`tools/dev/deploy.sh -i ~/.ssh/niox_testvm dev@192.168.122.201 ...` builds
release binaries into `/usr/local/bin` with the packaged unit pointed at
them (in `/etc/systemd/system`, enabled at boot), and restarts nioxd. It
builds on Fedora, so its binaries don't run on the Debian VM. Put each
VM's config in `/etc/niox/niox.toml` (mode `0600`) first; nioxd writes
one with a fresh keypair if it's missing. For held keys, use QMP rather
than `send-key` (which releases immediately):

    virsh qemu-monitor-command niox-host '{"execute":"input-send-event","arguments":{"events":[{"type":"key","data":{"down":true,"key":{"type":"qcode","data":"a"}}}]}}'

## Driving tests

All verified working:

- Key input on the host VM lands on its `AT Translated Set 2 keyboard`
  evdev device: `virsh send-key niox-host KEY_LEFTMETA KEY_GRAVE`.
- Mouse input lands as `REL_X`/`REL_Y`/`BTN_*` on the `QEMU Virtio Mouse`:
  `virsh qemu-monitor-command niox-host --hmp 'mouse_move 40 -20'`,
  `... --hmp 'mouse_button 1'` (bitmask; `0` releases).
- Observe a client: `sudo evtest /dev/input/eventN` or
  `sudo libinput debug-events` over SSH.
- See the screen (e.g. the login prompt): `./screenshot.sh niox-client-a out.png`.
- Fake a touchpad (the VMs have none): copy `fake-touchpad.py` over and
  run `sudo python3 -I fake-touchpad.py [--swipe]` on the VM; it makes
  a uinput clickpad until killed (`--swipe` also plays a one-finger
  swipe every 3 s; `--stdin` taps where each `tap X Y` line says).
- Fake a USB keyboard's media-key nodes: `fake-keyboard.py` makes a
  keyboard, its "System Control" and "Consumer Control" siblings (tied
  to it by `phys`), and a standalone power button, and presses keys on
  them as lines arrive on stdin (see its docstring). Careful with
  `system 142` (`KEY_SLEEP`): it suspends whichever machine gets it; a
  suspended VM wakes on `virsh send-key <vm> KEY_LEFTSHIFT`.
- KM latency: `km-latency.sh [frames] [variant...]` measures
  event-to-uinput latency (host-local passthrough and host to
  `niox-client-a`) for the stock unit, `Nice=-10`, and SCHED_FIFO, idle
  and under `stress-ng --cpu $(nproc)`, with `km-latency.py` on the VMs
  (see its docstring). Needs `niox-host` and `niox-client-a` running and
  paired, and `stress-ng` installed on both.
- Drive niox-settings: `a11y.py` (see its docstring) lists the window's
  widgets over AT-SPI, clicks buttons, and focuses fields to type into
  with `virsh send-key`. Launch the window from the desktop's menu, or
  over SSH with `systemd-run --user niox-settings` as the tray does.
- Serial console (e.g. a stuck kickstart): `python3 -I serial-peek.py <vm> [secs]`.
- Reset: `virsh snapshot-revert <vm> clean` (snapshot taken shut off,
  right after install; then `virsh start <vm>`).

Set `LIBVIRT_DEFAULT_URI=qemu:///system` (or pass `-c`) so `virsh` sees
the same VMs as Cockpit.

Notes:
- While niox grabs input on `niox-host`, typing into its Cockpit console
  is forwarded to the active client, by design.
- The netinst install sometimes lands on a very slow mirror (tens of
  KiB/s). If an install's network counter (`virsh domifstat`) stalls,
  destroy/undefine it and rerun; the mirrorlist picks another mirror.
