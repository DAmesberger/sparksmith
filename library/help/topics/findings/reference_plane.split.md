---
{
  "cause": "A controlled or unbroken-reference signal crosses between two different nets on its adjacent reference plane.",
  "covers": {
    "finding/reference_plane.split": "992621c4ec7d3e57f460afaae81b9124cc6d7f0b5482fa950595a9a5127b0744"
  },
  "explanation": "Crossing a split between two reference plane nets forces high-frequency return currents to detour around the split, raising loop inductance and radiated emissions.",
  "fix": "Stay over one reference net or add a return via",
  "fixed_by": [
    "entry/layout.route_connect",
    "entry/fill.edit"
  ],
  "id": "finding/reference_plane.split",
  "kind": "finding",
  "since": "0.1.0"
}
---
