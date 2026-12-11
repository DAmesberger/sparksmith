---
{
  "cause": "A controlled or unbroken-reference signal crosses between two different nets on its adjacent reference plane.",
  "covers": {
    "finding/reference_plane.split": "3fb9b1cc4292cc72c1426fad61105d1082d3cc9730c71e4db14e9cbeeb8670ca"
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
