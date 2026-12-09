---
{
  "id": "finding/reference_plane.split",
  "kind": "finding",
  "since": "0.1.0",
  "covers": {
    "finding/reference_plane.split": "0000000000000000000000000000000000000000000000000000000000000000"
  },
  "cause": "A controlled or unbroken-reference signal crosses between two different nets on its adjacent reference plane.",
  "fix": "Keep the trace over a single reference plane net or transition layers with a return via",
  "fixed_by": [
    "entry/layout.route_connect",
    "entry/layout.fill_edit"
  ],
  "explanation": "Crossing a split between two reference plane nets forces high-frequency return currents to detour around the split, raising loop inductance and radiated emissions."
}
---
