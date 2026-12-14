---
{
  "cause": "The selected sketch curves cannot form a usable closed board perimeter or cutout.",
  "covers": {
    "finding/board.shape_outline": "fa251dd933a627bae78ff5f4c7d4d39741ea2c6b1183f14118f1427da6253d67"
  },
  "explanation": "Read the sketch detail first. Missing or disconnected edges need a geometry edit. If a free curve requires too many arcs for the selected outline fit, inspect the board outline fit rule.",
  "fix": "Close the loop and check the curves at the reported break",
  "fixed_by": [
    "entry/board.edit"
  ],
  "id": "finding/board.shape_outline",
  "kind": "finding",
  "rule_key": "board_outline_fit",
  "since": "0.1.0"
}
---
