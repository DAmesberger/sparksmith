---
{
  "id": "finding/erc.bus_unconnected",
  "kind": "finding",
  "since": "0.1.0",
  "covers": {},
  "cause": "A bus spine has no bus entries, bus labels, bus sheet pins, or touching buses.",
  "fix": "Tap members onto the bus or remove the unused bus",
  "fixed_by": [
    "entry/bus_entry.add",
    "entry/bus.remove"
  ]
}
---
