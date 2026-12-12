---
{
  "id": "finding/board.legend_outside",
  "kind": "finding",
  "since": "0.1.0",
  "covers": {
    "finding/board.legend_outside": ""
  },
  "cause": "Legend text runs past the board outline, or over a cutout or slot.",
  "fix": "Move the text onto the board",
  "fixed_by": [
    "entry/layout.text_edit",
    "entry/layout.move_parts"
  ],
  "explanation": "The fabricator trims silkscreen ink that is off the board, so the text can't be read. Legend lines may run past an edge (a part that overhangs the board draws its outline there); only text is checked. The production check reports the same fault as fabrication.legend_outside, which can be waived."
}
---
