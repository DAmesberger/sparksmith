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
    "mating port",
    "MatingPort",
    "PortRef",
    "PortGizmo",
    "AssemblySpec",
    "SolidCraftAssemblySolver",
    "DOF",
    "DirectMate",
    "FlexInterconnect",
    "CableHarness",
    "detach mate",
    "FFC",
    "FPC",
    "ribbon",
    "wire harness",
    "board-to-board",
    "interconnect",
    "cross-board netlist",
    "cross-board ERC",
    "NetBridge",
    "TieSpec",
    "follow the net",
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
    "guide/dimensions",
    "guide/generators-connectors",
    "guide/automation",
    "guide/fab-output",
    "guide/view-3d",
    "guide/studio-render",
    "guide/spot-tool",
    "panel/browser",
    "panel/model-3d"
  ],
  "since": "0.2.0-beta.2",
  "summary": "Manage multiple boards inside one project, mate part-owned MatingPorts with SolidCraft, trace cross-board nets, NetBridges and ERC, and automate via CLI or MCP.",
  "title": "Design multi-board projects and 3D assemblies"
}
---

A `.sparksmith` project can hold multiple boards, v2 port-centric assemblies (`AssemblySpec` format `sparksmith/assembly` v2), and linked mechanical designs together so schematics, PCB layouts, interconnects, and 3D checks stay in lockstep.

Open the Browser with {key:view.browser} to navigate the three project sections: Boards, Assemblies, and Mechanical.

- Press + Add Board… to create another board inside the project.
- Renaming a board updates its display name only; its immutable board ID stays unchanged so assembly mates, mixed panels, and Hub sync history never break.
- Duplicating a board allocates a fresh immutable board ID and a fresh per-board fabrication GUID (`Production::board_id`) so orders and sync heads stay independent of the original.
- Removing a board shows an impact preview listing affected assembly placements, interconnects, and panels before anything is deleted.
- Press {key:view.switch-board} ([[command/view.switch-board]]) from any workspace to switch between boards without losing your place.

Choose [[command/project.assembly]] or open an entry under Assemblies in the Browser to enter the live interactive 3D Assembly workspace.

Part-owned MatingPorts and SolidCraft kinematic solving:

- Connectors, standoffs, and panel I/O parts carry typed 3D `MatingPort`s on their package definitions (see [[guide/generators-connectors]]) with canonical frame axes (`origin_nm`, `mating_axis`, `index_axis`, `normal_axis`), semantic interfaces, keying, per-contact terminal coordinates, and engagement keepouts.
- Toggle the 3D `PortGizmo` overlay in Assembly 3D to inspect every placed component port, board mounting hole, and linked mechanical datum with colour-coded axes and compatibility badges.
- Author `PortRef`-anchored mates (`Rigid`, `Coaxial`, `PlanarFlush`, `Slider`) between compatible ports—including closed kinematic loops across multiple standoffs or board-to-board headers.
- `SolidCraftAssemblySolver` solves closed loops, reports remaining per-board degrees of freedom (0-DOF when fully constrained), and surfaces exact conflict diagnostics (`BothPartsHeld`, `OverConstrainedLoop`, `LoopCannotStayClosed`). Mated boards lock their constrained axes until you suppress or detach the mate.
- Repeated placements: Add the same board design more than once as separate occurrences; edits to the underlying board update every occurrence cleanly.

Interconnects, cross-board nets, and NetBridges:

- Connect compatible ports with `DirectMate` (board-to-board headers and mezzanine receptacles), `FlexInterconnect` (FFC/FPC ribbons with Type A same-side vs Type D opposite-side contact-side pin-order checking), or `CableHarness` (discrete wires with 1:1 auto-fill and cut-lists).
- Every conductor in an FFC ribbon or harness is individually tracked in the `CrossBoardNetGraph`, enabling per-conductor FFC copper highlighting in 3D.
- Use Follow-the-Net X-Ray ([[command/view.follow-net]]) to trace a signal or power rail across boards with high-contrast PCB copper and FFC conductor tinting while ghosting unrelated geometry.
- Cross-board ERC runs mandatory 3D interconnect and port-keepout collision checks alongside electrical checks for voltage-domain mismatches, flipped FFC pin orders, net-name mismatches, and missing return paths.
- Use an explicit cross-board `NetBridge` (`signal_alias`, `star_ground`, `kelvin_sense`, `shield_bond`, `supply_join`) when two boards intentionally join differently named nets across a connector or cable. Keep intra-board galvanic joins as `TieSpec` net ties ([[term/tie]]) on the individual schematic and PCB; both are unified in `CrossBoardNetGraph`.

3D inspection, CLI, MCP, and outputs:

- Drag the Explode (0–100%) slider to separate stacked boards and shells smoothly, toggle linked enclosure visibility (`Hidden`, `X-Ray`, `Solid`; see [[guide/mechanical-codesign]]), measure distances with `D` / `Shift+D` and convert them to driving mates (see [[guide/dimensions]]), or click Return to board to jump back into Schematic or PCB.
- Automate multi-board inspection and authoring from the CLI (`sparksmith assembly ports|mate|connect|bridge-net|check|bom|export-3d`) or through MCP and QuickJS scripts with [[entry/assembly.ports]], [[entry/assembly.mate]], [[entry/assembly.connect]], [[entry/assembly.bridge_net]], and [[entry/assembly.check]] (see [[guide/automation]]).
- Export a Unified BOM and wire cut-list, export a Studio PBR `.glb` of the full assembly (see [[guide/studio-render]]), or plan mixed-board panels from the project's boards (see [[guide/fab-output]]).

Use 1-click holistic Hub sync in the Assembly workspace to publish the entire system atomically: Sparksmith verifies every board reference, pushes only child boards whose canonical revision changed for their board ID, uploads the Studio PBR `assembly.glb`, creates an immutable assembly snapshot (with ERC report, unified BOM, and cross-board net index), and pulls back the rolled-up BOM and 3D review pins.

> End-to-end encrypted (E2EE) projects support encrypted per-board revision sync through [[command/project.sync]], and refuse plaintext Assembly sync fail-closed so unencrypted assembly metadata and 3D previews are never uploaded.
