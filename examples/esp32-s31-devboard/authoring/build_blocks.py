"""Record the power LED (R2 and D1 on sheet 1) as a smart parametric block.

Its blueprint carries design parameters, checks and an advisory value
formula, so the block's Parameters, Datasheet Checks, Suggested Values and
Apply Suggested Values have something to show on the shipped board. The
values are physics, not a datasheet: the series resistor carries the LED
current I = (V_supply - V_f) / R. The parameters are the user's to set:
3.3 V supply, 2.1 V forward voltage (a typical green LED; take yours from
its datasheet), 2.5 mA target, 20 mA limit and a 0.1 W resistor. With R2 at
470 ohm (2.55 mA) every check passes and the suggestion, the E24 value
nearest (3.3 - 2.1) / 2.5 mA = 480 ohm, is R2's own 470 ohm. Change a
parameter and the checks and the suggestion follow; nothing changes R2 until
Apply Suggested Values is pressed:

- Supply voltage 5 V: LED current 6.2 mA, over 1.5 times the target (Warn);
  suggested 1.2 kohm.
- Target LED current 6 mA: 2.55 mA is under half of it (Unmet).
- Supply voltage 2.2 V: 0.1 V cannot drive the LED (Forbid).

This tool replays the replay through `sparksmith stdio --operator`, leaves
out any block requests a previous run recorded, and records the block's
requests just before the final `project.save`. Run it from the repository
root, then `regenerate.sh`:

    python3 -B examples/esp32-s31-devboard/authoring/build_blocks.py

`cargo test -p sparksmith-automation --test example_replay` fails until the
committed example is what the replay builds.
"""
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from board_shape import REPLAY, Recorder, kind  # noqa: E402

# Each script ends with ok(), warn(...), require(...) or forbid(...): the
# Pass, Warn, Unmet and Forbid verdicts of Datasheet Checks.
HEADROOM = """
let vs = param("v_supply");
let vf = param("v_f");
if vs - vf < 0.2 {
    forbid("A " + vs + " V supply cannot drive an LED of " + vf + " V forward voltage: the resistor needs at least 0.2 V.", ["led"])
} else {
    ok()
}
"""

CURRENT = """
if !has_value("r_series") {
    require("Bind the series resistor and give it a resistance.", ["r_series"])
} else {
    let i = (param("v_supply") - param("v_f")) / value("r_series");
    let target = param("i_led");
    let ma = round(i * 10000.0) / 10.0;
    let target_ma = round(target * 10000.0) / 10.0;
    if i > param("i_max") {
        forbid("LED current " + ma + " mA is over the LED's limit of " + round(param("i_max") * 10000.0) / 10.0 + " mA.", ["r_series", "led"])
    } else if i < 0.5 * target {
        require("LED current " + ma + " mA is under half the target (" + target_ma + " mA): the LED will be dim. Lower the resistance.", ["r_series"])
    } else if i < 0.75 * target {
        warn("LED current " + ma + " mA is below target (" + target_ma + " mA). Lower the resistance.", ["r_series"])
    } else if i > 1.3 * target {
        warn("LED current " + ma + " mA is over target (" + target_ma + " mA). Raise the resistance to save power.", ["r_series"])
    } else {
        ok()
    }
}
"""

POWER = """
if !has_value("r_series") {
    ok()
} else {
    let v = param("v_supply") - param("v_f");
    let p = v * v / value("r_series");
    let mw = round(p * 10000.0) / 10.0;
    if p > param("p_rated") {
        forbid("The series resistor dissipates " + mw + " mW, over its rating.", ["r_series"])
    } else if p > 0.5 * param("p_rated") {
        warn("The series resistor dissipates " + mw + " mW, over half its rating.", ["r_series"])
    } else {
        ok()
    }
}
"""

OHMS_LAW = "Ohm's law: I = (V_supply - V_f) / R"


def blueprint():
    return {
        "source": "Power LED: series resistor sized for the LED current",
        "anchor_slot": "led",
        "slots": [
            {"name": "led", "role": "diode"},
            {"name": "r_series", "role": "resistor"},
        ],
        "topology": [
            {"from_slot": "r_series", "from_pin": "*", "to_slot": "led", "to_pin": "A", "net_tag": "led_a"},
        ],
        "params": [
            {"name": "v_supply", "label": "Supply voltage", "unit": "V", "default_si": 3.3, "min_si": 1.0, "max_si": 30.0},
            {"name": "v_f", "label": "LED forward voltage", "unit": "V", "default_si": 2.1, "min_si": 1.0, "max_si": 5.0},
            {"name": "i_led", "label": "Target LED current", "unit": "A", "default_si": 0.0025, "min_si": 0.0001, "max_si": 0.05},
            {"name": "i_max", "label": "LED current limit", "unit": "A", "default_si": 0.02, "min_si": 0.001, "max_si": 0.1},
            {"name": "p_rated", "label": "Resistor power rating", "unit": "W", "default_si": 0.1, "min_si": 0.01, "max_si": 1.0},
        ],
        "rules": [
            {"id": "headroom", "summary": "Supply drives the LED", "script": HEADROOM.strip()},
            {"id": "current", "summary": "LED current near its target", "script": CURRENT.strip(), "source": OHMS_LAW},
            {"id": "resistor_power", "summary": "Series resistor within its power rating", "script": POWER.strip(),
             "source": "P = (V_supply - V_f)^2 / R"},
        ],
        "computes": [
            {"slot": "r_series", "label": "Series resistance", "unit": "Ω",
             "script": 'snap_e24((param("v_supply") - param("v_f")) / param("i_led"))',
             "source": OHMS_LAW + ", nearest E24 value"},
        ],
    }


def power_led(s):
    """The block, its blueprint, its two slots bound, its layout captured."""
    ids = {i["designator"]: i["id"] for i in s.project()["instances"]}
    r2, d1 = ids["R2"], ids["D1"]
    made = s.apply("Block", "block.add", {"parts": sorted([r2, d1]), "name": "Power LED"})
    block = made["outcome"]["block"]
    s.apply("Block", "block.set_blueprint", {"id": block, "blueprint": blueprint()})
    s.apply("Block", "block.set_slot_binding", {"id": block, "slot": "led", "instance": d1})
    s.apply("Block", "block.set_slot_binding", {"id": block, "slot": "r_series", "instance": r2})
    s.apply("Block", "block.capture_blueprint", {"id": block})


def is_block(request):
    return request["command"] == "project.apply" and request["params"]["operation"]["editor"] == "Block"


def main():
    with open(REPLAY, encoding="utf-8") as f:
        requests = [json.loads(line) for line in f.read().splitlines()]
    s = Recorder()
    for request in requests:
        if is_block(request):
            continue
        if kind(request) == "project.save":
            power_led(s)
            s.out.append(json.dumps(request, separators=(",", ":"), ensure_ascii=False))
        else:
            s.send(request)
    s.close()
    target = os.environ.get("BLOCKS_OUT", REPLAY)
    with open(target, "w", encoding="utf-8") as f:
        f.write("\n".join(s.out) + "\n")
    print(f"{len(s.out)} requests recorded in {target}")


if __name__ == "__main__":
    main()
