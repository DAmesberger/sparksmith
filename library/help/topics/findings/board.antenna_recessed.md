---
{
  "cause": "A module with an edge-radiating PCB antenna sits recessed inside the board outline or has another component placed between its antenna face and the board edge, degrading RF radiation.",
  "covers": {
    "finding/board.antenna_recessed": "670d706835acd1d22439f4172652a2476ab161ad7405bda9c1610e7455b95e41"
  },
  "fix": "Move the RF module flush with a board edge",
  "fixed_by": [
    "entry/layout.place",
    "entry/layout.move_parts"
  ],
  "id": "finding/board.antenna_recessed",
  "kind": "finding",
  "since": "0.3.4"
}
---
