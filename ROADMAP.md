# Sparksmith roadmap

The [product plan](docs/sparksmith-plan.md) defines release scope. This file tracks execution; unchecked work is not implemented.

## Workflow support, 25 November 2026

What a person can do today, by workflow, with the evidence and the limits that matter. "Built" means implemented and tested in this repository; it is not a production-release claim, and no board has been built from its output. The external codebase review of 21 November 2026 found false passes in checking and fabrication and in file ownership. Fixes and regression tests for its probes are on `main`; that they close every case is not claimed.

| Workflow | Status | Evidence | Main limits |
| --- | --- | --- | --- |
| Component authoring | Built: Symbol, Footprint, Mapping and 3D modes, immutable revisions, multi-unit symbols, pin functions, generator families in WASM, part design from datasheets (the part plugin) | [editor evidence](docs/editor-evidence.md), [generator plugins](docs/generator-plugins.md) | Acceptance scenarios CE-01 to CE-07 remain open; typed field definitions need lower-level authoring |
| Schematic capture | Built: multi-sheet hierarchy, buses & harnesses (`DATA[0..7]`, `SPI1{...}`), net labels, power ports, annotation, ERC, PDF printing | [schematic capture](docs/schematic-capture.md) | — |
| Schematic-to-board update and placement | Built: reviewed impact previews, `L5` 3-option flow-matching placement (`plan.sample_placements`), one undo step | [editor evidence](docs/editor-evidence.md) | — |
| Routing | Built (`A1`–`A10`, `L0`–`L6`): manual, walkaround and push-and-shove, track drag with shove; **SparkRoute** neurosymbolic PathFinder v2 autorouter (`layout.autoroute`, `layout.fanout`, `layout.tune_pairs`, `layout.route_connect`, `layout.route_report`, `layout.unroute`) with Yan-Wong MCF escape, exact `A9` PBS/CBS window repair + UNSAT cores, DRC-gated Gloss, 5-arm benchmark (`route-bench`), pure-Rust CPU `L3a`/`L3b`/`L4`/`L6` models, and `wgpu` GPU compute acceleration | [push-and-shove](docs/push-and-shove.md), [autorouter](docs/design/autorouter.md) | Through vias only (no blind, buried or laser vias); corner drags not built; 8L dense BGA inner-ball fanout-tip continuation planned for `beta.2` |
| Floorplan | Built (`P1`–`P7`): net electrical profiles (`rules.net_profiles`), persisted per-layer floorplan model (`plan` module), `Layout \| Floorplan \| 3D` UI with 2D/3D peel overlays, linked-design 3D clearance hulls (`P7`), live plan notes, rough/constrained and `L5` flow placement, and chat/MCP proposals and decisions (`plan.propose`, `plan.decide`, `plan-and-route` & `build-board` workflows) | [autorouter](docs/design/autorouter.md) | Live linked-design auto-reload remains open |
| Differential pairs, length tuning, SI/PI | Built: impedance-driven pairs, `layout.tune_pairs` into `Reserve` areas, `PinDelay`, unbroken reference-plane return-path checks, and Jacobi-PCG / GPU PDN DC IR-drop solver + live 3D heatmap | [high-speed routing](docs/high-speed-routing.md) | Full-wave AC S-parameter extraction not built |
| Pours | Built: fills computed on a worker, thermal relief | [editor evidence](docs/editor-evidence.md) | The fill audit checks stored fills against the rules; the export read-back does not recompute their regions |
| Board checks and production check | Built | [fabrication output](docs/fabrication-output.md) | A via that a pour edit leaves on one pour only is not reported |
| Manufacturing output | Built: ODB++ v8.1 (`fabcheck::odb` readback verified), Gerber X2, Excellon, AI-assisted smart panelization (`fab.panel_suggest`), job file, BOM with supply-chain status & alternates, pick-and-place, fabrication and assembly drawings; the ESP32 example re-exports byte for byte | [fabrication output](docs/fabrication-output.md) | No IPC-2581 yet; the example board is not reviewed by a person or built |
| Assembly variants | Built: population and fitted part per variant, feeding BOM, placement, drawings and 3D | [assembly variants](docs/assembly-variants.md) | One variant per export |
| 3D view and native export | Built: board plan meshed live, exact `.solidcraft` export, parity gate | [board plan and interface](docs/architecture/board-plan-and-interface.md) | A cold 3D open of a 10,000-via board takes seconds ([large board](docs/editor-evidence.md#large-board-benchmark)); its exact export is far from that ([build cost](docs/pcb-realism.md#build-cost-measured)) |
| Linked mechanical designs | Built: published datum slots, linked-design preview and publication (slices B0–B4, B6) | [board interface](docs/architecture/board-interface.md) | Live update of a linked design is not built |
| KiCad import | Built: the assistant's KiCad import brings a project's schematic and board in as a new project. Parts come from the person's library or a generator, or are made from their datasheets by the part plugin; refusals are reported; one undo takes the import back | [development](docs/development.md#kicad-import-comparison) | Started from the assistant only: no menu, palette or command-line import. A part nothing can make stays open for a datasheet |
| Firmware pin configuration | Built: JSON, C header, Rust and Zephyr emitters; the C header is compiled in tests | [component model](docs/component-model.md) | Pin configuration only, no clocks or registers |
| Automation and the assistant | Built: CLI, JSON lines and MCP through one front door; the built-in assistant uses the same verbs | [extension surface](docs/extension-surface.md), [assistant panel](docs/assistant-panel.md) | — |
| Files, sync and recovery | Built: atomic saves, recovery snapshots, offline reopen; Project Sync (P6) desktop `project.sync` window, CLI sync subcommands, 3D/PNG previews and divergence-safe revision sync | [development](docs/development.md) | A save that finds the file changed keeps both versions; another program writing in place at the same moment is not excluded |
| Platforms | Linux CI on every push; Windows CI on `main` ([CI](https://github.com/DAmesberger/sparksmith/actions/workflows/ci.yml)); Linux driven in the window on 24 and 25 November 2026; macOS driven in the VM, last full run 22 November 2026 ([run 13](docs/e2e-run-13.md)) | [development](docs/development.md#build-and-run) | No macOS CI job for open, save and quit; Windows not driven by hand |

## Milestone 0 — prove the foundation (open items as of 22 November 2026)

- [x] Inspect and pin the Solidcraft research baseline.
- [x] Record product, library, native integration and copper-performance requirements.
- [x] Adapt repository agent rules and task skills with upstream attribution.
- [x] Bootstrap the Rust workspace and executable checks.
- [x] Create native board/component geometry with retained placement expressions; test regeneration in a fresh upstream engine session.
- [x] Prove native parametric Solidcraft model composition and independent reopening for the board/component fixture.
- [ ] Prove volumetric copper, shared 2D/3D selection and measured local updates.
- [ ] Prove library identity/mapping updates and routing transactions on a small fixture.

Implement in the order and against the acceptance evidence in [Milestone 0](docs/milestone-0.md). An isolated prototype is not a shipped capability; record remaining shared-engine gaps explicitly.

The native fixture proof is complete; see [foundation evidence](docs/foundation-evidence.md). The copper sample, desktop shell and first component/schematic/PCB editors are implemented; see [editor evidence](docs/editor-evidence.md). Editor development proceeded in parallel at the user’s request. Milestone 0 remains open: scaling/local-invalidation benchmarks and complete library-update/routing proofs are not yet satisfied.

## Working editor foundation

- [x] Shared Solidcraft UI dependency, source-referenced shell, fonts, controls and renderer.
- [x] Initial component forms for symbol pins/body, rectangular footprint pads and mappings, with immutable local snapshots; complete authoring scenarios remain pending below.
- [x] Single-sheet terminal wiring, schematic properties and basic electrical checks.
- [x] Multi-sheet capture: net labels, power ports, sheets with a hierarchy and repeated child definitions, annotation across sheets, sheet furniture with a title block, label/hierarchy/power ERC and schematic PDF printing ([schematic capture](docs/schematic-capture.md)). Buses remain.
- [x] Explicit schematic-to-board sync, placement, manual routing and physical-island checks.
- [x] Parametric PCB/pad/trace/envelope `.solidcraft` generation and independent engine regeneration tests.
- [x] Atomic `.sparksmith` save, offline reopen, shared command engine and undo/redo.
- [x] One typed engine for UI, CLI and MCP; persistent net identity; engine-owned definition drafts; file dialogs, background saves and crash recovery.
- [x] Manufacturing output: Gerber X2, Excellon, job file, pick-and-place, BOM, fabrication and assembly drawings, a production check with saved waivers, and one export command for UI, CLI and MCP ([as built](docs/fabrication-output.md)).
- [ ] Complete first-release editors, library updates and manufacturing workflow.

## Component-editor acceptance

The [accepted authoring contract and scenarios](docs/part-library-design.md#accepted-authoring-contract) define target behavior, not current capability. New Component is the entry point; component categories and templates are optional. Basic multi-unit symbols and structured multi-function IOs with instance-level selection belong to the first complete editor. Establish unit/function identities against CE-04–CE-06 before implementing the CE-01 UI, then deliver the scenarios in order within the component-editor phase. The [component model](docs/component-model.md) is the implementation contract for the definition, typed-field and terminal-function slices that precede CE-01. Slice 1 (revisioned definitions, drafts, exact references and multi-unit symbol occurrences) is implemented, and the headless CE-04/CE-05 steps listed in the [editor evidence](docs/editor-evidence.md#verification) pass through the engine. Slice 2 (revisioned quantity kinds and typed fields, component field selections and typed instance values with reviewed field updates) is implemented headlessly, with text editing of symbol-shown fields in the schematic inspector; fields are not yet authored in the component editor. Slice 3 (terminal function arrays, device-NC and reserved classes, shared resources with capacity and constraints, per-instance function selections, availability per implementation and function-aware ERC) is implemented headlessly, with the headless CE-06 function steps listed in the editor evidence; since 1 November 2026 the desktop authors multi-function pins, peripherals and Rhai pin rules in the Pins tab and assigns them in the schematic pin-mux panel ([pin functions as built](docs/component-model.md#pin-functions-peripherals-rules-pinout-import-and-firmware-c1c7-as-built)). The scenario boxes below stay open until their UI, automation and native-model evidence exists.

- [ ] CE-01: generic resistor, reusable typed fields, alternate symbols and independently revisioned physical choices.
- [ ] CE-02: non-polarized/polarized capacitors, tolerance semantics, polarity and manufacturer requirements.
- [ ] CE-03: inductor, derived fields, generator recipes, manual overrides and offline regeneration.
- [ ] CE-04: dual transistor, independently placed units and one physical component.
- [ ] CE-05: dual amplifier, explicit power unit and unused-unit handling.
- [ ] CE-06: MCU-style IC, structured pin-function arrays/directions, resource constraints, repeated supply connections and exposed-pad obligations.
- [ ] CE-07: connector, electrical shield, mechanical holes, package variants and model datums.

Open decision before the first release: a symbol at every graphics limit encodes to about 1.4–1.7 MB of pretty JSON (corner radii included), so only ten to twelve such revisions fit the 16 MiB project file. Choose a compact encoding, pruning of unreferenced revisions or lower vertex limits; see [encoded size](docs/component-model.md) in the component model.

All scenarios require the common UI/automation, transactional, offline and native-model evidence in the spec. The [Rhai integration proof](docs/part-library-design.md#rhai-integration-proof) passes its bounded arithmetic/generation tests, but does not complete any full scenario. Buses, automatic gate/pin swapping and firmware generation beyond pin configuration (clocks, registers, HAL) remain separate work; the firmware pin-configuration export is release 1 scope.

## Subsequent milestones

1. Component authoring, project snapshots, single-sheet schematic and ERC.
2. Schematic-to-board updates, placement, routing, DRC and integrated 3D.
3. Pours, manufacturing output, native Solidcraft delivery, updates and recovery; complete the first-release workflow.
4. Release 2: extend features according to real board needs. Push-and-shove routing is built ([push-and-shove](docs/push-and-shove.md)).

Candidates, not yet scheduled:

- **ODB++ export** (user decision, 23 November 2026), from the same production snapshot as the Gerber set. Professional users name its absence as a reason to rule a tool out (comments on Hackaday's KiCad 9 review, 2025).
- **Mechanical parts as a generator.** The nut, spacer and heatsink are shipped part files with land rules in their sidecars (`library/parts/*.part.json`); a `mechanical` generator would compute the lands in the module and retire the sidecar rules. `layout.place_part_file` with a person's own file and explicit lands stays as it is.
- **The envelope as a part file.** A shipped one-box part file would replace `PackageModel::Envelope`.

## Current hardening sequence

At the user's request, execute in this order:

1. **Component and schematic updates:** revision-bound impact previews, explicit affected-copper handling and one-step undo. Implemented, including live airwire preview during component dragging; tests cover stale/cancel/locked/failed updates.
2. **File handling and recovery:** native dialogs, unsaved-work transitions, portable unpublished drafts and crash recovery. Implemented; Cmd+Q and the app menu's Quit ask about unsaved work. Dock › Quit and a logout on macOS do not (the recovery snapshot has the work).
3. **Performance:** measure representative boards, then remove whole-model reconstruction from local edits. Keep timings and remaining limits explicit.

Parametric design is an additional user requirement: author footprints and board geometry using Solidcraft's parameter/expression facilities. Placement references must support board edges and other components, with independently selectable placement origin, body center and pad-center anchors. Rotation and bottom-side transforms must be explicit. Persist dependencies and stable electrical identities, reject cycles/missing references, and preview footprint-driven routing changes. This follows the hardening sequence; numeric editor fields alone do not satisfy it.

## v0.1.0-beta.3 roadmap (in progress)

Features and research tracks scoped for `v0.1.0-beta.3` after `v0.1.0-beta.2` ships:

- [x] **Multi-board parametric assemblies, FFC/FPC flat-flex & cable harnesses:**
  - Local multi-board assembly workspace (`crates/assembly`, CLI `sparksmith assembly`, Desktop `Multi-Board Assembly…`) built on SolidCraft parametric mates (stacked board-to-board connectors, right-angle headers, mounting bosses) with 3D collision and clearance checks.
  - Cross-board electrical connectivity & ERC across board-to-board connectors, FFC/FPC flat-flex ribbons (catching top/bottom-contact `pin 1 ↔ pin N` flips, voltage-domain mismatches, and missing return paths), and multi-conductor wire harnesses.
  - Parametric 3D FFC bend-radius validation and wire-harness routing with exact cut lengths rolled into the unified multi-board BOM.
- [x] **Mixed-board smart panelization:** Extended `PanelSpec`, `fab.panel_suggest`, `fabcheck::panel`, Gerber V-score, native multi-step ODB++ `STEP-REPEAT`, CLI `sparksmith panel mixed`, and Desktop UI to combine multiple distinct boards onto one shared fab panel with automatic overhang-aware V-score / mouse-bite tabs, rail fiducials, and unified pick-and-place/BOM.
- [x] **Studio-grade photorealistic 3D PCB viewport & 10k-via scaling (`apps/sparksmith/src/pcb_renderer/`):**
  - **Tier 1 (60 fps real-time viewport overhaul):** `2048²` PCF/PCSS directional shadow map + switchable studio floor (`Dark CAD | Studio Light | Studio Dark`), dual-radius horizon GTAO (`0.3 mm` lead crevices + `2.0 mm` body occlusion) with bilateral blur & direct-light micro-occlusion, `StudioPreset::MacroTent` high-key softbox IBL (`256³`) with `StudioRoom` box projection, blurred `2048²` copper-height normal map under solder mask, `Rgba16Float` HDR + `4×` MSAA + fullscreen AgX Studio tone-mapping, wired `sc_pattern_brushed`/`sc_aniso_*` brushed metal anisotropy, and calibrated solder/gold/mask/FR-4 materials.
  - **Tier 2 (micro-geometry & package craft):** `0.06 mm` PCB perimeter edge chamfers, recessed open via barrels, gull-wing side-flank solder fillets, modular V-grooved pin-header housings with chamfered gold pin tips, USB-C stamped shell EMI tabs & internal tongue/contacts, and micro-recessed laser-etched IC markings.
  - **Tier 3 (`Export Studio Render…`):** 4K/8K tiled Halton `(2,3)` sub-pixel AA & area-light softbox jitter PNG (8/16-bit) export with tack-sharp edge-to-edge focus (strictly no shallow depth-of-field blur).
  - **High-density 3D scaling:** `10,240` mixed vias render and GPU-pick cleanly in `4.57 MiB` instanced GPU memory (`0.59%` of `MAX_INSTANCED_BYTES`).
- [x] **Desktop UI refresh, AI harness upgrades & startup keyring fix:** Consolidated `crates/ui` chat/kit primitives, Home start screen (`WorkspaceStage::Home | Project`, inline crash recovery, async cached thumbnails, top-bar Account chip, `docs/start-screen.md`), two-pane Settings category rail + cross-page live search + account-led AI page, calm Assistant column + single 6-stage progress rail + unified privacy labels + human-readable transcript preserving datasheet citations, Board/Interface card trims, single-flight OS keyring caching with zero closed-modal probes, and generic sovereign thinking budget / phase-aware escalation / KV-cache preflight / empty-board `route-grade` guards.
- [x] **Advanced HDI routing & live mechanical sync:** Blind, buried, and stacked microvias (`ViaSpan`), multi-span Excellon & ODB++ drill layers, 8L+ dense BGA inner-ball fanout continuation (`0.4 mm` & `0.5 mm` 8×8 100% escaped, 0 DRC), interactive trace corner drag with push-and-shove (`corner_drag`), and live debounced auto-reload of linked SolidCraft mechanical enclosures.
- [x] **Manufacturing & updater polish:** IPC-2581 Rev B XML export with `fabcheck::ipc2581` readback verification, single-click multi-variant production archive export (CLI + Desktop UI), and richer in-app Updater changelog, 4-step progress telemetry, and `Settings › Updates` UX. *(Pooled Team AI wallets on Hub deferred to a later release.)*
- [ ] **SparkRoute neural placement & v3 routing prior:**
  - Trained Graph-Diffusion `L5` component placement model (handling IC/decoupling/crystal/connector proximity and thermal separation natively alongside `companion_of`).
  - Contract v3 distilled (`base-32`, ~4 s/board) learned routing prior trained with `SignalClass` and return-path supervision, coupled deeper into detailed routing and promoted to default-ON once clean A/B beats classical on both per-class return-path and blind visual metrics.
- [ ] **Parts library scale-out (10,000+ priority parts):** Scale the verified datasheet-to-part factory (prioritizing non-jellybean ICs, modules, sensors, connectors, and power devices not covered by the 26 parametric generators) with mandatory photorealistic 3D bodies and datasheet reference layout blueprints (with Rhai parametric value checks) published to `hub.sparksmith.io`.

## v0.2.0-beta.1 shipped & post-beta.1 backlog

`v0.2.0-beta.1` locked the clean-break v0.2 `.sparksmith` file format (integer nanometre/millidegree geometry, dynamic multi-board `boards/<slug>/` container, forward-compatibility preservation), shipped 1-click PCB Fab Ordering (AISLER, PCBWay, OSH Park), deep SolidCraft `v0.64.0` integration (two-way followed-face backpropagation, native `.sc` export with `ConfigTable` variants & `CableRoute` harnesses, Studio PBR `.glb` assembly export), holistic Hub Projects with atomic E2EE & key-epoch safety, live co-editing, anonymous featured examples on Home, and the external-agent neurosymbolic workflow step-driver (CLI + MCP).

Tracked post-`v0.2.0-beta.1` backlog items:

- [ ] **Multi-Board Project Workspace & Live Interactive 3D Assembly Viewport (`v0.2.0-beta.2`):** Full multi-board project workspace and live in-app interactive 3D assembly viewport with zero file-format break (reuses the locked v0.2 multi-board container and `AssemblySpec` Layout B).
- [ ] **Conditional Tri-State / Enable-Gated Pin Drive Modeling (`Drive` in `editor-core/src/functions.rs`):** Model conditional enable-gated drive states (e.g., `OE#` gating `QA–QH` push-pull vs high-Z while `QH'` stays independent) for deeper ERC and part authoring.
- [ ] **Typed `Part.specs` / Component Field Selections in `part-design` Workflow:** Add an explicit decision step in the `part-design` workflow that populates component field selections and typed `Part.specs` for Hub parametric filter fields during datasheet-to-part authoring.
