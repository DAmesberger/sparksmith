#!/usr/bin/python3
"""Keep one virtual pointer attached to sway's seat for the session.

The headless backend has no input devices, so the seat has no pointer
capability and clients get no wl_pointer: `swaymsg seat seat0 cursor ...`
moves a cursor no client hears. This client creates a
zwlr_virtual_pointer_v1 (the device itself, never used to send events) and
stays connected; pointer input is then driven with sway's seat commands.
"""
import sys
import time

sys.path.insert(0, "/usr/local/lib/linux-desktop")
from pywayland.client import Display  # noqa: E402
from protocols.wlr_virtual_pointer_unstable_v1 import ZwlrVirtualPointerManagerV1  # noqa: E402
from protocols.wayland import WlSeat  # noqa: E402

display = Display()
display.connect()
registry = display.get_registry()
found = {}


def on_global(reg, name, interface, version):
    if interface == "zwlr_virtual_pointer_manager_v1":
        found["manager"] = reg.bind(name, ZwlrVirtualPointerManagerV1, 1)
    elif interface == "wl_seat" and "seat" not in found:
        found["seat"] = reg.bind(name, WlSeat, 1)


registry.dispatcher["global"] = on_global
display.roundtrip()
if "manager" not in found:
    sys.exit("virtual-pointer: the compositor has no zwlr_virtual_pointer_manager_v1")
pointer = found["manager"].create_virtual_pointer(found.get("seat"))
display.roundtrip()
print("virtual-pointer: attached", flush=True)
while display.dispatch(block=True) != -1:
    time.sleep(0)
