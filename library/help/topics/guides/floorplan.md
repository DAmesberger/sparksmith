---
{
  "covers": {
    "entry/plan.area_add": "c01dfe2f6e212189",
    "entry/plan.corridor_add": "3b47140d377e2b79",
    "entry/plan.power_set": "b1a22fbb6f995399",
    "entry/plan.sample_placements": "031d044dcea5622c"
  },
  "id": "guide/floorplan",
  "keywords": [
    "floorplan",
    "floor plan",
    "plan the board",
    "zones",
    "areas",
    "corridor",
    "routing channel",
    "power rail",
    "power tree",
    "rough placement",
    "placement options",
    "where do parts go",
    "colour mode",
    "keep clear"
  ],
  "kind": "guide",
  "related": [
    "guide/autorouter",
    "guide/arrange",
    "term/floorplan",
    "workflow/plan-and-route",
    "panel/layout"
  ],
  "since": "0.1.0-beta.2",
  "summary": "Divide the board into areas, draw routing corridors and power rails, then place parts and route along the plan.",
  "title": "Plan the board with areas and corridors"
}
---

A [[term/floorplan]] says where things go before parts and copper are placed: areas for the power supply, the MCU or the USB connector, corridors for buses, and rails for power. It is saved with the project and follows undo.

- In PCB, choose the Floorplan tab, between Layout and 3D. The command is [[command/pcb.floorplan]]. The Plan card is on the right.
- Press + Add Area, give it a name, a function and a layer, and press Create area. Functions are Power, Digital / MCU, Analog / RF, High-speed / USB, Controls / IO, Ground / Return, Keep clear and General. The new area takes free space on the board; drag its corners and shared edges into shape. Corners snap to the board edge.
- To keep an edge where it is, select it and tick Lock edge. A corner or edge held by a lock does not move until you unlock it.
- Press + Add Corridor for a routing channel. Choose its layer, width (0.2 to 25 mm), the net or pair it carries, and its Crossing: Allow by via or Forbid. The corridor starts as a straight line across the board; drag it to move it as a whole.
- Press + Add Power Rail, choose the rail net, its layer and whether it is carried by a Plane or a Wide track. Tick Power tree overlay to see the rails.

Colours on the card switches between Function, where each kind of area has its own colour and badge such as PWR, MCU or USB/HS, and Layer pastel, which tints areas by their layer. [[command/pcb.floorplan-color-mode]] switches too. Keep-clear areas are red.

With the plan in place:

- Rough place puts unplaced parts near their areas; Place parts places them, in one undo step.
- Compare 3 Options samples three placements. Each option shows its wire length, crossings and score; Apply one or Dismiss it.
- Check suggestions lists proposals under Open proposals, to Accept or Decline. Plan notes say whether each area fits.
- SparkRoute routes the board along the plan; see [[guide/autorouter]].

The router treats areas and corridors as preferences, not walls: a net may leave its corridor when it must, and the report says so. A corridor whose Crossing is Forbid keeps other nets out.

In Layout, the Plan button in the Output group shows the plan as Outlines or Corridors over the board. In 3D, the Layers popover has a Plan tick on each copper layer.

> The card does not delete areas or corridors, rename an area or make a fast lane. The assistant and automation do these through the plan entries, such as [[entry/plan.area_delete]] and [[entry/plan.corridor_edit]].
