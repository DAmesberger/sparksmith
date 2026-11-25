# Decision engine: the contract

25 November 2026, slice E0 of the [design](design/decision-engine.md). This is what the slices after it build against: the wire of a plugin's `step`, the files of a plugin and its harnesses, the chat items, and the run record. The types exist and are tested; nothing runs them yet. Where this file and the design differ, this file holds.

## Words

| Word | Meaning |
|---|---|
| Plugin | A workflow folder: a full harness for one skill-like task. Every workflow is one |
| Module | The plugin's WebAssembly file: its logic. One capability, `step`, effect `none`, no imports. A workflow without one runs on the shipped `steps` module (slice E2) |
| Harness | A folder of data under `harnesses/`, tuned for the models its `harness.json` lists: prompts, policies, schemas, examples, tool selection, loop settings, and the measured results |
| Step | One call of the module: `step(state, event) → (state, requests)` |
| State | The plugin's own canonical JSON text, opaque to the host, at most 24 KiB. It holds what is open, never content or settled decisions |
| Handle | Text the host issues for something it keeps: a call's reply, a model answer, a document page, a draft (`blob:17`, `draft:26`). Opaque to the plugin |
| View | The parts of a reply a request asked to see, as canonical JSON text |
| Decision | A question, candidates with evidence, and its answer once it has one |
| Ledger | The run's decisions, kept by the host; the plugin appends with `record` |
| Item | A card in the chat, drawn by the app from a layout of primitives and the plugin's data |

## Where each thing is defined

| Thing | Type | File | Checked by |
|---|---|---|---|
| The wire of `step` | `step::{Event, Request, Output, Decision, …}`, `step::limits` | `crates/generator-abi/src/step.rs` | `Output::check`, `Decision::check`, `step::read`; tests there |
| The manifest's plugin fields | `Workflow::{module, decisions, harnesses, fallback}` | `crates/automation/src/workflow/mod.rs`, `plugin.rs` | `Workflow::check` |
| `harness.json`, `policies.json`, `results.json` | `plugin::{HarnessFile, Policies, Results}` | `crates/automation/src/workflow/plugin.rs` | each type's `parse` |
| Which harness a model gets; whether it is tuned | `plugin::{select, Selected, standing, Standing, harness_digest}` | same | tests there |
| An item's layout and its answer | `items::{ItemLayout, Part, ItemAnswer}` | `crates/automation/src/workflow/items.rs` | `ItemLayout::check` |
| A worked module and a driver | the spike, on these types | `spikes/decision-engine/` | its ten scenarios |

`step.rs` is behind the ABI crate's feature `step`, which a harness plugin and its host turn on and a generator module leaves off. That is what keeps the shipped generator modules the bytes they were: without the feature gate the same 20 modules built about 3.3 KB smaller each, and `cargo xtask generators check` refused them.

## The wire

The host calls `sparksmith_invoke` with the ABI's own `Invoke`: `capability: "step"`, and two text parameters, `state` (empty at the start) and `event` (a canonical `step::Event`). `step::invoke` builds it and `step::read` reads it, on both sides. The reply is a status byte and the canonical `step::Output {state, requests}`.

**Rules both sides keep:**

1. One event per step. The host delivers events one at a time, in the order they arrive.
2. Everything is canonical JSON: sorted keys, no spaces, integers and text only. JSON of another shape (a command's parameters, a view, an item's data, the inputs) travels as **text holding canonical JSON**. A number that is not an integer reaches a plugin as text in its shortest decimal form (`"1.68"`); the host converts replies so before it builds a view. No float is ever in a module.
3. A request that takes an answer has an `id`, unique among the run's open requests. Exactly one event answers it. Requests of one step may be carried out at once.
4. `record`, `checkpoint`, `done` and an `item` without `waits` take no answer. `done` is the step's last request and nothing may be open after it.
5. On `cancel` the plugin answers with `done`; the host gives up what was open and delivers none of its replies. A reply nothing waits for changes nothing.
6. On `resume` the plugin says again every open request, from the state alone, and changes nothing. The host needs to keep only the state and the record.
7. The plugin's logic never depends on a model's name. What differs per model is the harness's data, which reaches the plugin as `start`'s `policies` and through `data` requests.

