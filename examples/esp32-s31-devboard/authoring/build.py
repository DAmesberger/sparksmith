import json, sys, os, traceback
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from pc import Session, Refused
import build_lib

WT = os.getcwd()  # run from the repository root
MODULE = "examples/esp32-s31-wroom-3/esp32-s31-wroom-3.sparksmith"
upto = sys.argv[1] if len(sys.argv) > 1 else "lib"
out = os.environ.get("E2E_OUT", "target/e2e-devboard")
os.makedirs(out, exist_ok=True)

s = Session(record=out + "/replay.jsonl")
s.raw("project.open", {"expected_revision": 0, "path": MODULE})
s.rev = None
# Fabrication profile: the shipped JLCPCB 4-layer file, previewed, at its
# own (recommended) values. It states filled and capped vias, which the
# module's thermal pad takes (build_route.py). Set first, so every later
# stage is checked by it.
jlcpcb = json.load(open("library/profiles/jlcpcb-4-layer.json"))["fab_profile"]
s.rev = s.revision()
s.query("rules.preview_fab_profile", {"profile": jlcpcb})
s.op("rules.set_fab_profile", {"profile": jlcpcb}, "profile JLCPCB 4-layer")
s.rev = None
stages =["lib", "sch", "pcb", "route", "fab"]
state = {}
try:
    L = build_lib.build(s)
    state["lib"] = L
    json.dump(L, open(out + "/lib.json", "w"), indent=1)
    if upto != "lib":
        import build_sch
        state["sch"] = build_sch.build(s, L)
        json.dump(state["sch"], open(out + "/sch.json", "w"), indent=1)
    if upto in ("pcb", "route", "fab"):
        import build_pcb
        state["pcb"] = build_pcb.build(s, L, state["sch"])
        json.dump(state["pcb"], open(out + "/pcb.json", "w"), indent=1)
    if upto in ("route", "fab"):
        import build_route
        short = build_route.build(s, L, state["sch"], state["pcb"])
        build_pcb.place_fiducials(s)
        s.op("project.rename", {"name": "ESP32-S31 dev board"})
        # J1's two locating holes are 0.175 mm from its GND lands, as GCT
        # draws the USB4105 land pattern. JLCPCB states "NPTH to Track"
        # (0.2 mm) and no value for pads, so the profile says it does not
        # state this; it is accepted, with why, at its measured value.
        pre = s.query("fabrication.preflight", {})
        pre = pre.get("result", pre)
        pre = pre.get("preflight", pre)
        j1 = state["sch"]["instances"]["J1"]["id"]
        keys = [i["key"] for i in pre["items"]
                if i["code"] == "board.pad_hole_clearance"
                and any(o.get("kind") == "pad" and o.get("instance") == j1 for o in i["objects"])]
        if len(keys) != 2:
            raise SystemExit(f"expected J1's two locating-hole findings, got {keys}")
        s.op("fabrication.waive", {"keys": keys, "reason":
             "GCT's USB4105 drawing places the 0.65 mm "
             "locating holes 0.175 mm from the A1B12 and B1A12 GND lands. JLCPCB publishes "
             "\"NPTH to Track\" 0.2 mm and no pad-to-NPTH row, so this is not stated, not refused."},
             "accept J1's locating holes")
        json.dump(short, open(out + "/route-short.json", "w"), indent=1)
        for x in short: print("SHORT", x)
except Refused as e:
    print("REFUSED:", e)
    traceback.print_exc(limit=3)
path = "examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith" if upto == "route" else out + f"/stage-{upto}.sparksmith"
if os.path.exists(path):
    os.remove(path)
s.raw("project.save", {"path": path})
print("saved", path, "revision", s.rev)
