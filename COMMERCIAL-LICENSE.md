# Sparksmith Commercial License

Sparksmith core software is dual-licensed under the **GNU Affero General Public License v3.0 (`AGPL-3.0-only`)** (see [`LICENSE-AGPL-3.0`](LICENSE-AGPL-3.0)) and a **Sparksmith Commercial License**.

## Your Hardware Designs Are 100% Yours (No Commercial License Needed)

If you use Sparksmith to **design hardware** — whether as an individual, startup, hardware team, contract manufacturer, or enterprise — you **do not** need a commercial license.

- Schematics, PCB layouts, Gerber X2, Excellon drill files, ODB++ archives, BOMs, pick-and-place files, STEP/GLB/`.solidcraft` 3D models, fabrication/assembly drawings, and firmware pinmaps created with Sparksmith are **your work**, not derivative works of Sparksmith.
- You may manufacture, distribute, and sell closed-source commercial hardware designed with the `AGPL-3.0-only` version of Sparksmith with **zero AGPL obligations and zero royalties**.
- Shipped library data in `library/` (`CC0-1.0` / `MIT OR Apache-2.0`, see [`library/LICENSE.md`](library/LICENSE.md)) carries no viral copyleft terms when embedded into your PCB projects.

## When You Need a Commercial License

A Sparksmith Commercial License is required if you wish to use Sparksmith outside the terms of `AGPL-3.0-only` or [`MODEL-LICENSE.md`](MODEL-LICENSE.md), including:

1. **Proprietary Software Embedding:** Incorporating Sparksmith core crates (such as `sparksmith-core`, the SparkRoute autorouter, `sparksmith-automation`, `sparksmith-io`, `sparksmith-fabcheck`, or `sparksmith-route-infer`) into a closed-source or proprietary EDA/CAD product or internal software distributed to third parties without releasing the combined work under `AGPL-3.0-only`.
2. **Cloud / SaaS / Network Services:** Operating Sparksmith or modified Sparksmith components (such as cloud autorouting, DRC/DFM checking, or automated PCB generation) as a network-accessible service without providing the complete corresponding source code to network users as required by AGPL-3.0 §13.
3. **Closed-Source Derivatives:** Modifying Sparksmith and distributing binaries without complying with AGPL-3.0 source disclosure obligations.
4. **Commercial Model Redistribution:** Embedding, hosting, reselling, or redistributing Sparksmith trained neural weights (`*.safetensors` / `model.json`) in competing EDA tools or third-party routing/placement APIs (see [`MODEL-LICENSE.md`](MODEL-LICENSE.md)).

## Permissive SDK & Integration Crates (No Commercial License Needed)

Writing third-party generator plugins, WASM modules, or Sparksmith Hub integrations against the public SDK, ABI, and contract crates does **not** require a commercial license. Those crates are licensed under **`MIT OR Apache-2.0`**:

- `crates/generator-abi` (`sparksmith-generator-abi`)
- `crates/generator-sdk` (`sparksmith-generator-sdk`)
- `crates/hub-contract` (`sparksmith-hub-contract`)

## Third-Party Clean-Room Guarantee

Sparksmith maintains a strictly permissive third-party dependency graph (enforced in CI by `cargo xtask licences --check`), with zero third-party GPL, LGPL, or AGPL dependencies, ensuring clean commercial licensing rights over the entire codebase.

## Contact

For commercial licensing, OEM embedding, or enterprise terms:

- Email: `licensing@sparksmith.io`
- Web: [https://sparksmith.io](https://sparksmith.io)
