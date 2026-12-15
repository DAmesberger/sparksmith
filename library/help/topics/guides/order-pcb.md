---
{
  "id": "guide/order-pcb",
  "keywords": [
    "order",
    "order PCB",
    "AISLER",
    "PCBWay",
    "OSH Park",
    "fabricator",
    "compatibility",
    "surcharge",
    "checkout",
    "upload",
    "manufacturing",
    "Gerber",
    "Excellon",
    "BOM",
    "CPL"
  ],
  "kind": "guide",
  "related": [
    "guide/fab-output",
    "guide/fab-profiles",
    "guide/export-disabled",
    "guide/waivers",
    "term/fab-profile",
    "term/fabricator"
  ],
  "since": "0.2.0-beta.1",
  "summary": "Check board compatibility against fabricator capabilities, build a verified Gerber, drill, BOM and CPL archive, and hand off directly to AISLER, PCBWay, or OSH Park.",
  "title": "Order PCBs directly from Production"
}
---

From PCB › Production, press Order PCB… to verify your board against a supported manufacturer and hand off a checked fabrication archive straight to your browser.

- Choose a fabricator: Pick AISLER, PCBWay, or OSH Park in the Order PCB dialog.
- Live compatibility gate: Sparksmith checks the active board against the chosen fabricator's [[term/fab-profile]] capabilities — layer count, minimum drill size, track width, clearance limits, solder mask colour, and surface finish. Blocking compatibility violations must be resolved before ordering is enabled.
- Surcharge notes and capability references: Any triggered fabricator surcharges are listed up front (noting when final pricing must be confirmed at checkout), and each rule links directly to the published fabricator capability reference row so you can verify the source limit.
- Verified archive generation: Before upload, Sparksmith builds the Gerber, Excellon drill, BOM, and pick-and-place (CPL) ZIP archive through the same read-back verification pipeline used by [[guide/fab-output]]. If any generated file disagrees with the board, the upload is refused and nothing is sent.
- Browser handoff and board identity: Once verified, Sparksmith uploads the archive and opens the fabricator's order page in your browser. For AISLER, Sparksmith remembers the project ID per board using the board's manufacturing GUID (`Production::board_id`) so later revisions update the same AISLER project; tick Start new AISLER project whenever you want a separate project instead.

To export files to disk without uploading, or to export multi-variant and mixed-board panel packages, see [[guide/fab-output]] and [[guide/fab-profiles]].
