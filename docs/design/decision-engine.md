# Decision engine: plugins in the AI flow

**Status:** milestones M1 and M2 built but for E2; M3 under way; M4 and the extension slices to come (§9). Built: the contract (E0, [decision engine](../decision-engine.md)), the host loop (E1, `crates/assist/src/engine/`), the chat's components, the run block with its larger window, and the views (E3–E5), the bench and the measurement of every run (T1), the part plugin from the library lookup to publishing (P1–P6, `plugins/part-design/`), the KiCad translator as entries (K0) and the KiCad-import plugin (K1, `plugins/kicad-import/`). A plugin runs in the window's chat as one block, on the person's model, with every run kept and measured. The plugins' bundles ship in the library, `library/assist/workflows/<id>/`, beside the workflows; their sources and corpus stay in `plugins/<id>/`. A person's copy runs in place of a shipped one only when its version is newer, and is named either way; `library/assist/workflows/versions.lock` (`cargo xtask workflows --check`) holds each bundle's version to its files. The spike in `spikes/decision-engine/` is not product. Estimates are agent hours. Related: [agent harness](agent-harness.md), [extension ABI](extension-abi-design.md), [extension surface](../extension-surface.md), [assistant panel](../assistant-panel.md), [workflow format](../workflow-format.md), [datasheet assistant](../datasheet-assistant.md), [generator plugins](../generator-plugins.md).

The founder's brief (25 November 2026): "we need the decision engine now. it should be invoked like skills are, but with neurosymbolic options. so basically we have plugins that can plug into the AI flow, and get triggered like skills are. but they can have custom logic, loops, etc, etc. (basically custom harnesses). one of them should be part design, one of them should be kicad import, etc, etc."

## One page

**What it is.** A plugin is a full harness for one task (designing a part from a datasheet, importing a KiCad project), tuned per model, with symbolic checks that make it robust. It is a folder with three things. A manifest says when to offer it, which models it is tuned for and what it adds to the app. A WebAssembly module holds its logic: the loops, the retries, the rules, the order of work. And for each tuned model there is a harness of data: prompts, decision policies, schemas, examples, tool selection, condensing.

**How it runs.** The module is one pure function, `step(state, event) → (state, requests)`. It never calls anything. It asks the host for things: a command, a model request, something to show, a decision for the person, another plugin. The host carries them out through the app's own API, under the app's grants and gates, records them, and calls `step` again with the result. A plugin decides nothing about access.

**Every run needs a model, and no model is refused.** A plugin names the models it has a measured harness for, and the card says whether the person's model is one of them. On another model the plugin is offered with a plain warning: it runs on the harness the plugin names as its fallback, or on the app's generic default when it names none (§1.6).

**The core type is a decision.** A decision has a question, candidates with evidence, the methods allowed to answer it in order (a rule, an engine check or solver, a generator plus a verifier, the model with a schema, several model samples that must agree, the person), and a recorded answer: who answered, why, what verified it, what it cost. The order and what lets an answer pass are a policy file in the model's harness, not code. An exact value is never the model's alone: it passes a verifier, or it is marked unverified, and what an unverified answer may do is each plugin's own policy.

**What a plugin shows.** A plugin can put any of the app's UI components into the chat: tables, forms, editable fields, 2D and 3D previews, a live canvas of a draft, pin maps, diffs, page excerpts, charts, drawings, laid out and nested as it likes. Any item opens as a larger window and goes back. Items stay in the conversation and are drawn again from the run's record. A plugin run is one block in the chat, like a subagent: open while it runs, folded to its summary when it is done, and it opens to every step (§4). The plugin composes the app's components, with typed drawings where no component fits; it draws no pixels and runs no code in the window.

**Plugins extend the app.** The API a plugin reaches is the app's surface: 13 modules, 314 entries, through the one gate. Beside the chat, a plugin can contribute commands, ribbon tools on the canvas, panels, Browser sections, checks with findings in Issues, importers and exporters, generators, and runs that stay resident and react to the document. All of them are runs of the same `step` function showing the same components (§5). The contract already carries what these need; the app's side of them is six later slices, about 60–89 hours.

**The part plugin** (§7.1) is how the library fills; there is no hand-made starter library. (1) Package: a symbolic rule asks whether a generator fits. If one does, the plugin uses the generator like a tool to get the footprint and the 3D model for few tokens, checked against the drawing; if none does, it works the package out from scratch. (2) Then step by step, each with its own decisions, methods and verifiers: the pins and their functions, the pin modes, the pin-mode rule script, the marking. (3) Checks, review, and the part is published to the library once. (4) It is found there by its part number and never made again.

**KiCad import** (§7.2) is a plugin and always works with a model. The translator becomes engine entries; the plugin decides per distinct part which generator makes it, with the copper compared against the source, runs the part plugin for the parts no generator fits, asks once for groups (all passives on one card), and ends with a real project.

**What the spike proved** (the plugin module ran on the existing wasmi host, unchanged, at its default limits; fake model, fake surface, scripted person):

| Claim | Result |
|---|---|
| A loop with a verifier that refuses twice, then a person's decision | Passes. Three model requests, three checks, one card, the part made once, in 11 steps |
| Replay from the recorded events alone, no model, no surface | Every step's reply is byte-identical and takes the same fuel, also in a second runtime |
| Stop in the middle | Ends cancelled, nothing open, nothing made; a reply that arrives late changes nothing |
| Resume in a new runtime from the saved state alone | The run ends in the same final state, byte for byte, and makes the part once |
| A parallel group answered in the other order | The same final state, byte for byte |
| Policy as data (two attempts allowed instead of three) | The same module hands the case to the person. No code changed |
| Cost of one step | 1.3–1.4 ms and 2.1–2.8 M fuel with a state under 1 KB (the bound is 500 M). 14–15 ms and 59–77 M fuel with a 22.6 KB state, near the contract's 24 KiB cap. Module 295 KB; memory 1.2–1.4 MiB of 32 |
| Where it breaks | A state past 24 KiB is refused by the host's check of the output and an event past 24 KiB by the module, each in plain words. And the generator's description check refuses a plugin without `generate-part`, so a harness plugin has a description check of its own |

**What the step function costs** (§2.4): the module is a hand-written state machine (the toy flow is 466 lines of logic); the state is decoded and encoded on every step, so it must stay small: it holds what is open, and content and settled decisions stay with the host under handles; the plugin sees no streamed text and no clock; heavy computing does not belong in a step.

**Where it stands** (§9): the part plugin runs end to end in the chat: the library lookup, the package by a generator held to the drawing and the land pattern, the pins with their functions, each pin's default, the device modes, the pin-rule script, the marking, and checks, review and publishing, each stage reporting its outcome. The checks that would have caught the 24 November mistakes (wrong QFN lands, pins read as inputs, a role on two pins, a warning that always fires, legal pairs blocked) each have a test. Open: the `steps` module (E2), the from-scratch package (the rest of P1), KiCad import's children (K2), truth from vendor data (T2), harnesses per model (T3), MCP runs (M1), and the tuning points of §6.

**Open for you** (§10): nothing that version 1 waits for. One question is for later: whether the app should limit what a hosted model may read.

**Whole plan:** version 1 is about 180–250 agent hours in all, in four milestones, each ending in a demonstration on the Linux desktop: plugins run in the app; the part plugin; KiCad import; tuning and MCP. Three agents work beside each other. The app's side of the extensions is 60–89 h after that (§9).

---

## 0. What is built today

| Piece | State | Where |
|---|---|---|
| One plugin ABI: four exports, three optional imports, one description with capabilities and effects | Built for effect `none` only. `read` and `edit` are not served | `crates/generators/src/lib.rs:84-89` (`Limits::for_effect` answers `None` for both); imports checked at `:223-239` |
| A fresh instance per invoke, fuel 500 M, memory 32 MiB, no floats, no clock | Built | `lib.rs:68-76`, `:146-161`, `:460` |
| Request at most 64 KiB, response 1 MiB | Built, set for generators | `crates/generator-abi/src/v1.rs:104-108`; the SDK's `alloc` refuses more, `crates/generator-sdk/src/entry.rs:33` |
| A generator's description must offer `generate-part`; a harness plugin's must offer `step`, of effect `none`, with no parameters | Built: two checks over one common part | `crates/generators/src/validate.rs:747` (`description`), `:721` (`harness_description`) |
| One step of a module on the host, held to the wire's bounds; the run, the loop that drives it, the app as its host | Built (slice E1) | `Loaded::step` in `crates/generators/src/lib.rs`; `crates/assist/src/engine/` |
| A module's size bound by what it declares: a generator 1 MiB, a step plugin 4 MiB | Built | `Limits::{module_bytes, step_module_bytes}`, [generator plugins](../generator-plugins.md#module-size) |
| A run in the chat: one block, its items in the chat or a larger pane, the views, the run kept and measured in the person's data folder | Built (E3–E5, T1) | `apps/sparksmith/src/run_blocks.rs`, `assistant/plugin_worker.rs`; `crates/ui/src/items/`; `crates/assist/src/engine/measure.rs` |
| The part plugin: package, pins, defaults, rules, marking, checks, review, publishing | Built (P1–P6) | `plugins/part-design/` (§7.1) |
| The surface: 13 versioned modules (project, files, schematic, layout, rules, library, generators, checks, fab, model3d, assist, help, view), 314 entries: 204 edit, 81 read, 24 ask, 4 show, 1 never. One front door and one gate, used by MCP, the CLI, the chat and workflows | Built | `crates/automation/surface.lock`; `Surface::call`, [extension surface](../extension-surface.md) |
| Events, jobs and progress out of the surface (S4b) | **Not built.** The surface is call and reply; `confirm` and `job` in the envelope are refused | `docs/extension-surface.md:147`, `:192` |
| A plugin as a caller (`Principal::Plugin`), calls answered on a fork (S9a, S9b) | **Not built.** Four principals exist: person, operator, local agent, remote agent | `crates/automation/src/gate.rs:178-188` |
| Approval by bundle hash, with what changed | Built as a store with a CLI (`sparksmith plugin approve`); nothing reads it before a bundle runs yet | `crates/io/src/plugin_approvals.rs:81`, `:130`, `:206`; `apps/sparksmith-cli/src/plugin.rs` |
| Cancel of a call, workers off the window's thread | Built | `crates/generators/src/cancel.rs`, `worker.rs`, `deferred.rs` |
| Workflows as data: id, summary, intents, `offer_when`, needs, reach, inputs, steps | Built. Two ship: datasheet → component, datasheet → 3D body | `crates/automation/src/workflow/mod.rs:89`; `library/assist/workflows/` |
| Offer by the model (`assist.offer`), by a signal, `/`, palette; the card | Built. Signals: attachment type, workspace, Issues row | `workflow/offer.rs:13`, `mod.rs:154`; `apps/sparksmith/src/workflow_cards.rs:99` |
| The step runner: five step kinds in order, `check` sends a step back, no loops | Built, in Rust | `crates/assist/src/workflow/runner.rs:383` (the loop), `:460` (send back), `:923` (model step) |
| The model loop of one step: a free conversation with the six verbs until `assist.step_result` | Built | `crates/assist/src/run.rs:599` |
| Ten chat controls, a fixed set; the ask card; the run block | Built | `workflow/control.rs:17`, `:201`; `workflow/ask.rs:30`; `crates/ui/src/chat_cards.rs` |
| One conversation per open project, in memory | Built | `docs/assistant-panel.md:394` |
| One run is one turn and one undo step | Built | `runner.rs:502`, `crates/editor-core/src/lib.rs:3104` |
| Engine fork that shares unchanged sections | Built; used inside entries (dry runs, rebasing, staging a generated part), not offered to a caller | `crates/editor-core/src/lib.rs:1931`; `crates/automation/src/session/rebase.rs:179` |
| Recording and replay of model replies, naming the workflow's digest | Built | `crates/assist/src/model/record.rs` |
| Run and harness profiles as data: a run profile lists the exact model ids it is for; a connection may name its harness | Built | `crates/assist/src/profile.rs:360`, `harness.rs`, `settings.rs:227`; `library/assist/profiles/`, `harness/` |
| Model-visible texts and limits in code: the step brief, the nudges, 24 page views a run, 120 000 characters a reply | In code | `runner.rs:851`, `crates/assist/src/run.rs:31-40`, `crates/assist/src/documents.rs:50`; they move into the harness in T3 (§6) |
| The app's commands, ribbon and keys | Built as the app's own tables, filled when it starts; a ribbon tool is named by a fixed text | `apps/sparksmith/src/commands.rs:812` (`Registry`), `apps/sparksmith/src/shell.rs:158` (`RibbonEvent`) |
| KiCad translator as entries: `kicad.read`, `kicad.compare_copper`, `kicad.build`, and `library.match_generators`; the KiCad-import plugin over them. No menu item, palette command or command-line subcommand imports a KiCad project: the plugin does, offered for a dropped or attached project | Built (K0, K1) | `crates/automation/src/session.rs` (the `kicad` module); `plugins/kicad-import/` (§7.2) |
| Agent bench: scripted and recorded board tasks with an independent verifier | Built; no datasheet task, live arm Anthropic only | `tools/agent-bench/` |

