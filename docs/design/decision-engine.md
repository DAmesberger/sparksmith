# Decision engine: plugins in the AI flow

**Status:** design, revised after the founder's decisions of 25 November 2026 (§9). Built so far: the contract (slice E0, [decision engine](../decision-engine.md): the wire types, the manifest's plugin fields, the harness files, the item layouts) and the spike in `spikes/decision-engine/` (not product). Nothing runs a plugin yet. Estimates are agent hours. Line numbers are this branch (`decision-engine`, from `integ-11` 798a2831). Related: [agent harness](agent-harness.md), [extension ABI](extension-abi-design.md), [assistant panel](../assistant-panel.md), [workflow format](../workflow-format.md), [datasheet assistant](../datasheet-assistant.md), [generator plugins](../generator-plugins.md).

Founder (25 November, verbatim): "we need the decision engine now. it should be invoked like skills are, but with neurosymbolic options. so basically we have plugins that can plug into the AI flow, and get triggered like skills are. but they can have custom logic, loops, etc, etc. (basically custom harnesses). one of them should be part design, one of them should be kicad import, etc, etc." Earlier: "a decision engine that drives some neurosymbolic path (modular, in WASM) for that part. so that we can tune and test that path! (the wasm plugin should aso be able to have custom items in the chat when decisions are required, etc)". 24 November: "precisely tune any model until it performs best, then run it on a vast array of parts that we can easily confirm … none of that prompt-tuning, harness-tuning and symbolic AI stuff can be hardcoded."

## One page

**What it is.** A plugin is a full harness for one skill-like task (designing a part from a datasheet, importing a KiCad project), tuned per model, with symbolic checks that make it robust. It is a folder with three things. A manifest says when to offer it, as a workflow's does today, and which models it is tuned for. A WebAssembly module holds its logic: the loops, the retries, the rules, the order of work. And for each tuned model there is a harness of data: prompts, decision policies, schemas, examples, tool selection, condensing.

**How it runs.** The module is one pure function, `step(state, event) → (state, requests)`. It never calls anything. It asks the host for things: a command, a model request, a card in the chat, a decision for the person, another plugin. The host carries them out through the app's own tools and API, under the app's grants and gates, records them, and calls `step` again with the result. A plugin decides nothing about access.

**Every run needs a model.** A plugin names the models it has a measured harness for. The card says whether the person's model is one of them. On another model the proposal (§1.6, the one open decision) is: offered with a plain warning, on the harness the plugin names as its fallback; a plugin that names none does not run on that model.

**The core type is a decision.** A decision has a question, candidates with evidence, the methods allowed to answer it in order (a rule, an engine check or solver, a generator plus a verifier, the model with a schema, several model samples that must agree, the person), and a recorded answer: who answered, why, what verified it, what it cost. The order and what lets an answer pass are a policy file in the model's harness, not code. An exact value is never the model's alone: it passes a verifier, or it is marked unverified, and what an unverified answer may do is each plugin's own policy.

**What the spike proved** (the plugin module ran on the existing wasmi host, unchanged, at its default limits; fake model, fake surface, scripted person):

| Claim | Result |
|---|---|
| A loop with a verifier that refuses twice, then a person's decision | Passes. Three model requests, three checks, one card, the part made once, in 11 steps |
| Replay from the recorded events alone, no model, no surface | Every step's reply is byte-identical and takes the same fuel, also in a second runtime |
| Stop in the middle | Ends cancelled, nothing open, nothing made; a reply that arrives late changes nothing |
| Resume in a new runtime from the saved state alone | The run ends in the same final state, byte for byte, and makes the part once |
| A parallel group answered in the other order | The same final state, byte for byte |
| Policy as data (two attempts allowed instead of three) | The same module hands the case to the person. No code changed |
| Cost of one step | 1.3–1.4 ms and 2.1–2.8 M fuel with a state under 1 KB (the bound is 500 M). 14–15 ms and 59–77 M fuel with a 22.6 KB state, near the contract's 24 KiB cap. Module 288 KB; memory 1.2–1.4 MiB of 32 |
| Where it breaks | A state past 24 KiB is refused by the host's check of the output and an event past 24 KiB by the module, each in plain words. And the host's description check refuses a plugin without `generate-part`: one check to relax |

**What the step function costs** (§2.4): the module is a hand-written state machine (the toy flow is 466 lines of logic); the state is decoded and encoded on every step, so it must stay small: it holds what is open, and content and settled decisions stay with the host under handles; the plugin sees no streamed text and no clock; heavy computing does not belong in a step. None of these stops the two plugins below.

**Decided** (§9): all workflows are plugins, and one without a module of its own runs on a shipped module that interprets its step list; the step function is the execution model; a run writes to the live document in named undo steps; KiCad import is a plugin and always works with a model.

**The two plugins.** Part design (§6.1): about twenty kinds of decision, from finding the pages to the exclusion rules, each with a method and a verifier, and the review report built from the decisions instead of written by the model. KiCad import (§6.2): the translator becomes engine entries, the plugin decides per distinct part which generator makes it with the copper compared against the source, asks once for groups (all passives on one card), and ends with a real project.

**First visible slice, 20–26 agent hours, about 13–17 hours on the clock with two agents after the contract** (§8, slice V1): in the datasheet workflow, the land pattern the generator made is compared with the values the drawing states, and a mismatch shows a card with the page excerpt beside the value. It is the check that would have caught the wrong QFN lands of my 24 November runs.

**Open for you** (§9): A. what happens on a model a plugin is not tuned for; B. whether the `sparksmith import-kicad` command goes with the menu item. C, for later and not needed for version 1: whether the app should limit what a hosted model may read.

**Whole plan:** contract 6–8 h, then engine and items 26–37 h, part design 28–41 h, KiCad import 30–42 h, tuning tools 26–37 h, MCP 8–10 h: about 125–175 agent hours in 16 slices, of which two or three run in parallel (§8).

---

## 0. What is built today

