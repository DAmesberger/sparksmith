---
{
  "cause": "Legend text is closer to a board edge, cutout or slot than the silkscreen edge clearance.",
  "covers": {
    "finding/board.legend_edge": "f5dd4536110aceef6fc0d43719006e9af7f12d0bc15a9a0acdadf6bc25993d20"
  },
  "explanation": "The check runs only when the rules set a silkscreen edge clearance. The production check reports the same fault as fabrication.legend_edge, which can be waived.",
  "fix": "Move the text further from the edge",
  "fixed_by": [
    "entry/layout.text_edit",
    "entry/layout.move_parts"
  ],
  "id": "finding/board.legend_edge",
  "kind": "finding",
  "rule_key": "silk_edge_clearance",
  "since": "0.1.0"
}
---
