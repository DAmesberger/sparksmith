---
{
  "cause": "Coaxial stacked microvias at this location span more consecutive dielectric layers than the board's maximum stacked microvia depth allows.",
  "covers": {
    "finding/board.microvia_stack": "2c2bfc3b368f5be8cbe233ac1cac3a65b209dd7e0f4a1a13ba3c72e6852e75ad"
  },
  "fix": "Stagger the microvias or raise the stack limit in Board Rules",
  "fixed_by": [
    "entry/layout.via_edit",
    "entry/layout.delete_objects"
  ],
  "id": "finding/board.microvia_stack",
  "kind": "finding",
  "since": "0.1.0",
  "summary": "Check that coaxially stacked microvias do not exceed the maximum stacked levels rule."
}
---
