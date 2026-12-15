# Build a complete PCB end to end

This workflow guides Sparksmith through all six engineering stages from an initial brief to verified manufacturing files (ODB++ v8.1, Gerber X2, and optional panelization), keeping every stage inspectable, deterministic, and undoable through the front door.

## Ground rules

- **Verify every claim against engine state.** Never assume a net is connected, a part is placed, or a check passes without calling `project.issues`, `plan.notes`, `layout.route_report`, or `fabrication.preflight`.
- **Enforce hard stage-exit gates.** Never advance or finish with `erc_errors > 0` (leaving Stage 2), `courtyard_overlap > 0` or `outside_outline > 0` (leaving Stage 4), or `open_nets > 0` / DRC errors (leaving Stage 5).
- **Batch edits in multi-op `apply` calls.** Combine independent edits (locks, floorplan areas, corridors, power rails, net labels, symbol placements) into ONE `apply` call with multiple `operations` instead of issuing 10–15 sequential single-op turns.
- **Avoid redundant `describe` and bad `inspect` calls.** Use the stage verb cheatsheets below directly; never call `describe` repeatedly for the same verb. `project.inspect` uses `{"at":"/project/instances"}` (never `path`, never `/library/components`); list project components with `query library.search {"query":"src:project kind:component","limit":200}`.
- **Ask once in one grouped card.** Use `assist.ask` only when a genuine design decision is missing from the brief or project (board outline, layer count, connector edge, rail current, or fab profile).
- **Respect locked geometry.** Never move a part locked with `layout.lock_objects` or an edge locked with `plan.edge_lock` unless the person explicitly unlocks it.
- **Keep terminology generic.** Refer to any external mechanical context as a **linked design** through an assembly link.
- **Keep replies concise and clean.** Present scannable 2–5 bullet summaries with key engineering numbers only; never narrate internal tool names or raw JSON payloads in visible replies, and let the person expand details on demand.

## Stage 1: Requirements and Parts

*Design phase: `qa` / `part_design`*

**Core verbs:** `query library.search {"query":"...","limit":10}`, `query library.generators {}` (hyphenated names like `gull-wing`, `no-lead`), `apply` `library.generate_part` (send ALONE, never batched), `query rules.fab_profiles {}`, `apply` `rules.set_fab_profile` + `layout.use_stackup` + `rules.edit` / `net_class.edit` + `diff_pair.add`, `show assist.ask {"why":"...","questions":[...]}`.

1. **Confirm requirements.** Summarize board outline, layer stackup, power rails, key interfaces, mechanical constraints (connectors, mounting holes, linked design keepouts), and target fab profile. Ask one grouped `assist.ask` card only for missing decisions that affect architecture.
   - **No under-scoping:** Honor every requested subsystem, interface, and approximate component count in the user's brief — never silently drop subsystems, protection diodes, or decoupling passives to finish early.
2. **Select and verify parts in parallel — prefer datasheet reference blocks first.** For multi-subsystem boards, use `spawn_agents` (`isolation: "read_only"`, `role: "research"`, up to 4 concurrent) to look up library parts, footprints, and generators for independent subsystems (MCU, power, USB/comms, field I/O, actuators) in parallel before drafting any missing custom parts. Whenever selecting PMICs/buck regulators, USB-C ESD arrays, crystal oscillators, or MCUs, inspect `reference_blocks` on the catalog entry and note any verified datasheet reference layout blocks to instantiate in Stage 2 instead of hand-improvising critical power, RF, or crystal loops. Ensure every component has verified pins, package footprint, and electrical characteristics, and resolve any `library.yanked` or `library.advisory` warnings before continuing.
   - **One generic component per passive family+package:** Generate ONE `Resistor 0603` / `Resistor 0402` / `Capacitor 0402` / `Capacitor 0805` component per package and set each instance's typed electrical value via `instance.set_property` (`Resistance`, `Capacitance`, `Voltage`, `Inductance`) — NEVER create duplicate value-named components like `R-10K-0402` with empty `properties: {}`.
   - **Bind real `Part` records on ICs and active devices:** Attach `mpn` (and datasheet marking when specified) on active components so MPN-override → value-calculated → bound `{mpn}` 3D markings and BOM MPNs populate cleanly.
3. **Configure stackup, fab profile, and net classes.** Call `query rules.fab_profiles {}` and `query layout.stackups {}` first to get exact shipped IDs, then commit `rules.set_fab_profile` (required before autorouting) and `layout.use_stackup`, plus declared rules (rail currents, impedance targets, differential pairs via `diff_pair.add`, clearance classes, and `ConfirmedElectrical.signal_class` on net classes via `net_class.edit`) so schematic, planner, the 5-stage router, and return-path checks read real electrical classes.
4. Submit the stage summary with `assist.step_result`.

## Stage 2: Schematic and ERC