What the local-model runs of 23–24 November showed: the workflow's own check accepted parts with wrong pin directions and wrong lands; a tuning that took Flash Next from 0 of 15 to 14 of 15 on small parts made the ESP32 module worse; a refused step was rewritten whole; and every tuning lived in one profile text. Those four are what this design answers.

## 1. What a plugin is, and how it is triggered

### 1.1 The bundle

```
library/assist/workflows/part-design/   (its source and corpus: plugins/part-design/)
  workflow.json      the manifest: what it is, when to offer it, what it may reach,
                     its harnesses, what it contributes to the app
  part-design.wasm   the module: the logic, shared by every harness; one capability, `step`, effect none
  method.md          the text an external agent gets (the MCP prompt)
  harnesses/
    baseline/        one folder per harness: today the one every model falls back to;
                     one per tuned model joins it as it is measured (§1.6)
      harness.json   the models it is for; tool selection, reply size, condensing, nudges
      policies.json  per decision kind: the methods in order, what lets an answer pass
      prompts/*.md   one per model method
      schemas/*.json the answers' shapes
      examples/*.json
      results.json   what the evaluation runner measured for this harness (§6)
  data/              what every harness shares: maps (a vendor's type codes → directions),
                     rule templates, the items' layouts
```

The manifest is the `workflow.json` of the [workflow format](../workflow-format.md), in the same folder and with the same format number. `id`, `version`, `title`, `summary`, `intents`, `offer_when`, `needs`, `reach` and `inputs` keep their meaning and their load check. A plugin adds (the contract is [decision engine](../decision-engine.md)):

| Field | Meaning |
|---|---|
| `module` | `{file, sha256}`: the module that runs it. Absent: the shipped `steps` module runs the manifest's `steps` list (§1.5) |
| `decisions` | The kinds of decision it makes: id, title, its verifiers. The evaluation runner and the policies are checked against this list |
| `harnesses`, `fallback` | The tuned harnesses by folder name, and the one a model without a harness of its own runs on (§1.6) |
| `contributes` | What it adds to the app beside its offer in the chat (§5) |

A `harness.json` holds, per plugin, what a run profile and a harness profile hold for the chat: `models` (the exact model ids it is for), `title`, the read entries a model request may use, and the reply, condensing, nudge and repeat settings. The module is the same for every harness; a harness changes what the model is told, in which pieces, and in which order the methods are tried.

**Where a plugin's source lives.** A generator's source is a crate in `generators/<name>/`; its bundle is generated from it (the manifest from the module's description, the part files) and ships in `library/generators/<name>/`. A harness plugin's source is in `plugins/<name>/`: its crate, and beside it its bundle `plugins/<name>/<name>/`, because that bundle is mostly hand-written data (the manifest, the method, the harnesses with their prompts and measured results) that is edited with the code and holds the built module. `generators/` stays what it is, a folder in which every crate is a generator with golden cases. Both are plugins of the one ABI, built and held to their committed modules by the same command (`cargo xtask generators`). A plugin's bundle ships in `library/assist/workflows/<name>/` once the window can run it.

This is the plugin of the extension ABI ("a plugin is a bundle", §2.6 there): the same four exports, the same description, the same approval by hash. A generator is a plugin that offers `generate-part`. A harness plugin offers `step`. Both are effect `none`.

### 1.2 Triggered like a skill

A skill is found by a one-line description and loaded only when it fits. A plugin works the same way, in three levels:

1. **The index line** is always in the chat's context: id, summary, intents, about 60 tokens a plugin, held under 1 KB by a test. Past that size the model calls `query assist.workflows {text}`.
2. **The card** appears when it fits: the start inputs, filled from the conversation, with Accept and continue or Just chat.
3. **The body** (method, prompts, policies, examples) is read only inside the run, by the module, one decision at a time. The chat's own context never holds it.

| Who triggers | How | State |
|---|---|---|
| The model | `show assist.offer {workflow, inputs, why}` | Built |
| The person | `/` in the composer, the palette, a start-page button | Built, generated from manifests |
| A structured signal | `offer_when`: a dropped file's type, the workspace, an Issues row. Never text matching. A KiCad project needs one addition: a signal names a media type and the app maps file names to media types in code (`workflow_cards.rs:1930`); a signal by file extension, and by a folder holding such a file, makes that data | Built for three kinds; the extension signal is new |
| An MCP client | `prompts/list` gives the method. `assist.run_start` and `assist.run_answer` run the plugin on the server and hand the client only what a model or a person must answer (§4.9) | Prompt built; run entries new |
| Another plugin | A `sub` request (§2.2). The child's reach is the smaller of its own and the parent's | New |
| A contribution | A command, a tool, an importer, an exporter, a check or a resident run of the plugin (§5) | New |

- **Small models** need no choosing at all for signals, `/` and the palette. Inside a run the model only ever sees one decision's context, which is what keeps a 32 k window workable.
- **Several match:** one card with the matches as a choice, in the order the signals rank them (`offer_when` entries may carry a `rank`; a more specific signal wins). A person's bundle with a shipped id takes its place, as run profiles do. No ranking logic in code.
- **Permissions:** the run's grant is the smaller of the caller's grant and the plugin's `reach`. The module has no rights: each call it asks for is one `Surface::call` as the caller's principal, in the run's turn, through the same gate and the same Ask cards.

### 1.3 Where bundles live, and approval

| Place | Path | Runs when |
|---|---|---|
| Shipped | `library/assist/workflows/<id>/` | Always: it came with the program |
| The person's | `<config>/assist/workflows/<id>/` | A bundle with its own module asks once, by bundle hash, showing id, reach, needs and contributions. A changed bundle asks again and says what changed (`plugin_approvals::changes`). A bundle without a module is checked on load |
| A project's | Not in version 1 (§11): a plugin that arrives with someone else's project is the case that needs the most care |

**A person's own harness** for a shipped plugin is data only and needs no approval: `<config>/assist/workflows/<id>/harnesses/<name>/` adds a harness or takes the place of the shipped one of that name (§1.6).

### 1.4 Skills

`skills/*/SKILL.md` are instructions for a coding agent in this repository. The one product skill (`sparksmith-datasheet-part`) points at the workflow's `method.md`. So there is no second product concept beside plugins: a plugin's `method.md` is its skill text, served as its MCP prompt.

### 1.5 One concept: every workflow is a plugin

A workflow folder is a plugin. One without a module of its own runs on a shipped module, `steps`, that interprets the manifest's step list, so there is one host loop, one recording format and one place an item comes from. A person can still write a workflow as data. The two shipped workflows run on `steps` first, unchanged for the person; then part design gets its own module. `steps` is slice E2, and its test is the `workflow_run` tests running unchanged.

### 1.6 Tuned per model

A plugin's harness is tuned for particular models, and the plugin says for which.

- **Selection.** The run's model is the connection the person chose in Settings › AI, one model per run. The host takes the harness whose `models` lists that model's exact id, a person's own harness first (`profile.rs:360` chooses run profiles the same way). A person can also name a harness for a connection (`settings.rs:227`), which is how a quantised copy under another id gets the harness of its base model. Nothing is guessed from a model's name.
- **Every run needs a model.** Without a connection the card says so and links to Settings › AI.
- **A model without a tuned harness is offered with a warning.** The plugin names one harness as its `fallback`, normally the one tuned for its weakest model: the smallest steps, the most checks, the most handed to the person. On a model without its own harness the card says "Not tuned for your model; it will run on the harness made for …, and results may be worse", and the run's result repeats it. A plugin that names no fallback runs on the app's generic default with the same warning: the loop settings the app ships for any model, with the prompts, schemas and policies of the first harness the plugin lists. A workflow without harnesses runs on the app's default alone. No model is refused.
- **Why a warning and not silence.** Flash Next on a harness not made for it finished 0 of 15 small parts, on its own 14 of 15. The harness tuned for Flash Next took the 27B model from 0 of 3 to 9 of 15, and the symbolic checks hold on any model: a fallback is useful, and the warning is honest.
- **What the person sees.** The card: "Tuned for your model (Qwen3.8 Flash Next): 14 of 15 parts right, measured 24 November", or "Not tuned for your model". The `/` menu row and Settings › AI › Workflows list each plugin's tuned models with the measured result and its date. `assist.workflows` answers the same for the model and for MCP clients.
- **"Tuned" is a measurement, not a claim.** A harness counts as tuned for a model only when its `results.json` was produced by the evaluation runner for that model id and for these exact harness files (their hash is in the results). Change a prompt and the harness shows "changed since it was measured" until it is run again (§6).

## 2. The execution model

### 2.1 The step function

```
        ┌──────────── host (Rust, sparksmith-assist) ────────────────────┐
event → │ load state → step(state, event) in wasmi → save state          │
        │ record (event, state, requests)                                │
        │ for each request: call │ model │ item │ decide │ sub │ listen  │ → events
        └────────────────────────────────────────────────────────────────┘
```

A plugin is `step(state, event) → (state, requests)`. It imports nothing. Each call is a fresh instance with a fuel bound; the same state and event give the same bytes on every machine. That is exactly an invoke of effect `none`, the one effect the host serves, so the engine does not wait for the unbuilt fork-backed `call` (S9a, S9b).

Why this shape: resume after a restart is loading the state; replay and tests without a model are feeding the recorded events; cancel is an event; a run that waits hours for a person costs the state's bytes and no live interpreter stack; and the plugin's symbolic code is typed and tested like any Rust.

### 2.2 Events and requests

| Event | Carries |
|---|---|
| `start` | The inputs, the selected harness's policies, what the host has (a window, the model's declared capabilities), and what started the run (the chat, or a contribution) |
| `reply` | The answer to a `call`: ok or the one error, a handle to the full reply, and the view the request asked for |
| `model` | The answer to a `model` request: the typed answer (already checked against its schema), or the refusal with where it broke; usage |
| `answer` | The person's answer to a decision, or to an item that waits for one answer: typed values, the action taken |
| `input` | One thing the person did in an item that stays open: a changed field, a picked row, a button, a pointer on a canvas |
| `signal` | Something in the app the run listens for: the selection moved, a project was opened or saved |
| `changed` | The document moved under the run: revision, what the person touched |
| `child` | A sub-plugin ended: its result and its ledger |
| `cancel`, `resume` | Stop; the host restarted and asks what is open |

| Request | The host does |
|---|---|
| `call {entry, params, want}` | One `Surface::call` as the caller's principal in the run's turn: any entry of the surface. `want` names the parts of the reply the plugin needs (JSON pointers); the rest stays behind a handle |
| `model {prompt, context, schema, tools?, samples?}` | One request to the run's model. `prompt` names a file of the harness, `context` is handles. Without `tools` it is one typed answer. With `tools` (a list of read entries) the host runs the chat's loop (`run.rs:599`) until the answer fits the schema. `samples: n` runs it n times and returns all answers |
| `item {layout, data, waits, place}` | Draws an item (§4) in the chat, as a window, or in a place the plugin contributes. It waits for no answer, for one, or stays open; the same id again replaces its data |
| `decide {decision, recommended}` | A decision for the person, drawn as an item; the answer is an `answer` event |
| `sub {plugin, inputs}` | Runs another plugin as a child with its own state; one `child` event at its end |
| `listen {signals}`, `close {id}` | Tells the run of signals as they happen; ends a listen or an open item |
| `record {decisions}` | Appends settled decisions to the run's ledger, which the host keeps (§2.3, §3.1) |
| `checkpoint {label}` | Closes the current undo step and opens the next, under this label |
| `done {outcome, result}` | Ends the run: `made`, `partial`, `cancelled` or `failed`, with the result's content |

Several requests from one step are a **group**: the host carries them out in the order given and delivers each reply as its own event, which the recording fixes. What a host could carry out at once (independent reads, model requests, children) is measured on every run (`groups`, §6); running them at once waits for a decision on those numbers.

### 2.3 What lives where

