#!/usr/bin/env python3
"""Minimal XDG portal service implementing org.freedesktop.portal.Screenshot.

Used to runtime-test skydrive's Wayland portal client without a compositor:
answers `Screenshot(parent, options)` with a Request handle, then emits
`Response` with a `file://` URI to a generated PNG (or response=1 when
MOCK_PORTAL_RESPONSE=1 to simulate the user cancelling).
"""
import os
import struct
import sys
import zlib

import dbus
import dbus.mainloop.glib
import dbus.service
from gi.repository import GLib

SHOT_PATH = "/tmp/portal-shot.png"
RESPONSE_CODE = int(os.environ.get("MOCK_PORTAL_RESPONSE", "0"))
WIDTH, HEIGHT = 64, 48


def write_png(path, width, height):
    def chunk(kind, data):
        return (struct.pack(">I", len(data)) + kind + data
                + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF))

    rows = bytearray()
    for y in range(height):
        rows.append(0)  # filter type 0
        for x in range(width):
            rows += bytes(((x * 4) % 256, (y * 5) % 256, ((x + y) * 3) % 256, 255))
    raw = bytes(rows)
    png = b"\x89PNG\r\n\x1a\n"
    png += chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0))
    png += chunk(b"IDAT", zlib.compress(raw, 6))
    png += chunk(b"IEND", b"")
    with open(path, "wb") as handle:
        handle.write(png)


class Request(dbus.service.Object):
    @dbus.service.signal("org.freedesktop.portal.Request", signature="ua{sv}")
    def Response(self, response, results):
        pass


class ScreenshotPortal(dbus.service.Object):
    def __init__(self, bus):
        self._bus = bus
        super().__init__(bus, "/org/freedesktop/portal/desktop")

    @dbus.service.method("org.freedesktop.portal.Screenshot", in_signature="sa{sv}",
                         out_signature="o", sender_keyword="sender")
    def Screenshot(self, parent_window, options, sender=None):
        token = str(options.get("handle_token", "skydrive"))
        sender_norm = str(sender).lstrip(":").replace(".", "_")
        handle = f"/org/freedesktop/portal/desktop/request/{sender_norm}/{token}"
        GLib.timeout_add(50, self._answer, handle)
        return dbus.ObjectPath(handle)

    def _answer(self, handle):
        request = Request(self._bus, handle)
        if RESPONSE_CODE == 0:
            request.Response(dbus.UInt32(0), {"uri": dbus.String(f"file://{SHOT_PATH}")})
        else:
            request.Response(dbus.UInt32(RESPONSE_CODE), {})
        return False


def main():
    write_png(SHOT_PATH, WIDTH, HEIGHT)
    dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
    bus = dbus.SessionBus()
    name = dbus.service.BusName("org.freedesktop.portal.Desktop", bus)
    portal = ScreenshotPortal(bus)
    print("MOCK_PORTAL_READY", flush=True)
    loop = GLib.MainLoop()
    loop.run()


if __name__ == "__main__":
    sys.exit(main())
