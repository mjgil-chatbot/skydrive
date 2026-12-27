#!/usr/bin/env python3
"""GTK3 fixture window for the skydrive Linux runtime test (AT-SPI2 + XTest)."""
import sys
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk, GLib  # noqa: E402

counter = {"count": 0}


def on_press(_button):
    counter["count"] += 1
    label.set_text(f"count: {counter['count']}")
    print(f"PRESSED count={counter['count']}", flush=True)


def report():
    print(f"RESULT count={counter['count']} field={entry.get_text()!r}", flush=True)
    return False


window = Gtk.Window(title="SkyDrive Linux Fixture")
window.set_default_size(520, 260)
window.connect("destroy", Gtk.main_quit)
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12)
box.set_border_width(16)
label = Gtk.Label(label="count: 0")
button = Gtk.Button(label="Press Me")
button.connect("clicked", on_press)
entry = Gtk.Entry()
entry.set_text("")
box.pack_start(label, False, False, 0)
box.pack_start(button, False, False, 0)
box.pack_start(entry, False, False, 0)
window.add(box)
window.show_all()
entry.grab_focus()
GLib.timeout_add(12000, report)
print("APP_READY", flush=True)
Gtk.main()
