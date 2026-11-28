#!/usr/bin/env python3
"""Measures nioxd's event-to-uinput latency.

A fake keyboard plays numbered frames, each a lone MSC_SCAN whose value
is the frame's number (no key, so nothing types anywhere), and a
listener reads them back from a `niox virtual keyboard` with the
kernel's timestamps. The latency of a frame is the listener's kernel
timestamp (taken when nioxd wrote it to uinput, however late the
listener reads it) minus the moment the fake keyboard wrote it. Both
sides use CLOCK_REALTIME; across machines, `offset` estimates the clock
difference from the fastest of many UDP round trips.

Run as root on the test VMs. Host-local passthrough, all on the host
(focus at home):

    sudo python3 -I km-latency.py listen >recv.log &
    sudo python3 -I km-latency.py inject >send.log
    python3 -I km-latency.py report send.log recv.log

Host to client (focus on the client; start the listener there first):

    client$ sudo python3 -I km-latency.py echo &
    client$ sudo python3 -I km-latency.py listen >recv.log &
    host$   sudo python3 -I km-latency.py offset <client-ip> >offset.log
    host$   sudo python3 -I km-latency.py inject >send.log
    host$   sudo python3 -I km-latency.py offset <client-ip> >>offset.log
    any$    python3 -I km-latency.py report send.log recv.log --offset offset.log

`listen` exits after --count frames or --timeout seconds of silence;
`inject` waits --settle seconds after creating its device (for nioxd to
grab it and grow its virtual keyboard) before the first frame. Run
`inject` under `chrt -f 50` so that only nioxd's scheduling is measured.
Only the standard library is used, so it runs on a stock VM.
"""

import argparse
import fcntl
import glob
import os
import select
import socket
import struct
import sys
import time

EV_SYN, EV_KEY, EV_MSC = 0x00, 0x01, 0x04
SYN_REPORT, MSC_SCAN = 0, 4


def _iow(n, size=4):
    return (1 << 30) | (size << 16) | (ord("U") << 8) | n


UI_DEV_CREATE = (ord("U") << 8) | 1
UI_DEV_DESTROY = (ord("U") << 8) | 2
UI_SET_EVBIT = _iow(100)
UI_SET_KEYBIT = _iow(101)
UI_SET_MSCBIT = _iow(104)
UI_DEV_SETUP = _iow(3, 92)
EVENT = struct.Struct("qqHHi")
PORT = 4778


def inject(args):
    fd = os.open("/dev/uinput", os.O_WRONLY)
    fcntl.ioctl(fd, UI_SET_EVBIT, EV_KEY)
    for key in list(range(1, 54)) + [57]:  # enough to look like a keyboard
        fcntl.ioctl(fd, UI_SET_KEYBIT, key)
    fcntl.ioctl(fd, UI_SET_EVBIT, EV_MSC)
    fcntl.ioctl(fd, UI_SET_MSCBIT, MSC_SCAN)
    setup = struct.pack("HHHH80sI", 0x03, 0x6E78, 0x6C61, 1, b"niox latency probe", 0)
    fcntl.ioctl(fd, UI_DEV_SETUP, setup)
    fcntl.ioctl(fd, UI_DEV_CREATE)
    try:
        time.sleep(args.settle)
        period = 1 / args.rate
        start = time.monotonic()
        for seq in range(1, args.count + 1):
            delay = start + seq * period - time.monotonic()
            if delay > 0:
                time.sleep(delay)
            buf = EVENT.pack(0, 0, EV_MSC, MSC_SCAN, seq) + EVENT.pack(0, 0, EV_SYN, SYN_REPORT, 0)
            t = time.clock_gettime_ns(time.CLOCK_REALTIME)
            os.write(fd, buf)
            print(seq, t, flush=False)
        time.sleep(0.5)
    finally:
        fcntl.ioctl(fd, UI_DEV_DESTROY)
        os.close(fd)
    sys.stdout.flush()


def find(name):
    for path in sorted(glob.glob("/sys/class/input/event*/device/name")):
        with open(path) as f:
            if f.read().strip() == name:
                return "/dev/input/" + path.split("/")[4]
    return None


