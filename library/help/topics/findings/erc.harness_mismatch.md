---
{
  "id": "finding/erc.harness_mismatch",
  "kind": "finding",
  "since": "0.1.0",
  "covers": {},
  "cause": "A bus, bus label, or sheet pin references an undefined harness or connects incompatible harnesses.",
  "fix": "Define the missing harness or align the connected harness names",
  "fixed_by": [
    "entry/harness.define",
    "entry/sheet_symbol.sync_pins"
  ]
}
---