- **The state holds what is open, not content and not history.** It holds the phase, the open requests, the few values later logic needs, and handles. Datasheet text, page images, pinout documents, file tables and model replies stay in the host's run store under handles. A model request names handles; the host assembles the prompt. When the module must compute on content (compare a pin table's type codes with a map), it asks for the rows it needs through `want`.
- **Settled decisions go to the host's ledger** with a `record` request and come back as a view when a later step needs them. The ESP32 module has 271 pin functions; at about 350 bytes a decision that ledger is near 95 KB, more than a state can carry.
- **Why:** the spike measured that a step costs 1.3–1.4 ms and 2.1–2.8 M fuel with a state under 1 KB, and that each further kilobyte of state adds about 0.6 ms and 2.6 M fuel, because the state is decoded, checked and encoded on every step. So the contract caps the state and the event at 24 KiB each, which keeps both inside the host's 64 KiB request. At the cap a step takes about 15 ms and 15 % of the fuel bound. The host's fuel and memory bounds are a generator's; only the module's size has a bound of its own, 4 MiB for a step plugin against a generator's 1 MiB, since a plugin is a whole harness.
- **The run record** is the list of (event, state hash, requests) plus the blobs. The state is saved after every step. Resume is: load the state, send `resume`, and the module says again what is open; the spike did this in a new runtime and ended in the same state byte for byte.
- **A run is pinned to its bundle hash.** A state names its format version; a module refuses a format it does not read (the spike's module does). An updated bundle starts new runs; a run in flight finishes on the bundle it started with, which the run store keeps.

### 2.4 What the step function costs

| # | Cost | How much | Answer |
|---|---|---|---|
| 1 | Authoring. Logic that would read as a loop is a hand-written state machine | The spike's six-phase flow is 466 lines of logic, 271 of them the step function, beside about 100 lines of its own types | An SDK: phases as an enum, `ask`/`refused`/`end` helpers as in the spike, `resume` generated from the open list |
| 2 | The whole state is decoded and encoded each step | About 2.6 M fuel and 0.6 ms per kilobyte of state per step (measured): 1.3–1.4 ms at 0.6 KB, 14–15 ms at 22.6 KB | The rule of §2.3, and the contract's 24 KiB cap |
| 3 | No streamed text reaches the plugin | It sees a model's finished answer only | The host streams to the chat itself; a plugin does not need the pieces |
| 4 | No clock, no randomness | By design | Waiting limits are the host's settings; sampling is `samples: n` |
| 5 | Heavy computing in a step | 500 M fuel was 0.11–0.14 s of the build machine's time in the spike | Solvers and enumerations over the design are engine entries (§3.4). A long pure computation splits over steps |
| 6 | Many tiny round trips | Each call from a window run crosses to the window's thread between frames | Requests go out in groups; a loop over 99 pins is one group, not 99 steps in a row |
| 7 | A run in flight cannot move to a new module version | Its state format may differ | Pinned to its bundle hash; the result of a finished run does not depend on the module |

### 2.5 Undo, staleness, forks

- **Undo:** a run writes to the live document in named undo steps. With `checkpoint` a long run is a few of them ("KiCad import: parts", "KiCad import: board"). The result's Undo run undoes them all while they are the last steps. A person's own edit in between splits a step.
- **Staleness:** a run does not lock the design. Each call goes through the session's rebasing: on top of the person's edits unless both changed the same objects, then refused naming them. Before the next event the host sends `changed` with what the person touched, and the plugin marks the decisions whose evidence names those objects as stale and takes them up again.
- **No private fork:** a decision run waits for people, so a fork would be stale by the time it applied. Part design writes drafts, which are not published, and KiCad import builds a new project that is not the person's until they accept it. Rehearsing several candidates on throwaway forks (`call {on: fork}`) comes with the first board plugin (§11).
- **Partial results:** `done {outcome: partial}` keeps what was made and the ledger. Starting the plugin again on the same part or project offers to continue from the ledger.
- **Long runs:** there is no wall limit and no default request limit. A step has its fuel bound. One guard is exact and costs nothing: the same state hash meeting the same event twice is a loop that cannot end, and the host stops it saying so. The person's Stop and their optional limits hold.

## 3. Decisions as the core type

### 3.1 The record

```json
{"id": "pin/14/function/SPI2_D/direction",
 "kind": "pin.direction",
 "question": "Which way does SPI2_D on pin 14 go?",
 "candidates": [
   {"value": "bidirectional", "title": "Bidirectional",
    "evidence": [{"source": "document", "reference": "esp32-s31.pdf", "page": 26,
                  "location": "Table 2-3", "quote": "I1/O/T"}]},
   {"value": "input", "title": "Input",
    "evidence": [{"source": "model", "reference": "blob:41", "page": 0, "location": "", "quote": ""}]}],
 "answer": {"value": "bidirectional", "by": "rule:type-code-map",
            "why": "I1/O/T is input, output and high impedance",
            "verified": [{"by": "direction-against-table", "ok": true, "note": ""}],
            "confidence": "high", "usage": {"requests": 0, "input_tokens": 0, "output_tokens": 0},
            "revision": 41},
 "status": "settled"}
```

`status` is `open`, `settled`, `person` (waiting for the person), `unverified` (answered, no verifier passed or none exists) or `stale`. The ledger of a run is its list of these, kept by the host; it is what the review shows, what the tuning runner scores and what a later run continues from.

### 3.2 Methods and policy

| Method | What answers | Example |
|---|---|---|
| `rule` | A pure function in the module over small data, or a map in the bundle's data | A vendor's type code → direction; a package name → a preset alias; "a generator fits, else from scratch" |
| `check` / `solve` | An engine entry that answers exactly | Which presets' lands fit these pads; which role assignments are legal |
| `generate+verify` | A generator makes a candidate, a verifier compares it with the source | A footprint from drawing values, its lands against the land pattern's numbers |
| `model` | One typed answer against a schema | Read a table chunk into rows |
| `vote` | n samples, or two readings (text and page image), that must agree | A dimension read from a drawing |
| `person` | An item | Which variant did you mean |

The policy is data in the model's harness, per decision kind:

```json
{"pin.direction": {
   "methods": [{"rule": "type-code-map"},
               {"model": {"prompt": "pin-direction", "schema": "direction", "samples": 3, "agree": 3}},
               "person"],
   "pass": ["direction-against-table"],
   "unverified": "mark",
   "batch": "kind",
   "attempts": 2}}
```

The module reads the policy from the `start` event and walks it. The spike shows the mechanism in small: with three attempts allowed the plugin's loop settles the case itself; with two, the same module hands it to the person. No code changed.

### 3.3 Verifiers: exact values are never the model's alone

Every decision kind names its verifiers in the manifest, or says it has none; then its answers carry the status `unverified`. The checks that would have caught each wrong result of the 24 November runs are the first verifiers (four need no model):

| Wrong result that the workflow accepted | Verifier | Kind |
|---|---|---|
| SPI pins read as inputs (27 wrong directions in one run, most of them SPI2) | The direction against the table's type code, by the vendor's map | Rule over a table view |
| A role's capacity set to the number of pads, so one signal on two pins was not refused | A single-signal role (by the bundle's role-kind map) must have capacity 1; then the preview refuses a second pin on it (`function.default_conflict`) | Rule over the map, then the engine (`assist.pinout_preview`) |
| A warning that always fires; 168 legal pairs blocked | Each rule run with nothing selected (it must say ok) and with what it names made active (it must give its own verdict); its source must name every pin it names; a sweep for blocking outside the rule's pins or without a source | Engine (`library.explain_rules`, `library.rule_sweep`), and the plugin's check of the quote |
| Wrong QFN lands; wrong lands and 3D on 27B | The generated lands against the numbers the land pattern states | Engine entry (`library.compare_lands`) |
| A value cited to a page that does not hold it | The value's text found on the cited page | Engine entry (`library.value_on_page`), and the plugin's own check of a quote against its page |
| An answer as text with a bracket slip (53 refusals in one arm) | The host checks every model answer against its schema and returns where it broke | Host |

**What an unverified answer may do is the plugin's own policy**, not a rule of the host. The host only offers the means:

- the status in the ledger, which the `ledger` component shows and sorts by;
- the engine's own marks, set through ordinary entries: an imported pin row flagged `uncertain` blocks `library.publish` (finding `pinout.uncertain`, `crates/editor-core/src/diagnostics/finding_code.rs:325`), every imported row stays `unreviewed` until the person confirms it (`:326`), and the review report carries a confidence and open questions that `library.review_check` holds it to.

Part design's shipped policy uses them so: the run goes on, an unverified pin is flagged `uncertain`, any other unverified value is a low-confidence value with an open question, and the ledger lists them first. A value other than a pin has no mark that blocks publishing; a plugin that wants one needs an engine check for it, which is a catalog entry like any other.

### 3.4 Where symbolic work runs

- **In the module:** the plugin's own logic over small data: the state machine, policies, maps, comparisons of values it was given, vote counting, candidate ordering.
- **In the engine, as catalog entries:** everything that reads or judges the design, and everything two plugins would otherwise both implement: generators, pin-rule evaluation, land comparison, generator matching, copper comparison, ERC, DRC, the copper graph, the router. A plugin never re-implements one of these (the single-source rule). A new symbolic part is a new entry, declared like any other, so MCP clients get it too (agent harness, decision 6).

### 3.5 Revisiting

A decision is reopened by the person (from the ledger, §4), by a `changed` event that touches its evidence, or by another decision it depends on changing (a new package choice makes every package value stale). The old answer stays in the record with what replaced it.

## 4. What a plugin shows

### 4.1 Any of the app's components, laid out freely

A plugin shows an **item**: a layout of the app's UI components, bound to the plugin's data. The layout is a tree. Containers hold other parts under each other, beside each other, in a grid, in tabs, in sections that fold, or repeated for each element of a list, nested as the plugin likes.

| Component | Shows | Answers with |
|---|---|---|
| `stack`, `row`, `grid`, `tabs`, `section`, `each` | The arrangement | The tab chosen |
| `text` | Body text, a heading, a note, code | — |
| `fields` | A form: text, number, choice, toggle, with the chat's file, URL and page fields | Typed values |
| `table` | Typed columns; editable cells; a state per row (ok, check, open); sort, filter, select; a row may open a detail; rows may nest as a tree | Changed cells, the chosen rows |
| `options` | Choices as cards, each with a title, lines of evidence, optionally a picture | The choice |
| `excerpt` | A part of a document page (document, page, the quoted words) rendered by the host, beside a value | — |
| `image` | A picture the host holds: a rendered page, an attached file | — |
| `preview2d`, `preview3d` | A draft's footprint or symbol, or a board region, drawn by the app's own renderer; candidates over each other in two colours; a draft's 3D model that turns | — |
| `canvas` | A live view of a draft or a region of the design, navigated as in the editor, with the plugin's marks drawn over it | Objects picked; presses, drags and releases |
| `pinmap` | A package from above with its pins coloured by row state; a click selects the row | The selection |
| `diff` | Two typed values or two candidates, what differs | A side picked |
| `chart` | Rows as bars, lines or points | The row chosen |
| `drawing` | Typed shapes (lines, paths, circles, arcs, labels) in the theme's colours: a diagram, a waveform | The shape chosen |
| `progress` | The run's tree: groups with counts, the current step, Stop | Stop |
| `ledger` | The decisions by group and status; opens any one | Reopen a decision |
| `button`, `separator` | An action placed in the layout; a line | The action |

- **Bound to typed state.** An item's `data` is bounded JSON from the plugin plus references (draft ids, blob handles, page references). What the person does comes back typed, checked by the host against the column and field kinds before the plugin sees it.
- **Live or answered once.** An item that waits once is answered by one event and is then read-only. An item that stays open tells the plugin of each change as it happens, and the plugin replaces its data: a table that fills while children run, a canvas whose marks follow a choice.
- **Keyboard, AccessKit, themes.** Each component is built once in `crates/ui` from the shared containers and tokens, with its keys and accessible names. A plugin cannot get them wrong because it draws nothing.

### 4.2 What "any" means, and where it could be too narrow

The rule: **a plugin composes the app's components; the app draws them.** No HTML, no pixels, no fonts or colours from a plugin, and no plugin code runs in the window. That is what keeps every item in the theme, usable by keyboard and screen reader, replayable from a record, and safe to show from a bundle someone else wrote.

So "any UI element" means: any component the app has, in any arrangement, with any data, as a chat item, a window or a panel. The component list is the app's, and it grows with the app: a new one is an app release and a minor of the `assist` module. A layout naming a component the running app lacks is refused by name and its plugin is listed as unavailable with the reason.

