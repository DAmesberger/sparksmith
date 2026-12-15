---
{
  "id": "guide/multiboard-assembly",
  "keywords": [
    "multi-board",
    "multiboard",
    "assembly",
    "3D assembly",
    "boards",
    "add board",
    "switch board",
    "duplicate board",
    "placement",
    "occurrence",
    "mate",
    "detach mate",
    "FFC",
    "FPC",
    "ribbon",
    "wire harness",
    "board-to-board",
    "interconnect",
    "cross-board netlist",
    "cross-board ERC",
    "explode",
    "mechanical x-ray",
    "collision",
    "AABB",
    "gizmo",
    "return to board",
    "holistic sync",
    "unified BOM",
    "mixed panel"
  ],
  "kind": "guide",
  "related": [
    "guide/project-sync",
    "guide/mechanical-codesign",
    "guide/fab-output",
    "guide/view-3d",
    "guide/studio-render",
    "guide/spot-tool",
    "panel/browser",
    "panel/model-3d"
  ],
  "since": "0.2.0-beta.2",
  "summary": "Manage multiple boards inside one project, mate them in the interactive 3D Assembly workspace, trace cross-board interconnects and ERC, and sync holistically to Hub.",
  "title": "Design multi-board projects and 3D assemblies"
}
---

A `.sparksmith` project can hold multiple boards, assemblies, and linked mechanical designs together so schematics, PCB layouts, interconnects, and 3D checks stay in lockstep.

Open the Browser with {key:view.browser} to navigate the three project sections: Boards, Assemblies, and Mechanical.

- Press + Add Board… to create another board inside the project.
- Renaming a board updates its display name only; its immutable board ID stays unchanged so assembly mates, mixed panels, and Hub sync history never break.
- Duplicating a board allocates a fresh immutable board ID and a fresh per-board fabrication GUID (`Production::board_id`) so orders and sync heads stay independent of the original.
- Removing a board shows an impact preview listing affected assembly placements, interconnects, and panels before anything is deleted.
- Press {key:view.switch-board} ([[command/view.switch-board]]) from any workspace to switch between boards without losing your place.

Choose [[command/project.assembly]] or open an entry under Assemblies in the Browser to enter the live interactive 3D Assembly workspace.

- Repeated placements: Add the same board design more than once as separate occurrences. Each placement carries its own immutable placement ID referencing the underlying board design ID, so edits to the board update every occurrence cleanly.
- Parametric 3D mates: Position boards with Explicit transforms, Stacked Board-to-Board mates, Right Angle mates, or Mounting Boss Offsets.
- Interconnects: Author Board-to-Board links, FFC/FPC Ribbon cables (with live Straight versus flipped contact-side pin-order checking), and Wire Harnesses (with 1:1 pin auto-fill and cable cut-lists).
- Cross-Board Netlist and ERC: Inspect hop-by-hop net traces from connector to connector across every cable or mating header. Cross-board ERC flags voltage-domain mismatches, flipped FFC pin orders, and missing return paths, and lets you jump straight to the offending board or connector.
- 3D inspection and gizmos: Drag the Explode (0–100%) slider to separate stacked boards and shells smoothly, enable Mechanical X-Ray for translucent mechanical shells, toggle collision AABBs to inspect clearance violations, and move free boards with interactive 3D gizmos. Mated boards lock their constrained axes until you explicitly choose Detach mate.
- Return to board: Select any board or cross-board finding and click Return to board to jump straight back into its Schematic or PCB workspace.
- Unified outputs: Export a Unified BOM and wire cut-list, export a Studio PBR `.glb` of the full assembly (see [[guide/studio-render]]), or plan mixed-board panels from the project's boards (see [[guide/fab-output]]).

Use 1-click holistic Hub sync in the Assembly workspace to publish the entire system atomically: Sparksmith verifies every board reference, pushes only child boards whose canonical revision changed for their board ID, uploads the Studio PBR `assembly.glb`, creates an immutable assembly snapshot (with ERC report, unified BOM, and cross-board net index), and pulls back the rolled-up BOM and 3D review pins.

> End-to-end encrypted (E2EE) projects support encrypted per-board revision sync through [[command/project.sync]], and refuse plaintext Assembly sync fail-closed so unencrypted assembly metadata and 3D previews are never uploaded.
