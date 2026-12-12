---
{
  "cause": "Legend text runs past the board outline, or over a cutout or slot.",
  "covers": {
    "finding/board.legend_outside": "fe8866190d883660bafb402891eb2b98e17a57ddf50a371f9237440067244127"
  },
  "explanation": "The fabricator trims silkscreen ink that is off the board, so the text can't be read. Legend lines may run past an edge (a part that overhangs the board draws its outline there); only text is checked. The production check reports the same fault as fabrication.legend_outside, which can be waived.",
  "fix": "Move the text onto the board",
  "fixed_by": [
    "entry/layout.text_edit",
    "entry/layout.move_parts"
  ],
  "id": "finding/board.legend_outside",
  "kind": "finding",
  "since": "0.1.0"
}
---
