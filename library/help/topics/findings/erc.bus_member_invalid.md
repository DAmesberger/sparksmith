---
{
  "id": "finding/erc.bus_member_invalid",
  "kind": "finding",
  "since": "0.1.0",
  "covers": {},
  "cause": "A bus entry names a member signal that does not belong to its bus or harness.",
  "fix": "Change the bus entry member to match the bus range or harness definition",
  "fixed_by": [
    "entry/bus_entry.remove",
    "entry/bus_entry.add"
  ]
}
---
