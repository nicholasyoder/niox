#!/usr/bin/env python3
"""Creates uinput devices that look like a USB keyboard's evdev nodes.

Run as root on a test VM (the VMs' keyboard is PS/2, a single node). It
makes four devices:

    keyboard  "niox fake keyboard", phys usb-niox-fake-1/input0
    system    "... System Control" (KEY_POWER, KEY_SLEEP, KEY_WAKEUP),
              phys usb-niox-fake-1/input1
    consumer  "... Consumer Control" (volume and media keys, plus
              ABS_VOLUME and REL_HWHEEL as many report), phys
              usb-niox-fake-1/input1
    power     "niox fake Power Button" (KEY_POWER), phys
              PNP0C0C/button/input0: standalone, like the ACPI button

A real keyboard's two interfaces hang off different sysfs parents, but
every uinput device's parent is /devices/virtual/input, so only phys
ties these together, which is what niox matches on.

The devices live until stdin closes or this gets SIGTERM. Each line on
stdin, `<device> <keycode>`, presses and releases that key on that device
(e.g. `consumer 115` for KEY_VOLUMEUP). With --companions-first, the
system and consumer nodes are made a second before the keyboard, as a
real keyboard's interfaces can be announced in either order.

    mkfifo /tmp/kb && sleep infinity >/tmp/kb &
    sudo python3 -I fake-keyboard.py [--companions-first] </tmp/kb &
    echo 'consumer 115' >/tmp/kb

Only the standard library is used, so it runs on a stock VM.
"""

import argparse
import fcntl
import os
import signal
import struct
import sys
import time

# linux/input-event-codes.h
EV_SYN, EV_KEY, EV_REL, EV_ABS = 0x00, 0x01, 0x02, 0x03
SYN_REPORT = 0
KEY_MUTE, KEY_VOLUMEDOWN, KEY_VOLUMEUP, KEY_POWER = 113, 114, 115, 116
KEY_SLEEP, KEY_WAKEUP = 142, 143
KEY_NEXTSONG, KEY_PLAYPAUSE, KEY_PREVIOUSSONG = 163, 164, 165
REL_HWHEEL = 0x06
ABS_VOLUME = 0x20
BUS_USB, BUS_HOST = 0x03, 0x19

# linux/uinput.h: _IOW('U', n, int) and _IO('U', n)
def _iow(n, size=4):
    return (1 << 30) | (size << 16) | (ord("U") << 8) | n


UI_DEV_CREATE = (ord("U") << 8) | 1
UI_DEV_DESTROY = (ord("U") << 8) | 2
UI_SET_EVBIT = _iow(100)
UI_SET_KEYBIT = _iow(101)
UI_SET_RELBIT = _iow(102)
UI_SET_ABSBIT = _iow(103)
UI_SET_PHYS = _iow(108, 8)  # takes a char *
UI_DEV_SETUP = _iow(3, 92)  # struct uinput_setup
UI_ABS_SETUP = _iow(4, 28)  # struct uinput_abs_setup

PHYS = "usb-niox-fake-1"
# KEY_ESC..KEY_SLASH, KEY_SPACE: enough for udev to call it a keyboard.
TYPING = list(range(1, 54)) + [57]

DEVICES = {
    "keyboard": dict(name="niox fake keyboard", phys=f"{PHYS}/input0", bus=BUS_USB, keys=TYPING),
    "system": dict(
        name="niox fake keyboard System Control",
        phys=f"{PHYS}/input1",
        bus=BUS_USB,
        keys=[KEY_POWER, KEY_SLEEP, KEY_WAKEUP],
    ),
    "consumer": dict(
        name="niox fake keyboard Consumer Control",
        phys=f"{PHYS}/input1",
        bus=BUS_USB,
        keys=[KEY_MUTE, KEY_VOLUMEDOWN, KEY_VOLUMEUP, KEY_NEXTSONG, KEY_PLAYPAUSE, KEY_PREVIOUSSONG],
        rel=[REL_HWHEEL],
        abs=[(ABS_VOLUME, 0, 1023)],
    ),
    "power": dict(
        name="niox fake Power Button",
        phys="PNP0C0C/button/input0",
        bus=BUS_HOST,
        keys=[KEY_POWER],
    ),
}


def create(spec):
    fd = os.open("/dev/uinput", os.O_WRONLY | os.O_NONBLOCK)
    fcntl.ioctl(fd, UI_SET_EVBIT, EV_KEY)
    for key in spec["keys"]:
        fcntl.ioctl(fd, UI_SET_KEYBIT, key)
    if spec.get("rel"):
        fcntl.ioctl(fd, UI_SET_EVBIT, EV_REL)
        for code in spec["rel"]:
            fcntl.ioctl(fd, UI_SET_RELBIT, code)
    if spec.get("abs"):
        fcntl.ioctl(fd, UI_SET_EVBIT, EV_ABS)
        for code, lo, hi in spec["abs"]:
            fcntl.ioctl(fd, UI_SET_ABSBIT, code)
            # struct uinput_abs_setup { __u16 code; struct input_absinfo
            # { value, minimum, maximum, fuzz, flat, resolution } }
            fcntl.ioctl(fd, UI_ABS_SETUP, struct.pack("HxxIiiiii", code, 0, lo, hi, 0, 0, 0))
    # UI_SET_PHYS copies a NUL-terminated string from the pointer given.
    phys = spec["phys"].encode() + b"\0"
    fcntl.ioctl(fd, UI_SET_PHYS, phys)
    # struct uinput_setup { struct input_id { bustype, vendor, product,
    # version }; char name[80]; __u32 ff_effects_max; }
    setup = struct.pack("HHHH80sI", spec["bus"], 0x6e78, 0x6b62, 1, spec["name"].encode(), 0)
    fcntl.ioctl(fd, UI_DEV_SETUP, setup)
    fcntl.ioctl(fd, UI_DEV_CREATE)
    print(f"created {spec['name']} ({spec['phys']})", flush=True)
    return fd


def emit(fd, events):
    now = time.time()
    sec, usec = int(now), int((now % 1) * 1e6)
    buf = b"".join(struct.pack("qqHHi", sec, usec, t, c, v) for t, c, v in events)
    os.write(fd, buf + struct.pack("qqHHi", sec, usec, EV_SYN, SYN_REPORT, 0))


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--companions-first", action="store_true", help="make the media-key nodes first"
    )
    args = parser.parse_args()
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    order = ["power", "keyboard", "system", "consumer"]
    if args.companions_first:
        order = ["power", "system", "consumer", "keyboard"]
    fds = {}
    try:
        for name in order:
            if name == "keyboard" and args.companions_first:
                time.sleep(1)
            fds[name] = create(DEVICES[name])
        for line in sys.stdin:
            parts = line.split()
            if len(parts) != 2 or parts[0] not in fds:
                print(f"? {line.strip()}", flush=True)
                continue
            fd, code = fds[parts[0]], int(parts[1])
            emit(fd, [(EV_KEY, code, 1)])
            time.sleep(0.05)
            emit(fd, [(EV_KEY, code, 0)])
            print(f"pressed {code} on {parts[0]}", flush=True)
    except KeyboardInterrupt:
        pass
    finally:
        for fd in fds.values():
            fcntl.ioctl(fd, UI_DEV_DESTROY)
            os.close(fd)
    return 0


if __name__ == "__main__":
    sys.exit(main())
