---
{
  "cause": "The measured edge-to-edge spacing of the paired tracks differs from their assigned gap beyond the allowed tolerance.",
  "covers": {
    "finding/pair.gap": "46377c3e1104e5494d5cd93dbf23b965bdd897e6ac74b153e5f6e35e9361e471"
  },
  "explanation": "The pair gap is resolved per layer from the impedance target or class geometry, with track-to-track clearance as a lower bound. The class can set a gap tolerance. Otherwise the checker takes the greater of the profile’s absolute tolerance and its share of the gap.",
  "fix": "Reroute the pair at its gap",
  "fixed_by": [
    "entry/layout.route_pair"
  ],
  "id": "finding/pair.gap",
  "kind": "finding",
  "rule_key": "pair_gap_tolerance",
  "since": "0.1.0"
}
---
