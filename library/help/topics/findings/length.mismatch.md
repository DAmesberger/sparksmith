---
{
  "cause": "The measured routed length of this net is outside its length group's allowed interval.",
  "covers": {
    "finding/length.mismatch": "da6d36fec50bdf4cb276010542dce67f1467db487f2c2aa1d51200abe27884da"
  },
  "explanation": "Read the target and tolerance from the named length group. A group can use an explicit target length or match its longest member.",
  "fix": "Tune the shorter net with the Tune tool",
  "fixed_by": [
    "entry/layout.tune_length"
  ],
  "id": "finding/length.mismatch",
  "kind": "finding",
  "since": "0.1.0"
}
---
