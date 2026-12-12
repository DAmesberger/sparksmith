---
{
  "id": "finding/board.legend_edge",
  "kind": "finding",
  "since": "0.1.0",
  "covers": {
    "finding/board.legend_edge": ""
  },
  "cause": "Legend text is closer to a board edge, cutout or slot than the silkscreen edge clearance.",
  "fix": "Move the text further from the edge",
  "fixed_by": [
    "entry/layout.text_edit",
    "entry/layout.move_parts"
  ],
  "rule_key": "silk_edge_clearance",
  "explanation": "The check runs only when the rules set a silkscreen edge clearance. The production check reports the same fault as fabrication.legend_edge, which can be waived."
}
---