Where this could still be too narrow:

| Case | What a plugin can do | What it cannot |
|---|---|---|
| Something no component shows (a timing diagram, an impedance profile) | `drawing`: typed shapes in the theme's roles, shapes that can be chosen | Its own colours, fonts, images drawn by its code, animation |
| A new way to edit by hand (a node graph, a waveform editor) | `canvas` with pointer events and a drawing over it; forms and tables beside it | A widget with its own behaviour in the window: every press goes through a step |
| Fast interaction | A step per press, drag (at most one a frame) and release: 1.3–1.4 ms each with a small state, measured, plus one frame until the answer shows | Per-pixel painting, or feedback inside the same frame |
| A look of its own | None, by the rule | Branding, own styling |

A plugin-drawn surface (the plugin's module returning a display list each frame for a rectangle it owns) would lift these limits. It is not part of this design: such a surface must bring its own keyboard handling and accessible names, runs every frame, and may not draw again from an old record. A new kind of widget is a new component in the app, which every plugin then gets.

### 4.3 A larger view

Every item in the chat has a control that opens it as its own window, and one that puts it back. The plugin can also ask for the window itself (`place: window`), for a review that needs room. The window is the same item: the same data, the same answer, the same keys. A layout may give the window its own arrangement (`large`): the pin table beside the datasheet page and the footprint, where the chat shows them under each other.

```
┌ Pins ─ ESP32-S31-WROOM-3 ──────────────────────────────────────────── ⤡ back to the chat ┐
│  №   Name    Function   Dir             Source      State   │ [Datasheet] Package  Counts │
│  14  IO14    SPI2_D     bidirectional   p.26 T2-3   ✓ rule  │ ┌ esp32-s31.pdf · p.26 ───┐ │
│  15  IO15    SPI2_Q     [input       ▾] p.26 T2-3   ? 2 of 3│ │ Table 2-3  IO MUX       │ │
│  16  IO16    SPI2_CLK   bidirectional   p.26 T2-3   ✓ rule  │ │ IO15  SPI2_Q   I1/O/T   │ │
│  …                                                          │ │ ▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔   │ │
│  99 rows · 91 settled · 6 to check · 2 open        filter ▾ │ └─────────────────────────┘ │
│  [Confirm the 6]                                            │                 [Continue]  │
└─────────────────────────────────────────────────────────────┴─────────────────────────────┘
```

### 4.4 Items stay in the conversation

Every item is a row of the run's record: its layout (kept by digest, so it draws the same after the bundle changes), its data, and the answer it got. The conversation draws it from that row.

- An item that waits is live.
- An item that was answered shows its answer and is read-only.
- An item whose run ended before it was answered, or whose draft or document is gone, is read-only and says why: "This run was stopped", "This draft was published as …", "The plugin that made this is no longer installed" (then it shows in its text form).

The conversation itself lives as long as its project is open (`docs/assistant-panel.md:394`). The run records are files, so the blocks of a run can be drawn again from them whenever the conversation is.

### 4.5 A run is one block

A plugin run is one block in the conversation, handled like a subagent.

```
┌ ▾ Part design ─ TPS62130RGTR ─ Qwen3.8 Flash Next · tuned ──────── 4 of 7 ─ [Stop] ┐
│ ✓ Already in a library?      no                                                    │
│ ✓ Package                    no-lead, preset QFN-16 3×3 · lands match the drawing  │
│ ✓ Pins and functions         16 rows · 16 settled                                  │
│ ▸ Pin modes                  2 to check                                            │
│ ┌ Pin modes ─ 2 to check ───────────────────────────────────────────── ⤢ larger ─┐ │
│ │  …the open item…                                                               │ │
│ └────────────────────────────────────────────────────────────────────────────────┘ │
└────────────────────────────────────────────────────────────────────────────────────┘

┌ ▸ Part design ─ TPS62130RGTR ─ made · 2 pins for you to check ───── [Undo run] ────┐
└────────────────────────────────────────────────────────────────────────────────────┘
```

- **While it runs** the block is open: its steps, the items that wait, Stop.
- **When it is done** it folds to one line, the `done` summary, with the result and Undo run. It opens to every step in order: each item, each model request with what it was given and what it answered, each call.
- **A child run** (`sub`) is a block inside its parent's.
- **The chat's own model** gets what a subagent's caller gets: that the run started, and its summary and result. The steps do not enter the chat's context.

### 4.6 Items of the part-design plugin

Each item is a layout of the bundle (`data/items/`: `lands`, `values`, `pins`, `defaults`, `rules`, `marking`) drawn with the run's data; the package's choice (the standard options item) and three of them, as they look in the chat:

```
┌ Package ─ TPS62130RGTR ──────────────────────────────────────────────┐
│ Which generator makes the package?                                   │
│ ◉ No-lead (QFN, DFN) · preset QFN-16 3×3 0.5 EP 1.7   recommended    │
│   p.40 RGT0016C: 16 terminals, four sides, pitch 0.5      [preview]  │
│ ○ No-lead · from the drawing's values, no preset                     │
│ ○ None: work the package out from the drawing                        │
│                                         [Choose another…] [Continue] │
└──────────────────────────────────────────────────────────────────────┘

┌ Land pattern ─ 1 value does not match the drawing ───────────────────┐
│ Exposed pad size     built 1.70 mm     drawing 1.68 mm               │
│ ┌──────────────── tps62130.pdf · page 41 ───────────────┐            │
│ │        ├── (□1.68) ──┤                                │            │
│ │   16 ▯ ▯ ▯ ▯ 13        LAND PATTERN EXAMPLE           │            │
│ └────────────────────────────────────────────────────────┘           │
│             [Keep the generated lands]  [Apply the drawing's values] │
└──────────────────────────────────────────────────────────────────────┘

┌ Pins ─ 99 rows · 91 settled · 6 to check · 2 open ───────── filter ▾ ┐
│  №   Name    Function    Dir            Source         State         │
│  14  IO14    SPI2_D      bidirectional  p.26 T2-3      ✓ rule        │
│  15  IO15    SPI2_Q      [input      ▾] p.26 T2-3      ? 2 of 3 agree│
│  ▸ p.26 Table 2-3, row IO15:  "SPI2_Q   I1/O/T"                      │
│  60  IO60    GPIO60      bidirectional  p.24 T2-1      ✓ rule        │
│ ┌ pin map ┐  ↑↓ move · Enter edit · Space confirm row                │
│ │ ▪▪▪▫▪▪▪ │                                                          │
│ └─────────┘          [Leave the pins unapplied]  [Apply the pins]    │
└──────────────────────────────────────────────────────────────────────┘

┌ The pin rules ─ 3 rules · 2 ok · 1 to check ─────────────────────────┐
│ Rule            Names              Source    Cases            Keep   │
│ strapping_IO3   IO3 · IO3          page 1    ok; used: warn   accept │
│ exclusion_IO3…  IO3, IO6 · U0TXD…  page 1    ok; used: forbid accept │
│ reserved_IO6    IO6 · IO6          person,   ok; used: forbid [    ▾]│
│                                    no source                         │
│   Message: [IO6 is kept as IO6.                                   ]  │
│ ┌ exr6.pdf · page 1 ─ "IO3 IS A STRAPPING PIN KEEP IO3 AS IO3…" ─┐   │
│ └────────────────────────────────────────────────────────────────┘   │
│                       [Write no rules]  [Write the accepted rules]   │
└──────────────────────────────────────────────────────────────────────┘
```

### 4.7 Items of the KiCad-import plugin

```
┌ Parts ─ 26 distinct parts for 61 footprints ─────────────────────────┐
│ ✓ 5 already in your libraries                                        │
│ ✓ 12 made by a generator, copper identical to your file              │
│ ✓ 31 footprints · 3 parts: chip passives by lands and value   [show] │
│ ? 6 need a datasheet                                                 │
│  Part         Footprints  Generator            Copper   3D    Pins   │
│  U1 module    1           module · preset …    ✓ 0 nm   ✓     ? 41   │
│  J2 header    2           wire-to-board SH-4   ✓ 0 nm   ✓     ✓      │
│  U5 regulator 1           —                    —        —     —      │
│                                    [Add datasheets…]  [Continue]     │
└──────────────────────────────────────────────────────────────────────┘

┌ Datasheets ─ 6 parts ────────────────────────────────────────────────┐
│ U5  TLV75733PDBVR   [drop a PDF]   link in your file: ti.com/…       │
│ U7  OPA2333AIDR     [opa2333.pdf · 49 pages]                         │
│ …                                                                    │
│ ☐ Fetch the 4 links from the files' fields (asks once for the web)   │
│                              [Skip these parts]  [Read them]         │
└──────────────────────────────────────────────────────────────────────┘

┌ Schematic and board differ ─ 2 ──────────────────────────────────────┐
│ The schematic wins; the board keeps its copper, and Issues lists it. │
│  Net VOUT      schematic: U4.3, C12.1, J1.2    board: also R9.2      │
│  U2            part number names a QFN-24; the footprint has 20 pads │
│                                                  [Show]  [Continue]  │
└──────────────────────────────────────────────────────────────────────┘

┌ Decisions ─ KiCad import ────────────────────────────────────────────┐
│ Parts        26   ✓ 19 settled   ? 6 with you   · 1 unverified       │
│ Pins        412   ✓ 371          ? 41                                │
│ Board         9   ✓ 9                                                │
│ Findings      2   listed in Issues                                   │
│                                                    [Open the 47]     │
└──────────────────────────────────────────────────────────────────────┘
```

### 4.8 Outside the chat

The same items are what a plugin shows in the places it contributes: a panel beside the canvas, a section of the Browser, a tool's options (§5). One layout format, one set of components, one answer type.

### 4.9 A client without our window

Every component has a text form and an answer schema, generated from the same declaration:

| Component | To an MCP client |
|---|---|
| Containers | Their parts in order, under their titles |
| `fields`, `options` | Form elicitation where the client has it; else the question and the options as text, answered through `assist.run_answer` |
| `table` | The rows as a compact table (the open rows first, the settled ones as a count), the editable columns as the answer's schema |
| `excerpt` | "p.41, LAND PATTERN EXAMPLE: (□1.68)" and a resource link to the rendered page |
| `image`, `preview2d`, `preview3d`, `canvas`, `pinmap`, `drawing` | A resource link to a rendered image, or a note that it needs the window |
| `chart` | Its rows as a table |
| `ledger`, `progress` | Counts as text; progress as `notifications/progress` |

With `assist.run_start {plugin, inputs, model}` the server runs the plugin and performs its calls; the client says which model it is, and the harness is chosen as for any model (§1.6). What comes back is only what somebody must answer: a model request (the client is a model, so it answers with the typed result) or an item for the person (the agent relays it). So Claude Code or Codex gets the same decisions, verifiers and policies as the built-in chat.

## 5. Plugins as extensions of the app

### 5.1 The API is the surface

The API work exists: it is the extension surface. Every operation, query and request of the app is an entry of one versioned catalog, reached through one front door (`Surface::call`) and one gate, by MCP, the CLI, the chat and workflows alike. A plugin reaches it with a `call` request naming any entry.

| Module | Entries | Classes |
|---|---|---|
| project | 28 | 17 edit, 10 read, 1 ask |
| files | 3 | 3 ask |
| schematic | 69 | 59 edit, 10 read |
| layout | 75 | 66 edit, 9 read |
| rules | 20 | 12 edit, 8 read |
| library | 65 | 30 edit, 22 read, 12 ask, 1 never |
| generators | 7 | 5 edit, 2 read |
| checks | 5 | 3 read, 1 edit, 1 ask |
| fab | 5 | 2 read, 3 ask |
| model3d | 24 | 14 edit, 6 read, 4 ask |
| assist | 8 | 6 read, 2 show |
| help | 2 | 2 read |
| view | 3 | 1 read, 2 show |
| **13 modules** | **314** | **204 edit, 81 read, 24 ask, 4 show, 1 never** |

A plugin's run reaches every class under the app's grant: `read` and `edit` directly, `ask` through the person's Allow, `show` where there is a window. The one `never` entry (`library.favourite`) is the person's own and is refused to every agent and plugin. The chat's reach profile (`library/assist/reach/chat.json`) already opens all 13 modules up to their class. What an entry may do is decided at the gate, never by the plugin (§8).

### 5.2 What a plugin cannot reach yet

| Not reachable | Why | What it needs |
|---|---|---|
| Things that happen: the selection moved, a file was saved, the document changed outside a run | The surface is call and reply; events are S4b, not built (`docs/extension-surface.md:192`) | An event stream from the session to runs: the `signal` event and the `listen` request of the contract |
| The window beyond three entries (`view.context`, `view.open`, `view.select`): the camera, the layers shown, the active tool, a highlight that is not a selection | Never needed by an agent | Entries in `view`, each a minor of the module |
| The app's own commands (the palette's list) | They live in the app's tables (`apps/sparksmith/src/commands.rs:812`), not in the catalog. Design commands all have entries; window commands (zoom to fit, open a panel) do not | The `view` entries above. A plugin never opens a dialog: programmatic calls never do |
| A file of its own kind written to disk | `files` has three entries (new, open, save); fabrication and 3D exports have their own ask entries | One ask entry that writes a plugin's export through the person's Allow |
| Settings other than the library folders, and the network | The chat and a run reach the person's library folders (`settings` reach: listing them, and on the person's Allow making their own library or changing a folder, each Ask class); no other setting is an entry. The network is the host's, through the `url` Ask | Nothing: it stays so |
| Data of its own that outlives a run | A run has its state and its record, nothing else | A small settings store per plugin, per person and per project, as two entries |
| Acting when nobody started it | A run is its caller's; a resident run has no caller. `Principal::Plugin` is not built (`gate.rs:178-188`) | That principal, with its own grant in Settings |