**Events** (`step::Event`):

| Event | Carries |
|---|---|
| `start` | `inputs` (text: the run's inputs by name; a `files` input is its attached documents, never a path), `policies` (text: the selected harness's `policies.json`), `host {window, vision}` |
| `reply` | To `call` or `data`: `handle`, `view` (text: an object from each `want` pointer to what it reads), `cut`, `revision?`, `refusal? {code, message}` |
| `model` | To `model`: `answers` (one text per sample that fits the schema), `handles`, `refusals` (samples that did not fit, with where they broke), `usage` |
| `answer` | To `item` or `decide`: `action`, `values` (text: `{"value": …}` for a decision; an `ItemAnswer` for an item) |
| `changed` | The document moved by another hand: `revision`, `touched` ids, `more` |
| `child` | To `sub`: `outcome`, `result` (text), `ledger` (handle) |
| `cancel`, `resume` | Stop; the host restarted |

**Requests** (`step::Request`):

| Request | The host does |
|---|---|
| `call {id, entry, params, want, dry_run}` | One `Surface::call` as the run's caller, under the run's grant, in the run's turn. The plugin has no rights of its own |
| `data {id, file, want}` | Reads a file of the bundle (`data/…`) or of the selected harness (`harness:…`) |
| `model {id, prompt, values, context, schema, tools, samples}` | One request to the run's model: the harness's `prompts/<prompt>.md` with `{{name}}` placeholders filled from `values`, the `context` handles attached as untrusted data, and the answer held to `schemas/<schema>.json` (a workflow `Output` shape, checked with `Output::check_value`). `tools` empty: one typed answer, no tools. Otherwise the model may call those read entries, each of which the harness's `tools` must list, until its answer fits |
| `item {id, layout, data, waits}` | Draws the layout `data/items/<layout>.json` with this data |
| `decide {id, decision, recommended}` | Draws the decision as the standard options card |
| `sub {id, plugin, inputs}` | Runs another plugin as a child, under the smaller of the two reaches |
| `record {decisions}` | Appends to the ledger, replacing decisions of the same id |
| `checkpoint {label}` | Closes the run's undo step and opens the next under this label |
| `done {outcome, summary, result}` | Ends the run |

