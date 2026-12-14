---
{
  "cause": "The via's layer span is invalid for the board stackup or uses a blind, buried, or microvia span that the board's HDI rules do not allow.",
  "covers": {
    "finding/board.via_span": "ec5a30ca84d5b350940fbef38688d881e8557ea57ebbc5f2172185fb3fc56c57"
  },
  "fix": "Change the via span, or allow HDI vias in Board Rules",
  "fixed_by": [
    "entry/layout.via_edit",
    "entry/layout.delete_objects"
  ],
  "id": "finding/board.via_span",
  "kind": "finding",
  "since": "0.1.0",
  "summary": "Check that every blind, buried, and microvia span is valid and permitted by HDI design rules."
}
---