def listen(args):
    deadline = time.monotonic() + args.timeout
    while (node := find(args.name)) is None:
        if time.monotonic() > deadline:
            sys.exit(f"no {args.name!r}")
        time.sleep(0.2)
    print(f"# {node}", file=sys.stderr, flush=True)
    fd = os.open(node, os.O_RDONLY)
    got, buf = 0, b""
    while got < args.count:
        # The device is replaced when its capabilities grow: reopen it.
        r, _, _ = select.select([fd], [], [], args.timeout)
        if not r:
            break
        try:
            buf += os.read(fd, EVENT.size * 64)
        except OSError:
            os.close(fd)
            while (node := find(args.name)) is None:
                time.sleep(0.05)
            fd = os.open(node, os.O_RDONLY)
            print(f"# reopened {node}", file=sys.stderr, flush=True)
            continue
        while len(buf) >= EVENT.size:
            sec, usec, kind, code, value = EVENT.unpack_from(buf)
            buf = buf[EVENT.size :]
            if kind == EV_MSC and code == MSC_SCAN:
                print(value, sec * 1_000_000_000 + usec * 1000)
                got += 1
    sys.stdout.flush()


def echo(_args):
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.bind(("0.0.0.0", PORT))
    while True:
        data, addr = sock.recvfrom(64)
        sock.sendto(data + struct.pack("q", time.clock_gettime_ns(time.CLOCK_REALTIME)), addr)


def offset(args):
    """Prints (remote - local) clock offset in ns from the fastest probe."""
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.settimeout(1)
    best = None
    for _ in range(args.probes):
        t0 = time.clock_gettime_ns(time.CLOCK_REALTIME)
        sock.sendto(struct.pack("q", t0), (args.peer, PORT))
        try:
            data = sock.recv(64)
        except socket.timeout:
            continue
        t2 = time.clock_gettime_ns(time.CLOCK_REALTIME)
        sent, t1 = struct.unpack("qq", data)
        if sent != t0:
            continue
        rtt = t2 - t0
        if best is None or rtt < best[0]:
            best = (rtt, t1 - (t0 + t2) // 2)
        time.sleep(0.002)
    if best is None:
        sys.exit("no echo")
    print(best[1], best[0])


def report(args):
    def load(path):
        out = {}
        with open(path) as f:
            for line in f:
                if line.strip() and not line.startswith("#"):
                    seq, t = line.split()
                    out[int(seq)] = int(t)
        return out

    sent, recv = load(args.send), load(args.recv)
    off = 0
    if args.offset:
        with open(args.offset) as f:
            offs = [int(line.split()[0]) for line in f if line.strip()]
        off = sum(offs) // len(offs)
        spread = (max(offs) - min(offs)) / 1000
        print(f"offset {off / 1000:.0f}us (drift {spread:.0f}us over {len(offs)} estimates)")
    lat = sorted((recv[s] - off - sent[s]) / 1000 for s in sent if s in recv)
    if not lat:
        sys.exit("no frames matched")

    def pct(p):
        return lat[min(len(lat) - 1, int(p / 100 * len(lat)))]

    print(
        f"n={len(lat)}/{len(sent)} p50={pct(50):.0f}us p90={pct(90):.0f}us "
        f"p99={pct(99):.0f}us max={lat[-1]:.0f}us (us)"
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("inject")
    p.add_argument("--count", type=int, default=2000)
    p.add_argument("--rate", type=float, default=100, help="frames per second")
    p.add_argument("--settle", type=float, default=3)
    p = sub.add_parser("listen")
    p.add_argument("--name", default="niox virtual keyboard")
    p.add_argument("--count", type=int, default=2000)
    p.add_argument("--timeout", type=float, default=30)
    sub.add_parser("echo")
    p = sub.add_parser("offset")
    p.add_argument("peer")
    p.add_argument("--probes", type=int, default=500)
    p = sub.add_parser("report")
    p.add_argument("send")
    p.add_argument("recv")
    p.add_argument("--offset")
    args = parser.parse_args()
    {"inject": inject, "listen": listen, "echo": echo, "offset": offset, "report": report}[args.cmd](args)


if __name__ == "__main__":
    main()