| Piece | State | Where |
|---|---|---|
| One plugin ABI: four exports, three optional imports, one description with capabilities and effects | Built for effect `none` only. `read` and `edit` are not served | `crates/generators/src/lib.rs:84-89` (`Limits::for_effect` answers `None` for both); imports checked at `:223-239` |
| A fresh instance per invoke, fuel 500 M, memory 32 MiB, no floats, no clock | Built | `lib.rs:68-76`, `:146-161`, `:460` |
| Request at most 64 KiB, response 1 MiB | Built, set for generators | `crates/generator-abi/src/v1.rs:104-108`; the SDK's `alloc` refuses more, `crates/generator-sdk/src/entry.rs:33` |
| The description check requires a `generate-part` capability | Built; a plugin with only `step` is refused by `describe()` | `crates/generators/src/validate.rs:714` |
| A plugin as a caller (`Principal::Plugin`), calls answered on a fork (S9a, S9b) | **Not built.** Four principals exist: person, operator, local agent, remote agent | `crates/automation/src/gate.rs:178-188` |
| Approval by bundle hash, with what changed | Built as a store with a CLI (`sparksmith plugin approve`); nothing reads it before a bundle runs yet | `crates/io/src/plugin_approvals.rs:81`, `:130`, `:206`; `apps/sparksmith-cli/src/plugin.rs` |
| Cancel of a call, workers off the window's thread | Built | `crates/generators/src/cancel.rs`, `worker.rs`, `deferred.rs` |
| Workflows as data: id, summary, intents, `offer_when`, needs, reach, inputs, steps | Built. Two ship: datasheet → component, datasheet → 3D body | `crates/automation/src/workflow/mod.rs:87`; `library/assist/workflows/` |
| Offer by the model (`assist.offer`), by a signal, `/`, palette; the card | Built. Signals: attachment type, workspace, Issues row | `workflow/offer.rs:13`, `mod.rs:127`; `apps/sparksmith/src/workflow_cards.rs:99` |
| The step runner: five step kinds in order, `check` sends a step back, no loops | Built, in Rust | `crates/assist/src/workflow/runner.rs:383` (the loop), `:460` (send back), `:923` (model step) |
| The model loop of one step: a free conversation with the six verbs until `assist.step_result` | Built | `crates/assist/src/run.rs:599` |
| Ten chat controls, a closed set; the ask card; the run block | Built | `workflow/control.rs:17`, `:201`; `workflow/ask.rs:30`; `crates/ui/src/chat_cards.rs` |
| One run is one turn and one undo step | Built | `runner.rs:502`, `crates/editor-core/src/lib.rs:3025` |
| Engine fork that shares unchanged sections | Built; used inside entries (dry runs, rebasing, staging a generated part), not offered to a caller | `crates/editor-core/src/lib.rs:1914`; `crates/automation/src/session/rebase.rs:179` |
| Recording and replay of model replies, naming the workflow's digest | Built | `crates/assist/src/model/record.rs` |
| Run and harness profiles as data: a run profile lists the exact model ids it is for; a connection may name its harness | Built | `crates/assist/src/profile.rs:360`, `harness.rs`, `settings.rs:227`; `library/assist/profiles/`, `harness/` |
| Model-visible texts and limits still in code: the step brief, the nudges, 24 page views a run, 120 000 characters a reply | In code | `runner.rs:851`, `crates/assist/src/run.rs:31-40`, `crates/assist/src/documents.rs:50`; the full list is in `review/local-models-report.md`, "For the tuning system (a)" |
| KiCad translator: board, schematic, rules into a **new project in one call** | Built | `crates/automation/src/kicad_import.rs:86`; `crates/kicad/src/import.rs:149` |
| Which generator makes a footprint: matching in Rust, with a placeholder part when none fits | Built | `crates/automation/src/kicad_models/presets.rs` (1 746 lines); the seam is `Provider::part`, `crates/kicad/src/models.rs:244`; placeholders `crates/kicad/src/report.rs:777` |
| File › Import KiCad project…, drop of a `.kicad_pro`, CLI `import-kicad` | Built; the menu item was never approved | `apps/sparksmith/src/commands.rs:1373`; `apps/sparksmith/src/open_documents.rs:12`; `apps/sparksmith-cli/src/main.rs:441` |
| Agent bench: scripted and recorded board tasks with an independent verifier | Built; no datasheet task, live arm Anthropic only | `tools/agent-bench/` |

What the measurements of 23–24 November add (`review/local-models-report.md`): the workflow's own check accepted parts with wrong pin directions and wrong lands; a tuning that took Flash Next from 0 of 15 to 14 of 15 on small parts made the ESP32 module worse; a refused step was rewritten whole; and every tuning lived in one profile text. Those four are what this design answers.

## 1. What a plugin is, and how it is triggered

### 1.1 The bundle

```
library/assist/workflows/part-design/
  workflow.json      the manifest: what it is, when to offer it, what it may reach, its harnesses
  part-design.wasm   the module: the logic, shared by every harness; one capability, `step`, effect none
  method.md          the text an external agent gets (the MCP prompt), as today
  harnesses/
    qwen-flash/      one folder per tuned harness
      harness.json   the models it is for; tool selection, reply size, condensing, nudges
      policies.json  per decision kind: the methods in order, what lets an answer pass
      prompts/*.md   one per decision kind
      schemas/*.json the answers' shapes
      examples/*.json
      results.json   what the evaluation runner measured for this harness (§5)
    opus/ …
  data/              what every harness shares: maps (a vendor's type codes → directions),
                     rule templates, the chat items' layouts
```

The manifest is today's `workflow.json` with three additions; the file, its folder and its format number stay as they are (the contract is [decision engine](../decision-engine.md)). Everything else (`id`, `version`, `title`, `summary`, `intents`, `offer_when`, `needs`, `reach`, `inputs`) keeps its meaning and its load check.

| Field | Meaning |
|---|---|
| `module` | `{file, sha256}`: the module that runs it. Absent: the shipped `steps` module runs the manifest's `steps` list (§1.5) |
| `decisions` | The kinds of decision it makes: id, title, value type, whether a verifier exists. The evaluation runner and the policies are checked against this list |
| `harnesses` | The tuned harnesses by folder name, and `fallback`: the one a model without a harness of its own runs on, or none (§1.6) |

A `harness.json` is today's run profile and harness profile in one, per plugin: `models` (the exact model ids it is for), `title`, the read entries a model request may use, and the reply, condensing, nudge and repeat settings that `library/assist/harness/*.json` holds today. The module is the same for every harness; a harness changes what the model is told, in which pieces, and in which order the methods are tried.

This is the plugin of the extension ABI ("a plugin is a bundle", §2.6 there): the same four exports, the same description, the same approval by hash. A generator is a plugin that offers `generate-part`. A harness plugin offers `step`. Both are effect `none`.

### 1.2 Triggered like a skill

A skill is found by a one-line description and loaded only when it fits. A plugin works the same way, in three levels:

1. **The index line** is always in the chat's context: id, summary, intents, about 60 tokens a plugin, held under 1 KB by today's test. Past that size the model calls `query assist.workflows {text}`.
2. **The card** appears when it fits: the start inputs, filled from the conversation, with Accept and continue or Just chat.
3. **The body** (method, prompts, policies, examples) is read only inside the run, by the module, one decision at a time. The chat's own context never holds it.

| Who triggers | How | State |
|---|---|---|
| The model | `show assist.offer {workflow, inputs, why}` | Built |
| The person | `/` in the composer, the palette, a start-page button | Built, generated from manifests |
| A structured signal | `offer_when`: a dropped file's type, the workspace, an Issues row. Never text matching. A KiCad project needs one addition: a signal names a media type today and the app maps file names to media types in code (`workflow_cards.rs:1930`); a signal by file extension, and by a folder holding such a file, makes that data | Built for three kinds; the extension signal is new |
| An MCP client | `prompts/list` gives the method as today. New: `assist.run_start` and `assist.run_answer` run the plugin on the server and hand the client only what a model or a person must answer (§4.4) | Prompt built; run entries new |
| Another plugin | A `sub` request (§2.2). The child's reach is the smaller of its own and the parent's | New |

- **Small models** need no choosing at all for signals, `/` and the palette. Inside a run the model only ever sees one decision's context, which is what keeps a 32 k window workable.
- **Several match:** one card with the matches as a choice, in the order the signals rank them (`offer_when` entries may carry a `rank`; a more specific signal wins). A person's bundle with a shipped id takes its place, as run profiles do. No ranking logic in code.
- **Permissions:** unchanged. The run's grant is the smaller of the caller's grant and the plugin's `reach`. The module has no rights: each call it asks for is one `Surface::call` as the caller's principal, in the run's turn, through the same gate and the same Ask cards.

### 1.3 Where bundles live, and approval

