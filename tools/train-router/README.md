# Sparksmith Track 3 Routing Model Trainer (`tools/train-router`)

Standalone offline trainer for Sparksmith's deterministic pure-Rust CPU routing guidance models (`L3a`, `L3b`, `L4`, `L6`). End users never run Python or need a GPU — this trainer runs only offline during model development and exports plain JSON weights + SHA-256 `manifest.json` read at runtime by `crates/editor-core/src/layout/autoroute/strategy.rs`.

## End-to-End Pipeline

### 1. Generate Self-Play Traces (`L0` + `L1`)
```bash
cargo xtask route-dataset \
  --boards 200 \
  --out target/route-dataset.jsonl \
  --seed 1000
```
Pass `--real-board path/to/board.sparksmith` (repeatable) to include additional real designs alongside `examples/esp32-s31-devboard` and synthetic 2L/4L/6L/8L motifs.

### 2. Train Models on CUDA, Apple MPS, or CPU
```bash
uv run --with torch --with numpy tools/train-router/train.py \
  --dataset target/route-dataset.jsonl \
  --out-dir library/models \
  --device cuda
```
Use `--device mps` on Apple Silicon, `--device cpu` on CPU-only machines, or `--device auto`.

### 3. Evaluate on Held-Out Multi-Arm A5 Benchmark
```bash
cargo xtask route-bench \
  --boards 32 \
  --models-dir library/models \
  --seed 90000
```
Compares `no-plan`, `no-model` (classical baseline), and `full` (classical + learned `strategy.rs`) across clean-pass %, DRC count, vias, wirelength, Craftsmanship metrics (`bends`, `micro_jogs`, `corridor_adherence`, `clearance_margin`, `craftsmanship`), solver ms, inference ms, and byte-identical replay verification.

## Exported Artifacts
- `l3a_order.json` — Gradient-Boosted Decision Trees for net ordering & victim ranking
- `l3b_portal_gnn.json` — 3-layer GraphSAGE portal congestion & craftsmanship layer-preference GNN
- `l4_floorplan_gnn.json` — 5-model Floorplan routability & uncertainty GNN ensemble
- `l6_cost_policy.json` — 2-layer offline-RL PathFinder cost schedule MLP
- `manifest.json` — Versioned SHA-256 digest manifest verified before deserialization
