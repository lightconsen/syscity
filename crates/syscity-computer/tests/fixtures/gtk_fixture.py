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
    parser.add_argument("--undecorated", action="store_true")
    parser.add_argument("--pointer-overlay", action="store_true")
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
        cover.set_default_size(560, 400)
        cover.move(100, 100)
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

    if args.pointer_overlay:
        window = Gtk.Window(title="Syscity Gtk Fixture Target")
        window.set_default_size(520, 430)
        window.set_decorated(False)
        window.connect("destroy", Gtk.main_quit)
        overlay = Gtk.EventBox()
        overlay.set_visible_window(True)
        overlay.set_above_child(True)
        overlay.set_can_focus(True)
        overlay.set_hexpand(True)
        overlay.set_vexpand(True)
        overlay.get_accessible().set_name("Pointer Overlay")
        overlay.add_events(
            Gdk.EventMask.BUTTON_PRESS_MASK
            | Gdk.EventMask.BUTTON_RELEASE_MASK
            | Gdk.EventMask.POINTER_MOTION_MASK
            | Gdk.EventMask.SCROLL_MASK
            | getattr(Gdk.EventMask, "SMOOTH_SCROLL_MASK", 0)
            | Gdk.EventMask.FOCUS_CHANGE_MASK
        )
        interaction = {"button_down": False}

        def overlay_press(widget, event):
            if event.button == 1:
                interaction["button_down"] = True
                widget.grab_focus()
            log(f"mouse_down button={event.button}")
            return False

        def overlay_release(_widget, event):
            if event.button == 1:
                interaction["button_down"] = False
            log(f"mouse_up button={event.button}")
            return False

        def overlay_motion(_widget, _event):
            if interaction["button_down"]:
                log("mouse_dragged")
            return False

        def overlay_scroll(_widget, event):
            direction = {
                Gdk.ScrollDirection.UP: "up",
                Gdk.ScrollDirection.DOWN: "down",
                Gdk.ScrollDirection.LEFT: "left",
                Gdk.ScrollDirection.RIGHT: "right",
            }.get(event.direction, "smooth")
            log(f"scroll direction={direction}")
            return False

        overlay.connect("button-press-event", overlay_press)
        overlay.connect("button-release-event", overlay_release)
        overlay.connect("motion-notify-event", overlay_motion)
        overlay.connect("scroll-event", overlay_scroll)
        window.add(overlay)
        window.show_all()
        window.present()
        log(f"ready covered=false pid={os.getpid()}")
        Gtk.main()
        return

    count = {"value": 0}

    window = Gtk.Window(title="Syscity Gtk Fixture Target")
    window.set_default_size(520, 430)
    if args.undecorated:
        window.set_decorated(False)
    window.move(120, 120)
    window.connect("destroy", Gtk.main_quit)

    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
    box.set_border_width(12)
    window.add(box)

    count_label = Gtk.Label(label="count=0")
    box.pack_start(count_label, False, False, 0)

    press_button = Gtk.Button(label="Press Me")
    rename_button = Gtk.Button(label="Rename Target")
    # Keep controls within the adapter's bounded tree read (depth 5).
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

    toggle = Gtk.CheckButton(label="Toggle Option")
    toggle.get_accessible().set_name("Toggle Option")
    toggle.connect(
        "toggled",
        lambda widget: log(f"toggle active={'true' if widget.get_active() else 'false'}"),
    )
    box.pack_start(toggle, False, False, 0)

    entry = Gtk.Entry()
    entry.set_text("seed")
    entry.get_accessible().set_name("Input Field")
    entry.connect("changed", lambda widget: log(f"text={widget.get_text()}"))
    entry.connect("focus-in-event", lambda *_: (log("focus input"), False)[1])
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
    drag.set_can_focus(True)
    drag.add_events(
        Gdk.EventMask.BUTTON_PRESS_MASK
        | Gdk.EventMask.BUTTON_RELEASE_MASK
        | Gdk.EventMask.POINTER_MOTION_MASK
        | Gdk.EventMask.SCROLL_MASK
        | Gdk.EventMask.KEY_PRESS_MASK
        | Gdk.EventMask.KEY_RELEASE_MASK
        | Gdk.EventMask.FOCUS_CHANGE_MASK
    )
    interaction = {"button_down": False}

    def on_button_press(widget, event):
        if event.button == 1:
            interaction["button_down"] = True
            widget.grab_focus()
        log(f"mouse_down button={event.button}")
        return False

    def on_button_release(_widget, event):
        if event.button == 1:
            interaction["button_down"] = False
        log(f"mouse_up button={event.button}")
        return False

    def on_motion(_widget, _event):
        if interaction["button_down"]:
            log("mouse_dragged")
        return False

    def on_scroll(_widget, event):
        direction = {
            Gdk.ScrollDirection.UP: "up",
            Gdk.ScrollDirection.DOWN: "down",
            Gdk.ScrollDirection.LEFT: "left",
            Gdk.ScrollDirection.RIGHT: "right",
        }.get(event.direction, "smooth")
        log(f"scroll direction={direction}")
        return False

    def on_key(_widget, event):
        name = Gdk.keyval_name(event.keyval) or "unknown"
        ctrl = bool(event.state & Gdk.ModifierType.CONTROL_MASK)
        log(f"key name={name.lower()} ctrl={'true' if ctrl else 'false'}")
        return False

    drag.connect("button-press-event", on_button_press)
    drag.connect("motion-notify-event", on_motion)
    drag.connect("button-release-event", on_button_release)
    drag.connect("scroll-event", on_scroll)
    drag.connect("key-press-event", on_key)
    box.pack_start(drag, False, False, 0)

    deep_label = Gtk.Label(label="Deep Label")
    box.pack_start(deep_label, False, False, 0)
    deep_button = Gtk.Button(label="Deep Press")
    deep_button.connect("clicked", lambda _widget: log("deep press"))
    box.pack_start(deep_button, False, False, 0)

    deep_root = Gtk.EventBox()
    deep_root.get_accessible().set_name("Deep Truncated Tree")
    deep_cursor = deep_root
    for _ in range(6):
        next_box = Gtk.Box()
        deep_cursor.add(next_box)
        deep_cursor = next_box
    deep_cursor.add(Gtk.Button(label="Too Deep"))
    box.pack_start(deep_root, False, False, 0)

    if args.undecorated:
        def log_drag_geometry(*_args):
            try:
                x, y = drag.translate_coordinates(window, 0, 0)
                log(
                    f"drag_origin x={x} y={y} "
                    f"width={drag.get_allocated_width()} height={drag.get_allocated_height()}"
                )
            except Exception as exc:
                log(f"drag_origin_error {exc}")
            if not window.get_mapped():
                return
            try:
                origin = window.get_position()
                if origin is None:
                    origin = (0, 0)
                log(f"window_origin x={origin[0]} y={origin[1]}")
            except Exception as exc:
                log(f"window_origin_error {exc}")

        drag.connect("size-allocate", lambda *_args: log_drag_geometry())
        GLib.timeout_add(300, lambda: (log_drag_geometry(), False)[1])
        GLib.timeout_add(700, lambda: (log_drag_geometry(), False)[1])

    selection_list = Gtk.ListBox()
    selection_list.set_selection_mode(Gtk.SelectionMode.MULTIPLE)
    selection_list.get_accessible().set_name("Selection List")
    for label in ("Select One", "Select Two"):
        row = Gtk.ListBoxRow()
        row.get_accessible().set_name(label)
        row.add(Gtk.Label(label=label))
        selection_list.add(row)
    box.pack_start(selection_list, False, False, 0)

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
