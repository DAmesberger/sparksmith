---
{
  "cause": "The portion routed without a coupled partner exceeds the pair's maximum uncoupled length.",
  "covers": {
    "finding/pair.uncoupled": "f1d41dc670a6d4e3740d7f4d2dfad36f570f97d6210114e3da8ce452e7061173"
  },
  "explanation": "The positive net’s class sets a maximum uncoupled length. Compare that limit with the longer of the two uncoupled lengths in the routing report.",
  "fix": "Route the halves together with pair routing",
  "fixed_by": [
    "entry/layout.route_pair"
  ],
  "id": "finding/pair.uncoupled",
  "kind": "finding",
  "since": "0.1.0"
}
---
