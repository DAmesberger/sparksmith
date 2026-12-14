# Contributing to Sparksmith

Thank you for contributing to Sparksmith!

## 1. Contributor License Agreement (CLA)

Sparksmith is dual-licensed: core software is offered under **`AGPL-3.0-only`** alongside a **[Sparksmith Commercial License](COMMERCIAL-LICENSE.md)**, public SDK/ABI/contract crates (`crates/generator-abi`, `crates/generator-sdk`, `crates/hub-contract`) are **`MIT OR Apache-2.0`**, and shipped library data in `library/` is **`CC0-1.0`** / **`MIT OR Apache-2.0`**.

To keep dual licensing legally clean, **every external contributor must confirm [CLA.md](CLA.md)** before their first pull request can be merged. You retain full copyright ownership in your contributions.

Include this line (or check the box in the PR template) in your pull request description:

> `I have read and agree to the Sparksmith Contributor License Agreement (CLA.md).`

## 2. Clean-Room & Dependency Rules

Sparksmith is an independent clean-room implementation:

- **No copied EDA code or library data:** Do not copy source code, symbols, footprints, or 3D models from GPL/LGPL/AGPL EDA tools or proprietary commercial EDA software (enforced by `cargo xtask clean-room`).
- **Permissive third-party dependencies only:** Every third-party crate in the workspace must use an approved permissive license (no GPL/LGPL/AGPL dependencies, enforced by `cargo xtask licences --check`).
- **Strict workspace layering:** Public SDK/ABI/contract crates (`sparksmith-generator-abi`, `sparksmith-generator-sdk`, `sparksmith-hub-contract`) must remain free of core AGPL workspace dependencies (enforced by `cargo xtask layers`).

## 3. Running Local Checks

```sh
nix develop                                      # optional: pinned Rust toolchain
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets --profile ci -- -D warnings
cargo xtask ci
```

See [docs/development.md](docs/development.md) for architecture notes, crate layout, and testing guides.
