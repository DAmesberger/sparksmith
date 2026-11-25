# Spike: a decision plugin as one step function

Not product. It checks the execution model of [the decision-engine design](../../docs/design/decision-engine.md) §2 on the plugin host as built, on the wire types of [the contract](../../docs/decision-engine.md). It is the worked example of a module and of a driver until slice E1's host loop and its tests take that place; then it goes.

- `module/`: the plugin. One capability, `step`, effect `none`, no imports. A toy part design: read two pages (a parallel group), ask a model for a pin table, check it with a rule of its own and with an engine check, ask again with the refusal while the policy allows, hand the case to the person when it does not, let the person choose the generator, make the part.
- `host/`: the driver. It runs the module on `sparksmith_generators::WasmiRuntime` with `Limits::DEFAULT` through `Loaded::generate_raw`, with the ABI's own `Invoke` envelope (`step::invoke`: the state and the event are two text parameters), a fake model, a fake surface and a scripted person. Nothing in the product's crates changed.

It is its own workspace, so the product's members, lock file and gates are untouched.

```sh
cd spikes/decision-engine
cargo build --release -p decision-step-spike --lib --target wasm32-unknown-unknown
cargo build --release -p decision-host-spike
target/release/decision-host-spike target/wasm32-unknown-unknown/release/decision_step_spike.wasm out.json
```

The driver prints each check and exits unsuccessfully when one fails; `out.json` gets the per-step measurements. The results and what the spike did not test are in the design's appendix.
