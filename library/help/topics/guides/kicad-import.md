---
{
  "covers": {
    "entry/kicad.build": "2fd3b2193e73d8da",
    "entry/kicad.read": "30c1ffa43d51c1c1"
  },
  "id": "guide/kicad-import",
  "keywords": [
    "kicad",
    "import kicad",
    "kicad_pro",
    "kicad_pcb",
    "kicad_sch",
    "migrate",
    "convert a project",
    "open a kicad board",
    "compare",
    "hardware diff",
    "what changed",
    "diff two revisions",
    "compare with an older file"
  ],
  "kind": "guide",
  "related": [
    "workflow/kicad-import",
    "guide/project-sync",
    "finding/import.board_joins_nets",
    "finding/import.board_splits_net",
    "panel/assistant"
  ],
  "since": "0.1.0-beta.2",
  "summary": "Bring a KiCad project in as a new Sparksmith project, then compare two versions of a design.",
  "title": "Import a KiCad project and compare designs"
}
---

A KiCad project comes in as a new project, with its schematic and its board. The import runs as a card in the assistant, one step at a time, and asks before it changes anything.

- Choose Import KiCad Project… in the File menu, or [[command/file.import-kicad]] in the command palette ({key:app.palette}), and choose the .kicad_pro file. A .kicad_pcb or .kicad_sch works too when its project file is beside it. Dropping a .kicad_pro on the window offers the import as well.
- The KiCad import card can take up to 16 datasheets as PDFs, for parts the library and the generators cannot make.
- The card lists the parts it found: for each, whether it comes from your library or a generator, or is still open. Then the datasheets, and what the read did not understand. Press Continue at each step.
- Over unsaved work you are asked to save first; Cancel keeps your project as it is. One undo takes the whole import back.

Board files from KiCad 7 to 9 are read. What comes in: footprints and pads with mask, paste and drill, tracks, vias, zones as fills, rule areas as keepouts, the outline as a board sketch, the stackup, net classes and the project's rules, and the schematic's sheets, symbols, wires, labels and power ports. A rule looser than your fabrication profile is not taken. Texts and drawings on the board and in footprints, 3D model links, variants, blind and buried vias, and copper on no net are listed as not imported.

When the board's copper and the schematic disagree, the schematic's nets are kept and Issues says where: [[finding/import.board_joins_nets]] and [[finding/import.board_splits_net]].

Compare shows what changed between two versions of a design: the open project and an older file or revision.

- Choose Compare / Hardware Diff… in the File menu ([[command/project.compare]]). Press Compare with .sparksmith file… and choose the baseline. Or, in Sync Project, press Compare beside a revision in Revision history; see [[guide/project-sync]].
- Four tabs list the changes: Schematic / Nets, Placement Δmm, Copper and BOM. Tick Show only changed rows to hide the rest. Each row is marked added, removed or changed.
- Press Focus on a row to show it on the small board view: green is added, red removed, grey unchanged. Parts are matched by designator.

The open project is always the newer side. Press Refresh after you edit it.
