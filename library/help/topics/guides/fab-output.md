---
{
  "covers": {
    "entry/fabrication.preflight": "637ca41fa533dccc",
    "entry/project.export_fabrication": "affc62fb58c374f8"
  },
  "id": "guide/fab-output",
  "keywords": [
    "manufacturing",
    "Gerber",
    "Excellon",
    "ODB++",
    "IPC-2581",
    "BOM",
    "bill of materials",
    "pick and place",
    "export ZIP",
    "order a PCB",
    "gerber files",
    "drill file",
    "factory",
    "preflight",
    "mixed panel",
    "order PCB",
    "board_id",
    "fabrication GUID"
  ],
  "kind": "guide",
  "related": [
    "guide/fab-profiles",
    "guide/order-pcb",
    "guide/multiboard-assembly",
    "guide/export-disabled",
    "guide/waivers",
    "panel/issues",
    "panel/model-3d"
  ],
  "since": "0.1.0",
  "summary": "Check the board under the intended fabrication profile and export Gerber, ODB++, IPC-2581, drill, pick-and-place, and bill of materials (BOM) files.",
  "title": "Prepare production files"
}
---

In PCB, choose Production. Under Production check, choose the Fab profile of your manufacturer. Under Output, choose Folder or One ZIP file, press Choose… beside Save to, and pick a new or empty folder or a new file. Under Files, tick what you need. Then press Export. If Export is off, see [[guide/export-disabled]]. A check under Standard, the profile a new board starts with, says to choose your fabricator's before ordering: do that in the board's Rules. Check which assembly variant is active before exporting.

- Read the production check grouped by finding. Unplaced parts, open connections and stale fills can block production. Locate a finding through Issues, correct the board, refill where needed, and check again.
- A waiver records a reviewed exception ([[guide/waivers]]). Waive only a finding you have evaluated. Add a reason so the next reviewer can see why the exception is acceptable. A waiver accepts the value the finding has: it holds while that stays the same or gets better, and ends when the value or its limit gets worse, saying what was accepted and what it is now. A waiver saved without its value counts for nothing until you waive again. You can restore a waived finding. A finding that breaks the fab profile's own limit cannot be waived: change the design, or switch to a profile that allows it ([[entry/fabrication.profile_suggestions]] lists them). Where the fabricator's own pages disagree, or say nothing, the limit is not stated: such a finding can be waived, only with a reason, and the waiver holds for that profile and those vias. What the fabricator does not make cannot be waived, nor can a short (copper of two nets that touches) nor a finding whose files would not be the design: fills that are stale or never filled (refill them), an outline that is open, invalid or does not solve (finish it in Board shape), a part without a footprint (choose one) or one that does not resolve.
- Review the placement origin and bottom-side convention with the assembler. The Gerber layers, ODB++ archive, IPC-2581 XML package, job file and drills describe board manufacture. The assembly groups include the placement file, bill of materials (BOM), and drawings. Use Export All Variants… (or [[entry/project.export_variants_archive]]) to write shared bare-board fabrication files once under `fab/` alongside per-variant assembly subfolders under `variants/<slug>/`.
- Per-board fabrication identity: Each board stores its own manufacturing GUID (`Production::board_id`), and duplicating a board in a multi-board project allocates a fresh GUID so job files and manufacturer project links stay distinct per board.
- Mixed-board panels and direct ordering: Multi-board projects can combine different boards into a single mixed-board panel (see [[guide/multiboard-assembly]]), referencing each slot by its immutable board ID. To check fabricator capabilities and upload a verified archive straight to AISLER, PCBWay, or OSH Park, use Order PCB… (see [[guide/order-pcb]]).
- When a via is filled, or a published charge falls on the board, the set has order notes: what to choose and write on the order. Copy them into the order form.
- Export after the blocking findings are resolved. Before anything is released, the files are read back and compared with the design. A difference refuses the whole set, names the file, the place and both values, and writes nothing; it cannot be waived, so report it with the project. Stop ends an export with nothing written. The result lists the actual files written. Review those files with the fabricator and assembler before ordering.

[[entry/fabrication.preflight]] reads the check without writing files. Its optional profile selects the rules for the check. [[entry/project.export_fabrication]] requires the output destination and uses the chosen profile for the production snapshot. Project overrides, net classes and fitted variant carry into that snapshot.

```example
{"entry":"entry/fabrication.preflight","params":{}}
```
