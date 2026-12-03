#!/usr/bin/python3
"""AT-SPI driver for the test desktop: read the accessibility tree of the
running apps and act on elements by name, role or path.

  at apps
  at tree [--app NAME] [--depth N] [--all] [--json]
  at find TEXT [--role ROLE] [--app NAME] [--exact]
  at press TEXT [--role ROLE] [--app NAME] [--exact] [--index I] [--action NAME]
  at focus TEXT ...
  at set-text TEXT VALUE ...
  at bounds TEXT ...         (prints the centre "X Y" for a pixel click)

TEXT matches the accessible name (case-insensitive substring; --exact for
equality) or, when it starts with '@', an element path from `tree`
(for example @0.2.5). Coordinates are screen pixels: sway tiles the window
to the whole 1920x1080 output, so window and screen coordinates agree.
"""
import argparse
import json
import sys
import warnings

warnings.filterwarnings("ignore", category=DeprecationWarning)

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi  # noqa: E402

MAX_NODES = 20000


def desktop_apps():
    desktop = Atspi.get_desktop(0)
    apps = []
    for i in range(desktop.get_child_count()):
        app = desktop.get_child_at_index(i)
        if app is not None:
            apps.append(app)
    return apps


def pick_apps(name):
    apps = desktop_apps()
    if name:
        apps = [a for a in apps if name.lower() in (a.get_name() or "").lower()]
    else:
        # Default: everything but the AT-SPI registry and portal helpers.
        apps = [a for a in apps if (a.get_name() or "") not in ("", "at-spi-bus-launcher")]
    return apps


def has(node, iface):
    try:
        return iface in node.get_interfaces()
    except Exception:
        return False


def extents(node):
    if not has(node, "Component"):
        return None
    try:
        r = Atspi.Component.get_extents(node, Atspi.CoordType.SCREEN)
        return [r.x, r.y, r.width, r.height]
    except Exception:
        return None


def actions(node):
    if not has(node, "Action"):
        return []
    try:
        return [Atspi.Action.get_action_name(node, i) for i in range(Atspi.Action.get_n_actions(node))]
    except Exception:
        return []


STATE_NAMES = ("focused", "selected", "checked", "pressed", "expanded", "editable", "focusable")


def states(node):
    try:
        ss = node.get_state_set()
    except Exception:
        return []
    out = []
    for s in STATE_NAMES:
        st = getattr(Atspi.StateType, s.upper(), None)
        if st is not None and ss.contains(st):
            out.append(s)
    if not ss.contains(Atspi.StateType.SHOWING):
        out.append("hidden")
    if not ss.contains(Atspi.StateType.ENABLED) and not ss.contains(Atspi.StateType.SENSITIVE):
        out.append("disabled")
    return out


def value_of(node):
    try:
        if has(node, "Text"):
            n = Atspi.Text.get_character_count(node)
            if n:
                return Atspi.Text.get_text(node, 0, min(n, 200))
        if has(node, "Value"):
            return Atspi.Value.get_current_value(node)
    except Exception:
        pass
    return None


def describe(node, path):
    d = {
        "path": path,
        "role": node.get_role_name(),
        "name": node.get_name() or "",
    }
    desc = node.get_description() or ""
    if desc:
        d["description"] = desc
    val = value_of(node)
    if val not in (None, "", d["name"]):
        d["value"] = val
    box = extents(node)
    if box:
        d["box"] = box
    st = states(node)
    if st:
        d["states"] = st
    acts = actions(node)
    if acts:
        d["actions"] = acts
    return d


def walk(apps, depth, include_hidden):
    count = 0
    for ai, app in enumerate(apps):
        stack = [(app, str(ai), 0)]
        while stack:
            node, path, level = stack.pop()
            count += 1
            if count > MAX_NODES:
                return
            d = describe(node, path)
            if level > 0 and not include_hidden and "hidden" in d.get("states", []):
                continue
            yield d, node, level
            if depth is not None and level >= depth:
                continue
            try:
                n = node.get_child_count()
            except Exception:
                n = 0
            kids = []
            for i in range(n):
                try:
                    c = node.get_child_at_index(i)
                except Exception:
                    c = None
                if c is not None:
                    kids.append((c, f"{path}.{i}", level + 1))
            stack.extend(reversed(kids))


def resolve_path(apps, path):
    parts = [int(p) for p in path.split(".")]
    node = apps[parts[0]]
    for i in parts[1:]:
        node = node.get_child_at_index(i)
        if node is None:
            raise SystemExit(f"no element at @{path}")
    return node


