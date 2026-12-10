# Plan and route a PCB from a staged floorplan

You plan a PCB layer by layer before placing parts or drawing copper, revise bottlenecks through typed proposals, place parts with the constraint placer, and run the deterministic autorouter with the floorplan as a guide.

This file is the method of the `plan-and-route` workflow (`workflow.json` beside it). The assistant in the app gives each judgement step its section below, and external MCP clients follow the same stages through the six verbs.

## Ground rules

- **Every element cites real facts.** Every area, corridor, fast lane, and power branch carries a `rationale` referencing concrete facts: net profiles, rules, plan notes, other plan elements, or what the person stated. Never invent numbers or write an ungrounded rationale.
- **Inferred values never drive hard rules or widths.** Net profile fields carry a basis:
  - **Declared** (pin function, part, net class, pair, tie, stackup) and **Derived** (computed by a named rule such as `impedance.calculate` or summing declared load currents) may drive widths, clearances, and checks.
  - **Inferred** (a heuristic or model guess) may steer only soft choices such as initial ordering or area grouping. It becomes declared only when the person confirms it or a datasheet step sources it.
  - **Unknown** values that would change the floorplan are asked once; anything left unconfirmed stays marked unknown and unchecked.
- **Ask once, in one grouped card.** Call `assist.ask` only for unknowns that change the floorplan (for example an unstated rail current, allowed temperature rise, or fixed connector edge). Skip anything the person already said, anything readable from the project, and anything that would not change the floorplan.
- **The floorplan is rough, visible, and a suggestion.** Areas on one copper layer do not overlap; shared edges move both neighbours cleanly; locked edges (`plan.edge_lock`) are moved by no solver or proposal until unlocked. Plan notes (`fits`, `short`, `not estimated`) inform and never block Issues or `fabrication.preflight`.
- **Propose revisions; never force coordinates or widen rules.** Use `plan.propose` and `plan.decide` for floorplan improvements so the engine computes before/after numbers on a fork. Never state raw copper coordinates unchecked, widen a rule, add a waiver, or claim a net is done without reading `layout.route_report` and `project.issues`.
- **Keep terminology generic.** Refer to any external mechanical context as a **linked design** (through an assembly link).

## Stage 0: Characterize

