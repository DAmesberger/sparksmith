---
{
  "id": "guide/mechanical-codesign",
  "keywords": [
    "mechanical",
    "co-design",
    "codesign",
    "solidcraft",
    ".sc",
    "board.sc",
    "enclosure",
    "enclosure overlay",
    "Hidden",
    "X-Ray",
    "Solid",
    "Shift+D",
    "FaceFrame",
    "driving mate",
    "linked design",
    "add linked design",
    "LinkTree",
    "subassembly",
    "constraint readback",
    "CopperImpact",
    "Apply Update",
    "Update & Reroute",
    "mating origin",
    "board interface",
    "datum",
    "mechanical shell",
    "case"
  ],
  "kind": "guide",
  "related": [
    "guide/board-shape",
    "guide/dimensions",
    "guide/view-3d",
    "guide/multiboard-assembly",
    "term/linked-design",
    "term/board-interface",
    "term/interface-datum",
    "panel/model-3d"
  ],
  "since": "0.2.0-beta.2",
  "summary": "Publish a parametric board.sc interface, overlay linked .sc enclosures in PCB and Assembly 3D, pick enclosure wall faces for dimensions or driving mates, and review copper impact.",
  "title": "Co-design boards with linked SolidCraft designs"
}
---

Two-way mechanical co-design links a Sparksmith board directly with SolidCraft `.sc` designs — such as cases, brackets, or multi-part mechanical shells — through a versioned [[term/board-interface]] instead of one-way exchange exports.

Publish the board interface (`board.sc`):

- In PCB, open the Board card's Interface section to see which datums are exported: board dimensions, named outline edges, mounting holes, and connector mating origins.
- Mark or unmark individual datums with [[entry/interface.export]] and [[entry/interface.unexport]], or configure automatic rules. Hovering a row highlights that [[term/interface-datum]] on both the 2D layout and 3D view.
- Press Publish… to inspect the datum-by-datum diff and dry-run any linked design before writing `board.sc`. Publishing is blocked while any required reference is broken.

Link multiple SolidCraft designs and unified 3D enclosure overlay:

- Press Add linked design ([[entry/assembly.record_link]]) in the Interface section to attach a `.sc` file. A board can link up to 32 designs simultaneously, including flexible subassemblies (`LinkTree`) whose child parts move relative to one another.
- Both single-board PCB 3D and multi-PCB Assembly 3D share the same live `.sc` enclosure overlay with three display modes: `Hidden` (off), `X-Ray` (translucent shell so internal components and cables stay visible), and `Solid` (opaque shaded enclosure).
- In PCB 3D, press `Shift+D` to enter 3D Dimension mode and pick linked enclosure wall faces directly alongside board edges or component centres (see [[guide/dimensions]]). Sparksmith records the followed face reference (`RecordReference`) and creates a live parametric dimension (`DimensionCommand::Add`) holding the part or connector flush to the enclosure wall.
- In Assembly 3D, press `D` or `Shift+D` to measure between any board, component port, or enclosure wall face, then choose Convert to Driving Mate… (`PortRef::FaceFrame`) to lock the measured offset into the assembly's SolidCraft mate solver.
- Follow faces or datums from a [[term/linked-design]] ([[entry/assembly.follow]]) and bind board parameters or outline edges to mechanical dimensions ([[entry/assembly.record_binding]]).
- Constraint readback checks every link continuously ([[entry/assembly.status]]) and surfaces issues in Issues ({key:view.issues}): [[finding/assembly.stale]], [[finding/assembly.newer]], [[finding/assembly.both_changed]], [[finding/assembly.reference_lost]], [[finding/assembly.missing]], and [[finding/assembly.cycle]].

Review copper impact before applying updates:

When a linked `.sc` design changes on disk, Sparksmith never alters board geometry or copper silently. Press Update… ([[entry/assembly.preview]]) to open the docked review panel:

- Inspect every moving edge, hole, and part alongside the `CopperImpact` summary: affected nets, stretched or detached tracks, newly opened airwires, stale copper fills, and copper DRC deltas.
- Resolve two-sided edits explicitly when both the board and the linked design changed ([[finding/assembly.both_changed]]).
- Choose Apply Update ([[entry/assembly.update]]) to apply the mechanical geometry changes in one atomic undo step while leaving copper edits under manual control.
- Choose Update & Reroute to apply the mechanical geometry changes, reroute affected nets, and refill stale pours together in one atomic undo step.

See [[guide/board-shape]] for parametric board outlines, [[guide/dimensions]] for 2D and 3D dimensioning, and [[guide/multiboard-assembly]] for multi-board 3D assemblies.
