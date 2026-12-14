"""World pad positions and nets of a project (from project.inspect JSON)."""
import math


def _pt_mm(pt):
    if isinstance(pt, dict):
        return (pt["x_nm"] / 1e6, pt["y_nm"] / 1e6)
    return (pt[0], pt[1])


def xf(pt, pos, rot, bottom=False):
    x, y = _pt_mm(pt)
    px, py = _pt_mm(pos)
    if bottom:
        x = -x
    c, s = math.cos(math.radians(rot)), math.sin(math.radians(rot))
    return (round(px + c * x - s * y, 4), round(py + s * x + c * y, 4))


def pads(P):
    """[(designator, pad number, (x, y), net name or None, pad dict, rotation)]"""
    lib = P["library"]
    fps = {(f["id"], f["revision"]): f["definition"] for f in lib["footprints"]}
    binds = {(b["id"], b["revision"]): b["definition"] for b in lib["bindings"]}
    comps = {(c["id"], c["revision"]): c["definition"] for c in lib["components"]}
    net_of = {}
    for n in P["nets"]:
        for t in n["terminals"]:
            net_of[(t["instance"], t["terminal"])] = n["name"]
    place = {p["instance"]: p for p in P["placements"]}
    out = []
    for inst in P["instances"]:
        pl = place.get(inst["id"])
        if not pl:
            continue
        comp = comps[(inst["component"]["id"], inst["component"]["revision"])]
        bref = next(i for i in comp["implementations"] if i["id"] == inst["physical"]["binding"])
        b = binds[(bref["id"], bref["revision"])]
        fpref = next(f for f in b["footprints"] if f["id"] == inst["physical"]["footprint"])
        fp = fps[(fpref["id"], fpref["revision"])]
        pk2t = {m["package_terminal"]: m["terminal"] for m in b["mappings"]}
        rot_deg = pl["rotation_mdeg"] / 1000.0 if "rotation_mdeg" in pl else pl["rotation_deg"]
        is_bottom = pl["layer"].lower() == "bottom"
        for pad in fp["pads"]:
            pos = xf(pad["position"], pl["position"], rot_deg, is_bottom)
            term = pk2t.get(pad.get("terminal"))
            out.append((inst["designator"], pad["number"], pos, net_of.get((inst["id"], term)), pad, rot_deg))
    return out
