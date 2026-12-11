---
{
  "cause": "The routed impedance is outside the allowed band, or the layer has no reference plane for the estimate.",
  "checks": "setting/impedance_tolerance_pct",
  "covers": {
    "finding/impedance.mismatch": "aa6f0f286f76ec8fe7c77a928107a62ba3f37e77db188ea8d1ab08efbaeb21e7"
  },
  "explanation": "For a numeric result, compare the named track or coupled run with its net class target. The class tolerance takes precedence over Settings. If the message names a missing reference plane, inspect the stackup for that layer.",
  "fix": "Route at the width the Route card shows for the layer",
  "fixed_by": [
    "entry/layout.track_set",
    "entry/net_class.edit"
  ],
  "id": "finding/impedance.mismatch",
  "kind": "finding",
  "since": "0.1.0"
}
---
