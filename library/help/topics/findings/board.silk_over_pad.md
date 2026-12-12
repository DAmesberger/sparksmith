---
{
  "id": "finding/board.silk_over_pad",
  "kind": "finding",
  "since": "0.1.0",
  "covers": {
    "finding/board.silk_over_pad": ""
  },
  "cause": "Legend ink (a part's silkscreen or a board text) reaches into the solder mask opening of a pad on the same side.",
  "fix": "Move the text or the part clear of the pad",
  "fixed_by": [
    "entry/layout.text_edit",
    "entry/layout.move_parts"
  ],
  "explanation": "The fabricator clips silkscreen ink inside pad openings, so the part of the legend over the pad is lost and the rest can become hard to read. The check looks at every pad on the board, including pads of neighbouring parts. The production check reports the same fault as fabrication.silk_over_pad, which can be waived."
}
---