**Limits** (`step::limits`; the host's own, `sparksmith_generators::Limits::DEFAULT`, are unchanged):

| Bound | Value | Why |
|---|---|---|
| State | 24 KiB | Decoded and encoded every step: about 2.4 M fuel and 0.6 ms per kilobyte, measured |
| Event | 24 KiB | With the state it must fit the host's 64 KiB request; a view that would pass it is cut and flagged |
| Text field of a request | 16 KiB | Content stays with the host; a request names handles |
| Requests of one step | 256 | |
| Decisions in one `record` | 64; candidates 32; evidence 8 | |
| Names | 256 bytes; lists of names 64 | |
| Samples of one model request | 9 | |
| Fuel, memory | 500 M and 32 MiB a step | The host's, as for generators |

The host checks every output with `Output::check` before it acts on any request of it. An output that fails ends the run as failed, naming the bound.

## The files of a plugin

```
<id>/
  workflow.json            the manifest (below)
  <id>.wasm                the module; absent: the shipped steps module runs the manifest's steps
  method.md                the text an external agent gets as the MCP prompt
  harnesses/<name>/
    harness.json           the models it is for; the read entries a model request may use; the loop's settings
    policies.json          per decision kind: the methods in order, what lets an answer pass
    system.md              the system text of this harness's model requests
    prompts/<name>.md      one per model method
    schemas/<name>.json    the answers' shapes
    examples/…             worked examples a prompt names
    results.json           what the evaluation runner measured; written by the runner only
  data/
    items/<name>.json      chat item layouts
    …                      what every harness shares: maps, rule templates
```

**The manifest** keeps format 1 and gains four optional fields; `steps` becomes optional:

| Field | Type | Rule |
|---|---|---|
| `module` | `{file, sha256}` | A `.wasm` file directly in the folder. With it, `steps` and `outputs` are empty and the start inputs are all inputs |
| `decisions` | list of `{kind, title, verifiers?}` | At most 128 kinds, each once. A kind without verifiers has unverified answers |
| `harnesses` | list of names | At most 32 folder names, each once. With harnesses, `harness_profile` is refused: each harness carries its own loop settings |
| `fallback` | name | One of `harnesses`: what a model without a harness of its own runs on, with a warning. Absent: the workflow is not run on such a model |

**`harness.json`** (`plugin::HarnessFile`):

```json
{"format": 1, "name": "small-local", "title": "Qwen3.8 Flash Next",
 "models": ["RadixArk/Qwen3.8-Flash-Next-NVFP4"],
 "tools": ["assist.document_text", "assist.document_page"],
 "loop": {"surface_view": {"strategy": "input", "full_on_request": true},
          "reply_shape": {"strategy": "shorten", "reply_chars": 120000},
          "condense": {"strategy": "stubs-then-summary", "keep_rounds": 2, "bulky_chars": 1500,
                       "batch_chars": 12000, "trigger": 0.7, "target": 0.35, "window_tokens": 80000},
          "nudge": {"after_tokens": 250000}, "recover": {"repeat_limit": 3}}}
```

`models` are exact ids. `loop` is the object a harness profile holds today (`library/assist/harness/*.json`), without its `format` and `name`; the loop reads and checks it when a run starts.

**`policies.json`** (`plugin::Policies`), integers and text only, because the module gets it as canonical JSON (`Policies::canonical`):

```json
{"format": 1, "decisions": {
  "pin.direction": {
    "methods": [{"rule": "type-code-map"},
                {"model": {"prompt": "pin-direction", "schema": "direction", "samples": 3, "agree": 2}},
                "person"],
    "pass": ["direction-against-table"],
    "unverified": "mark",
    "batch": "kind",
    "attempts": 2}}}
```

Methods: `{"rule": id}`, `{"check": entry}`, `{"generate": {generator, verify}}`, `{"model": {prompt, schema, samples?, agree?, tools?}}`, `"person"`. `pass` names verifiers the manifest declares for that kind. `unverified` is `mark`, `ask` or `block`: the plugin's own policy, which the module carries out with the means the host has (the ledger's status; the engine's marks through ordinary entries). The host reads a policy only to check it against the manifest and to hand it to the module.

**`results.json`** (`plugin::Results`): `harness`, `model`, `context_tokens`, `vision`, `harness_digest`, `module_sha256`, `corpus`, `measured` (`YYYY-MM-DD`), `kinds` (kind → `{right, wrong, person, unverified}`), `dev` and `held` (`{cases, right}`), `medians` (`{requests, input_tokens, output_tokens, seconds}`).

**Which harness a run takes** (`plugin::select`, in this order): the one the person named for the connection; the first that lists the model's exact id, a person's own before the shipped; the fallback; none, and the workflow is not run. The fallback rule is the design's open decision A: if the founder decides otherwise, `Selected::Fallback` is the one place that changes.

**Whether a harness is tuned** (`plugin::standing`): `tuned` when its results name this model, the digest of the harness's files as they are now (`plugin::harness_digest`: every file but `results.json`, by path) and the module that would run; `changed` when results exist for the model but a file or the module differs; `unmeasured` otherwise. The card, the `/` row and Settings show this, never a claim in a file.

## Items

A layout (`items::ItemLayout`, `data/items/<name>.json`) stacks at most 8 parts, which do not nest; each part reads the item's data by JSON pointers.

```json
{"format": 1, "name": "pins", "title_at": "/title",
 "parts": [
   {"part": "table", "at": "/rows", "key": "number", "select": "many", "columns": [
     {"id": "number", "title": "№", "kind": "text"},
     {"id": "direction", "title": "Dir", "kind": "choice", "editable": true,
      "options": ["input", "output", "bidirectional"]},
     {"id": "source", "title": "Source", "kind": "evidence"},
     {"id": "state", "title": "State", "kind": "state"}]},
   {"part": "pinmap", "at": "/package", "rows_at": "/rows", "key": "number"},
   {"part": "excerpt", "at": "/open/source", "value_at": "/open/direction"}],
 "actions": [{"id": "confirm", "title": "Confirm the open rows"},
             {"id": "continue", "title": "Continue", "primary": true}]}
```

| Primitive | Reads | The person's answer |
|---|---|---|
| `text` | A line of text | — |
| `fields` | An object; each field by its id | `fields` |
| `table` | A list of row objects; a row's `detail` is an evidence object shown under it | `cells`, `chosen` |
| `options` | A list of `{value, title, evidence, preview?}` | `chosen` |
| `excerpt` | An evidence object, and optionally the value it speaks for | — |
| `preview2d`, `preview3d` | A handle, or handles drawn over each other | — |
| `pinmap` | A package handle and the rows that colour its pins | `chosen` |
| `diff` | Two values or handles | `chosen` (`left` or `right`) |
| `progress` | A list of `{title, done, total, state}` | — |
| `ledger` | Nothing: the host's ledger | — |

Column and field kinds: `text`, `number`, `choice` (with `options`), `state` (`ok`, `check`, `open`) and `evidence`; only the first three may be `editable`. An evidence object is the wire's (`source`, `reference`, `page`, `location`, `quote`). The app checks each changed value against its kind before the plugin sees it. The answer (`items::ItemAnswer`: `fields`, `cells`, `chosen`) reaches the module as the `values` of an `answer` event, with the action's id as `action`.

A primitive the app does not have fails the layout's load check by name, and the plugin is listed as unavailable with the reason. Every primitive has a text form for a client without the window; slice E3 writes them beside the widgets.

## The run record

A run's record is JSON lines in the recording format the loop already writes (`crates/assist/src/model/record/trace.rs`), with one more row per step:

```json
{"record": "step", "n": 4, "event": {"reply": {"…": "…"}}, "state_sha256": "…",
 "requests": [{"call": {"…": "…"}}], "fuel": 2178555, "ms": 1.4}
```

The first row names the plugin's id, version and digest, the module's hash, the harness and its digest, and the model id. Model replies and calls keep their rows. A replay feeds the `event` of each step row to the module and must get the same `state_sha256` and `requests`; it calls no model and no entry.

## What each slice after this one owns

| Slice | Owns | Does not touch |
|---|---|---|
| E1 host loop | `crates/assist/src/engine/` (new): driving `step`, carrying out requests, the ledger and blob store, harness selection at run start, the step rows of the record, the conversion of replies to canonical views. `crates/generators`: the description check accepts a plugin without `generate-part`; `generate_raw` gets a name of its own | The wire types; the item layouts |
| E2 `steps` module | `generators/steps/` or a like folder for the module's source; the shipped bundle; `crates/assist/src/workflow/runner.rs` (deleted when the tests pass on the module) | `step.rs` |
| E3 items | `crates/ui/src/chat_cards.rs` and a file beside it for the new primitives; `apps/sparksmith/src/workflow_cards.rs`; the text forms | The layout types, except to add a primitive with its check |
| K0 translator as entries | `crates/kicad`, `crates/automation/src/kicad_import.rs`, `kicad_models/`, the catalog | Everything above |
| T1, T3 | The bench (`tools/agent-bench`), `Results` writing, the card's tuned line | The wire |

A slice that needs a wire or file-format change makes it here first, with its test, and says so in its report.
