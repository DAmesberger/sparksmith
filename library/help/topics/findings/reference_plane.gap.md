---
{
  "cause": "A signal requiring an unbroken reference plane runs over a gap or void in the adjacent reference pour.",
  "covers": {
    "finding/reference_plane.gap": "2fd9677f9c704e50ad954fa75d530befd90ad0b53585e16d084cd0be9fdf7004"
  },
  "explanation": "High-speed return current flows directly beneath the trace on the adjacent reference layer. Reroute the trace around the cutout or fill the reference plane continuously beneath the corridor.",
  "fix": "Reroute over continuous plane copper or extend the pour",
  "fixed_by": [
    "entry/layout.route_connect",
    "entry/fill.edit"
  ],
  "id": "finding/reference_plane.gap",
  "kind": "finding",
  "since": "0.1.0"
}
---
