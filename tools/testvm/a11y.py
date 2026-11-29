#!/usr/bin/python3
"""Drives niox-settings over AT-SPI (its AccessKit tree), on a VM over SSH.

Run as the desktop's user, with the session bus and accessibility on:

  export DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/$(id -u)/bus
  busctl --user set-property org.a11y.Bus /org/a11y/bus org.a11y.Status IsEnabled b true
  python3 -I a11y.py dump

`focus` a field, then type into it with `virsh send-key`.

  a11y.py dump                 every node: role, name, text
  a11y.py click NAME [N]       clicks the N-th (default 0) button, check box, or radio button named NAME
  a11y.py focus NAME [N]       gives the N-th text field named NAME keyboard focus
  a11y.py text NAME [N]        prints that text field's text
  a11y.py has SUBSTRING        exit 0 if any node's name or text contains it
"""
import sys

import pyatspi


def app():
    desktop = pyatspi.Registry.getDesktop(0)
    for a in desktop:
        if a is not None and "niox" in (a.name or "").lower():
            return a
    sys.exit("niox-settings isn't on the a11y bus")


def nodes(node, depth=0):
    yield node, depth
    for i in range(node.childCount):
        child = node.getChildAtIndex(i)
        if child is not None:
            yield from nodes(child, depth + 1)


def text(node):
    try:
        t = node.queryText()
        return t.getText(0, t.characterCount)
    except NotImplementedError:
        return ""


ROLES = {
    "click": {"push button", "button", "check box", "radio button"},
    "focus": {"entry", "text"},
}


def find(name, n=0, roles=None):
    matches = [
        node
        for node, _ in nodes(app())
        if node.name == name and (roles is None or node.getRoleName() in roles)
    ]
    if len(matches) <= n:
        sys.exit(f"no node {n} named {name!r} ({len(matches)} found)")
    return matches[n]


def main():
    cmd, *args = sys.argv[1:]
    if cmd == "dump":
        for node, depth in nodes(app()):
            print("  " * depth + f"{node.getRoleName()} {node.name!r} {text(node)!r}")
    elif cmd == "click":
        node = find(args[0], int(args[1]) if len(args) > 1 else 0, ROLES["click"])
        node.queryAction().doAction(0)
    elif cmd == "focus":
        node = find(args[0], int(args[1]) if len(args) > 1 else 0, ROLES["focus"])
        node.queryComponent().grabFocus()
    elif cmd == "text":
        print(text(find(args[0], int(args[1]) if len(args) > 1 else 0, ROLES["focus"])))
    elif cmd == "has":
        needle = args[0]
        sys.exit(0 if any(needle in (n.name or "") or needle in text(n) for n, _ in nodes(app())) else 1)
    else:
        sys.exit(__doc__)


main()
