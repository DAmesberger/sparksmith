# Sparksmith Model License (Draft)

> **DRAFT NOTICE:** This license text is a draft prepared for the `v0.1.0-beta.2` license transition and is flagged for review and sign-off by IP counsel prior to publishing trained neural weights.

## 1. Scope

This Sparksmith Model License ("Model License") governs the trained neural network weights, checkpoints, quantized parameters, and accompanying configuration or metadata files (including `*.safetensors` and `model.json` routing, placement, and floorplanning priors) distributed by Sparksmith (collectively, the **"Models"**).

This Model License does **not** apply to:
- Sparksmith source code (governed by [`LICENSE`](LICENSE) / [`LICENSE-AGPL-3.0`](LICENSE-AGPL-3.0) / [`COMMERCIAL-LICENSE.md`](COMMERCIAL-LICENSE.md));
- Public SDK/ABI/contract crates (governed by `MIT OR Apache-2.0`); or
- Hardware designs and manufacturing outputs produced by you using Sparksmith.

## 2. Permitted Uses (Free, Including Commercial Hardware Design)

Subject to Section 3, Sparksmith grants you a non-exclusive, worldwide, royalty-free, revocable license to:

1. Download, store, and execute the Models locally inside Sparksmith (desktop application, CLI, or local MCP workflow) for personal, academic, research, open-source, or commercial PCB design; and
2. Own, manufacture, distribute, and sell any hardware designs, schematics, PCB layouts, Gerber/ODB++ files, or physical products created with the assistance of the Models, under any license you choose, with zero royalties or share-alike obligations on your hardware designs.

## 3. Prohibited Uses (Commercial License Required)

Without a separate written Commercial License from Sparksmith, you may **not**:

1. **Competing EDA / Routing Products:** Embed, integrate, bundle, or use the Models in any competing electronic design automation (EDA) tool, PCB layout application, schematic editor, or automated PCB placement/routing engine;
2. **Hosted / API Routing Services:** Host, expose, or offer the Models (or inference endpoints backed by the Models) as a commercial or third-party cloud service, SaaS platform, or routing/placement API;
3. **Redistribution & Resale:** Redistribute, resell, sublicense, or mirror the Models as standalone files or model packages outside unmodified distributions of Sparksmith; or
4. **Distillation & Derivative Model Extraction:** Fine-tune for redistribution, convert, or systematically query the Models to distill, replicate, or train a competing placement, floorplanning, or PCB routing model.

## 4. Ownership & No Warranty

Sparksmith retains all right, title, and interest in and to the Models and their underlying training pipeline and datasets.

THE MODELS ARE PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE, NON-INFRINGEMENT, OR MANUFACTURING CORRECTNESS. YOU ARE SOLELY RESPONSIBLE FOR VERIFYING ALL PCB DESIGNS, DESIGN RULES, AND MANUFACTURING OUTPUTS BEFORE FABRICATION.

## 5. Commercial Licensing

To license the Models for OEM integration, cloud services, or other uses outside Section 2, contact `licensing@sparksmith.io` (see [`COMMERCIAL-LICENSE.md`](COMMERCIAL-LICENSE.md)).
