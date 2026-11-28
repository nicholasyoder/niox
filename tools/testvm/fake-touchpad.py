#!/usr/bin/env python3
"""Creates a uinput device that looks like a clickpad to libinput.

Run as root on a test VM (the VMs' QEMU tablet is an absolute mouse, not
a touchpad). The device lives until this gets SIGINT or SIGTERM
(a backgrounded `&` job ignores SIGINT, so stop one with `kill`). With --swipe, it
also plays a one-finger swipe every few seconds, so motion from it can be
watched on a client. With --stdin, each `tap X Y` line read plays a
one-finger tap at (X, Y), out of 3000 x 2000; tapping the same spot twice
shows whether a client gets values the kernel didn't repeat.

    sudo python3 -I fake-touchpad.py [--swipe | --stdin]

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
EV_SYN, EV_KEY, EV_ABS = 0x00, 0x01, 0x03
SYN_REPORT = 0
BTN_LEFT = 0x110
BTN_TOOL_FINGER, BTN_TOUCH = 0x145, 0x14A
BTN_TOOL_DOUBLETAP, BTN_TOOL_TRIPLETAP = 0x14D, 0x14E
ABS_X, ABS_Y, ABS_PRESSURE = 0x00, 0x01, 0x18
ABS_MT_SLOT, ABS_MT_POSITION_X, ABS_MT_POSITION_Y = 0x2F, 0x35, 0x36
ABS_MT_TRACKING_ID = 0x39
INPUT_PROP_POINTER, INPUT_PROP_BUTTONPAD = 0x00, 0x02
BUS_I2C = 0x18

# linux/uinput.h: _IOW('U', n, int) and _IO('U', n)
def _iow(n, size=4):
    return (1 << 30) | (size << 16) | (ord("U") << 8) | n


UI_DEV_CREATE = (ord("U") << 8) | 1
UI_DEV_DESTROY = (ord("U") << 8) | 2
UI_SET_EVBIT = _iow(100)
UI_SET_KEYBIT = _iow(101)
UI_SET_ABSBIT = _iow(103)
UI_SET_PROPBIT = _iow(110)
UI_DEV_SETUP = _iow(3, 92)  # struct uinput_setup
UI_ABS_SETUP = _iow(4, 28)  # struct uinput_abs_setup

NAME = b"niox fake touchpad"
W, H, RES = 3000, 2000, 30  # units, units/mm: a 100 x 67 mm pad
AXES = [
    (ABS_X, 0, W, RES),
    (ABS_Y, 0, H, RES),
    (ABS_PRESSURE, 0, 255, 0),
    (ABS_MT_SLOT, 0, 4, 0),
    (ABS_MT_POSITION_X, 0, W, RES),
    (ABS_MT_POSITION_Y, 0, H, RES),
    (ABS_MT_TRACKING_ID, 0, 65535, 0),
]
KEYS = [BTN_LEFT, BTN_TOOL_FINGER, BTN_TOUCH, BTN_TOOL_DOUBLETAP, BTN_TOOL_TRIPLETAP]


def create():
    fd = os.open("/dev/uinput", os.O_WRONLY | os.O_NONBLOCK)
    for ev in (EV_KEY, EV_ABS):
        fcntl.ioctl(fd, UI_SET_EVBIT, ev)
    for key in KEYS:
        fcntl.ioctl(fd, UI_SET_KEYBIT, key)
    for prop in (INPUT_PROP_POINTER, INPUT_PROP_BUTTONPAD):
        fcntl.ioctl(fd, UI_SET_PROPBIT, prop)
    for code, lo, hi, res in AXES:
        fcntl.ioctl(fd, UI_SET_ABSBIT, code)
        # struct uinput_abs_setup { __u16 code; struct input_absinfo
        # { value, minimum, maximum, fuzz, flat, resolution } }
        fcntl.ioctl(fd, UI_ABS_SETUP, struct.pack("HxxIiiiii", code, 0, lo, hi, 0, 0, res))
    # struct uinput_setup { struct input_id { bustype, vendor, product,
    # version }; char name[80]; __u32 ff_effects_max; }
    fcntl.ioctl(fd, UI_DEV_SETUP, struct.pack("HHHH80sI", BUS_I2C, 0x6e78, 0x7470, 1, NAME, 0))
    fcntl.ioctl(fd, UI_DEV_CREATE)
    return fd


def emit(fd, events):
    now = time.time()
    sec, usec = int(now), int((now % 1) * 1e6)
    buf = b"".join(struct.pack("qqHHi", sec, usec, t, c, v) for t, c, v in events)
    os.write(fd, buf + struct.pack("qqHHi", sec, usec, EV_SYN, SYN_REPORT, 0))


def swipe(fd, tracking_id):
    x, y = 1000, 1000
    emit(fd, [
        (EV_ABS, ABS_MT_SLOT, 0), (EV_ABS, ABS_MT_TRACKING_ID, tracking_id),
        (EV_ABS, ABS_MT_POSITION_X, x), (EV_ABS, ABS_MT_POSITION_Y, y),
        (EV_KEY, BTN_TOUCH, 1), (EV_KEY, BTN_TOOL_FINGER, 1),
        (EV_ABS, ABS_X, x), (EV_ABS, ABS_Y, y), (EV_ABS, ABS_PRESSURE, 60),
    ])
    for _ in range(40):
        time.sleep(0.012)
        x += 25
        emit(fd, [(EV_ABS, ABS_MT_POSITION_X, x), (EV_ABS, ABS_X, x)])
    emit(fd, [
        (EV_ABS, ABS_MT_TRACKING_ID, -1), (EV_KEY, BTN_TOUCH, 0),
        (EV_KEY, BTN_TOOL_FINGER, 0), (EV_ABS, ABS_PRESSURE, 0),
    ])


def tap(fd, tracking_id, x, y):
    emit(fd, [
        (EV_ABS, ABS_MT_SLOT, 0), (EV_ABS, ABS_MT_TRACKING_ID, tracking_id),
        (EV_ABS, ABS_MT_POSITION_X, x), (EV_ABS, ABS_MT_POSITION_Y, y),
        (EV_KEY, BTN_TOUCH, 1), (EV_KEY, BTN_TOOL_FINGER, 1),
        (EV_ABS, ABS_X, x), (EV_ABS, ABS_Y, y), (EV_ABS, ABS_PRESSURE, 60),
    ])
    time.sleep(0.05)
    emit(fd, [
        (EV_ABS, ABS_MT_TRACKING_ID, -1), (EV_KEY, BTN_TOUCH, 0),
        (EV_KEY, BTN_TOOL_FINGER, 0), (EV_ABS, ABS_PRESSURE, 0),
    ])


def read_taps(fd):
    n = 0
    for line in sys.stdin:
        words = line.split()
        if len(words) == 3 and words[0] == "tap":
            n += 1
            tap(fd, n, int(words[1]), int(words[2]))
            print(f"tapped {words[1]} {words[2]}", flush=True)
        elif words:
            print(f"expected `tap X Y`, got {line.strip()!r}", file=sys.stderr, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--swipe", action="store_true", help="swipe every 3 s")
    mode.add_argument("--stdin", action="store_true", help="tap where each `tap X Y` line says")
    args = parser.parse_args()
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    fd = create()
    print(f"created {NAME.decode()}", flush=True)
    try:
        if args.stdin:
            read_taps(fd)
            return 0
        n = 0
        while True:
            time.sleep(3)
            if args.swipe:
                n += 1
                swipe(fd, n)
    except KeyboardInterrupt:
        pass
    finally:
        fcntl.ioctl(fd, UI_DEV_DESTROY)
        os.close(fd)
    return 0


if __name__ == "__main__":
    sys.exit(main())
