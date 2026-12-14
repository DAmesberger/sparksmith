---
{
  "cause": "A silkscreen stroke lies on a pad opening or too close to it.",
  "covers": {
    "finding/footprint.silk_over_pad": "5fcd130006e1011e713a0f7e393a194c4f7191cde047e396ceb339359bef7dc5"
  },
  "explanation": "A stroke that crosses the pad opening can be clipped during fabrication. For a stroke outside the opening, the check compares the gap to the silkscreen-to-pad clearance.",
  "fix": "Move the silkscreen away from the pad opening",
  "fixed_by": [
    "entry/library.edit_graphics"
  ],
  "id": "finding/footprint.silk_over_pad",
  "kind": "finding",
  "rule_key": "silk_pad_clearance",
  "since": "0.1.0"
}
---