*Design phase: `schematic`*

**Core verbs:** batch `sheet.add` + `schematic.place_symbol` + `schematic.connect_net_label` + `instance.set_companion` + `block.add` / `block.set_sheet_region` / `block.instance_schematic` in multi-op `apply`, `block.instantiate_from_library` for verified datasheet reference blocks, `apply schematic.auto_layout {}` to produce a clean readable sheet, then `query project.issues {"scope":{"kind":"schematic"}}`.

1. **Use multi-sheet schematics on larger boards, instantiate datasheet reference blocks, and instance repeated subcircuits.** Whenever the board exceeds ~35 instances, organize it into **multi-sheet schematics** (`sheet.add` — one sheet per functional block or repeated channel) so every sheet stays readable and uncluttered. For key ICs carrying `reference_blocks` (PMICs/bucks, USB-C ESD, crystals, MCUs), instantiate their verified datasheet sub-circuit and layout blueprint directly via `block.instantiate_from_library` (importing member definitions, de-duplicated designators, internal wiring, `SheetBlockRegion`, PCB `outline`, and the slot-keyed `BlockBlueprint` with its `slot_bindings` and `param_values` in one step). Place remaining components in multi-op `apply` batches (`component.place` auto-selects the default symbol and footprint; omit `position` to auto-place inside the sheet frame, or keep `x` in `-20..250`, `y` in `-170..20` mm). Group related subcircuits into generic blocks (`block.add`, optional dashed `block.set_sheet_region`); for repeated channels/stages, build ONE template channel and duplicate it with `block.instance_schematic` so every linked instance keeps its template link and binds the shared slot-keyed blueprint through its own `slot_bindings` (`block.match_blueprint`).
   - **No under-scoping:** Honor every requested subsystem, interface, and approximate component count in the user's brief — never silently drop subsystems, protection diodes, or decoupling passives to finish early.
2. **Wire with net labels, buses, and companion tags.** Prefer `schematic.connect_net_label` and structured buses for multi-signal interfaces (SPI, I2C, UART, USB, RMII/RGMII) to avoid tangled cross-sheet wires. Include required decoupling, pull-ups, ESD protection, and star-ground net ties, setting every passive instance's typed electrical value via `instance.set_property` (`Resistance`, `Capacitance`, `Voltage`, `Inductance`) on its shared generic component and ensuring active ICs bind real `Part` records (`mpn` + marking). Set `companion_of` decoupling tags via `instance.set_companion` (e.g. `target: "U1"` or `"U1:VDD"`) and confirm `ConfirmedElectrical.signal_class` on net classes so Stage 4 placement keeps decaps next to their parent IC pins and the 5-stage router gets real signal classes.
3. **Auto-layout every schematic sheet before ERC and visual review.** Once blocks, `companion_of` tags, and logical connections are committed on each sheet, run `apply schematic.auto_layout {}` (or specify `{"sheet": <id>}` for each additional sheet; `preserve_wired_blocks` defaults to `true` so verified datasheet reference blocks stay intact while positioning cleanly). This deterministically arranges functional stages left-to-right, glues decoupling caps/crystals/dividers beside their parent IC pins with zero overlaps, frames every block with a padded `SheetBlockRegion`, routes clean orthogonal wires for local intra-block signals while keeping power ports and long/bus signals crisply labeled, and preserves 100% electrical netlist equivalence in one undoable step.
4. **Run ERC and pass the hard exit gate.** Inspect `project.issues` (schematic scope) and resolve unconnected inputs, missing power flags, or pin-direction conflicts. **Hard gate:** never leave Stage 2 with `erc_errors > 0`.
5. Submit the schematic summary with `assist.step_result`.

## Stage 3: Floorplan and Anchor Lock

*Design phase: `floorplan`*

**Core verbs (batch in 1–2 `apply` calls):**
- `board.edit`: parametric outline & mounting holes (`AddMountingHole` with drill diameter and plated flag)
- `diff_pair.add`: register high-speed differential pairs alongside their fast-lane corridors
- `layout.lock_objects`: `{"objects": {"parts": [<id>, ...]}, "locked": true}`
- `plan.edge_lock`: `{"layer": "top", "edges": [<edge_id>, ...], "locked": true}`
- `plan.area_add`: `{"layer": "top", "name": "...", "function": "power|mcu|digital|analog|io|rf", "uses": ["parts"|"pour"|"keep_clear"], "polygon": [ [x_mm, y_mm], ... ]}`
- `plan.corridor_add`: `{"layer": "top", "name": "...", "nets": [<net_id>, ...], "width_mm": 2.0, "path": [ [x_mm, y_mm], ... ]}`
- `plan.power_set` / `plan.intent_set`, then `query plan.notes {}`

