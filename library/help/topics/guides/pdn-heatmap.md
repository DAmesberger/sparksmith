---
{
  "covers": {},
  "id": "guide/pdn-heatmap",
  "keywords": [
    "pdn",
    "power distribution",
    "ir drop",
    "voltage drop",
    "current density",
    "heatmap",
    "heat map",
    "ActualCopper",
    "HypotheticalPlane",
    "PCG",
    "SOR",
    "residual",
    "OffCopper",
    "DisconnectedFromSource",
    "UnknownCurrent",
    "power plane",
    "is my plane wide enough",
    "copper too thin",
    "rail",
    "3d overlay"
  ],
  "kind": "guide",
  "related": [
    "guide/view-3d",
    "guide/fills",
    "guide/floorplan",
    "panel/model-3d"
  ],
  "since": "0.1.0-beta.2",
  "summary": "Colour a power rail's actual copper in 3D by voltage drop or current density with residual-checked solving, per-load diagnostics, and 2D/3D overlay persistence.",
  "title": "See voltage drop and current density in 3D"
}
---

The PDN heatmap colours the copper of one power rail by how much voltage it loses on the way from its source to its loads, or by how much current each part of the copper carries. It shows where a pour, neck, or power trace is too narrow before you build.

- In PCB, press PDN Heatmap in the ribbon's Output group, or choose [[command/pcb.pdn-heatmap]] in the command palette ({key:app.palette}). The board switches to 3D. Each press steps through Off, Voltage drop (IR) and Current density.
- In 3D, the Layers popover has a PDN Heatmap section: choose the Mode, the Power rail, and the copper modeling mode (`ActualCopper` vs opt-in `HypotheticalPlane`). Floorplan power rails come first in the list, then nets with fills, then nets named like supplies, such as `GND`, `VCC`, or `3V3`.
- The solve runs off the UI thread, on the graphics card when available, with residual-checked SOR and an automatic Jacobi-preconditioned Conjugate Gradient (Jacobi-PCG) fallback that drives the relative residual below `1e-5`. The legend shows Solving off-thread… while running.
- The legend at the bottom right names the rail, the mode, the copper badge (`Actual copper` or `Hypothetical plane`), and the layer, and gives the range: `0.00` → the largest drop in mV, or the largest density in A/mm², alongside total conserved load current. Dark blue is low; yellow is high. × turns the heatmap off.

What it models and reports:

- Actual copper by default (`ActualCopper`): solves strictly over the rail's real routed tracks, pads, and filled pours on the target layer so missing copper or broken necks are never hidden behind a fake plane. Switch explicitly to `HypotheticalPlane` during early floorplanning if you want to preview a solid board-outline plane—the legend displays an explicit badge whenever hypothetical copper is active.
- Exact per-load current conservation: the foil thickness from the stackup, copper's resistivity, and each load's current from the floorplan power plan (or a clearly marked `1.0 A ref` relative load when no current is specified) are conserved node-for-node.
- Unresolved load reporting: any load that cannot participate in the solve is reported explicitly in the legend instead of being silently dropped—`OffCopper` (pad does not touch solved copper on that layer), `DisconnectedFromSource` (copper island with no path back to the rail's source), or `UnknownCurrent` (no load current configured).
- 2D↔3D overlay persistence: switching between PCB 2D and 3D ([[command/pcb.toggle-3d]]) preserves your selected PDN heatmap mode and rail so you can widen a pour or trace in 2D, refill copper ([[guide/fills]]), and return to 3D without reconfiguring the overlay.

> Single-layer DC IR drop is not a full multi-layer via-stitching or thermal sign-off simulation. Use it to find bottlenecks and compare actual copper shapes before fabrication.
