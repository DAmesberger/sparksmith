---
{
  "cause": "Legend ink (a part's silkscreen or a board text) reaches into the solder mask opening of a pad on the same side.",
  "covers": {
    "finding/board.silk_over_pad": "5fcd130006e1011e713a0f7e393a194c4f7191cde047e396ceb339359bef7dc5"
  },
  "explanation": "The fabricator clips silkscreen ink inside pad openings, so the part of the legend over the pad is lost and the rest can become hard to read. The check looks at every pad on the board, including pads of neighbouring parts. The production check reports the same fault as fabrication.silk_over_pad, which can be waived.",
  "fix": "Move the text or the part clear of the pad",
  "fixed_by": [
    "entry/layout.text_edit",
    "entry/layout.move_parts"
  ],
  "id": "finding/board.silk_over_pad",
  "kind": "finding",
  "since": "0.1.0"
}
---