1. **Define the mechanical anchor checkpoint and compact board sizing.** Identify all mechanically fixed items: external connectors, mounting holes, board outline edges, and linked-design keep-clear zones. Unless a mechanical spec dictates a larger enclosure footprint, size the board outline proportionally to total component courtyard area targeting **~35–55% component-courtyard packing density** (never leave sparse, oversized boards for small passive/IC counts). Create M3 mounting holes as parametric board features via `board.edit` (`AddMountingHole`) — never generate SMD `M3_Standoff` spacers wired to `GND` unless threaded standoffs are explicitly requested.
2. **Group blocks, set custom outlines/blueprints, and lock fixed anchors.** Group subcircuits with `block.add` (and optional complex polygon `block.set_outline` for L-shapes/notches, or internal-only datasheet reference `block.set_blueprint` / `block.capture_blueprint` / `block.apply_blueprint` with automatic instance sync) before global placement, then present the anchor list for confirmation and commit locks using `layout.lock_objects` for fixed parts and `plan.edge_lock` for fixed board/area edges.
3. **Author the per-layer floorplan.** Answer all eight floorplan questions (fixed edges, power tree, isolated domains, fast lanes, unbroken return planes, inner-layer assignments, bottom-side rules, and pin arrival order) using `plan.area_add`, `plan.corridor_add`, `plan.power_set`, and `plan.intent_set` (assigning functional blocks to areas via `PlacementIntent::Block`). Give each repeated `Block` instance its **own disjoint floorplan sub-area** (never dump multiple repeated channels into a single shared area where their hulls interleave), and register every high-speed differential pair with `diff_pair.add` alongside its corridor. For USB-C receptacles with interleaved duplicate `D+`/`D-` pads (`A6/B6`, `A7/B7`), do not restrict the USB net class to `["top"]`-only — allow `["top", "bottom"]` so duplicate pads can bridge cleanly with a via while keeping the main diff-pair run on `top`.
4. **Verify `plan.notes`.** Inspect every `short` note and resolve bottlenecks via `plan.propose` / `plan.decide` before placing parts.
5. Submit the floorplan & anchor summary with `assist.step_result`.

## Stage 4: Placement Options

*Design phase: `placement`*

**Core verbs:** `apply` `block.arrange` (optional per block), `query plan.sample_placements {}` (omit `instances` to place all unplaced parts), then `apply` `plan.apply_option` or `apply` `plan.place {"relocate_unlocked": true}` (send ALONE, never set outer `apply.dry_run`). Verify zero unplaced components remain before submitting `assist.step_result`.

1. **Arrange blocks and sample 3 scored `L5` placement candidates.** Use `block.arrange` (honoring any attached `BlockBlueprint` poses/proximity constraints or pure netlist connectivity) and `block.apply_blueprint` to pack critical subcircuit passives around each block's anchor, then run `plan.sample_placements` to produce three distinct legal candidates (**Option A**, **Option B**, **Option C**) respecting all locked anchors, corridors, and intents. On complex boards with competing floorplan/placement trade-offs, you may also fan out 2–3 parallel `spawn_agents` (`isolation: "board_clone"`, `role: "layout_sandbox"`) candidates and commit the winning `changeset_id` via `apply_candidate` based on deterministic ERC/DRC/routing scorecards.
2. **Compare objective scores.** Report each candidate's HPWL (mm), airwire crossings, `L4` routability %, `plan.notes` short count, and concise engineering rationale (e.g. compact power loop vs. thermal separation vs. single-sided assembly).
3. **Commit the chosen option atomically and pass the hard placement gate.** Once the person picks an option (or confirms the recommended option), commit the exact verified poses from that option atomically via `plan.apply_option` (or `plan.place` with `poses`), then verify `project.issues` (`scope: {"kind": "board"}`). **Hard gate:** never leave Stage 4 with unplaced parts, `courtyard_overlap > 0`, or `outside_outline > 0`.
4. Submit the placement summary with `assist.step_result`.

## Stage 5: Autoroute Gloss and Repair

*Design phase: `routing` / `repair`*

**Core verbs:** `apply` `fill.add` (explicit `>=4`-point board outline) + `fill.refill` (pour internal planes before routing), `apply` `layout.autoroute {"prefer_floorplan": true, "profile": "default"}` (send ALONE — requires `rules.set_fab_profile`), `query layout.route_report {}`, `query project.issues {"scope":{"kind":"all"}}`, `apply` `plan.suggest {}` / `plan.corridor_edit` / `plan.area_edit` / `plan.decide {"proposal": <id>, "outcome": "accepted", "by": "assistant", "note": "..."}`, `layout.tune_pairs`, `layout.fanout`.

