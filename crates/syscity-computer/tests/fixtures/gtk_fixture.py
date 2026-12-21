#!/usr/bin/env python3
"""Controlled GTK3 window used by the Linux live qualification tests.

The fixture has no production dependencies: it logs what real input and
AT-SPI actions did to a state file, never reads user data and exits when its
window is closed or the parent test drops the process.
"""

import argparse
import os
import sys

import gi

gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
from gi.repository import Gdk, GLib, Gtk  # noqa: E402


def parse_args():
    parser = argparse.ArgumentParser()
    parser.add_argument("--state", required=True)
    parser.add_argument("--cover", action="store_true")
    return parser.parse_args()


def main():
    args = parse_args()
    GLib.set_prgname("syscity-gtk-cover" if args.cover else "syscity-gtk-fixture")
    GLib.set_application_name("SyscityGtkCover" if args.cover else "SyscityGtkFixture")
    with open(args.state, "w", encoding="utf-8"):
        pass

    def log(line):
        with open(args.state, "a", encoding="utf-8") as handle:
            handle.write(line + "\n")
            handle.flush()

    if args.cover:
        cover = Gtk.Window(title="Syscity Gtk Fixture Cover")
        cover.set_default_size(460, 260)
        cover.move(120, 120)
        cover.set_accept_focus(False)
        cover.set_focus_on_map(False)
        cover.set_keep_above(True)
        cover.add(Gtk.Label(label="Cover"))
        cover.connect("destroy", Gtk.main_quit)
        cover.show_all()
        cover.present()
        log(f"ready covered=true pid={os.getpid()}")
        Gtk.main()
        return

    count = {"value": 0}

    window = Gtk.Window(title="Syscity Gtk Fixture Target")
    window.set_default_size(460, 260)
    window.move(120, 120)
    window.connect("destroy", Gtk.main_quit)

    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
    box.set_border_width(12)
    window.add(box)

    count_label = Gtk.Label(label="count=0")
    box.pack_start(count_label, False, False, 0)

    press_button = Gtk.Button(label="Press Me")
    rename_button = Gtk.Button(label="Rename Target")
    # Keep controls within the adapter's bounded depth-3 tree read.
    box.pack_start(press_button, False, False, 0)
    box.pack_start(rename_button, False, False, 0)

    def press(_widget):
        count["value"] += 1
        count_label.set_text(f"count={count['value']}")
        log(f"press count={count['value']}")

    def rename(_widget):
        press_button.set_label("Press Me Changed")
        log("rename label=Press Me Changed")

    press_button.connect("clicked", press)
    rename_button.connect("clicked", rename)

    entry = Gtk.Entry()
    entry.set_text("seed")
    entry.get_accessible().set_name("Input Field")
    entry.connect("changed", lambda widget: log(f"text={widget.get_text()}"))
    box.pack_start(entry, False, False, 0)

    password = Gtk.Entry()
    password.set_visibility(False)
    password.set_text("secret")
    password.get_accessible().set_name("Password Field")
    password.connect("changed", lambda _widget: log("password_changed"))
    box.pack_start(password, False, False, 0)

    drag = Gtk.EventBox()
    drag.get_accessible().set_name("Drag Area")
    drag.add(Gtk.Label(label="Drag Area"))
    drag.set_size_request(340, 44)
    drag.add_events(
        Gdk.EventMask.BUTTON_PRESS_MASK
        | Gdk.EventMask.BUTTON_RELEASE_MASK
        | Gdk.EventMask.POINTER_MOTION_MASK
    )
    drag.connect("button-press-event", lambda *_args: (log("mouse_down"), False)[1])
    drag.connect("motion-notify-event", lambda *_args: (log("mouse_dragged"), False)[1])
    drag.connect("button-release-event", lambda *_args: (log("mouse_up"), False)[1])
    box.pack_start(drag, False, False, 0)

    window.show_all()
    window.present()
    log(f"ready covered=false pid={os.getpid()}")
    Gtk.main()


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:  # pragma: no cover - surfaced by the test timeout/log
        print(f"gtk fixture failed: {exc}", file=sys.stderr, flush=True)
        raise