def matches(args):
    apps = pick_apps(args.app)
    if not apps:
        raise SystemExit("no accessible application (is the app running, and AT-SPI on?)")
    if args.text.startswith("@"):
        path = args.text[1:]
        node = resolve_path(apps, path)
        return [(describe(node, path), node)]
    want = args.text.lower()
    found = []
    for d, node, _ in walk(apps, None, args.all if hasattr(args, "all") else False):
        name = d["name"].lower()
        ok = name == want if args.exact else want in name
        if ok and args.role and d["role"] != args.role:
            ok = False
        if ok:
            found.append((d, node))
    return found


def one(args):
    found = matches(args)
    if not found:
        raise SystemExit(f"no element matches {args.text!r}" + (f" with role {args.role}" if args.role else ""))
    if args.index >= len(found):
        raise SystemExit(f"{len(found)} matches; index {args.index} is out of range")
    if len(found) > 1 and args.index == 0:
        print(f"note: {len(found)} matches, using the first (see `at find`)", file=sys.stderr)
    return found[args.index]


def line(d, level=0):
    s = "  " * level + f"[{d['path']}] {d['role']}"
    if d["name"]:
        s += f" {json.dumps(d['name'])}"
    if "value" in d:
        s += f" value={json.dumps(d['value'])}"
    if "box" in d:
        x, y, w, h = d["box"]
        s += f" @{x},{y} {w}x{h}"
    if d.get("states"):
        s += " {" + ",".join(d["states"]) + "}"
    if d.get("actions"):
        s += " actions=" + ",".join(d["actions"])
    return s


def main():
    p = argparse.ArgumentParser(prog="at", description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)
    sub.add_parser("apps")
    t = sub.add_parser("tree")
    t.add_argument("--app")
    t.add_argument("--depth", type=int)
    t.add_argument("--all", action="store_true", help="include elements that are not showing")
    t.add_argument("--json", action="store_true")
    for name in ("find", "press", "focus", "bounds", "set-text"):
        s = sub.add_parser(name)
        s.add_argument("text")
        if name == "set-text":
            s.add_argument("value")
        s.add_argument("--role")
        s.add_argument("--app")
        s.add_argument("--exact", action="store_true")
        s.add_argument("--all", action="store_true")
        s.add_argument("--index", type=int, default=0)
        if name == "press":
            s.add_argument("--action", help="action name (default: the first one)")
        if name == "find":
            s.add_argument("--json", action="store_true")
    args = p.parse_args()

    if args.cmd == "apps":
        for i, a in enumerate(desktop_apps()):
            print(f"[{i}] {a.get_name()!r} pid={a.get_process_id()} children={a.get_child_count()}")
        return
    if args.cmd == "tree":
        apps = pick_apps(args.app)
        if args.json:
            print(json.dumps([d for d, _, _ in walk(apps, args.depth, args.all)], indent=1))
        else:
            for d, _, level in walk(apps, args.depth, args.all):
                print(line(d, level))
        return
    if args.cmd == "find":
        found = matches(args)
        if args.json:
            print(json.dumps([d for d, _ in found], indent=1))
        else:
            for d, _ in found:
                print(line(d))
        if not found:
            sys.exit(1)
        return
    d, node = one(args)
    if args.cmd == "bounds":
        if "box" not in d:
            raise SystemExit("element has no on-screen extents")
        x, y, w, h = d["box"]
        print(f"{x + w // 2} {y + h // 2}")
    elif args.cmd == "press":
        names = actions(node)
        if not names:
            raise SystemExit(f"{line(d)}\nhas no actions; click its centre instead (`bounds`)")
        idx = 0 if not args.action else names.index(args.action) if args.action in names else -1
        if idx < 0:
            raise SystemExit(f"no action {args.action!r}; has {names}")
        ok = Atspi.Action.do_action(node, idx)
        print(f"{names[idx]}: {line(d)}" + ("" if ok else " (refused)"))
        if not ok:
            sys.exit(1)
    elif args.cmd == "focus":
        if not has(node, "Component") or not Atspi.Component.grab_focus(node):
            raise SystemExit(f"cannot focus {line(d)}")
        print(f"focused: {line(d)}")
    elif args.cmd == "set-text":
        if has(node, "EditableText") and Atspi.EditableText.set_text_contents(node, args.value):
            print(f"set: {line(d)}")
            return
        if has(node, "Value"):
            try:
                Atspi.Value.set_current_value(node, float(args.value))
                print(f"set value: {line(d)}")
                return
            except ValueError:
                pass
        raise SystemExit(f"{line(d)}\nis not settable; focus it and type instead")


if __name__ == "__main__":
    try:
        main()
    except BrokenPipeError:
        pass
