"""One pointer gesture on sway's seat, through a wlr virtual pointer.

Run in the desktop by `linux-desktop` (piped to python3). sway's own
`seat cursor` commands send no wl_pointer motion while a button is down and
no axis events; a virtual pointer sends both.

  move X Y
  click X Y [BUTTON] [--double]
  drag X1 Y1 X2 Y2 [BUTTON] [--steps N] [--hold SECONDS]
  scroll X Y up|down|left|right [N]
and --mod ctrl+shift with any of them.
"""
import argparse
import subprocess
import sys
import time

sys.path.insert(0, "/usr/local/lib/linux-desktop")
from pywayland.client import Display  # noqa: E402
from protocols.wayland import WlSeat  # noqa: E402
from protocols.wlr_virtual_pointer_unstable_v1 import ZwlrVirtualPointerManagerV1  # noqa: E402

WIDTH, HEIGHT = 1920, 1080  # the fixed output (image/sway.config)
BUTTONS = {"left": 0x110, "right": 0x111, "middle": 0x112}
WHEEL = {"up": (0, -1), "down": (0, 1), "left": (1, -1), "right": (1, 1)}  # axis, sign
NOTCH = 15.0  # wl_pointer axis units of one wheel notch
MODS = {
    "ctrl": "ctrl", "control": "ctrl", "shift": "shift", "alt": "alt", "opt": "alt",
    "option": "alt", "super": "logo", "logo": "logo", "cmd": "logo", "meta": "logo",
}
# egui reads the hover position from a frame before a press: let one pass.
SETTLE, STEP = 0.05, 0.02


def coordinate(limit):
    def parse(text):
        value = int(text)
        if not 0 <= value < limit:
            raise argparse.ArgumentTypeError(f"{value} is outside 0..{limit - 1}")
        return value
    return parse


def modifiers(text):
    names = [MODS.get(m.lower()) for m in text.split("+")]
    if None in names:
        raise argparse.ArgumentTypeError(f"unknown modifier in {text}")
    return list(dict.fromkeys(names))


def count(text):
    value = int(text)
    if not 1 <= value <= 1000:
        raise argparse.ArgumentTypeError("1 to 1000")
    return value


X, Y = coordinate(WIDTH), coordinate(HEIGHT)
verb = sys.argv[1]
parser = argparse.ArgumentParser(prog=f"linux-desktop {verb}")
for point in ("", "2") if verb == "drag" else ("",):
    parser.add_argument("x" + point, type=X)
    parser.add_argument("y" + point, type=Y)
if verb in ("click", "drag"):
    parser.add_argument("button", nargs="?", choices=BUTTONS, default="left")
if verb == "click":
    parser.add_argument("--double", action="store_true")
elif verb == "drag":
    parser.add_argument("--steps", type=count, default=12)
    parser.add_argument("--hold", type=float, default=0.0)
elif verb == "scroll":
    parser.add_argument("direction", choices=WHEEL)
    parser.add_argument("n", nargs="?", type=count, default=3)
parser.add_argument("--mod", type=modifiers, default=[])
args = parser.parse_intermixed_args(sys.argv[2:])

display = Display()
display.connect()
found = {}


def on_global(registry, name, interface, _version):
    if interface == "zwlr_virtual_pointer_manager_v1":
        found["manager"] = registry.bind(name, ZwlrVirtualPointerManagerV1, 1)
    elif interface == "wl_seat" and "seat" not in found:
        found["seat"] = registry.bind(name, WlSeat, 1)


registry = display.get_registry()
registry.dispatcher["global"] = on_global
display.roundtrip()
if "manager" not in found:
    sys.exit("linux-desktop: the compositor has no zwlr_virtual_pointer_manager_v1")
pointer = found["manager"].create_virtual_pointer(found.get("seat"))


def now():
    return int(time.monotonic() * 1000) & 0xFFFFFFFF


def send(pause):
    """End the event group, hand it to sway and wait `pause` seconds."""
    pointer.frame()
    display.roundtrip()
    time.sleep(pause)


def move(x, y, pause=SETTLE):
    pointer.motion_absolute(now(), x, y, WIDTH, HEIGHT)
    send(pause)


def button(name, down, pause):
    pointer.button(now(), BUTTONS[name], int(down))
    send(pause)


def gesture():
    move(args.x, args.y)
    if verb == "click":
        for _ in range(2 if args.double else 1):
            button(args.button, True, 0.03)
            button(args.button, False, SETTLE)
    elif verb == "drag":
        button(args.button, True, SETTLE)
        try:
            for i in range(1, args.steps + 1):
                move(
                    args.x + round((args.x2 - args.x) * i / args.steps),
                    args.y + round((args.y2 - args.y) * i / args.steps),
                    STEP,
                )
            time.sleep(max(SETTLE, args.hold))
        finally:
            button(args.button, False, SETTLE)
    elif verb == "scroll":
        axis, sign = WHEEL[args.direction]
        for _ in range(args.n):
            pointer.axis_source(0)
            pointer.axis_discrete(now(), axis, sign * NOTCH, sign)
            send(STEP)


held = None
if args.mod:
    # A virtual keyboard holds the modifiers until its stdin text, sent after
    # the gesture, ends (`wtype -`); it then releases them itself.
    held = subprocess.Popen(
        ["wtype", *(a for m in args.mod for a in ("-M", m)), "-",
         *(a for m in args.mod for a in ("-m", m))], stdin=subprocess.PIPE
    )
    time.sleep(0.15)
try:
    gesture()
finally:
    if held:
        held.stdin.close()
        held.wait()
    pointer.destroy()
    display.roundtrip()
    display.disconnect()