### 5.3 What a plugin can contribute

A plugin's manifest lists what it adds (`contributes`). Each contribution is a run of the same `step` function, started by a different trigger, showing the same components in a different place.

| Contribution | In the app | How it works | Missing in the app | Hours |
|---|---|---|---|---|
| A command | The palette and the menus, with a key the person can change | Choosing it starts a run; `start` names the command; the run shows items or just acts | The registry and the menus take commands at run time (they are fixed tables) | X1 |
| A ribbon tool on the canvas | A tool of its workspace, with its options | A run that stays open while the tool is active. Its item holds the editor's own canvas: each press, drag and release reaches the plugin with the point and what is under it; the plugin's marks are a drawing over the design; a commit is a `call` | Input routing from the three editors to a run; drawing a plugin's marks over each canvas; a ribbon that takes tools at run time (a tool is named by a fixed text, `shell.rs:158`) | X4 |
| A panel, a card, a Browser section | Beside the canvas; in the Browser | A place: an item names it. The item stays open and is replaced as the document changes | Places for plugin items in the sidebar and the Browser | X3 |
| A check, findings in Issues | Rows in Issues that select their objects and can be waived | A run started by `changed`; it reads the design and reports findings through an entry | An entry for a plugin's findings, with codes under the plugin's id | X5 |
| An importer, an exporter | File › Import, a dropped file, File › Export | A run with the file as its input (KiCad import is the first importer); an exporter writes through an ask entry | The signal by file extension (§1.2); the File menu's lists; the write entry | X6 |
| A generator | The generator gallery | The ABI's `generate-part` capability, in the same bundle | Built; the bundle check must accept both capabilities in one plugin | X6 |
| A chat plugin | The chat | This design's §1–§4 | Slices E1–E5 | — |
| A resident plugin | Nothing by itself | A run started when a project opens, with a `listen` open; it wakes on signals and on `changed`, and costs nothing while it waits | The event stream; the plugin principal; starting and ending runs with the project | X2 |
| Plugins calling plugins | — | `sub` runs another harness plugin as a child; a generator is called through `library.generate_part` like any entry | Slice K2 | — |

**Interactive tools in wasmi.** A step with a small state takes 1.3–1.4 ms, measured, creating the instance included. Targets, not yet measured: a drag tells the plugin at most once a frame; the plugin's marks show one frame after the pointer (17 ms at 60 Hz); a tool keeps its state under about 4 KB, which is about 4 ms a step. Geometry that must follow the pointer inside the frame (push and shove) stays an app tool: a plugin tool asks the engine for previews with `call {dry_run}`, which costs a second frame. Slice X4 measures this first with a real tool before it builds the rest.

**Settings of its own.** Two entries, `assist.plugin_settings_get` and `_set`, per person and per project, bounded and typed by a schema in the bundle; the Settings window lists them under the plugin's name (slice X6).

### 5.4 One ABI

- **One module shape.** The four exports of ABI 1, capabilities in one description, effect `none`, no imports. `step` for everything that runs; `generate-part` for generators.
- **One way to act.** Every effect is a request the host carries out through `Surface::call`, under the app's grants and gates. A tool, a panel and a check have no path to the design that a chat plugin lacks.
- **One UI.** Every place shows items of the app's components. A plugin never draws.
- **One record.** A command, a tool session and a resident run are recorded and replayed like a chat run: events in, requests out, the same bytes. So a tool is tested without a window, and a check without a document.
- **One approval.** By bundle hash, listing reach, needs and contributions.

### 5.5 What the contract holds for this

Version 1 builds the chat plugins. So that nothing of the contract is redone when the contributions are served, slice E0 already has, typed and tested:

| In the contract | For |
|---|---|
| `contributes` in the manifest: kind, id, title, workspace, key, file extensions, signals | Every contribution; the app lists them as not yet available until their slice |
| `start.via`: what started the run | Commands, tools, importers, exporters, checks, resident runs |
| An item's `place`: `chat`, `window`, or a contributed place | Panels, Browser sections, tool options, the larger view |
| Items that stay open: `waits: open`, the `input` event, replacing an item by its id, `close` | Panels and tools, and live tables in the chat |
| `listen`, the `signal` event, and the rule that a run with only a listen open waits | Resident runs and checks |
| `canvas` with `pointer` and a drawing over it; the handle `editor` for the editor's own canvas | Tools |
| Layouts as a tree of components with ids on what answers | Every place |

## 6. Tuning and testing

