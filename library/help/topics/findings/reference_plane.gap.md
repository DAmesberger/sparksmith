---
{
  "cause": "A signal requiring an unbroken reference plane runs over a gap or void in the adjacent reference pour.",
  "covers": {
    "finding/reference_plane.gap": "20de71f1073d57b10fd5d72e72d26611dfabaed457c9e94b839bfcfb8a6cd2fb"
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