1. **Pour planes and autoroute with closed-loop per-stage floorplan revision.** Ensure all internal/outer copper planes are cleanly added and poured (`fill.add` + `fill.refill`) and high-speed differential pairs are registered (`diff_pair.add`). **Hard rule on 4+ layer boards:** NEVER call `layout.autoroute` until inner plane fills (`In1` GND, `In2` power/GND) are added via `fill.add` and poured via `fill.refill` (`fills_computed >= 2`). On simple boards, run `layout.autoroute` (`prefer_floorplan: true`) end-to-end. On dense or high-speed boards, run **per-stage stepping**: call `layout.autoroute` with `through_stage: "critical"` first (Stages 1–3: power, escapes, critical signals) and inspect `stage_grades` (`open_nets`, `weighted_return_path_penalty`, `unstitched_ref_changes`, `blocker_nets`), `left_corridor`, and a quick `view.render_snapshot` (`mode: "layout"`, `som_overlay: true`, plus `highlight_nets` to spotlight any suspect net). **Closed-loop floorplan revision:** whenever Stage 1–3 reports `open_nets > 0` on Stage 1–3 nets, `left_corridor` is non-empty, or `weighted_return_path_penalty > 0`, call `plan.suggest` and/or revise the bottleneck corridor or area (`plan.corridor_edit` / `plan.area_edit` + `plan.decide`, or relocate unlocked parts in the bottleneck while keeping user-locked anchors fixed) and re-route Stages 1–3 BEFORE advancing. Once Stage 1–3 is clean, lock critical routes if needed and resume with `from_stage: "slow"` through `"cleanup"` (Stages 4–5) preserving committed Stage 1–3 copper.
2. **Inspect `RouteDiagnostics`, `stage_grades`, `blueprint_adherence` & `A9` conflict cores.** Read `layout.route_report` and `project.issues` (`scope: {"kind": "all"}`) for open nets, portal overflows, return-path breaks, `blueprint_adherence`, DRC findings, and minimal UNSAT conflict cores.
3. **Run bounded repair rounds (up to 3).** For any open cut or diagnostic violation:
   - Call `plan.suggest` to produce fork-verified floorplan/placement repair proposals (or on stubborn multi-cut boards, optionally fan out 2–3 parallel `spawn_agents` `board_clone` `layout_sandbox` repair candidates and commit the winning `changeset_id` via `apply_candidate`).
   - Apply accepted repairs through `plan.propose` / `plan.decide` without moving locked anchors.
   - Selectively `layout.unroute` only affected nets and re-run `layout.autoroute`, re-running `fill.refill` after copper edits and stopping as soon as `(open_connections, drc_errors, return_path_breaks, total_vias, total_length_mm)` reaches zero faults or stops strictly improving.
4. **Tune, fan out, and pass the hard post-route gate.** Apply `layout.tune_pairs` for length/skew-matched high-speed pairs and `layout.fanout` for fine-pitch BGAs/QFNs where required, then re-verify `project.issues` and `layout.route_report`. **Hard gate:** never advance to visual critique or finish with `open_nets > 0`, DRC errors (`> 0`), courtyard overlaps, or differential-pair uncoupling/return-path breaks; also verify minimal vias/net, clean detours, and minimal micro-jogs.
5. Submit the routing summary with `assist.step_result`.

## Stage 6: Visual Critique and Fab Export

*Design phase: `visual_critique` / `fabrication`*

**Core verbs:** `query view.render_snapshot {"workspace":"pcb","mode":"layout","som_overlay":true}` / `{"workspace":"pcb","mode":"layout","highlight_nets":["..."]}` / `{"workspace":"pcb","mode":"3d","camera":"iso"}` (skip cleanly if `host.unavailable` in headless sessions), `query fab.panel_suggest {}`, `query fabrication.preflight {}`, `act project.export_fabrication`.

1. **Render visual snapshots.** Call `view.render_snapshot` with `mode: "layout"` and `som_overlay: true` (using the returned `som_legend` and `highlight_nets` to spotlight any suspect net, detour, via hop, or return-path transition) alongside top, bottom, and 3D views to inspect routing craftsmanship, component clearance, silkscreen legibility, polarity/pin-1 markers, thermal relief, and mechanical fit.
2. **Structured self-critique.** Optionally fan out 2 parallel `spawn_agents` (`isolation: "read_only"`, `role: "review"`) subagents — one for schematic/BOM/ERC audit and one for PCB/DRC/fab-readiness audit. Record each visual inspection item as **Pass**, **Warn**, or **Fixable** and fix any actionable silkscreen, marking, or clearance defects before export.
3. **Panelization & preflight.** Run `fab.panel_suggest` (when multi-up panelization is requested or beneficial) and `fabrication.preflight` to verify zero unwaived blocking DFM findings.
4. **Export production package.** Generate verified **ODB++ v8.1** and **Gerber X2** (plus drill, BOM, pick-and-place, and optional panel) outputs through the fabrication front door once approved by the person.
5. Submit the final visual critique and fabrication summary with `assist.step_result`.