1. **Inspect what exists.** Read the net profiles with `query` `rules.net_profiles` (when unavailable on an older host, read `net_class.list`, `rules.effective`, `tie.list`, and `project.inspect`), plus the existing floorplan with `query` `plan.get` (`encoding: "compact"`).
2. **Classify each net, pair, and rail.** Record which facts are **declared** or **derived** (voltage, current, highest rate or edge time, impedance target, interface role, source/sinks, tie anchors) versus **inferred** suggestions versus **unknowns**. Never turn an inferred name match into a rule or track width.
3. **Ask only for floorplan-changing unknowns.** If a planning decision depends on a missing value (for example a power rail's current, an allowed temperature rise, a fixed connector edge, or whether a pair needs unbroken reference copper), ask once with `show` `assist.ask` using one grouped card with plain options and `recommended` defaults.
4. **Store confirmed values in rules.** Apply confirmed values via `net_class.edit` (or per-net rule edit) citing `"set by the person"` as source, so board checks, planner, and router all read the same numbers. Submit your summary with `assist.step_result`.

## Stage 1: Floorplan

Work through the **eight engineering questions** in order. Draw each answer onto the per-layer floorplan (`plan.area_add`, `plan.area_edit`, `plan.edge_reshape`, `plan.edge_lock`, `plan.corridor_add`, `plan.power_set`, `plan.intent_set`) with a cited rationale on every area, corridor, and power branch.

1. **What is fixed?**
   - *Facts:* Board outline, mounting holes, locked parts, linked design datums, and the person's constraints.
   - *Draw:* Lock fixed boundaries with `plan.edge_lock`, add connector and keep-clear areas (`uses: ["parts"]` or `["keep_clear"]`), and set fixed or edge-pinned intents (`edge(J1, left)`, `orientation`, `side`) with `plan.intent_set`.
2. **Where does power come in and go?**
   - *Facts:* Power rails, sources, loads, and declared or derived currents.
   - *Draw:* Place each converter's area with its switching-loop parts grouped tightly (`plan.area_add`, `function: "power"`), then record each rail's tree, carrier per branch (pour area, sized track, or plane), layer-change via count, ties/star points, and return with `plan.power_set`. Mark any branch whose current is unknown as unknown rather than sizing it by guesswork.
3. **Which domains must stay apart?**
   - *Facts:* Net profiles (analog, digital, radio, voltage domains) and class-pair isolation clearances.
   - *Draw:* Carve separate `quiet` areas for analog, sense, and Kelvin circuits away from switching power branches, add `isolation` areas where high-voltage domains meet low-voltage domains, and identify the star ground / tie anchor where grounds meet.
4. **What is fast?**
   - *Facts:* Impedance targets, declared toggle/bit rates, rise/edge times, and typed interfaces.
   - *Draw:* Plan fast lanes first and shortest using `plan.corridor_add` (`fast_lane: true`), specifying each lane's planned width (from `impedance.calculate` / rules), its `reference_layer`, and keeping it on one layer without vias unless its net class permits them. Reserve tuning room with `reserve` areas where length/skew matching applies.
5. **Where does each return run?**
   - *Facts:* Reference layers, net ties, and ground/power pours.
   - *Draw:* Define unbroken `return` or `pour` areas on the inner/reference layers directly beneath every fast lane. Never split a return area across a fast lane's spine.
6. **What does each inner layer do?**
   - *Facts:* Stackup, plane marks, and net-class allowed layers.
   - *Draw:* Assign explicit `routing`, `pour`, and `return` areas on every inner copper layer so inner planes stay intact and signal corridors only cross inner layers where intended.
7. **What goes on the other side?**
   - *Facts:* Part side rules, package heights (compared against linked design room when linked), and single- or double-sided assembly choice.
   - *Draw:* Add bottom-side areas (`plan.area_add` on the bottom layer) and side intents (`plan.intent_set`) for decoupling, low-profile passives, or secondary connectors as appropriate.
8. **In which order do nets arrive?**
   - *Facts:* Pin order at both ends of each bus, pair, or connector bundle.
   - *Draw:* Set `start_order` and `end_order` on each corridor (`plan.corridor_add` / `plan.corridor_edit`) to minimise crossings. Where two corridors must cross, assign the layer change to the lower-priority corridor whose class allows vias.

After drawing the floorplan, run `query` `plan.notes` and inspect every row (`corridor width`, `corridor room`, `crossings`, `area fill`, `reference under a fast lane`, `current width`, `length`, `voltage drop`, `height`). Record all `short` or notable `not estimated` rows in `assist.step_result`.

## Stage 2: Revise

1. **Diagnose bottlenecks from `plan.notes`.** Focus on `short` rows (narrow corridors, tight obstacle gaps, excessive crossings, overcrowded areas, broken fast-lane references, or excess length) and twisted connector/bus order.
2. **Record typed proposals.** Call `plan.propose` for each concrete improvement (`move_part`, `rotate_part`, `reshape_edge`, `reshape_corridor`, `change_layer`, `change_carrier`, `change_stackup`, or `ask_rule`), supplying its typed operations, the notes it answers, and its rationale. Never state invented before/after numbers — let the engine compute them on a fork.
3. **Decide each proposal.** Resolve proposals with `plan.decide`:
   - In interactive chat, present the proposal so the person can **Accept**, **Decline**, or offer an **Alternative** (in words or by dragging on the canvas; a hand edit supersedes the proposal and records `replaced_by`).
   - In an unattended run whose grant permits self-decision, accept proposals that reduce `short` notes without violating locked edges or fixed intents, and decline ones that regress notes.
4. **Re-evaluate.** Query `plan.notes` again after accepted revisions (and `plan.diff` if needed) until bottlenecks are resolved or documented. Submit the revision log with `assist.step_result`.

## Stage 3: Place

1. **Rough positions.** Run `apply` `plan.rough_place` so unplaced parts receive rough positions derived from their areas and placement intents (rough positions exist in the floorplan only until a part is placed on the board).
2. **Preview legal placement.** Run `query` `plan.sample_placements {}` (omit `instances` to evaluate all unplaced parts without mutating the board) or `apply` `plan.place` with `"dry_run": true` inside `plan.place`'s own `params` (never on the outer `apply` envelope). Review every unmet intent and its shortfall amount.
3. **Adjust if needed, then commit.** If a critical intent cannot be met, refine the relevant area or intent (or record a `plan.propose` / `plan.decide` revision) and preview again. Once acceptable, commit with `apply` `plan.apply_option` or `apply` `plan.place` (sent ALONE, without outer `apply.dry_run`). Report placed count and any unmet intents via `assist.step_result`.

## Stage 4: Route

Run a deterministic, bounded closed loop (**Route -> Inspect `RouteDiagnostics` -> Targeted Revise -> Selective Unroute + Reroute -> Verify**) that monotonically improves the lexicographic A5 board objective:
`(open_connections, drc_error_findings, si_return_path_breaks, total_vias, total_length_mm)`.

1. **Prepare the brief.** Inspect `layout.route_space` if portal capacities are tight. Keep durable rules in net classes and pass only per-run preferences (target nets, routing profile from inputs, soft layer preferences, via/detour budgets, keeping locked copper).
2. **Autoroute preferring the floorplan.** Run `layout.autoroute` with `prefer_floorplan: true` and the chosen routing profile.
3. **Inspect `RouteDiagnostics` & verify independently.** Read `layout.route_report` (including its `diagnostics` block: `portal_overflows`, `corridors`, `layer_saturation`, `bottleneck_parts`, `return_path_breaks`, and `repair_options`) alongside `project.issues` (`scope: {"kind": "all"}`). Every net's status, layers, length, vias, detour, corridor adherence, return-path check, and open cut comes from the engine, never from memory.
4. **Targeted revise -> selective unroute + reroute (up to 3 bounded rounds).** If any net is `open`, violates a DRC/SI/return-path rule, leaves its corridor, or hits a congested cut:
   - Call `plan.suggest` (which consumes `RouteDiagnostics` and emits fork-verified `ReshapeCorridor`, `ChangeLayer`, `RotatePart`, and `MovePart` proposals).
   - Record targeted proposals via `plan.propose` and resolve them through `plan.decide` (only accepting revisions that improve or preserve the lexicographic A5 objective without moving locked edges or locked parts).
   - Unroute **only** the affected nets (or nets attached to moved/rotated parts) with `layout.unroute` (keeping locked copper) and re-run `layout.autoroute`.
   - Re-verify via `layout.route_report` and `project.issues`. Stop immediately once `open_connections == 0`, `drc_errors == 0`, and `return_path_breaks == 0`, when the person stops the loop, or when a round makes no strict lexicographic gain (report exact remaining open nets, cuts, and `RouteDiagnostics`).
5. Submit the routing summary with `assist.step_result`.

## Stage 5: Summary

The final result card presents the characterization, floorplan, revisions, placement, engine `layout.route_report`, and engine `project.issues`, with quick actions to open the PCB in Floorplan view (`view.open` `workspace: "pcb", view: "floorplan"`) or 3D peeling view (`view.open` `workspace: "pcb", view: "3d"`).