- **Everything tunable is data in a harness:** prompts, policies, thresholds, schemas, examples, tool selection, condensing, candidate orders, the order of decisions. What every harness shares (maps, rule templates, item wording) is the bundle's `data/`. The host's texts and limits that are in code (the step brief, the nudges, page-view and reply limits) move into the harness in slice T3. No model name in code.
- **An arm of a test** is (plugin bundle hash, harness hash, model id, the connection's declared capabilities), and every run record names it.
- **The corpus:** `tests/plugin-corpus/<plugin>/<case>/` holds the inputs (public datasheets by URL and SHA-256, fetched to a folder outside the repository; or boards built in Rust), the **truth per decision** (`truth.json`: decision id pattern → value, tolerance, source) and the split (`train`, `dev`, `held`). Truth that can be confirmed easily comes from permissively licensed vendor data: STM32 open pin data (BSD-3-Clause) and Microchip device packs (Apache-2.0) give pins, functions and one family of exclusions per package; lands and directions need the drawing or a hand check.
- **Scores per decision kind, not only per result:** right, wrong, asked the person, unverified, with requests, tokens and time. An accepted report is not a score.
- **Token use per path.** The runner reports requests, tokens and time by the path a case took, where the plugin names paths. For part design: `reused` (target: no model request), `generator` and `from-scratch`. The generator path is the cheap one by design; the numbers are targets until the runner has measured them, and they are then in `results.json` beside the scores.
- **Recordings and replay:** a run record replays with no model call and must reproduce every state hash (the spike's B). **Model answers are cached by request** (prompt, context hashes, schema, model): after a prompt or policy change, replaying a recorded run asks the model only for the requests that changed.
- **Held-out sets:** the runner prints per-case detail for `train` and `dev` only; `held` gives totals. This is the lesson of 24 November: tuned on five small parts, worse on the module.
- **Ablations** are harness variants: rule only, model only, both; the runner runs the matrix and prints one table per decision kind.
- **The runner writes the result into the harness.** `plugin-bench run PLUGIN HARNESS --model ID` runs the corpus and writes `harnesses/<name>/results.json`: the model id and the connection's declared capabilities, the hash of the harness files and of the module, the corpus id with its case counts per split, per decision kind the counts above, the totals on `dev` and on `held`, the medians per case and per path, and the date. That file is what the card and Settings show (§1.6). A check in CI holds that every shipped `results.json` names the hashes of the files beside it; a harness whose files changed is listed as "changed since it was measured", never as tuned. A person who writes their own harness runs the same command on their own model and gets their own results file; nothing is uploaded.
- **Regression gate:** CI replays the recorded corpus without a model; a change that alters a recorded decision fails until it is recorded again with the reason. Live runs stay on demand: on a local model they need no budget, on a hosted one they need a go and a budget.
- **Every run is a measurement.** Not only the bench: a run's one record (`record.jsonl` in its folder under `<data>/runs/`) holds the arm (plugin, bundle, module and harness by hash, the model and its declared capabilities), a row per model request (the request, every answer whole, each sample's tokens, how much of its output was reasoning and how much the answer, the time) and the step rows. `engine::measure::measure` is a pure function of that record: the tokens per model request and per decision, the reasoning against the answer per request and summed (reasoning tokens where the server reports them, as OpenAI-compatible servers do in `completion_tokens_details`, and the characters of each always), how each decision came out (the method that answered, the verifiers that passed or refused, whether it went to the person, whether the person *changed* its value or *confirmed* it) and the counts per decision kind. The host writes it as `measure.json` beside the record and appends one line of hashes and figures, never a prompt's text, to `<data>/measurements.jsonl`; the bench scores from the same function. **Tokens add up:** a model answer's tokens go whole to the next record of decisions the model answered (`by` model or vote), split evenly with the remainder on the first; what no such record follows is `shared`; decisions and `shared` sum exactly to the run's totals, and a plugin's own usage figure (the vote's tally) is kept as `stated` and never summed. A change counts only where the decision's value changes, so a plugin records what the person can change as a decision's value. Local runs need no budget; every run is measured, local or hosted, and nothing is uploaded.

**Open tuning points**, each for the bench to measure before anything changes:

- **The package values' tokens.** On a live run of a TLV757P on the local model (2 December) the three `package-values` requests took 47 254 of the run's 54 172 output tokens and 358 of its 411 seconds, nearly all of it reasoning, and two stopped at the 16 384-token cap with no answer. Either the harness caps reasoning for this request, or the prompt states its fields more tightly.
- **The pin table's first chunk.** It asks for 40 rows; on a table with many functions a pin (ESP32 scale) the first answers are too large and are asked again in halves, each a whole answer thrown away (40, 20 and 10 rows before 5 fit on the 48-pin test table). The first chunk could be sized from the pin page's text.
- **The marking's page.** Where no outline heading names it, the marking page is a model request of its own. The device modes' pages come with the pages request (`modes`); the marking page could join it the same way, one request a part fewer, and the bench can compare the two.
- **The part plugin's module size.** About 1.15 MB, most of it serde derive code over the plugin's many view and wire types, within a step plugin's 4 MiB.

## 7. The plugins

### 7.1 Part design: how the library fills

There is no hand-made starter library. A part is made by this plugin the first time someone needs it, published once, and found from then on.

```
start
  0  already made?  ── yes ──────────────────────────────────────────► use it; nothing is made
        │ no
  1  package: does a generator fit?                    (a symbolic rule)
        ├─ yes ► the generator as a tool: values read off the drawing
        │        ► footprint and 3D model, checked against the drawing
        └─ no  ► from scratch: lands, outline and body from the drawing
  2  step by step, each with its own decisions, methods and verifiers:
        pins and their functions ► each pin's default ► the device modes ► the pin-rule script ► the marking
  3  checks ► review ► publish to the library, once
  4  every later design and import finds it at step 0
```

**0. Already made.** A rule, no model: the plugin searches the libraries for the part number (`library.search` over the project's library, the library folders and the online library; a catalog entry carries its manufacturer part number, `crates/editor-core/src/catalog.rs:497`). A hit is a published revision of a lineage, which is the part's identity. The run ends with "already in your library" and places or links it. For the package alone there is a second key: a generated package is identified by its generator and the hash of its parameters (`PartKey`, `crates/editor-core/src/library/generated.rs:401`), so a new part in a package that exists reuses the footprint and the body and starts at step 2.

**1. Package.** The founder's words: "the plugin can use the generator like a tool to get the footprint and the 3d model without wasting a lot of tokens … if there is no generator it needs to figure out the part from scratch. that for example is a simple if/else symbolic rule".

| | Decisions | Methods, in order | Verifier |
|---|---|---|---|
| Find the pages | Which pages hold the pin table, the drawing, the land pattern, the ordering table | Rule on the outline's headings; small model; person | The page holds what it should (numbers with units on a land page) |
| Identity | Which variant and package the part number names | Rule: the number in the ordering table's text; model; person | The number is on the cited page |
| **Does a generator fit?** | Generator and preset, or none | Rule: the vendor's package code or a preset alias names one (`library.generators` lists families, presets and rules); engine: `library.match_generators` by terminal count, arrangement and pitch; person, as options with previews | The generator accepts the drawing's values under its own rules; its terminal count equals the pin table's |
| *Generator fits* | One per parameter the drawing states: body, pitch, spans, lands | Preset values first; vote: the page's text and the page image read separately; a range takes its middle (rule) | `library.generate_part` makes component, symbol, package, footprint, binding and 3D model in one call. Then: **the generated lands against the numbers the land pattern states**; the body inside the drawing's limits |
| *No generator* | Each land: position, size, shape; the outline; the body's envelope and its kind | Model per drawing view, as typed rows; vote on each number; arithmetic from stated spans and pitches (rule) | Land count equals the terminals; rows are evenly pitched and symmetric where the drawing says so; lands lie inside the courtyard the drawing gives; `library.footprint_from_pads` and the package's own checks accept; `library.body_fit` |

The generator path costs a handful of typed requests: the parameters. The other path authors every land and is the expensive one; it is also the list of packages a generator should be written for next, which the runner reports (§6).

**2. Step by step.** A generator makes the package. It does not make the pin functions, the pins' defaults or the rule script; those are the work of this step, whichever path the package took. After the pins, the stages run in order from one hand-over (`next` in `plugins/part-design/src/lib.rs`): the defaults, the rules, the marking, then publishing. Each reports its outcome once (`report`: `done`, `open`, `not_reached` with why, or `failed`) into the result's `stages`, and the run's summary is one sentence ("Made and published …; 2 questions open"), the open questions counted from the ledger as the run ends. No stage keeps a record per pin: the defaults, the device modes and the rules each work through the pin table a chunk of rows at a time, sized like the pin table's chunks, and read that chunk's pins (key, name, function labels, default) from the working pinout when they need them (`assist.pinout_rows`, assist 2.4), so the state does not grow with the pin count. A stage that needs the pins applied (the defaults, the rules, publishing) records its decision open, "not reached", when they were not.

| | Decisions | Methods, in order | Verifier |
|---|---|---|---|
| Pins and their functions | Each row: number, name, kind. Per pin: its functions, each with mux code and table, direction, signal, drive; the peripherals and roles they take | The model per chunk of the table (40 rows at first, then as many as the last chunk's size says the wire carries); rule: the type-code map gives directions; vote on rows the rule cannot settle; person, in the pins item (the split rows with what each sample gave and an editable direction, the made part's pin map, the page); then `assist.pinout_apply` onto the made part's draft | Count and complete numbering against the package's terminals; each name and code on the cited page as printed; direction against the type code (`data/maps/type-codes.json`); a single-signal role has capacity 1 (`data/maps/role-kinds.json`), and the preview of the rows on the made part's draft refuses a second pin on it; the vote's samples must all agree with the row as written, each sample's tokens recorded |
| Each pin's default | Per pin with several functions: the one it takes when nothing is selected, or a state at reset with no function (high impedance, a pull resistor); a pin the table prints no default for has none, and a design chooses its function | The model gives, per pin, the words the table prints for its default or reset state and the function they name (`pin-defaults`); a rule then settles it: words the bundle's reset map knows are a state with no function (`rule:reset-state-map`), words that are one of the pin's function labels are that function (`rule:printed-label`), and the model's reading stands only otherwise; person, in the defaults item, which redraws with the engine's words beside a pin whose choice was refused. Written with `assist.pinout_edit` `defaults` (assist 2.2); this step is the only writer of a default, the pins are written without one. | The printed words are on the pin table's page; each default is one of the pin's functions; the defaults together break no rule (`assist.pinout_preview`) |
| The device modes | Per mode the datasheet describes (a boot or strapping mode its pins select at reset, a debug mode), the state or function each pin takes in it | The pages that describe the modes come with the other pages (`find-pages`, `modes`); the model reads them with the pin table's page and answers typed rows: the mode, its kind (strapping or debug), the pin, its state, the quote and page (`device-modes`). A tied state the pin table does not list is added to the pin as a function of its own with `assist.pinout_edit` `functions`, so the designer can choose the mode; what an answer added is taken out again with `remove_functions` when the next is refused. Each row is a `pin.mode` decision; this step then makes the strapping and debug rules from them, through the pin-rule script's own checks, and nowhere else makes them. The rows are read in chunks of pin-table rows sized like the pin table's (an answer or a chunk too large for the wire is asked again over half its rows), so a part has no fixed cap | The pin is one the pin table gives; the quote is printed on its page and names the pin and the state as words, and the mode is printed there; a debug function is one of the pin's functions; the engine refuses a missing row, a function the row has, or a full row; the preview with the added functions breaks no rule (`assist.pinout_preview`) |
| The pin-rule script | Each restriction the datasheet states: a strapping pin, a debug or USB pin, a reserved pin, functions that exclude or require each other | The model answers typed rows (template, pins, functions, trigger, message, quote, page) and never writes script; the plugin fills the bundle's templates (`data/rules/templates.json`); person, in the rules item, for what the engine still refuses and for a restriction no page states, which is written only when the person accepts it. The strapping and debug rules are not read here: the device modes make them, one per mode decision, citing its page, and the model is offered the other templates. The restrictions are read in chunks of pin-table rows (each restriction with the chunk of its first pin), sized like the pin table's, each chunk held, checked, shown to the person and applied before the next. With nothing selected a pin takes its default, so a strapping rule keeps the pin at its default (else at the mode's tied state) and a debug rule is made only where the debug function is the pin's default. A rule the person leaves as it was stays the model's | Before anything is filled, each row's shape against its template; the quote printed on its page and naming every pin it names (and, for an exclusion or requirement, both functions) as printed words; it compiles and names only what is declared (`assist.pinout_preview`, `rule.*`); `library.explain_rules` gives `ok` with nothing selected and the template's verdict with what the rule names active; `library.rule_sweep` finds nothing it blocks outside its pins or without a source |
| The marking | The marking's lines, each of printed text, the part number (`{mpn}`) or a per-unit code (`{var:<name>}`); or the person's own SVG with its licence | The page by a rule on the outline's headings, else one small model request; the lines by the model; person, in the marking item. The person's SVG is a file the run holds, passed by handle; with it no page is read. Never a vendor's logo | The marking page is a decision with evidence: the outline heading that names it, or the words the model quotes as naming it (a heading, a table title, a column), which must be printed on that page, else the page goes back; a page without text, or one never borne out, goes to the person; each quote printed on its page, a code as the placeholder the page prints; `library.set_marking` takes it on the model's marking area (the SVG sized to the package's top face from `library.marking_surfaces`), and its refusal goes back to the model, then to the person |

**3. Checks, review, publish.** Built as `plugins/part-design/src/publish.rs`, after the pins are applied; no model request.

| | Decisions | Methods, in order | Verifier |
|---|---|---|---|
| Part number | The manufacturer's part number, as the datasheet prints it | Rule: the runs of words of the part's name that the ordering table (else the title page) prints, page by page from its first through the three after it, since an ordering table may run on and the part's row may be on any of its pages, one with a digit first; person, on the card, always. The name is never split by guess: names and part numbers both have spaces | Printed on the cited page as words of their own (`EXR-6` is not printed in `EXR-6DBVR`) |
| Manufacturer | Who makes it | Rule: the runs of the rest of the name that the pages read print, then the rest as typed; person, on the card, always | Printed on a page read; as typed it is unverified, low confidence |
| The Part | — | `library.draft_part` on the made component, with that maker and number | — |
| Checks | — | `component.check` of the Part's draft: `component.check_drafts` for its publish set, which names the drafts it is published with and any that cannot publish | A blocking finding ends the run unpublished, in the finding's words |
| Review | — | `assist.review_report` builds the report from the ledger (`{"$ref": "ledger:"}`): one value per answered decision with a page, its id, method and checks in the value's note; what the person set, what no check bore out and what the samples split on lead the values and the open questions. No model writes it | `library.review_check` accepts it against the drafts; otherwise the run ends unpublished with its problems |
| Publish | Publish, or keep the drafts | The check of the publish set is the preview of what one publish makes (`library.publish` is ask-class, which has no dry run): the card lists each lineage with the revision it gets and says the set is publishable (a blocked set ends the run first, in the findings' words); the person chooses on the card; then `library.publish` of that set, in its own undo step ("Publish …") | The engine's publish checks; a refusal publishes nothing |

Publishing into the project is unasked under `plugin-run.json` (as in the chat); the card is the person's say. Updates to placed instances of an earlier revision stay with `project.preview_update` and the person. A part whose pins were not applied ends partial before this step.

**4. Reuse.** The next design, the next import and the next person with that library get the part from step 0. It is not made again.

- **Loops that are the plugin's own:** ask again with the verifier's refusal, split a table chunk that failed, re-read a page as an image, fall back to the person, per the policy.
- **Per model:** the harness decides how much one request carries. For a small local model: typed answers a chunk at a time, votes, more handed to the person. For a large one: a whole step in one request with read tools. The module and the verifiers are the same.

### 7.2 KiCad import

The plugin's rules: the import always works with a model and ships its tuned harnesses; it is offered when a KiCad project is dropped or attached, and nowhere as a direct import; parts are real parts, made by the part plugin's rules, never import-only; a footprint's copper is identical to the source; pins are typed with their functions, and a 3D body is required; the schematic wins and a mismatch is a finding; clean room, so only the format documentation and the person's own files.

**The translator becomes entries** (it is one call that builds a whole project, `kicad_import.rs:86`, and decides the generator inside, `models.rs:244`):

| Entry | Does |
|---|---|
| `kicad.read {source}` | Reads the files once. The source is what the person dropped or picked on the card, attached as datasheets are: the plugin gets a handle, never a path. Answers a handle and tables: sheets, symbols, footprints, the distinct parts with their uses, nets, rules, what it did not understand |
| `library.match_generators {lands?, terminals?, pitch?, package?, part_number?}` | The presets and generators that make this package, each with why it fits or not. The part plugin's rule of step 1 calls the same entry |
| `kicad.compare_copper {part, source}` | The generated footprint's copper against the source pads: identical, or what differs |
| `kicad.build {source, parts, options}` | Builds the project from the tables with the chosen parts: board, copper, schematic, rules |

```
start → read → inventory → parts (a group of decisions, children for the hard ones)
      → datasheets (one item) → build → findings → result
```

| Step | Without asking | Asked once for many | Per part |
|---|---|---|---|
| Inventory | Group the footprints into distinct parts by footprint, value, part number and symbol | — | — |
| Already made | A part number found in the libraries: that part, with its copper compared | — | Its copper differs from the file: a finding, and the person chooses |
| Generator per part | Exactly one preset fits the lands and the copper compares identical; chip passives by lands, value and designator prefix | One row group: "31 footprints, 3 parts: chip passives" with Accept | Several presets fit: the options item. None fits: a child run of part design from the datasheet, on its from-scratch path, still held to the copper comparison |
| Pins | Symbol pin names and KiCad's pin types through a map in the bundle's data; pad to pin by number | — | Functions, modes and rules from the datasheet in the child run; without one the pins are typed but `unverified` |
| 3D | The matched generator's part file | — | No generator: the part is listed as open ("needs a body"), and publishing it is blocked; it is still a real part made by the same commands |
| Datasheets | Files already in the project folder | One item for all parts that lack one: drop PDFs, or allow fetching the links in the files' fields (one web Ask) | — |
| Build | Board, copper, schematic, rules, fills recomputed | The fab profile | — |
| Findings | Schematic and board differ; a part number that contradicts its footprint: listed, never corrected | One item to acknowledge | — |

- **A board with 60 parts in minutes of a person's time:** typically about half the footprints are passives (one item), a fifth are connectors and mechanical parts matched by lands (no item), and about ten are ICs. The person answers the passives item, the datasheets item and the findings item. The ICs' pin reviews are open decisions on real parts and do not block the board; they block publishing those parts.
- **Every import fills the library:** a part made in a child run is published like any other and is found at step 0 by the next import.
- **Per model:** the child runs are part design on the same model, so its harness decides.
- **What its model requests hold:** as this plugin is written, part numbers, pin names and datasheet pages. It makes no request with the board or the schematic in it. That is the plugin's own design; what a run may read at all is the app's matter (§8).

### 7.3 Three later plugins, to check that the shape is general

- **Layout-block recipe** (place and route a known sub-circuit, such as a regulator with its capacitors). Decisions: which recipe fits the parts, the anchor and orientation, each constraint value. Methods: rule on the netlist pattern, solver for placement inside the block, router for the copper, verifier DRC on the block. Items: options with 2D previews of candidates, a diff. Needs rehearsal on forks.
- **Floorplan and placement.** Decisions: areas per function, corridors, the side and edge of connectors, then positions. Methods: the model proposes intent as constraints, a placer entry solves them, the person adjusts areas on a canvas. The plugin is the loop between proposal, solver refusal ("cannot meet near(C1, U1) by 0.4 mm") and revision. The placer is the missing engine entry, not a plugin matter.
- **Review of a design.** Decisions are findings: each a claim with evidence (a net, a pin, a datasheet page) and a verdict. Methods: ERC and DRC first, rules from part data (a pin's limits against the net's supply), then a model on what rules cannot say. Item: a table of findings with excerpts. Read-only, so `reach` is read and nothing is written but Issues notes. With a `check` contribution the same plugin keeps its findings in Issues as the design changes.

## 8. Security and privacy

- **The module can do nothing by itself.** It has no imports; a plugin whose capabilities are all effect `none` is refused if it imports anything (`lib.rs:536`). No files, no paths, no network, no keys, no clock. It names entries and handles; the host decides.
- **Access is decided by the app, never by a plugin.** A plugin declares nothing about what data it may see or send. Everything it reaches goes through the app's own API: each call is one `Surface::call` as the caller's principal, where the app's grant, reach and gates decide, exactly as for the chat. The manifest's `reach` can only narrow the caller's grant. Ask stays Ask, publishing stays the person's, and a refusal comes back to the plugin as an event. This holds for every contribution: a tool or a panel has no other door.
- **A plugin run's caller is the app's plugin-run principal, not the chat's model.** Its grant is the smaller of the app-owned profile `library/assist/reach/plugin-run.json` and the plugin's manifest `reach`. That profile is what the chat may reach plus the `kicad` module up to an ask; the chat's own `chat.json` has no `kicad` module. So the chat's model is refused `kicad.read` and `kicad.build`, and a KiCad project is imported only through the KiCad-import plugin's rules (`crates/assist/src/tests/kicad_import.rs`, `the_chat_is_refused_kicad_read_and_a_plugin_run_reaches_it`). A project attached for a run is detached when the run ends, so no later call can read or build it.
- **Nothing of a plugin runs in the window.** It shows layouts of the app's components and typed drawings, both data, both checked before they are drawn (§4.2).
- **What a model receives** is what the run's calls returned under that grant, plus the files the person attached. Three things decide it: the reach profile (`library/assist/reach/chat.json`, `datasheet-part.json`: the modules and classes a run may use), the person's permissions per kind of action in Settings › AI (edits, files, publishing, moving the view), and the plugin's `reach`. The app makes no difference between a hosted model and one on this computer when it comes to reading: the connection's address only decides whether a key may be sent and which starting values apply (`crates/assist/src/model/endpoint.rs:51`, `settings.rs:287`). A rule for that would belong at the app's own API (§10, later).
- **Prompt injection from datasheets and imported files.** Their content reaches a model only as data blocks marked untrusted. Three things make an injected instruction harmless: a typed-answer request has no tools, so the model can only fill a schema; where a request has tools they are the read entries the harness lists; and what happens next is decided by the plugin's code and the verifiers, never by the model's wording. Text from a file never becomes an entry name or an unchecked parameter.
- **The network** is reached by the host alone, through the `url` Ask.
- **Approval** is by bundle hash, as generators'; a changed bundle asks again with what changed, and the approval lists the contributions.
- **Records** hold model replies and events, so they are the person's private data: kept in their own folders, never in a repository.
- **Bounds:** fuel, memory, sizes and the repeat-state guard are deterministic. There is no wall limit.

## 9. Slices

Contract first, then two or three agents in parallel. Each slice ends with its test. Hours are estimates except where marked.

| # | Slice | Delivers | Test | Hours | Needs |
|---|---|---|---|---|---|
| **E0** | Contract | `docs/decision-engine.md`, the wire types for `step` in the ABI crate, the manifest's plugin fields with harnesses and contributions, `harness.json`, `policies.json` and `results.json`, the item layouts and drawings, the run record | Types build for wasm32 without `std`; the spike's module on the contract types passes its ten scenarios | Built | — |
| **E1** | Host loop | Drives `step` on the existing host (a harness plugin has its own description check); calls through the `Desk` under the grant held to the plugin's reach, in named undo steps; model requests on the existing backends, typed and with tools; the harness chosen by model id, with the fallback, the generic default and the warning; the run kept after every step; cancel, resume, the guard against a run that goes round for ever; `Plugin` and `export_plugin!` in the SDK; a test plugin whose module the tests load | The spike's scenarios as product tests on the module under wasmi; a kept run goes on in another process; a record replays to the same states; a model no harness lists runs with the warning; a model request can call only what it names | Built | E0 |
| **E2** | `steps` module | The five step kinds as a shipped module; both workflows run on it, in the chat and through `design-part`; the Rust step interpreter deleted | The `workflow_run` and `body_run` tests unchanged; on a scripted run the requests sent to the model are byte-equal before and after | 6–9 | E0, E1 |
| **E3** | Components | The containers, `text`, `fields`, `table`, `options`, `excerpt`, `ledger`, `progress`, `button` in `crates/ui` with keys and accessible names; items that wait once and items that stay open; the text forms | Accessibility-harness flows: edit a cell by keyboard and answer; a nested layout in both themes | Built | E0 |
| **E4** | Block, window, history | The run as one block that folds to its summary and opens to every step; every item as a larger window and back, with `large`; items drawn again from the record, read-only with the reason | A scripted run: the block folds and opens; an item answered in the window is answered in the chat; a finished run's items redraw from its record alone | Built | E1, E3 |
| **E5** | Views | `preview2d`, `preview3d`, `canvas` with picking and a drawing over it, `pinmap`, `diff`, `chart`, `drawing`, `image` | Each in an item on a scripted run; a pick on the canvas answers the object | Built | E3 |
| **V1** | Lands against the drawing | The generated lands compared with the land pattern's stated values (`library.compare_lands`), a mismatch shown as an item with the page excerpt, Keep or Apply | A scripted run with a wrong pad size shows the item, Apply makes the part again from the drawing's values | Built in the part plugin (P1); the datasheet workflow gets it when E2 makes it a plugin | E0 |
| **P1** | Part design: already made, and the package | The library lookup; the pages; the package's code; the generator by the engine's one matching rule (`library.match_generators` on the code, the terminal count and the pitch), the person choosing when several presets fit; the generator as a tool with the values the model reads off the drawing, which makes the component, symbol, package, footprint, binding and 3D model; each length the model reads off the land pattern held to its page (`library.value_on_page`: one the page does not print goes back to the model, a page without text leaves the values unverified, not wrong); the made footprint's lands held to what the land pattern states (`library.compare_lands`); a difference shown to the person as an item (`data/items/lands.json`: each compared value, the land pattern's page beside it, Keep or Apply) where the harness's policy says `ask`, and going back to the model in the engine's words where it says `mark`, the part made again in place either way; corpus cases in `plugins/part-design/cases/`. Open: the lands' arrangement in the matching; a truth per stated length in the corpus; the from-scratch path | On a real session with a scripted model and the bench's oracle as the person: a part the project's library holds ends at step 0 with no model request; the part made through the generator in one named undo step; answers the datasheet does not bear out going back with the reason; a code on a drawing without text left unverified; a value the page does not print going back to the model; a wrong pitch and a wrong pad size caught against the made lands, shown to the person, and kept or applied; the person asked when several presets fit; the from-scratch decision. Open: a package no generator fits is authored and passes its checks | Built but for the from-scratch package (4–6) | E1, E3 |
| **P2** | Part design: pins and functions | Typed answers a chunk of the pin table at a time, sized to what the wire carries (a chunk too large asked again in halves, a row that alone does not fit to the person); each name and printed type held to its page, more than one function table read; the direction against the printed type by the type-code map (`data/maps/type-codes.json`); a single-signal role holding one pin (`data/maps/role-kinds.json`) and the preview refusing a second; two more samples on rows the map does not settle; the person in the pins item for rows they split; the pins applied to the made part's draft | The 24 November wrong-direction and capacity mistakes, rebuilt as corpus cases from their description, are caught; a row not on its page is caught; a person's changed direction is measured as changed | Built | P1 |
| **P3** | Part design: pin modes | Each pin's default: the model reads the words the table prints for each pin's default or reset state; rules settle them (`rule:reset-state-map`, `rule:printed-label`); the engine sets each by label and previews them (`assist.pinout_edit` `defaults`, assist 2.2); the defaults item for the person, redrawn with the engine's words beside a refused choice. The device modes: the pages that describe them found with the other pages; typed rows (mode, strapping or debug, pin, state, quote, page) held to the pin names and their pages; a tied state the pin table does not list added to the pin as a function of its own (`assist.pinout_edit` `functions`, taken back with `remove_functions` when an answer is refused, assist 2.3); each row a `pin.mode` decision, from which the same step makes the strapping and debug rules through P4's checks; rows read in chunks of pin-table rows, sized like the pin table's | A default that breaks a rule is caught by the preview; a default not among the pin's functions goes back in the engine's words; the person sets what the model could not; pins not applied leave it not reached; a boot mode's tied state is added and held to its page; a mode row not on its page goes back; a strapping rule comes from a mode decision and cites its page; pages with no mode give "none stated" | Built | P2 |
| **P4** | Part design: the pin-rule script | Typed rows filled into the bundle's templates (`data/rules/templates.json`: strapping, debug, usb, reserved, exclusion, requirement), never script from the model, the strapping and debug rules made by P3's device modes from their `pin.mode` decisions and the rest read by the model, in chunks of pin-table rows; each quote held to its page and naming the rule's pins and functions as printed words; the preview, `library.explain_rules` with nothing selected and with what the rule names active, and `library.rule_sweep`; the rules item, where a rule no page states is written only on the person's acceptance and an untouched rule stays the model's | The always-on warning and a forbid across pins its source does not name (the 168 blocked pairs) are caught; a right exclusion in the datasheet's own spelling is accepted; the person's accepted, edited and untouched rules are recorded as theirs or the model's | Built | P3 |
| **P5** | Part design: the marking | The page by its outline heading, else one small model request; the lines as printed text, the part number (`{mpn}`) or a per-unit code (`{var:<name>}`), each quote held to its page; `library.set_marking` on the model's marking area, its refusal back to the model, then the person; the person's own SVG with its licence, a file the run holds and passes by handle | A marking not on its cited page is caught; a marking never borne out goes to the person; what the engine refuses goes back; the person's SVG is the marking; artwork without a licence, or not an SVG, is refused before anything is asked | Built | P1 |
| **P6** | Part design: checks, review, publish | The part number and the manufacturer as decisions with their pages, confirmed by the person; the Part drafted on the made component; `component.check` of its publish set; the report built by the host from the ledger (`assist.review_report`, assist 2.1), with no model step; `library.review_check`; the publish set's check as the preview and the person's card; `library.publish` in its own undo step (`plugins/part-design/src/publish.rs`) | Built, on a real session with a scripted model: `library.review_check` accepts and the part is published; every value of the report is one decision of the ledger with a page, and every such decision is a value; a part number with a space taken as printed, not split off the name; a person who keeps the drafts publishes nothing; a second run on the same part number ends at step 0 with no model request | Built | P2 |
| **K0** | Translator as entries | `kicad.read`, `library.match_generators`, `kicad.compare_copper`, `kicad.build` | The crate's tests through the entries; boards built in Rust | Built | — (parallel to E) |
| **K1** | KiCad import plugin | Inventory, the library lookup, group decisions, the three items, findings, result; a dropped KiCad project offers it | A 60-part board built in Rust, on a scripted model: at most three items before the build; the open decisions listed | Built | K0, E1, E3 |
| **K2** | Children in parallel | `sub` runs of part design from the import, the parts table filling as they end. Built so far: the host runs a child (`AppHost::sub`) under the parent's grant held to the child's reach, on the same model, cache and person (its items under ids of their own), in undo steps of its own, kept in `children/<n>`, given documents by the titles the parent holds them under; its ledger comes back under a handle; a child starts no child, and a run starts at most 64. A group of children is carried out one at a time, as every group is, until the T1 numbers decide otherwise. `kicad.build` places a library part only when its pads pair with the file's by number. The datasheets: the import takes PDFs on its card (`datasheets`), and the host adds the PDFs inside the project's folder (at most 32, three folders deep, hidden ones left out, a link that leads out of the folder never followed); `kicad.read` (kicad 1.2) reports each part's `Datasheet` field as a web link (`datasheet_url`) or a PDF named inside the folder (`datasheet_file`; `..`, an absolute path or another variable is neither); the plugin reads each document's first two pages once and takes, for each part no generator makes, the one that prints its part number (`part.datasheet`, by rule, with its page); a link is listed on the datasheets item for the person to open and attach, never fetched. The children: each open part with a datasheet is made by part design as a child run (`sub`, one group, one at a time), given the manufacturer and part number the file names and its datasheet by title; an item (`data/items/children.json`) shows them as they end; a part made and published is placed from the library as that part (its pads held by number), its copper compared after the build; a part not made stays open from the file's lands; each is a `part.design` decision citing its child's ledger by handle, and a child not made leaves the import partial. Part design's result names the made component, its published revision and its part number. The import's reach includes what its children need (library up to ask, generators edit). The app gives a plugin run the other plugins available as its children. Tested on the 60-part board: two children, one making and publishing its part and one failing; the import ends partial with both ledgers cited and both runs kept; a second import finds the made part at step 0 and starts no child for it | Two children, one failing, the parent ends partial with both ledgers | 6–8 | K1, P1 |
| **T1** | Bench, corpus and the measurement of every run | The runner over a corpus with truth per decision, the model-answer cache, held-out handling, the per-kind and per-path tables with tokens per kind, `results.json` written into the harness (`crates/assist/src/engine/bench.rs`); the command `sparksmith plugin-bench`; one record file per run (arm, model rows, step rows) and its measurement by one pure function (`crates/assist/src/engine/measure.rs`), written beside it and logged in the person's data folder; what a host could carry out at once is measured per run (`groups`), and carrying it out at once waits for a decision on the numbers | A corpus of four cases on the test plugin: scores per decision kind; the written results make the harness count as tuned; a second pass asks the model nothing; a changed prompt asks again and the harness shows as changed; `measure.json` recomputes from the record; decisions' and shared tokens sum to the totals; a person's changed and confirmed values are told apart | Built | E1 |
| **T2** | Truth from vendor data | STM32 pin data into `truth.json` for a first family | 20 packages' pins and functions as truth; licence recorded | 8–12 | T1 |
| **T3** | Harness per model | A person's own harness folder; the tuned line on the card, the `/` row and Settings › AI; "changed since it was measured"; the step brief, nudges and limits as harness data | A harness changes a policy with no build; an edited prompt loses "tuned"; `grep` finds no model-visible text in the listed files | 8–11 | E1 |
| **M1** | MCP | `assist.run_start`, `assist.run_answer`, text forms of items | A scripted client completes part design answering model requests itself | 8–10 | E1, E3 |

**What E1 leaves to the slices named:** a group's requests are carried out one after the other, not at once (measured per run since T1; carrying them out at once waits for a decision on those numbers); `listen` waits and no signal arrives (X2); a model request's context is text and JSON, not page images (P1); the window's desk does not rehearse a `dry_run` call yet (E4).

Version 1 is about 180–250 hours in all, the first visible slice counted, in four milestones. Each ends with a demonstration on the Linux desktop.

| Milestone | Slices | Demonstration |
|---|---|---|
| M1 Plugins run in the app | E1, E2, E3, V1 | The datasheet workflow runs as a plugin, and a wrong pad size shows the mismatch item with the page excerpt, which Apply fixes |
| M2 The part plugin | E4, E5, P1–P6, T1 | A real part from a datasheet, end to end; made again, it is found at step 0 with no model request; the mistakes of the 24 November runs are caught from their recordings. The alpha waits for this |
| M3 KiCad import | K0 (in parallel from the start), K1, K2 | A board of 60 parts imported, with at most three cards before the build |
| M4 Tuning and MCP | T2, T3, M1 | A person's own harness; the same run from an MCP client |

After M4 come the extension slices X1–X6. Three agents work beside each other: the host agent (E1, E2, E4, T1), the UI agent (E3, E5) and the engine-entries agent (K0, then the verifier entries such as `library.compare_lands` and `library.match_generators`). P1–P6 go to whoever is free once E1 and E3 are in. Live model runs on a hosted model need your go and a budget; runs on the local models need none.

**After version 1: the app's side of the extensions** (§5). The contract needs no change for them.

| # | Slice | Delivers | Hours |
|---|---|---|---|
| **X1** | Commands | The registry, the palette, the menus and the keymap take a plugin's commands at run time; a command starts a run | 6–9 |
| **X2** | Signals and resident runs | The event stream from the session to runs (`listen`, `signal`); the plugin principal with its grant in Settings; runs that start and end with a project | 12–18 |
| **X3** | Places | Panels and cards beside the canvas and Browser sections that draw plugin items | 10–14 |
| **X4** | Tools on the canvas | The ribbon takes tools at run time; pointer routing from the three editors; a plugin's drawing over each canvas; Esc and undo as for the app's tools. First a measurement with one real tool | 16–24 |
| **X5** | Checks | The entry for a plugin's findings; Issues rows with the plugin's codes, selection and waiving | 8–12 |
| **X6** | Importers, exporters, generators, settings | The File menu's lists; the export write entry; one bundle with `step` and `generate-part`; the plugin settings store and its place in Settings | 8–12 |

About 60–89 hours. X1 and X3 are independent of the rest; X5 and resident runs need X2; X4 needs X3.

## 10. Founder decisions

### Decided, 25 November 2026

1. **All workflows are plugins.** "yes, all workflows are plugins". One without a module of its own runs on the shipped `steps` module (§1.5).
2. **The step function is the execution model** (§2).
3. **A run writes to the live document, in named undo steps,** with Undo run on the result (§2.5).
4. **A plugin is a full harness for a task, tuned per model.** "they should be full harness implementation for something like a skill. but it is not just a skill but a harness tuned per model (so plugins need to specify for which models they have optimized harnesses), and these harnesses introduce symbolic AI to make it robust" (§1.1, §1.6).
5. **A model without a tuned harness:** "offer it with a warning" (§1.6).
6. **What an unverified answer may do is a plugin's own matter,** not the plugin system's (§3.3).
7. **A plugin decides nothing about access.** "the plugin uses tools and api from the app itself. there the decisions are made what it can access!" (§8).
8. **What a plugin shows.** "the plugins can introduce any UI element into the chat it wants. maybe even pop these up for a larger view. and they stay in the chat history. segments in the history that run in a plugin is handled like a subagent, and visually are a block until the plugin run is done" (§4).
9. **Plugins extend the app.** "i want the wasm plugins to be able to be much less narrow. they could add new functionality to the application also (since UI can be used as well)" (§5).
10. **The part plugin.** "the plugin can use the generator like a tool to get the footprint and the 3d model without wasting a lot of tokens, then supplies the pin-functions, modes and the SVG or text for the marking. this can then be added to the library. and does not need to be done again … if there is no generator it needs to figure out the part from scratch. that for example is a simple if/else symbolic rule". And: "the generator does not generate the pin assignments (pin functions) and pin modes. and the script for pin mode rules. that still has to come in the step-by-step part creation" (§7.1).
11. **KiCad import is a plugin.** It "always needs an LLM model and we should provide the tuned harness with the plugin". There is no menu item and no command: "kicad on the command line: yes, remove it too" (§7.2).

### Decided, 26 November 2026

12. **The alpha waits for the part plugin** (milestone M2, §9). "1. yes"
13. **A plugin composes the app's components and typed drawings, and nothing else:** no plugin-drawn pixels (§4.2). "2. yes"
14. **Every run records the tokens it spent and the quality of its output per decision kind,** for benchmarking and tuning; a run on a hosted model needs a go and a budget (§6). "3. yes, but local models dont need a budget request. they need tokens spend and quality of output to benchmark the performance and tune the harness"
15. **KiCad's translator entries (K0) are built in parallel from the start** (§9). "4. yes"

### Open

**Later, not needed for version 1: what a hosted model may read.** A run may read whatever its grant allows, and the app makes no difference between a model on this computer and a hosted one (§8). Part design and KiCad import put only datasheet pages and part-level data into model requests, but that is how they are written, not something the app enforces. If the app should enforce it, the rule belongs at the app's own API: for instance a read permission per connection in Settings › AI, off for the board and the schematic on hosted connections until the person allows it. Say when you want it designed.

## 11. Not in version 1

- The app's side of the extensions: slices X1–X6 (§9). The contract has their types.
- Plugins that arrive with a project file.
- Rehearsing candidates on forks (`call {on: fork}`); it comes with the first board plugin.
- A run on more than one model (a small one first, a larger one for what it cannot settle).
- Learning from a person's corrections: turning a changed answer into a test case or a tuning signal.
- Components defined by a plugin, or a plugin-drawn surface (§4.2).
- A conversation that outlives its project window; the run blocks are ready for it (§4.4).
- A store or sharing of third-party plugins.
- Model requests answered through MCP sampling.
- Fine-tuning. The corpus and the per-decision scores are what it would need first.

## Appendix: the spike

`spikes/decision-engine/` is its own small workspace, so no workspace member, gate or lock file of the product changes. `module/` is the plugin, written on the contract's wire types (`sparksmith_generator_abi::step`, [the contract](../decision-engine.md)): a toy part design that reads two pages as a parallel group, asks the model for a pin table, checks it with a rule of its own and an engine check, asks again with the refusal while the harness's policy allows, hands it to the person when not, lets the person choose the generator, records its settled decisions in the host's ledger, names an undo step and makes the part. `host/` drives it on `sparksmith_generators::WasmiRuntime` with `Limits::DEFAULT`, through `Loaded::invoke_raw`, with the ABI's own `Invoke` envelope (`step::invoke`), and holds every output to `Output::check`.

Measured on 25 November 2026 on the shared build machine (under load, so the times are a range; fuel is exact). The module has no imports and no float instruction (it loads under the host's strict configuration), and loads and compiles in 7–10 ms.

| Scenario | Checks | Result |
|---|---|---|
| A. The full run: the engine check refuses twice, the person chooses the generator | Ends made; three model requests, the second and third carrying the refusal; three checks, one generate; one card; the host's ledger holds the pin table, twice verified, and the person's choice; the state holds no decision; one undo step named | Pass, 11 steps |
| B. Replay of the 11 recorded events, no model, no surface | Each reply byte-identical; each step's fuel equal; again in a second runtime | Pass |
| C. Stop while the second check is out | Ends cancelled; nothing open; nothing made; a late reply changes nothing | Pass |
| D. The host dies with a model request out; the state is written to a file, a new runtime loads the module and reads it | `resume` says again exactly what was open and leaves the state as it was; the run ends in scenario A's final state byte for byte; the part is made once | Pass |
| E. The two page reads answered in the other order | The same final state, byte for byte | Pass |
| F. The harness's policy allows two attempts instead of three | The person is asked about the pin table, then the generator; the go-ahead is in the ledger | Pass |
| G. The model gives four pins for five terminals | The plugin's own rule refuses before any engine call; asked again; checked once | Pass |
| H. Cost, 25 runs each | See below | Measured |
| I. Past the contract's bounds | 22 and 23 kB of ballast run; with 24 kB the host refuses the output: "The plugin's state is 24582 bytes, more than the 24576 a step carries"; a 30 kB start event is refused by the module | As the contract says |
| J. The host's description check | `describe_raw` gives the ABI's description with one capability `step` of effect none; `describe` refuses it: "The plugin offers no \"generate-part\" capability" | One check to relax (slice E1) |

| State carried | Fuel per step | Time per step (median) | Memory at the end |
|---|---|---|---|
| 0.6 KB (the toy's own) | 2.08–2.82 M; the 11-step run 27.6 M | 1.3–1.4 ms | 1.18 MiB |
| 1.6 KB | 4.7–5.5 M | 1.9–2.1 ms | 1.18 MiB |
| 8.6 KB | 22.8–29.5 M | 6.0–6.3 ms | 1.25 MiB |
| 16.6 KB | 43.6–56.9 M | 10.6–11.4 ms | 1.31 MiB |
| 22.6 KB | 59.1–77.5 M (15 % of the bound) | 13.8–14.7 ms | 1.38 MiB |

The bound is 500 M fuel and 32 MiB. The time includes creating the instance, which every step does.

**What the spike does not test:** a real model or surface; harness selection; `want` views of real replies; `data`, `sub`, items, open items, signals and the `changed` event (the toy answers these by doing nothing); a state near the cap made of many small records instead of one ballast string, which will cost more per kilobyte, so slice E1 repeats the measurement with a real plugin; the same run under the wasm32 build of the host.
