# Sparksmith Contributor License Agreement (Draft)

> **DRAFT NOTICE:** This Contributor License Agreement ("CLA") is a draft prepared for the `v0.1.0-beta.2` license transition and is flagged for review and sign-off by IP counsel prior to accepting external pull requests.

Thank you for your interest in contributing to Sparksmith!

Because Sparksmith is dual-licensed — offering core software under **`AGPL-3.0-only`** alongside a **Commercial License** ([`COMMERCIAL-LICENSE.md`](COMMERCIAL-LICENSE.md)), public SDK/ABI/contract crates under **`MIT OR Apache-2.0`**, and shipped library data under **`CC0-1.0`** / **`MIT OR Apache-2.0`** — we require a Contributor License Agreement before merging external contributions.

## 1. Definitions

- **"You"** means the individual or legal entity submitting a Contribution to Sparksmith.
- **"Contribution"** means any original work of authorship — including source code, documentation, tests, part definitions, 3D assets, or modifications — intentionally submitted by You to Sparksmith (via pull request, patch, issue, or other repository channel).

## 2. You Retain Your Copyright

You retain full copyright ownership in Your Contributions. Nothing in this CLA assigns ownership of Your copyright away from You; You remain free to use and license Your own Contributions elsewhere.

## 3. Grant of Copyright License

Subject to the terms of this CLA, You hereby grant to Sparksmith and to recipients of software distributed by Sparksmith a perpetual, worldwide, non-exclusive, no-charge, royalty-free, irrevocable copyright license to reproduce, prepare derivative works of, publicly display, publicly perform, sublicense, and distribute Your Contributions and such derivative works under:

- `AGPL-3.0-only`,
- `MIT OR Apache-2.0` (for SDK/ABI/contract crates and permissively licensed assets),
- `CC0-1.0` (for shipped library data, where submitted to `library/`), and
- Sparksmith Commercial License terms.

## 4. Grant of Patent License

Subject to the terms of this CLA, You hereby grant to Sparksmith and to recipients of software distributed by Sparksmith a perpetual, worldwide, non-exclusive, no-charge, royalty-free, irrevocable (except as stated in this section) patent license to make, have made, use, offer to sell, sell, import, and otherwise transfer Your Contributions, where such license applies only to those patent claims licensable by You that are necessarily infringed by Your Contributions alone or by combination of Your Contributions with the Sparksmith project to which such Contributions were submitted.

## 5. Clean-Room & Authority Representations

By submitting a Contribution, You represent that:

1. **Authority:** You are legally entitled to grant the licenses above. If Your employer has rights to intellectual property that You create, You represent that You have received permission from Your employer to make the Contribution on their behalf, or that Your employer has waived such rights.
2. **Original Clean-Room Work:** Each Contribution is Your original creation and contains **no** source code, symbol/footprint/3D library data, or proprietary material copied from GPL/LGPL/AGPL EDA tools or commercial EDA software (consistent with [`NOTICE`](NOTICE) and `cargo xtask clean-room`).
3. **No Unapproved Dependencies:** Any third-party dependency introduced by Your Contribution complies with Sparksmith's permissive third-party dependency policy (`cargo xtask licences --check`).

## 6. No Support Obligation & As-Is Basis

You are not expected to provide support for Your Contributions. Unless required by applicable law or agreed to in writing, You provide Your Contributions on an **"AS IS"** basis, without warranties or conditions of any kind.

## 7. How to Sign

Before Your first external pull request is merged, confirm your agreement in the pull request description (or via the repository's CLA sign-off workflow once enabled):

> `I have read and agree to the Sparksmith Contributor License Agreement (CLA.md).`