| Place | Path | Runs when |
|---|---|---|
| Shipped | `library/assist/workflows/<id>/` | Always: it came with the program |
| The person's | `<config>/assist/workflows/<id>/` | A bundle with its own module asks once, by bundle hash, showing id, reach and needs. A changed bundle asks again and says what changed (`plugin_approvals::changes`). A bundle without a module is checked on load, as a workflow is today |
| A project's | Not in version 1 (§10): a plugin that arrives with someone else's project is the case that needs the most care |

**A person's own harness** for a shipped plugin is data only and needs no approval: `<config>/assist/workflows/<id>/harnesses/<name>/` adds a harness or takes the place of the shipped one of that name (§1.6).

### 1.4 Skills

`skills/*/SKILL.md` stay what they are: instructions for a coding agent in this repository. The one product skill (`sparksmith-datasheet-part`) already points at the workflow's `method.md`. So there is no second product concept beside plugins: a plugin's `method.md` is its skill text, served as its MCP prompt.

### 1.5 One concept: workflows become plugins

Today's step list is a small fixed language interpreted in Rust. Three options:

| Option | Consequence |
|---|---|
| Keep the Rust runner beside the engine | Two runners, two recording formats, two places a card comes from |
| Delete step lists; every workflow is a module | A person can no longer write a workflow as data |
| **The step list is run by one shipped module, `steps`** | One host loop. A manifest without `module` gets `steps`. The two shipped workflows run on it first, unchanged for the person, then part design gets its own module |

I recommend the third. `steps` is slice E2 (6–9 h, estimated), and its test is today's `workflow_run` tests running unchanged.

### 1.6 Tuned per model

A plugin's harness is tuned for particular models, and the plugin says for which.

- **Selection.** The run's model is the connection the person chose in Settings › AI, one model per run. The host takes the harness whose `models` lists that model's exact id, a person's own harness first, as run profiles are chosen today (`profile.rs:360`). A person can also name a harness for a connection (the field exists: `settings.rs:227`), which is how a quantised copy under another id gets the harness of its base model. Nothing is guessed from a model's name.
- **Every run needs a model.** Without a connection the card says so and links to Settings › AI.
- **What the person sees.** The card: "Tuned for your model (Qwen3.8 Flash Next): 14 of 15 parts right, measured 24 November", or "Not tuned for your model". The `/` menu row and Settings › AI › Workflows list each plugin's tuned models with the measured result and its date. `assist.workflows` answers the same for the model and for MCP clients.
- **"Tuned" is a measurement, not a claim.** A harness counts as tuned for a model only when its `results.json` was produced by the evaluation runner for that model id and for these exact harness files (their hash is in the results). Change a prompt and the harness shows "changed since it was measured" until it is run again (§5).
- **A model without a harness** (proposal, decision A in §9). Three ways: refuse; run on a fallback harness the plugin ships, with a warning; run on whatever harness without saying anything. My measurements say the third is wrong: Flash Next on a harness not made for it finished 0 of 15 small parts, on its own 14 of 15. They also say refusing is harsher than needed: the harness tuned for Flash Next took the 27B model from 0 of 3 to 9 of 15, and the symbolic checks hold on any model. So: **the plugin names one harness as its fallback, normally the one tuned for its weakest model (the smallest steps, the most checks, the most handed to the person). On a model without its own harness the card says "Not tuned for your model; it will run on the harness made for …, and results may be worse", and the run's result card repeats it. A plugin that names no fallback is not run on such a model and the card says for which models it is tuned.**

## 2. The execution model

### 2.1 The hypothesis

```
        ┌──────────── host (Rust, sparksmith-assist) ────────────┐
event → │ load state → step(state, event) in wasmi → save state  │
        │ record (event, state, requests)                        │
        │ for each request: call │ model │ item │ decide │ sub    │ → events
        └─────────────────────────────────────────────────────────┘
```

A plugin is `step(state, event) → (state, requests)`. It imports nothing. Each call is a fresh instance with a fuel bound; the same state and event give the same bytes on every machine. That is exactly an invoke of effect `none`, which is the only effect the host serves today, so the engine does not wait for the unbuilt fork-backed `call` (S9a, S9b).

### 2.2 Events and requests

