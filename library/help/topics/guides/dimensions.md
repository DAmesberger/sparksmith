---
{
  "covers": {
    "entry/layout.dimension_add": "010e645719a81a93"
  },
  "id": "guide/dimensions",
  "keywords": [
    "dimension",
    "3D dimension",
    "Shift+D",
    "distance",
    "measure",
    "triad",
    "enclosure wall",
    "face picking",
    "driving mate",
    "FaceFrame",
    "keep from edge",
    "hold part",
    "held by its dimensions",
    "align connector"
  ],
  "kind": "guide",
  "related": [
    "guide/parameters",
    "guide/mechanical-codesign",
    "guide/multiboard-assembly",
    "guide/update-pcb",
    "guide/view-3d"
  ],
  "since": "0.1.0",
  "summary": "Dimension parts in 2D and 3D PCB views against board edges, components, or linked enclosure walls, and measure or convert offsets to driving mates in Assembly 3D.",
  "title": "Dimension parts in 2D, 3D PCB, and Assembly"
}
---

A dimension on the board holds a part at a distance from a board edge, a hole, another part, or a linked SolidCraft enclosure wall. It is kept when the board or linked mechanical design changes.

In PCB 2D Layout and PCB 3D:

- In PCB 2D Layout, choose Dimension ([[command/pcb.dimension]]). In PCB 3D, press `Shift+D` to start 3D Dimension mode—bare `D` stays bound to [[command/pcb.toggle-3d]] so toggling between 2D and 3D never collides.
- Pick your first anchor and second anchor: a board outline edge, a component centre, a part's face, edge, hole or pad, or a face on a linked `.sc` SolidCraft enclosure wall (see [[guide/mechanical-codesign]]).
- Picking a linked enclosure wall face in PCB 3D automatically records the followed face reference (`RecordReference`) and commits a driving dimension (`DimensionCommand::Add` / [[entry/layout.dimension_add]]) in one undoable step.
- The value field shows the current distance. Type the target distance, such as `2 mm` or `width / 2` with a board parameter, and press Enter. On a board with a sketched shape, `gap = 2 mm` creates the parameter `gap`. Press Esc to cancel or start again.
- Click a drawn dimension to select it. Double-click it to change the value. Delete removes it.

In Assembly 3D (Measure and Driving Mates):

- Press `D` or `Shift+D` in the 3D Assembly workspace to enter Measure mode.
- Click any two faces, ports, or board features across boards and linked enclosures to display the live 3D Euclidean distance and `ΔX` / `ΔY` / `ΔZ` axis triad.
- Click Convert to Driving Mate… to turn the measured clearance into a persistent `PortRef::FaceFrame` mate solved by `SolidCraftAssemblySolver` (see [[guide/multiboard-assembly]]).

A part that does not move and says it is held by its dimensions: edit or delete one of them. Free part in Properties does that when there is only one.

To read a distance only in PCB 2D or 3D, look at the value field and press Esc.
