# Sparksmith

**Parametric PCB design software with integrated 3D.**
Parts, schematic, board layout, multi-board assemblies and photorealistic 3D in one app, built on [Solidcraft](https://github.com/tangency-labs/solidcraft)'s CAD engine (`v0.64.0`). Currently in public beta (`v0.2.0-beta.1`).

Formerly Pcbcraft. Renamed to avoid confusion with tangency-labs' PCBCraft, a separate project.

> **Open Source (`AGPL-3.0-only` + [Commercial License](COMMERCIAL-LICENSE.md)).**
> Sparksmith claims no rights over user designs or generated manufacturing outputs (schematics, PCBs, Gerbers, ODB++, IPC-2581, 3D models, BOMs, firmware pinmaps) — those belong to you under whatever open or proprietary license you choose. The `AGPL-3.0-only` license applies only to modifications, distribution, or network hosting of Sparksmith itself. Shipped library footprints/symbols are `CC0-1.0`, and public plugin/Hub SDK crates are `MIT OR Apache-2.0`. See [Licence and attribution](#licence-and-attribution).

<img src="docs/media/highlight.webp" width="960" alt="Highlights: a board designed from schematic to 3D, a board parameter changed with everything following, a part dimensioned in 3D, the realistic view, and a track dragged with push-and-shove">

## Why it's different

**Parametric boards.** A board is a design with named parameters and expressions, not a fixed drawing. Width, height and corner radius drive the outline, and placements, fills and keepouts can be tied to its named edges — or driven directly by a linked Solidcraft enclosure with live auto-reload. Footprints are constrained sketches. Part bodies can be parametric Solidcraft models, and common generic parts (chip R, C and L, LEDs, diodes, headers, connectors) are generated on demand from what you type.

**3D is the same design, not an export.** Copper, pads, plated holes, blind/buried microvias and fills have their real thickness. Layout and 3D are two views of one board, with one selection, one undo history and one set of properties. Pick a track in 3D and it is selected in the layout. Built on Solidcraft `v0.64.0`, the whole board and multi-board assemblies save as native, parametric `.sc` / `.solidcraft` models (with `ConfigTable` assembly variants and `CableRoute` wire harnesses), export Studio PBR `.glb` assemblies and tack-sharp 4K/8K studio renders, and support live auto-reload with two-way part-to-followed-face backpropagation against linked mechanical enclosures.

**The whole workflow is there.** Multi-sheet schematics with buses and ERC, per-layer floorplanning, push-and-shove routing with trace corner dragging, a 5-stage return-path-aware PathFinder autorouter, HDI microvias and dense BGA fanout, differential pairs, length tuning, copper fills, DC IR-drop PDN heatmaps, multi-board parametric assemblies, mixed-board smart panelization, readback-verified IPC-2581, ODB++ and Gerber production files behind a pre-flight check, and 1-click PCB Fab Ordering directly from your workstation.

**Scriptable, and AI if you want it.** Every change, from a wire to a published part, is a typed command on one engine. The desktop app, the command line and the MCP server send the same commands (including an external-agent neurosymbolic workflow step-driver over CLI and MCP for datasheet-to-part authoring and future WASM workflows), and a refused command leaves the design untouched. Nothing needs an AI model or an account. If you connect one, an assistant can work on a file in the background or, when you allow it, live in the open window, on your undo history. One use is drafting a part from its datasheet: the model cites every value, Sparksmith checks the citations, and you review and publish.

## What it does today

<table>
  <tr>
    <td width="50%"><img src="docs/media/parametric.webp" alt="Board parameters changed: the outline, the parts held to its edges, their tracks and the fills follow"><br><b>Parametric boards.</b> Change a parameter; the outline, the parts held to it, their tracks and the fills follow.</td>
    <td width="50%"><img src="docs/media/3d-dimension.webp" alt="A face of the USB-C receptacle picked in 3D and dimensioned to the board edge; the part moves to the typed value"><br><b>Dimensions in 3D.</b> Pick a part's face and a board edge, type a value, and the part moves.</td>
  </tr>
  <tr>
    <td><img src="docs/media/ai-part.webp" alt="A model reads a regulator datasheet and drafts the part with the app's own tools; every value cites its page"><br><b>Parts from datasheets.</b> A model drafts symbol, typed pins, footprint and 3D, citing every value; you review and publish.</td>
    <td><img src="docs/media/shove.webp" alt="A route and a dragged track push neighbouring tracks aside live"><br><b>Push-and-shove.</b> Route, drag a segment, or drag a trace corner; neighbouring tracks make room live, in one undo step.</td>
  </tr>
  <tr>
    <td><img src="docs/media/realistic.webp" alt="The board in the realistic studio view, orbiting"><br><b>Studio 3D &amp; 4K/8K render.</b> Photorealistic PBR lighting, solder fillets and laser markings, plus tack-sharp 4K/8K studio export.</td>
    <td><img src="docs/media/3d-layers.webp" alt="The 3D board in the realistic view, peeled layer by layer down to the laminate"><br><b>Real copper.</b> Peel the stackup layer by layer, in the realistic view too; copper, holes and fills are solids.</td>
  </tr>
  <tr>
    <td><img src="docs/media/timelapse.webp" alt="A new design from schematic to a placed, routed board in 3D, sped up"><br><b>End to end.</b> Schematic, placement, routing, fills and 3D in one app (sped up).</td>
    <td><img src="docs/media/components.webp" alt="The ESP32-S31 module's pins with their typed function lists"><br><b>Typed pins.</b> Pins carry typed function lists, peripherals and pin-mux rules.</td>
  </tr>
  <tr>
    <td><img src="docs/media/production.webp" alt="The production check reports no issues and the export writes the production files"><br><b>Production.</b> A pre-flight check, then IPC-2581, ODB++, Gerber, drill, pick-and-place, BOM and drawings.</td>
    <td><img src="examples/esp32-s31-devboard/images/app-pcb-2d.png" alt="The ESP32-S31 dev board in the PCB layout view, routed, with its top copper fill"><br><b>The reference board.</b> A 4-layer ESP32-S31 dev board, from parts to production archives.</td>
  </tr>
</table>

- **Components.** Symbol, footprint, pin functions, mapping and 3D in one workspace. Publishing creates immutable revisions. A project keeps an exact snapshot of its library, so it reopens offline, and a library change reaches a board only through a reviewed update.
- **Schematic.** Multi-sheet hierarchy, structured buses & harnesses (`DATA[0..7]`, `SPI1{...}`), net labels, power ports, title blocks, annotation, ERC, vector PDF output, and firmware pin-configuration export (JSON, C header, Rust, Zephyr). The Place palette searches with units, smart ontology synonyms, and optional natural-language Hub search (`res>=10k 0603`).
- **PCB & HDI Routing.** 2 to 64 copper layers with a typed stackup, plus blind, buried, and stacked microvias (`ViaSpan`) and dense 8-layer BGA inner-ball fanout (`0.4 mm` & `0.5 mm` pitch). Interactive `Layout | Floorplan | 3D` modes with per-layer floorplan overlays (including 3D layer peel and linked-design 3D clearance hulls), net electrical profiles, live plan notes, rough/constrained and 3-option flow-matching placement (`plan.sample_placements`), and reviewable floorplan proposals. Push-and-shove and walkaround interactive routing with live segment and trace-corner dragging, plus **SparkRoute** — our 5-stage return-path-aware PathFinder v2 autorouter (`layout.autoroute`, `layout.fanout`, `layout.tune_pairs`, `layout.route_connect`, `layout.route_report`, `layout.unroute`) combining exact window repair, DRC-gated Gloss polish, reference-plane return-path checks, and a GPU-accelerated DC IR-drop PDN solver + live 3D heatmap. Differential pairs at a gap derived from the stackup's impedance, length meanders into reserve areas, fab profiles, net classes with hard allowed-layer and via-limit DRC rules, copper fills with thermals, and parametric board outlines.
- **Multi-Board Assemblies & Linked Enclosures.** Parametric multi-board assembly authoring (Desktop `Multi-Board Assembly…`, CLI `sparksmith assembly`) with 3D board-to-board mates, mechanical clearance checks, FFC/FPC flat-flex ribbons (contact-side flip & bend-radius validation), wire-harness cut-lists, cross-board ERC, unified multi-board BOMs, Studio PBR `.glb` assembly export, and native Solidcraft `.sc` export (`ConfigTable` variants & `CableRoute` harnesses). Deep Solidcraft `v0.64.0` linking to mechanical enclosures with stable datum slots, publish dry-run previews, conflict/cycle detection, live auto-reload on disk change, and two-way part-to-followed-face backpropagation.
- **Studio-Grade 3D.** One key from the layout with instanced GPU rendering that scales smoothly past 10,000+ vias. Softbox studio IBL, dual-radius ambient occlusion, directional shadows, copper-height normal relief under solder mask, AgX tone-mapping, PCB edge chamfers, recessed via barrels, gull-wing solder fillets, laser IC markings, and tack-sharp 4K/8K `Export Studio Render…` (PNG). Peel the stackup layer by layer, inspect live 3D PDN heatmaps and linked-design clearance hulls, preview multi-up panels, and import STEP, GLB and `.solidcraft` models.
- **Production, Panelization & 1-Click Fab Ordering.** Readback-verified **IPC-2581 Rev B**, **ODB++ v8.1** (including multi-step `STEP-REPEAT`), **Gerber X2**, and multi-span **Excellon** drill files, plus single-click multi-variant production archive export, mixed-board smart panelization (`fab.panel_suggest`, `sparksmith panel mixed`) with overhang-aware V-score / mouse-bite tabs, pick-and-place, BOMs with supply-chain status & alternates (`bom.supply_status`, `bom.suggest_alternates`), and fabrication and assembly drawings. 1-click PCB Fab Ordering for **AISLER**, **PCBWay**, and **OSH Park** behind a local fab-profile compatibility gate — private designs upload directly from your workstation to the fabricator. Automated readback tests verify exported IPC-2581, ODB++ and Gerber layers against the board.
- **Versioned v0.2 Project Format.** Clean-break v0.2 `.sparksmith` container with integer nanometre/millidegree geometry precision, a versioned extensible multi-board layout (`boards/<slug>/`, `assemblies/`, `mechanical/`), deterministic byte-for-byte saves, and preserved forward-compatibility fields across future releases.
- **Automation & AI.** MCP (`2026-07-28`: six verbs over the whole catalog) and JSON lines over the same commands as the UI, including live MCP into the open window and an external-agent neurosymbolic workflow step-driver (CLI + MCP) for datasheet-to-part authoring and future WASM workflows. Optional phase-aware Sparksmith AI assistant with native Mission-Control cards (`build-board`, `plan-and-route`, `part-design`), visual 3D inspection (`view.render_snapshot`), and EU Sovereign / EU Hybrid / Frontier privacy modes — 100% of local CAD works offline without an account.
- **Sparksmith Hub & Collaboration.** Optional native integration with `hub.sparksmith.io`: anonymous zero-login featured examples on the Home screen, holistic Projects (boards + 3D assemblies + rolled-up BOM + unified 2D/3D review notes), end-to-end encryption (E2EE) with atomic creation and key-epoch safety, revision-safe project sync, `sparksmith://` deep links, live cooperative editing, spatial review pins & discipline sign-offs, and research docs.
- **KiCad import.** Attach a KiCad project in the assistant to bring its schematic and board in as a new project. Each part is taken from your library, made by a generator, or drafted from its datasheet by the part plugin; a part none of them can make stays open for a datasheet. What the engine refuses is reported, and one undo takes the whole import back.

The included reference design is a 4-layer [ESP32-S31-WROOM-3 dev board](examples/esp32-s31-devboard/README.md): USB-C, a 90 Ω USB differential pair, an LDO, and 20 parts on the BOM, routed cleanly with zero ERC and zero DRC errors.

## Where it's going

The goal is one workflow from idea to product: design, simulate, test without hardware, then manufacture, with an AI assistant for the parts of it you want to hand over. Everything in this section is **planned**, not built.

- **Circuit simulation.** Analog simulation in the style of LTspice, run from the same schematic.
- **The board as a digital twin.** Emulate the microcontroller running your real compiled firmware. UART, GPIO, LEDs, displays and buttons work on the 3D board. Press a button in 3D and watch an LED blink. Write and test firmware before the board exists.
- **Smart parts.** Parts that carry electrical and behavioural models next to their symbol, footprint and 3D body, mapped pin by pin, so they simulate both as circuits and in software.
- **Multi-board interactive workspace & rigid-flex.** Full multi-board project workspace and live in-app interactive 3D assembly viewport (`v0.2.0-beta.2`, zero file-format break on the locked v0.2 container), folded flat-flex / rigid-flex boards, and live two-way Solidcraft control-channel sync.

The [roadmap](ROADMAP.md) tracks active execution, and the [product plan](docs/sparksmith-plan.md) defines release scope.

## Status

**Public Beta (`v0.2.0-beta.1`).** Sparksmith is under active development and first test boards are now going through fabrication verification. `v0.2.0-beta.1` locks the clean-break v0.2 `.sparksmith` file format (integer nanometre/millidegree precision, extensible multi-board container, preserved forward-compat fields) for forward stability across the `v0.2.x` beta series — keep backups of important work and review your fabrication outputs in a Gerber/ODB++/IPC-2581 viewer before ordering production runs.

The built-in fab profiles hold limits from fabricators' published pages (JLCPCB, PCBWay, and for the neutral Standard profile also OSH Park and Eurocircuits). Each rule names its source and each profile the date its pages were read; defaults the author chose say so. Check them against your fabricator's current page before you order.

What is checked, and how:

| System | Automatic checks | Packaging & live verification |
| --- | --- | --- |
| Linux (`x86_64`) | Full `cargo xtask ci` on every push ([CI](https://github.com/DAmesberger/sparksmith/actions/workflows/ci.yml)) | `.tar.xz` package smoke-tested on every release; live X11 UX pass in Light & Dark themes for `v0.2.0-beta.1` |
| macOS (Apple silicon) | Signed & notarized package build + smoke test on every release (`mac-build`) | Developer ID signed, Apple notarized `.dmg` & updater `.app.zip` with Data Protection Keychain |
| Windows (`x86_64`) | Full `cargo xtask ci` on `main` + `.zip` smoke test on every release | Not yet Authenticode-signed (SmartScreen prompt on first run); manual Windows UX pass planned |

### Known limits

- **Beta fabrication maturity:** First physical test boards from Sparksmith output are currently entering fabrication; always inspect exported Gerbers / ODB++ / IPC-2581 before committing to a production batch.
- **Differential pair layer hops:** A differential pair does not automatically change layer around a pad in its way during interactive routing; route around or drop a manual pair via.
- **Exact `.solidcraft` export on very dense boards:** Live 3D opens 10,000+ via boards smoothly via instanced GPU rendering, whereas exporting an exact B-Rep `.solidcraft` solid model with thousands of individual vias remains slow.
- **Orphaned pour vias:** A via left connected to one pour only after a pour edit is not yet flagged automatically.
- **KiCad import entry point:** KiCad import currently runs through the Assistant (no standalone File menu or CLI import command yet).
- **Interactive multi-board 3D viewport:** Multi-board assemblies currently author and verify 3D mates, clearances, FFC bend/flip rules, wire harnesses, cross-board ERC, unified BOMs, mixed-board panels, and export Studio PBR `.glb` and native Solidcraft `.sc` assembly files; the full multi-board interactive workspace and live in-app 3D assembly viewport are scheduled for `v0.2.0-beta.2` with zero file-format break.
- **Windows Authenticode signing:** Windows release zips are currently unsigned (SmartScreen asks for confirmation on first launch); Authenticode signing is planned.

## Download and install

Pre-release packages are published on [GitHub Releases](https://github.com/DAmesberger/sparksmith/releases). Each package includes the desktop app, the command line, the shipped library, and an in-app updater with release notes and live transfer progress ([packages guide](docs/packages.md)):

- **macOS (Apple silicon, `.dmg`)**: Developer ID signed and Apple notarized. Open the disk image, drag **Sparksmith** to Applications, and launch. Updates in place from the app.
- **Linux (`x86_64`, `.tar.xz`)**: unpack and run `bin/sparksmith-desktop`, or `sh install.sh` for a desktop menu entry and `.sparksmith` file association (`sh install.sh --uninstall` removes it). Updates in place from the app.
- **Windows (`x86_64`, `.zip`)**: extract the folder and run `sparksmith-desktop.exe` (SmartScreen asks on unsigned beta builds: **More info → Run anyway**). To register `.sparksmith` files for your user, run `powershell -ExecutionPolicy Bypass -File file-type.ps1` (`-Remove` undoes it). Updates in place from the app.

Nothing requires an account or an AI key. On first launch, open the included example from the Home screen, press **D** to switch between layout and 3D, **Ctrl+P** (**⌘P** on macOS) to find any command, and **F1** for help (start with [Make your first board](library/help/topics/guides/first-board.md)). Switch between **Dark**, **Light**, or **System** themes in **Settings › Interface**, and connect Sparksmith AI, Anthropic, OpenAI, or a local model server in **Settings › AI**.

## Build from source

Needs Rust (the toolchain is pinned in `rust-toolchain.toml`) or Nix.

```sh
nix develop    # optional: the pinned toolchain without rustup
cargo run --locked --profile ci -p sparksmith -- examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith
```

## Documentation

- [Development](docs/development.md): build, checks, crate layout, command line, JSON lines and MCP.
- [Architecture and product plan](docs/sparksmith-plan.md), [board interface](docs/architecture/board-interface.md), and the [component model](docs/component-model.md).
- [MCP and AI integration](docs/llm-integration.md), including [live MCP](docs/development.md#live-mcp) and [plugins in the AI flow](docs/design/decision-engine.md), such as part design.
- [Keyboard shortcuts](docs/keyboard-shortcuts.md), [push-and-shove routing](docs/push-and-shove.md), [high-speed routing](docs/high-speed-routing.md), [fabrication output](docs/fabrication-output.md).

## Licence and attribution

- **Sparksmith core software** (desktop app, CLI, engine, SparkRoute autorouter, `route-infer`, automation/MCP, assistant, UI, generators, and internal crates) is dual-licensed under the **[GNU Affero General Public License v3.0 (`AGPL-3.0-only`)](LICENSE-AGPL-3.0)** or a **[Sparksmith Commercial License](COMMERCIAL-LICENSE.md)** (see [`LICENSE`](LICENSE)).
- **User designs and outputs:** Sparksmith claims no rights over schematics, PCB layouts, Gerbers, ODB++, IPC-2581, 3D models, BOMs, or firmware pinmaps created with Sparksmith — those belong to you under whatever open or commercial licence you choose. The `AGPL-3.0-only` license applies only to modifications, distribution, or network hosting of Sparksmith itself.
- **Public SDK, ABI & contract crates** (`crates/generator-abi`, `crates/generator-sdk`, `crates/hub-contract`) are dual-licensed under the **[MIT License](LICENSE-MIT)** or the **[Apache License, Version 2.0](LICENSE-APACHE)**, at your option, so third-party plugin and Hub authors have zero friction.
- **Shipped library data** in [`library/`](library) is dedicated to the public domain under `CC0-1.0` (with shipped parametric part files under `MIT OR Apache-2.0`), apart from the compiled generator plugins and the assistant and help texts; see [library/LICENSE.md](library/LICENSE.md).
- **Trained neural weights** (`*.safetensors`, `model.json`) are governed by the **[Sparksmith Model License](MODEL-LICENSE.md)** (free for personal and commercial PCB design inside Sparksmith; non-competing).
- **Solidcraft attribution:** Parametric 3D part models, exact `.solidcraft` export, and the underlying CAD engine come from [Solidcraft](https://github.com/tangency-labs/solidcraft), and the interface architecture started from its MIT/Apache-2.0 sources. We are grateful to its authors.
- **Contributions, notices & trademarks:** External contributions are governed by [CLA.md](CLA.md). Third-party notices are in [NOTICE](NOTICE) and [ATTRIBUTION.md](ATTRIBUTION.md). The name and logo are covered by [TRADEMARKS.md](TRADEMARKS.md).

This is an independent clean-room implementation. It uses public specifications and strictly permissive third-party dependencies (enforced by `cargo xtask licences --check`), and contains no code or library data from GPL-family or commercial EDA tools. Manufacturer CAD data is used only like a datasheet, with its source and licence recorded.