| Event | Carries |
|---|---|
| `start` | The inputs, the selected harness (its policies and the names of its prompts and schemas), what the host has (a window, the model's declared capabilities) |
| `reply` | The answer to a `call`: ok or the one error, a handle to the full reply, and the view the request asked for |
| `model` | The answer to a `model` request: the typed answer (already checked against its schema), or the refusal with where it broke; usage |
| `answer` | The person's answer to an item or a decision: typed values, the action taken |
| `changed` | The document moved under the run: revision, what the person touched |
| `child` | A sub-plugin ended: its result and its ledger |
| `cancel`, `resume` | Stop; the host restarted and asks what is open |

| Request | The host does |
|---|---|
| `call {entry, params, want}` | One `Surface::call` as the caller's principal in the run's turn. `want` names the parts of the reply the plugin needs (JSON pointers, row ranges); the rest stays behind a handle |
| `model {prompt, context, schema, tools?, samples?}` | One request to the run's model. `prompt` names a file of the harness, `context` is handles. Without `tools` it is one typed answer. With `tools` (a list of read entries) the host runs today's loop (`run.rs:599`) until the answer fits the schema. `samples: n` runs it n times and returns all answers |
| `item {kind, data, binds}` | Draws a chat item (§4). No answer unless it has actions |
| `decide {decision, question, candidates, recommended}` | A decision for the person, drawn as an item; the answer is an `answer` event |
| `sub {plugin, inputs}` | Runs another plugin as a child with its own state; one `child` event at its end |
| `record {decisions}` | Appends settled decisions to the run's ledger, which the host keeps (§2.3, §3.1) |
| `checkpoint {label}` | Closes the current undo step and opens the next, under this label |
| `done {outcome, result}` | Ends the run: `made`, `partial`, `cancelled` or `failed`, with the result card's content |

Several requests from one step are a **parallel group**: the host runs them at once where they are independent (reads, model requests, children) and delivers the replies one at a time in the order they arrive. The recording fixes that order.

### 2.3 What lives where

- **The state holds what is open, not content and not history.** It holds the phase, the open requests, the few values later logic needs, and handles. Datasheet text, page images, pinout documents, file tables and model replies stay in the host's run store under handles. A model request names handles; the host assembles the prompt. When the module must compute on content (compare a pin table's type codes with a map), it asks for the rows it needs through `want`.
- **Settled decisions go to the host's ledger** with a `record` request and come back as a view when a later step needs them. The ESP32 module has 271 pin functions; at about 350 bytes a decision that ledger is near 95 KB, more than a state can carry.
- **Why:** the spike measured that a step costs 1.3–1.4 ms and 2.1–2.8 M fuel with a state under 1 KB, and that each further kilobyte of state adds about 0.6 ms and 2.6 M fuel, because the state is decoded, checked and encoded on every step. So the contract caps the state and the event at 24 KiB each, which keeps both inside the host's 64 KiB request as built (the spike's first version measured 31–40 ms and 140 M fuel a step at 57 KB). At the cap a step takes about 15 ms and 15 % of the fuel bound. No limit of the host changes in version 1.
- **The run record** is the list of (event, state hash, requests) plus the blobs. The state is saved after every step. Resume is: load the state, send `resume`, and the module says again what is open; the spike did this in a new runtime and ended in the same state byte for byte.
- **A run is pinned to its bundle hash.** A state names its format version; a module refuses a format it does not read (the spike's module does). An updated bundle starts new runs; a run in flight finishes on the bundle it started with, which the run store keeps.

### 2.4 Where the hypothesis loses

| # | Loss | How much | Answer |
|---|---|---|---|
| 1 | Authoring. Logic that reads as a loop in a blocking style is a hand-written state machine here | The spike's six-phase flow is 466 lines of logic, 271 of them the step function, beside about 100 lines of its own types | An SDK: phases as an enum, `ask`/`refused`/`end` helpers as in the spike, `Resume` generated from the open list |
| 2 | The whole state is decoded and encoded each step | About 2.6 M fuel and 0.6 ms per kilobyte of state per step (measured): 1.3–1.4 ms at 0.6 KB, 14–15 ms at 22.6 KB | The rule above, and the contract's 24 KiB cap |
| 3 | No streamed text reaches the plugin | It sees a model's finished answer only | The host streams to the chat itself; a plugin does not need the pieces |
| 4 | No clock, no randomness | By design | Waiting limits are the host's settings; sampling is `samples: n` |
| 5 | Heavy computing in a step | 500 M fuel was 0.11–0.14 s of this machine's time in the spike | Solvers and enumerations over the design are engine entries (§3.4). A long pure computation splits over steps |
| 6 | Many tiny round trips | Each call from a window run crosses to the window's thread between frames | Requests go out in groups; a loop over 99 pins is one group, not 99 steps in a row |
| 7 | A run in flight cannot move to a new module version | Its state format may differ | Pinned to its bundle hash; the result of a finished run does not depend on the module |

### 2.5 Alternatives

| | Step function | Blocking host calls in the module | Data steps with expressions (Rhai) | MCP servers as plugins |
|---|---|---|---|---|
| How logic reads | State machine | Straight code | A step list with conditions | Any language |
| Needs from the host | Nothing new: effect `none` | The `call` import answered (S9a, not built), and calls that wait hours for a person or a model. wasmi 2.0.2 can pause a call (`call_resumable`), but the paused run is a live interpreter stack in memory | A script interpreter in the AI loop (Rhai is in the engine for pin rules only) | Process management, a socket |
| Resume after a restart | Load the state | wasmi offers no way to save the stack. Resume means running from the start against the recorded replies, which needs the same determinism and costs the whole history each time | From the step index | The server's own business |
| Replay, tests without a model | Feed the recorded events | Same, with a mock host | Same | No |
| Cancel | An event | A trap injected into the paused call | An event | Kill |
| Memory while a person thinks | The state's bytes | Up to the module's whole memory per paused run | Small | A process |
| Custom verifiers and symbolic code | Yes, typed and tested | Yes | Scripts without types or a test harness | Yes, outside our gate |
| Our chat items, our permissions, approval by hash | Yes | Yes | Yes | No |

Blocking calls win on how the code reads and lose everything else. Data steps are right for the simple linear case, which is why `steps` stays. MCP servers stay what they are: clients of Sparksmith, not parts of its AI path.

### 2.6 Undo, staleness, forks

- **Undo:** a run is one turn today. With `checkpoint` a long run is a few named steps ("KiCad import: parts", "KiCad import: board"). The result card's Undo run undoes them all while they are the last steps. A person's own edit in between splits a step, as built.
- **Staleness:** a run does not lock the design. Each call goes through today's rebasing: on top of the person's edits unless both changed the same objects, then refused naming them. Before the next event the host sends `changed` with what the person touched, and the plugin marks the decisions whose evidence names those objects as stale and takes them up again.
- **Forks or the live document:** the extension ABI runs an `edit` plugin on a private fork and applies once. That fits a command that takes seconds. A decision run waits for people, so a fork would be stale by the time it applies. The two plugins here do not need one: part design writes drafts, which are not published, and KiCad import builds a new project that is not the person's until they accept it. So runs write to the live document in their own undo steps. Rehearsing several candidates on throwaway forks (`call {on: fork}`) is the later addition for board work.
- **Partial results:** `done {outcome: partial}` keeps what was made and the ledger. Starting the plugin again on the same part or project offers to continue from the ledger.
- **Long runs:** there is no wall limit and no default request limit. A step has its fuel bound. One guard is exact and costs nothing: the same state hash meeting the same event twice is a loop that cannot end, and the host stops it saying so. The person's Stop and their optional limits hold as today.

## 3. Decisions as the core type

### 3.1 The record

```json
{"id": "pin/14/function/SPI2_D/direction",
 "kind": "pin.direction",
 "question": "Which way does SPI2_D on pin 14 go?",
 "candidates": [
   {"value": "bidirectional", "evidence": [{"document": "esp32-s31.pdf", "page": 26, "table": "Table 2-3", "cell": "I1/O/T"}]},
   {"value": "input", "evidence": [{"model": "small", "sample": 2}]}],
 "constraints": {"one_of": ["input", "output", "bidirectional", "passive", "power_input", "power_output"]},
 "answer": {"value": "bidirectional", "by": "rule:type-code-map", "why": "I1/O/T is input, output and high impedance",
            "verified": [{"by": "check:direction-against-table", "ok": true}],
            "confidence": "high", "cost": {"requests": 0, "tokens": 0}, "revision": 41, "policy": "default"},
 "status": "settled"}
```

`status` is `open`, `settled`, `person` (waiting for the person), `unverified` (answered, no verifier passed or none exists) or `stale`. The ledger of a run is its list of these, kept by the host; it is what the review shows, what the tuning runner scores and what a later run continues from.

### 3.2 Methods and policy

| Method | What answers | Example |
|---|---|---|
| `rule` | A pure function in the module over small data, or a map in the bundle's data | A vendor's type code → direction; a package name → a preset alias |
| `check` / `solve` | An engine entry that answers exactly | Which presets' lands fit these pads; which role assignments are legal |
| `generate+verify` | A generator makes a candidate, a verifier compares it with the source | A footprint from drawing values, its lands against the land pattern's numbers |
| `model` | One typed answer against a schema | Read a table chunk into rows |
| `vote` | n samples, or two readings (text and page image), that must agree | A dimension read from a drawing |
| `person` | A card | Which variant did you mean |

The policy is data in the model's harness, per decision kind:

```json
{"pin.direction": {
   "methods": [{"rule": "type-code-map"},
               {"model": {"prompt": "pin-direction", "samples": 3, "agree": 3}},
               {"person": {}}],
   "pass": {"verifiers": ["direction-against-table"]},
   "unverified": "mark",
   "ask_person": {"batch": "per_table"}}}
```

The module reads the policy from the `start` event and walks it. The spike shows the mechanism in small: with three attempts allowed the plugin's loop settles the case itself; with two, the same module hands it to the person. No code changed.

### 3.3 Verifiers: exact values are never the model's alone

Every decision kind names its verifiers in the manifest, or says it has none; then its answers carry the status `unverified`. The checks that would have caught each wrong result of the 24 November runs are the first verifiers (four need no model):

| Wrong result that the workflow accepted | Verifier | Kind |
|---|---|---|
| SPI pins read as inputs (27 wrong directions in one run, most of them SPI2) | The direction against the table's type code, by the vendor's map | Rule over a table view |
| A role's capacity set to the number of pads, so one signal on two pins was not refused | Each single-signal role refuses a second pin | Engine (`functions` rule evaluation) |
| A warning that always fires; 168 legal pairs blocked | Each rule run on a made positive and negative case, and a sweep for blocking without a source | Engine (`rules::check_samples`, `samples.rs:328`) |
| Wrong QFN lands; wrong lands and 3D on 27B | The generated lands against the numbers the land pattern states | Engine entry, new |
| A value cited to a page that does not hold it | The value's text found on the cited page | Engine entry, new |
| An answer as text with a bracket slip (53 refusals in one arm) | The host checks every model answer against its schema and returns where it broke | Host |

**What an unverified answer may do is the plugin's own policy**, not a rule of the host. The host only offers the means:

- the status in the ledger, which the `ledger` item shows and sorts by;
- the engine's own marks, set through ordinary entries: an imported pin row flagged `uncertain` blocks `library.publish` (finding `pinout.uncertain`, `crates/editor-core/src/diagnostics/finding_code.rs:324`), every imported row stays `unreviewed` until the person confirms it (`:325`), and the review report carries a confidence and open questions that `library.review_check` holds it to.

Part design's shipped policy uses them so: the run goes on, an unverified pin is flagged `uncertain`, any other unverified value is a low-confidence value with an open question, and the ledger lists them first. A value other than a pin has no mark that blocks publishing today; a plugin that wants one needs an engine check for it, which is a catalog entry like any other.

### 3.4 Where symbolic work runs

- **In the module:** the plugin's own logic over small data: the state machine, policies, maps, comparisons of values it was given, vote counting, candidate ordering.
- **In the engine, as catalog entries:** everything that reads or judges the design, and everything two plugins would otherwise both implement: generators, pin-rule evaluation, land comparison, preset matching by lands, copper comparison, ERC, DRC, the copper graph, the router. A plugin never re-implements one of these (the single-source rule). A new symbolic part is a new entry, declared like any other, so MCP clients get it too (agent harness, decision 6).

### 3.5 Revisiting

A decision is reopened by the person (from the map of decisions, §4), by a `changed` event that touches its evidence, or by another decision it depends on changing (`depends` in the manifest: a new package choice makes every package value stale). The old answer stays in the record with what replaced it.

## 4. Chat items

### 4.1 Primitives the app draws; layouts the plugin declares

Today a workflow chooses among ten controls. A plugin needs more (a pin table with evidence, a choice with pictures), but the app must not learn what a pin table is. So the app owns a closed set of **primitives**, generic over any plugin, and a plugin declares an **item** as a layout of primitives bound to its data. No HTML, no drawing code, no fonts or colours from a plugin.

| Primitive | Shows | Answers with |
|---|---|---|
| `fields` | Today's text, number, choice, files, URL, pages | Typed values |
| `table` | Typed columns; editable cells; a state per row (ok, check, open); sort, filter, select; a row may open a detail | Changed cells, the chosen rows, an action |
| `options` | Choices as cards, each with a title, lines of evidence, optionally a picture | The choice |
| `excerpt` | A part of a document page (document, page, rectangle) rendered by the host, beside a value | — |
| `preview2d` | A draft's footprint or symbol, or a board region, drawn by the app's own renderer; candidates as overlays in two colours | A candidate picked |
| `preview3d` | A draft's model | — |
| `pinmap` | A package from above with its pins coloured by row state; a click selects the row | The selection |
| `diff` | Two typed values or two candidates, what differs | A side picked |
| `progress` | The run's tree: groups with counts, the current step, Stop | Stop |
| `ledger` | The decisions by group and status; opens any one | Reopen a decision |
| `impact`, `result` | As today | As today |

- **Bound to typed state:** an item's `data` is bounded JSON from the plugin plus references (draft ids, blob handles, page references). Edits come back as one `answer` event of typed changes, checked by the host against the column types before the plugin sees them.
- **Keyboard, AccessKit, themes:** each primitive is built once in `crates/ui` from the shared containers and tokens, with its keys and accessible names, as the ten controls are. A plugin cannot get them wrong because it draws nothing.
- **Beyond the set:** a new primitive is an app release and a minor of the `assist` module. A plugin names what it needs; on an app without it the plugin is listed as unavailable with the reason, as a workflow naming an unknown control is today.

### 4.2 Items of the part-design plugin

```
┌ Package ─ TPS62130RGTR ──────────────────────────────────────────────┐
│ Which generator makes the package?                                   │
│ ◉ No-lead (QFN, DFN) · preset QFN-16 3×3 0.5 EP 1.7   recommended    │
│   p.40 RGT0016C: 16 terminals, four sides, pitch 0.5      [preview]  │
│ ○ No-lead · from the drawing's values, no preset                     │
│ ○ Grid (BGA, LGA)                                                    │
│   p.40: no ball array                                                │
│                                         [Choose another…] [Continue] │
└──────────────────────────────────────────────────────────────────────┘

┌ Land pattern ─ 1 value does not match the drawing ───────────────────┐
│ Exposed pad size     built 1.70 mm     drawing 1.68 mm               │
│ ┌──────────────── tps62130.pdf · page 41 ───────────────┐            │
│ │        ├── (□1.68) ──┤                                │            │
│ │   16 ▯ ▯ ▯ ▯ 13        LAND PATTERN EXAMPLE           │            │
│ └────────────────────────────────────────────────────────┘           │
│ ◉ Use the drawing's 1.68 mm  recommended   ○ Keep 1.70 mm            │
│                                                   [Skip]  [Apply]    │
└──────────────────────────────────────────────────────────────────────┘

┌ Pins ─ 99 rows · 91 settled · 6 to check · 2 open ───────── filter ▾ ┐
│  №   Name    Function    Dir            Source         State         │
│  14  IO14    SPI2_D      bidirectional  p.26 T2-3      ✓ rule        │
│  15  IO15    SPI2_Q      [input      ▾] p.26 T2-3      ? 2 of 3 agree│
│  ▸ p.26 Table 2-3, row IO15:  "SPI2_Q   I1/O/T"                      │
│  60  IO60    GPIO60      bidirectional  p.24 T2-1      ✓ rule        │
│ ┌ pin map ┐  ↑↓ move · Enter edit · Space confirm row                │
│ │ ▪▪▪▫▪▪▪ │                                                          │
│ └─────────┘                              [Confirm the 6]  [Continue] │
└──────────────────────────────────────────────────────────────────────┘

┌ Rules ─ 8 rules · 7 pass their cases · 1 to decide ──────────────────┐
│ ✓ IO36 strapping (warn)        2 of 2 cases   p.28 T2-9              │
│ ✓ USB pins reused (warn)       2 of 2 cases   p.31                   │
│ ? LP UART excludes LP I2C (forbid)   blocks 4 pairs · source says    │
│   only "share a pin" (p.26 note 2)                                   │
│   ◉ Make it a warning  recommended  ○ Keep forbid  ○ Remove          │
│                                                           [Apply]    │
└──────────────────────────────────────────────────────────────────────┘
```

### 4.3 Items of the KiCad-import plugin

```
┌ Parts ─ 26 distinct parts for 61 footprints ─────────────────────────┐
│ ✓ 14 made by a generator, copper identical to your file              │
│ ✓ 31 footprints · 3 parts: chip passives by lands and value   [show] │
│ ? 6 need a datasheet                                                 │
│ ! 1 footprint does not fit its part number                    [show] │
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

### 4.4 A client without our window

Every primitive has a text form and an answer schema, generated from the same declaration:

| Primitive | To an MCP client |
|---|---|
| `fields`, `options` | Form elicitation where the client has it; else the question and the options as text, answered through `assist.run_answer` |
| `table` | The rows as a compact table (the open rows first, the settled ones as a count), the editable columns as the answer's schema |
| `excerpt` | "p.41, LAND PATTERN EXAMPLE: (□1.68)" and a resource link to the rendered page |
| `preview2d`, `preview3d`, `pinmap` | A resource link to a rendered image, or a note that it needs the window |
| `ledger`, `progress` | Counts as text; progress as `notifications/progress` |

With `assist.run_start {plugin, inputs, model}` the server runs the plugin and performs its calls; the client says which model it is, and the harness is chosen as for any model (§1.6). What comes back is only what somebody must answer: a model request (the client is a model, so it answers with the typed result) or an item for the person (the agent relays it). So Claude Code or Codex gets the same decisions, verifiers and policies as the built-in chat, which is the founder's "regardless if via MCP or the internal chat".

## 5. Tuning and testing

- **Everything tunable is data in a harness:** prompts, policies, thresholds, schemas, examples, tool selection, condensing, candidate orders, the order of decisions. What every harness shares (maps, rule templates, item wording) is the bundle's `data/`. The host's texts and limits that are still in code (the step brief, the nudges, page-view and reply limits) move into the harness in the same slice. No model name in code.
- **An arm of a test** is (plugin bundle hash, harness hash, model id, the connection's declared capabilities), and every run record names it.
- **The corpus:** `tests/plugin-corpus/<plugin>/<case>/` holds the inputs (public datasheets by URL and SHA-256, fetched to a folder outside the repository; or boards built in Rust), the **truth per decision** (`truth.json`: decision id pattern → value, tolerance, source) and the split (`train`, `dev`, `held`). Truth that can be confirmed easily comes from permissively licensed vendor data: STM32 open pin data (BSD-3-Clause) and Microchip device packs (Apache-2.0) give pins, functions and one family of exclusions per package; lands and directions need the drawing or a hand check.
- **Scores per decision kind, not only per result:** right, wrong, asked the person, unverified, with requests, tokens and time. An accepted report is not a score.
- **Recordings and replay:** a run record replays with no model call and must reproduce every state hash (the spike's B). **Model answers are cached by request** (prompt, context hashes, schema, model): after a prompt or policy change, replaying a recorded run asks the model only for the requests that changed.
- **Held-out sets:** the runner prints per-case detail for `train` and `dev` only; `held` gives totals. This is the lesson of 24 November: tuned on five small parts, worse on the module.
- **Ablations** are harness variants: rule only, model only, both; the runner runs the matrix and prints one table per decision kind.
- **The runner writes the result into the harness.** `plugin-bench run PLUGIN HARNESS --model ID` runs the corpus and writes `harnesses/<name>/results.json`: the model id and the connection's declared capabilities, the hash of the harness files and of the module, the corpus id with its case counts per split, per decision kind the counts above, the totals on `dev` and on `held`, median requests, tokens and time per case, and the date. That file is what the card and Settings show (§1.6). A check in CI holds that every shipped `results.json` names the hashes of the files beside it; a harness whose files changed is listed as "changed since it was measured", never as tuned. A person who writes their own harness runs the same command on their own model and gets their own results file; nothing is uploaded.
- **Regression gate:** CI replays the recorded corpus without a model; a change that alters a recorded decision fails until it is recorded again with the reason. Live runs stay on demand: on a local model they cost nothing, on a hosted one they need a go and a budget.

## 6. Two plugins in full

### 6.1 Part design (datasheet → a real part)

Today: three model steps (package plan, pinout document, review report), each a free conversation; a refused step is rewritten whole (`runner.rs:460`, at most three times); the model writes the review. What that loses is in §0.

```
start → read → identity → package → package values → pin table
      → functions → roles → rules → marking and orderables → review → done
        (each arrow: decisions settle or go to the person; `changed` may reopen any)
```

| Phase | Decisions | Methods, in order | Verifier |
|---|---|---|---|
| Read | Which pages hold the pin table, drawing, land pattern, ordering table | Rule on the outline's headings; small model; person | The page holds what it should (numbers with units on a land page) |
| Identity | Which variant and package the part number names | Rule: the number in the ordering table's text; model; person | The number is on the cited page |
| Package | Generator and preset | Rule: preset alias or the vendor's package code; engine: presets by terminal count and pitch; model; person (options with previews) | The generator accepts; terminal count equals the pin table's |
| Package values | One per parameter the drawing states: body, pitch, spans, lands | Vote: the page's text and the page image read separately; a range takes its middle (rule) | Generator rules; **generated lands against the land pattern's numbers**; body inside the drawing's limits |
| Pin table | Each row: number, name, kind | Model per chunk of at most 40 rows; person | Count, complete numbering, each name on the cited page |
| Functions | Per pin: functions, mux code and table, direction, signal, drive | Vendor data when a corpus source covers the chip; rule: type-code map; model per table chunk; vote on rows the rule cannot settle | Direction against the type code; code as printed; row counts |
| Roles | Peripherals, roles, capacities | Rule: one pin per signal unless the table says otherwise | A second pin on one signal is refused (engine) |
| Rules | Each restriction: strapping, debug, USB, reserved, exclusions | Model fills a rule template from the bundle's data, not free script; person for exclusions the text does not state | Compiles; passes a positive and a negative case; blocks no pair without a source |
| Marking, orderables | Marking text; the orderable part numbers | Rule and model; marking is a judgement | On the cited page |
| Review | — | The report is built from the ledger: each value already has its page, its method and its verifier | `library.review_check`, as today |

- **What the person gets:** the ledger sorted by need: with you, unverified, low agreement. Confirming a row there is today's pin review.
- **Loops that are the plugin's own:** ask again with the verifier's refusal, split a table chunk that failed, re-read a page as an image, fall back to the person, per the policy.
- **Per model:** the harness decides how much one request carries. For a small local model: typed answers per chunk of at most 40 rows, votes, more handed to the person. For a large one: a whole phase in one request with read tools. The module and the verifiers are the same.

### 6.2 KiCad import

The founder's rules, as the plugin's contract: it is never a direct import and has no menu item; it always works with a model; parts are real parts, generated like any other, never import-only; a footprint's copper is identical to the source; pins are typed with their functions, and a 3D body is required; the schematic wins and a mismatch is a finding; clean room, so only the format documentation and the person's own files; the translator is a building block.

**First the translator becomes entries** (it is one call that builds a whole project today, `kicad_import.rs:86`, and decides the generator inside, `models.rs:244`):

| Entry | Does |
|---|---|
| `kicad.read {source}` | Reads the files once. The source is what the person dropped or picked on the card, attached as datasheets are: the plugin gets a handle, never a path. Answers a handle and tables: sheets, symbols, footprints, the distinct parts with their uses, nets, rules, what it did not understand |
| `library.match_generators {lands, prefix?, part_number?}` | The presets and generators whose package these lands are, each with why it fits or not (today's `presets.rs`) |
| `kicad.compare_copper {part, source}` | The generated footprint's copper against the source pads: identical, or what differs |
| `kicad.build {source, parts, options}` | Builds the project from the tables with the chosen parts: board, copper, schematic, rules |

```
start → read → inventory → parts (a group of decisions, children for the hard ones)
      → datasheets (one card) → build → findings → result
```

| Step | Without asking | Asked once for many | Per part |
|---|---|---|---|
| Inventory | Group 61 footprints into distinct parts by footprint, value, part number and symbol | — | — |
| Generator per part | Exactly one preset fits the lands and the copper compares identical; chip passives by lands, value and designator prefix | One row group: "31 footprints, 3 parts: chip passives" with Accept | Several presets fit: the options card. None fits: a child run of part design from the datasheet, still held to the copper comparison |
| Pins | Symbol pin names and KiCad's pin types through a map in the bundle's data; pad to pin by number | — | Functions and modes from the datasheet in the child run; without one the pins are typed but `unverified` |
| 3D | The matched generator's part file | — | No generator: the part is listed as open ("needs a body"), and publishing it is blocked; it is still a real part made by the same commands |
| Datasheets | Files already in the project folder | One card for all parts that lack one: drop PDFs, or allow fetching the links in the files' fields (one web Ask) | — |
| Build | Board, copper, schematic, rules, fills recomputed | The fab profile | — |
| Findings | Schematic and board differ; a part number that contradicts its footprint (`Outcome.contradiction`): listed, never corrected | One card to acknowledge | — |

- **A board with 60 parts in minutes of a person's time:** typically about half the footprints are passives (one card), a fifth are connectors and mechanical parts matched by lands (no card), and about ten are ICs. The person answers the passives card, the datasheets card and the findings card. The ICs' pin reviews are open decisions on real parts and do not block the board; they block publishing those parts.
- **Per model:** the child runs are part design on the same model, so its harness decides: a small local model reads datasheets in chunks with votes and hands more rows to the person; a large one takes a part's datasheet in one request with read tools.
- **What its model requests hold:** as this plugin is written, part numbers, pin names and datasheet pages. It makes no request with the board or the schematic in it. That is the plugin's own design; what a run may read at all is the app's matter (§7).

### 6.3 Three later plugins, to check that the shape is general

- **Layout-block recipe** (place and route a known sub-circuit, such as a regulator with its capacitors). Decisions: which recipe fits the parts, the anchor and orientation, each constraint value. Methods: rule on the netlist pattern, solver for placement inside the block, router for the copper, verifier DRC on the block. Items: options with 2D previews of candidates, a diff. Needs rehearsal on forks, which is why forks come with board work.
- **Floorplan and placement.** Decisions: areas per function, corridors, the side and edge of connectors, then positions. Methods: the model proposes intent as constraints, a placer entry solves them, the person adjusts areas in a preview. The plugin is the loop between proposal, solver refusal ("cannot meet near(C1, U1) by 0.4 mm") and revision. It fits the step model; the placer is the missing engine entry, not a plugin matter.
- **Review of a design.** Decisions are findings: each a claim with evidence (a net, a pin, a datasheet page) and a verdict. Methods: ERC and DRC first, rules from part data (a pin's limits against the net's supply), then a model on what rules cannot say. Item: a table of findings with excerpts. Read-only, so `reach` is read and nothing is written but Issues notes.

## 7. Security and privacy

- **The module can do nothing by itself.** It has no imports; a plugin whose capabilities are all effect `none` is refused if it imports anything (`lib.rs:536`). No files, no paths, no network, no keys, no clock. It names entries and handles; the host decides.
- **Access is decided by the app, never by a plugin.** A plugin declares nothing about what data it may see or send. Everything it reaches goes through the app's own tools and API: each call is one `Surface::call` as the caller's principal, where the app's grant, reach and gates decide, exactly as for the chat. The manifest's `reach`, a workflow field today, can only narrow the caller's grant. Ask stays Ask, publishing stays the person's, and a refusal comes back to the plugin as an event.
- **What a model receives** is what the run's calls returned under that grant, plus the files the person attached. That is decided today by three things: the reach profile (`library/assist/reach/chat.json`, `datasheet-part.json`: the modules and classes a run may use), the person's permissions per kind of action in Settings › AI (edits, files, publishing, moving the view), and the workflow's `reach`. Nothing in the app today tells a hosted model from one on this computer when it comes to reading: the connection's address only decides whether a key may be sent and which starting values apply (`crates/assist/src/model/endpoint.rs:51`, `settings.rs:287`). If a hosted model should ever get less than a local one, the app would need that rule at its own API, for instance a read permission per connection in Settings › AI that the gate applies to runs on that connection. That is question C in §9, for later; it is no plugin's declaration.
- **Prompt injection from datasheets and imported files.** Their content reaches a model only as data blocks marked untrusted, as today. Three things make an injected instruction harmless: a typed-answer request has no tools, so the model can only fill a schema; where a request has tools they are the read entries the harness lists; and what happens next is decided by the plugin's code and the verifiers, never by the model's wording. Text from a file never becomes an entry name or an unchecked parameter.
- **The network** is reached by the host alone, through the `url` Ask.
- **Approval** is by bundle hash, as generators'; a changed bundle asks again with what changed.
- **Records** hold model replies and events, so they are the person's private data: kept in their own folders, never in a repository.
- **Bounds:** fuel, memory, sizes and the repeat-state guard are deterministic. There is no wall limit.

## 8. Slices

Contract first, then two or three agents in parallel. Each slice ends with its test. Hours are estimates except where marked measured.

| # | Slice | Delivers | Test | Hours | Needs |
|---|---|---|---|---|---|
| **E0** | Contract | `docs/decision-engine.md` (the contract), the wire types for `step` in the ABI crate (events, requests, the state envelope, limits for the capability), the manifest's plugin fields with its harnesses, `harness.json`, `policies.json` and `results.json`, the item primitives' schema, the decision and policy schemas, the run record | Types build for wasm32 without `std`; schemas pinned; the spike's module, moved onto the contract types, passes its ten scenarios | 6–8 (built, 25 November) | — |
| **E1** | Host loop | Drives `step` on the existing host (the description check no longer demands `generate-part`); calls through the `Desk`; model requests on the existing backends, typed and with tools; the harness chosen by model id; state saved every step; cancel, resume, the repeat-state guard | The spike's scenarios as product tests on scripted backends; a killed process resumes; a recording replays to the same state hashes | 10–14 | E0 |
| **E2** | `steps` module | The five step kinds as a shipped module; both workflows run on it, in the chat and through `design-part` as today; the Rust step interpreter deleted | Today's `workflow_run` and `body_run` tests unchanged; on a scripted run the requests sent to the model are byte-equal before and after | 6–9 | E0, E1 |
| **E3** | Items | `table`, `options`, `excerpt`, `ledger`, `progress` in `crates/ui` with keys and accessible names; the adapter; text forms | Accessibility-harness flows: edit a cell by keyboard and answer; both themes | 10–14 | E0 |
| **V1** | First visible: lands against the drawing | The datasheet workflow's plugin compares the generated lands with the stated values and shows the mismatch card with the excerpt; entry `library.compare_lands` | A scripted run with a wrong pad size shows the card, Apply fixes the draft, the review cites the value | 20–26 in all: E0 (6–8), a minimal E1 without resume or groups (6–8), the `excerpt` and value item (5–6), the entry and the plugin logic (4–5) | — |
| **P1** | Part design: pin table | Chunked typed answers, count and citation verifiers, the pins table item | Scripted and recorded: a row on the wrong page is caught | 6–9 | E1, E3 |
| **P2** | Part design: functions and roles | Type-code map as data, direction verifier, role-capacity verifier, votes | The 24 November wrong-direction and capacity cases, from their recordings, are caught | 8–12 | P1 |
| **P3** | Part design: rules | Rule templates as data, cases, the over-blocking sweep, the rules item | The always-on warning and the 168 blocked pairs are caught | 6–9 | P2 |
| **P4** | Part design: review from the ledger | The report generated from decisions; the model's report step removed | `library.review_check` accepts; no value without a decision | 4–6 | P1 |
| **K0** | Translator as entries | `kicad.read`, `library.match_generators`, `kicad.compare_copper`, `kicad.build`; the menu item and the direct import on a dropped KiCad file removed | The crate's tests through the entries; boards built in Rust | 12–18 | — (parallel to E) |
| **K1** | KiCad import plugin | Inventory, group decisions, the three cards, findings, result; drop of a KiCad file offers it | A 60-part board built in Rust, on a scripted model: at most three cards before the build; the open decisions listed | 12–16 | K0, E1, E3 |
| **K2** | Children in parallel | `sub` runs of part design from the import, the parts table filling as they end | Two children, one failing, the parent ends partial with both ledgers | 6–8 | K1, P1 |
| **T1** | Bench and corpus | The runner over a corpus with truth per decision, the model-answer cache, held-out handling, the per-kind table, `results.json` written into the harness | A recorded corpus replays without a model; a changed prompt asks only the changed requests; the results name the harness files' hash | 10–14 | E1 |
| **T2** | Truth from vendor data | STM32 pin data into `truth.json` for a first family | 20 packages' pins and functions as truth; licence recorded | 8–12 | T1 |
| **T3** | Harness per model | A person's own harness folder; the fallback and its warning; the tuned line on the card, the `/` row and Settings › AI; "changed since it was measured"; the step brief, nudges and limits as harness data | A harness changes a policy with no build; a model without a harness gets the fallback and the warning, or is refused where the plugin names none; an edited prompt loses "tuned"; `grep` finds no model-visible text in the listed files | 8–11 | E1 |
| **M1** | MCP | `assist.run_start`, `assist.run_answer`, text forms of items | A scripted client completes part design answering model requests itself | 8–10 | E1, E3 |

Order: E0; then E1, E3 and K0 in parallel; V1 falls out of the first three as soon as a minimal E1 and one item exist; then E2, P1–P4 and K1 by two or three agents; T1–T3 beside them. Live model runs for tuning need your go and a budget; the local models cost nothing.

## 9. Founder decisions

### Decided, 25 November 2026

1. **All workflows are plugins** ("yes, all workflows are plugins"). A workflow folder is a plugin; one without a module of its own runs on the shipped `steps` module (§1.5).
2. **The step function is the execution model** (§2).
3. **A run writes to the live document, in named undo steps,** with Undo run on the result card (§2.6).
4. **A plugin is a full harness for a skill-like task, tuned per model.** "they should be full harness implementation for something like a skill. but it is not just a skill but a harness tuned per model (so plugins need to specify for which models they have optimized harnesses), and these harnesses introduce symbolic AI to make it robust". KiCad import "always needs an LLM model and we should provide the tuned harness with the plugin" (§1.1, §1.6, §6.2).
5. **What an unverified answer may do is a plugin's own matter,** not the plugin system's (§3.3).
6. **A plugin decides nothing about access.** "the plugin uses tools and api from the app itself. there the decisions are made what it can access!" (§7).

### Open

**A. A model the plugin is not tuned for.** A plugin ships harnesses for the models it was measured on. A person may have another model: a local one we never ran, or a new hosted one. Today any model runs any workflow on the one default profile, which is how Flash Next finished 0 of 15 small parts where its own harness finishes 14 of 15. Options: (a) refuse: the plugin runs only on its tuned models; safe, but a new model is locked out until someone tunes for it; (b) the plugin names a fallback harness, the card warns plainly, the run goes on, and the result card repeats the warning; a plugin that names no fallback refuses; (c) run on any harness without saying anything, as today. *Recommendation: (b).* The symbolic checks hold on any model, and the harness tuned for Flash Next took the 27B model from 0 of 3 to 9 of 15, so a fallback is useful and the warning is honest (§1.6).

**B. The `sparksmith import-kicad` command.** It runs the translator directly, with no model, and makes placeholder parts where no preset fits, which is the direct import you ruled out for the menu. The menu item and the direct import on a dropped file go with slice K0. Options for the command: (a) it goes with them; scripts and tests reach the translator through its entries; (b) it stays for scripts as it is. With (b) the direct import and its placeholder parts stay reachable. *Recommendation: (a).*

**C. For later, not needed for version 1: what a hosted model may read.** Today a run may read whatever its grant allows, and the app makes no difference between a model on this computer and a hosted one (§7). Part design and KiCad import, as written, put only datasheet pages and part-level data into model requests, but that is how they are written, not something the app enforces. If the app should enforce it, the rule belongs in the app's own API: for instance a read permission per connection in Settings › AI. Options: (a) leave it as today; (b) add that permission, off for the board and the schematic on hosted connections until the person allows it. No recommendation is needed now; say when you want it designed.

## 10. Not in version 1

- Plugins that arrive with a project file.
- Rehearsing candidates on forks (`call {on: fork}`); it comes with the first board plugin.
- A run on more than one model (a small one first, a larger one for what it cannot settle).
- Learning from a person's corrections: turning a changed answer into a test case or a tuning signal.
- Plugins that stay resident, panels outside the chat, primitives defined by a plugin.
- A store or sharing of third-party plugins.
- Model requests answered through MCP sampling.
- Fine-tuning. The corpus and the per-decision scores are what it would need first.

## Appendix: the spike

`spikes/decision-engine/` is its own small workspace, so no workspace member, gate or lock file of the product changed. `module/` is the plugin, written on the contract's wire types (`sparksmith_generator_abi::step`, [the contract](../decision-engine.md)): a toy part design that reads two pages as a parallel group, asks the model for a pin table, checks it with a rule of its own and an engine check, asks again with the refusal while the harness's policy allows, hands it to the person when not, lets the person choose the generator, records its settled decisions in the host's ledger, names an undo step and makes the part. `host/` drives it on `sparksmith_generators::WasmiRuntime` with `Limits::DEFAULT`, through `Loaded::generate_raw`, with the ABI's own `Invoke` envelope (`step::invoke`), and holds every output to `Output::check`.

Built and run on 25 November 2026 on the shared build machine (under load, so the times are a range; fuel is exact). Module: 287 897 bytes, no imports, no float instruction (it loads under the host's strict configuration), loaded and compiled in 7–10 ms.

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

The bound is 500 M fuel and 32 MiB. The time includes creating the instance, which every step does. The spike's first version (commit `1d0b784c`, on its own wire types and without the contract's caps) carried a state up to 57 KB: 31–40 ms and 139–140 M fuel a step, and the host refused a request past its 64 KiB.

**What the spike did not test:** a real model or surface; harness selection; `want` views of real replies; `data`, `sub`, items and the `changed` event (the toy answers the last two by doing nothing); a state near the cap made of many small records instead of one ballast string, which will cost more per kilobyte, so slice E1 should repeat the measurement with a real plugin; the same run under the wasm32 build of the host.
