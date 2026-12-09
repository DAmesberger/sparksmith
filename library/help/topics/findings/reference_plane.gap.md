---
{
  "id": "finding/reference_plane.gap",
  "kind": "finding",
  "since": "0.1.0",
  "covers": {
    "finding/reference_plane.gap": "0000000000000000000000000000000000000000000000000000000000000000"
  },
  "cause": "A signal requiring an unbroken reference plane runs over a gap or void in the adjacent reference pour.",
  "fix": "Reroute the trace over continuous adjacent plane copper or extend the reference pour",
  "fixed_by": [
    "entry/layout.route_connect",
    "entry/layout.fill_edit"
  ],
  "explanation": "High-speed return current flows directly beneath the trace on the adjacent reference layer. Reroute the trace around the cutout or fill the reference plane continuously beneath the corridor."
}
---
