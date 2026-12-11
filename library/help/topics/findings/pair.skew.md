---
{
  "cause": "The routed lengths of the positive and negative halves differ by more than their net class permits.",
  "covers": {
    "finding/pair.skew": "6faa4a6a2e41af5c02e1468e5509d9e6b8210f6cc22f2e1a7160ea47d8fcde02"
  },
  "explanation": "The positive net’s class supplies the maximum skew. The check compares the measured lengths of the pair’s two signal paths against that class limit.",
  "fix": "Tune the shorter net with the Tune tool",
  "fixed_by": [
    "entry/layout.tune_length"
  ],
  "id": "finding/pair.skew",
  "kind": "finding",
  "since": "0.1.0"
}
---
