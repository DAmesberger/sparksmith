# Learned routing prior (`route.portal_prior`)

The autorouter can take a learned prior over where each net's copper runs.
It only reprices PathFinder v2: it never forbids a portal, never relaxes a
rule, and with no backend, `prior_model = "none"` or `strength = 0` routing
is bit-identical to classical routing (`autoroute::prior` tests).

## Layers

- `sparksmith-core`, `layout/autoroute/prior.rs` (wasm-safe, no GPU):
  `PriorTuningConfig`, `PriorField` / `NetPortalPrior` (quantised occupancy
  per copper layer, doubled-angle direction, via likelihood in the project
  frame), the `PortalPriorBackend` trait, and `project_prior`, which turns a
  field into per-portal and per-via-site multipliers. The projection is
  algebraic (`cargo xtask route-space` checks it uses no trigonometry):
  occupancy at ¼, ½, ¾ along a portal blends `off_path_mult` → `on_path_mult`;
  above `occ_dir_threshold` the doubled-angle agreement of the predicted
  direction with the portal's crossing normal scales it by
  `1 ∓ dir_weight·occ`; the 3×3 via neighbourhood blends `via_off_mult` →
  `via_on_mult`. `strength` blends everything with 1; every multiplier is
  clamped to `[max(0.55, h_scale_floor), 2]`, which also bounds the A*
  heuristic scale. `board.rs` predicts wave 1 before global routing; with
  `waves = 2` it predicts again for the nets still open before Stage 3b,
  on the board with the copper committed so far. Fields are re-projected on
  every rebuilt route space.
- `sparksmith-route-infer` (layer 4, `wgpu` compute only): the `Project` →
  board adapter, the contract v1 (16/7/12) and v2 (37/7/33) rasteriser, the
  WGSL engine and `HotSwapPriorBackend`. GPU only: without an adapter the
  backend predicts nothing and routing is classical. The CPU reference is
  compiled for unit tests only.

## Model folder (no rebuild)

`model.json` (architecture, contract, `input.pitch_mm`, `tile_px`,
`context_px`, `weights.file`, `weights.sha256`), the weights, and an
optional `prior-tuning.json`. Tuning layers, lowest first: defaults, the
`routing` object of `model.json`, `prior-tuning.json`, then the caller
(`--prior-config`, `--prior-strength`, `--prior-waves`, the brief). The
backend compares file sizes and modification times before every prediction
and reloads a changed model.

- `cargo xtask route-grade BOARD --reroute --prior-model none|auto|DIR
  [--prior-config F] [--prior-strength S] [--prior-waves 1|2]` records
  `prior_model`, `prior_backend`, `prior_infer_ms`, `prior_nets` and the
  effective `prior_tuning` in its JSON.
- Desktop: Settings › Routing › Learned Routing Prior (GPU), with an
  optional model folder (default `$SPARKROUTE_PRIOR_DIR`, else
  `~/.config/sparksmith/models/routing-prior`); it runs on the renderer's
  device.
