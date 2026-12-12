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
  "summary": "Colour a power rail's copper in 3D by its voltage drop or current density, to find narrow necks before you build.",
  "title": "See voltage drop and current density in 3D"
}
---

The PDN heatmap colours the copper of one power rail by how much voltage it loses on the way from its source to its loads, or by how much current each part of the copper carries. It shows where a fill or a plane is too narrow.

- In PCB, press PDN Heatmap in the ribbon's Output group, or choose [[command/pcb.pdn-heatmap]] in the command palette ({key:app.palette}). The board switches to 3D. Each press steps through Off, Voltage drop (IR) and Current density.
- In 3D, the Layers popover has a PDN Heatmap section: choose the Mode and the Power rail there. Floorplan power rails come first in the list, then nets with fills, then nets named like supplies, such as GND, VCC or 3V3.
- The solve runs off the UI thread, on the graphics card when there is one; the legend says Solving off-thread… meanwhile.
- The legend at the bottom right names the rail, the mode and the layer, and gives the range: 0.00 → the largest drop in mV, or the largest density in A/mm², and the current. Dark blue is low; yellow is high. × turns the heatmap off.

What it models:

- One copper layer: the rail's fill on that layer, else its planned plane, else the layer of its first track. With no fill, the whole board outline stands in for a plane.
- The foil thickness from the stackup, and copper's resistivity.
- The source and loads from the floorplan's power rail when it has them; otherwise the rail's connector, or else its regulator, is the source and its other pads are loads.
- The current from the floorplan power plan. Without one, 1 A is assumed, and the legend says 1.0 A ref: read the colours as relative.

> Vias and other layers are not part of the solve, and it is not a thermal simulation. Use it to compare copper shapes, not as a sign-off.

The heatmap is shown only in 3D; leaving 3D turns it off. Refill copper after a change ([[guide/fills]]) so the heatmap sees the new shape.
