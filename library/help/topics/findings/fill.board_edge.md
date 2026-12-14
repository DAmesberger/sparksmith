---
{
  "cause": "The computed fill copper reaches closer to a board edge than the required gap.",
  "covers": {
    "finding/fill.board_edge": "a7e50b235cc8129169e0c3ed3c618d2cc328973d1ed207c3864fb1d711a47df4"
  },
  "explanation": "The fill-to-board-edge clearance applies around the perimeter and cutouts. Copper that crosses into a cutout or outside the perimeter is reported even without a positive clearance margin.",
  "fix": "Refill the fill",
  "fixed_by": [
    "entry/fill.refill"
  ],
  "id": "finding/fill.board_edge",
  "kind": "finding",
  "rule_key": "clearance_fill_board_edge",
  "since": "0.1.0"
}
---
