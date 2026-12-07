# Decision engine: the contract

The contract of the [design](design/decision-engine.md) (slice E0), with the host loop that keeps it (slice E1). This is what the other slices build against: the wire of a plugin's `step`, the files of a plugin and its harnesses, what a plugin contributes to the app, the items it shows, and the run record. Where this file and the design differ, this file holds.

## Words

| Word | Meaning |
|---|---|
| Plugin | A workflow folder: a full harness for one task. Every workflow is one |
| Module | The plugin's WebAssembly file: its logic. One capability, `step`, effect `none`, no imports, at most 4 MiB. A workflow without one runs its manifest's `steps` on the app's step runner |
| Harness | A folder of data under `harnesses/`, tuned for the models its `harness.json` lists: prompts, policies, schemas, examples, tool selection, loop settings, and the measured results |
| Step | One call of the module: `step(state, event) → (state, requests)` |
| State | The plugin's own canonical JSON text, opaque to the host, at most 24 KiB. It holds what is open, never content or settled decisions |
| Handle | Text naming something the host keeps: a call's reply, a model answer, a document page (`blob:17`), issued by the host and opaque to the plugin; or a draft (`draft:26`) or a published footprint revision (`footprint:31@1`, from the ids a generator's report gives), which the app's views draw |
| View | The parts of a reply a request asked to see, as canonical JSON text |
| Decision | A question, candidates with evidence, and its answer once it has one |
| Ledger | The run's decisions, kept by the host; the plugin appends with `record` |
| Item | Something a plugin shows: a layout of the app's components and the plugin's data, drawn by the app |
| Place | Where an item is drawn: the conversation, its own window, or a place a plugin contributes (a panel, a Browser section) |
| Contribution | What a plugin adds to the app beside its offer in the chat: a command, a tool, a panel, a Browser section, a check, an importer, an exporter, a resident run |
| Signal | Something that happened in the app that a run asked to be told of |

## Where each thing is defined

| Thing | Type | File | Checked by |
|---|---|---|---|
| The wire of `step` | `step::{Event, Request, Output, Decision, Waits, …}`, `step::limits` | `crates/generator-abi/src/step.rs` | `Output::check`, `Decision::check`, `step::read`; tests there |
| The manifest's plugin fields | `Workflow::{module, decisions, harnesses, fallback, contributes}` | `crates/automation/src/workflow/mod.rs`, `plugin.rs` | `Workflow::check` |
| A contribution | `plugin::{Contribution, ContributionKind}` | `crates/automation/src/workflow/plugin.rs` | `Workflow::check` |
| `harness.json`, `policies.json`, `results.json` | `plugin::{HarnessFile, Policies, Results}` | same | each type's `parse` |
| Which harness a model gets; whether it is tuned | `plugin::{select, Selected, standing, Standing, harness_digest}` | same | tests there |
| An item's layout, its answer, a drawing | `items::{ItemLayout, Part, ItemAnswer, Pointer, Drawing}` | `crates/items/src/lib.rs` (`sparksmith-items`, re-exported as `workflow::items`) | `ItemLayout::check`, `Drawing::check` |
| What a plugin is written with | `sparksmith_generator_sdk::step::{Plugin, export_plugin!}` (the SDK's feature `step`) | `crates/generator-sdk/src/step.rs` | the fixture |
| One step of a module; a harness plugin's description | `Loaded::step`, `Loaded::describe_harness`, `validate::harness_description` (the host's feature `step`) | `crates/generators/src/lib.rs`, `validate.rs` | tests of the engine |
| A run and the loop that drives it | `engine::{Run, Stepper, Host, start, resume, replay}` | `crates/assist/src/engine/run.rs`, `drive.rs`, `store.rs`, `view.rs` | `engine/tests.rs` |
| A plugin's files; the app as the host | `engine::{Bundle, Harness, Chosen, Person, PluginRun, run_plugin, resume_plugin}` | `crates/assist/src/engine/bundle.rs`, `host.rs` | `crates/assist/src/tests/plugin_run.rs` |
| The part-design plugin | `sparksmith-gen-part-design` and its bundle (manifest, method, harnesses), with the module committed in the bundle, and its corpus cases (`cases/<id>/`: `case.json` with the truth, the made-up datasheet's text in `pages.json`, a scripted model's answers in `answers.json`) | `plugins/part-design/` (the crate and the cases), `library/assist/workflows/part-design/` (the bundle the library ships) | `crates/assist/src/tests/part_design.rs`, which also runs the cases through the bench with its oracle as the person; `cargo xtask generators check` holds the module to its source and the manifest to the module's hash |
| A run's folder as one timeline; its problems sorted into kinds | `engine::inspect::{inspect, Inspection, Problem}`, `engine::faults::{Rules, sort_run, sort}`; the rules in `library/assist/faults.json` and a bundle's `data/faults.json` | `crates/assist/src/engine/inspect.rs`, `faults.rs`; the commands in `apps/sparksmith-cli/src/run_inspect.rs` | `crates/assist/src/engine/lab_tests.rs` |
| A test plugin | `sparksmith-gen-step-fixture`: a toy part design; its built module is committed and loaded by the tests as data | `crates/step-fixture/` | `cargo xtask generators check` holds the module to its source |

`step.rs` is behind the ABI crate's feature `step`, and so are the SDK's and the host's parts for harness plugins. A harness plugin and its host turn the feature on and a generator module leaves it off. That keeps the shipped generator modules the bytes they are: without the feature gate the same 20 modules build about 3.3 KB smaller each, and `cargo xtask generators check` refuses them.

A plugin crate is named `sparksmith-gen-…` and depends on the SDK and the ABI alone (`cargo xtask layers`); it derives serde's traits through the SDK's re-export (`#[serde(crate = "sparksmith_generator_sdk::step::serde")]`). No crate links a plugin: a module is loaded as data.

## The wire

The host calls `sparksmith_invoke` with the ABI's own `Invoke`: `capability: "step"`, and two text parameters, `state` (empty at the start) and `event` (a canonical `step::Event`). `step::invoke` builds it and `step::read` reads it, on both sides. The reply is a status byte and the canonical `step::Output {state, requests}`. A module built on another version of the step wire, which cannot read an event this host writes, is refused as `plugin.step_wire`: the message names the module, its version and ABI and the field it does not know (`field`), and says to rebuild it with this version's SDK.

**Rules both sides keep:**

1. One event per step. The host delivers events one at a time, in the order they arrive.
2. Everything is canonical JSON: sorted keys, no spaces, integers and text only. JSON of another shape (a command's parameters, a view, an item's data, the inputs) travels as **text holding canonical JSON**. A number that is not an integer reaches a plugin as text in its shortest decimal form (`"1.68"`); the host converts replies so before it builds a view. No float is ever in a module. A plugin gives an entry a length as text with its unit (`"0.95mm"`), which the surface's lengths read; a model's answer kept as a handle carries its decimals as text too, and a length field reads text without a unit as millimetres.
3. A request that takes an answer has an `id`, unique among the run's open requests. `call`, `data`, `model`, `decide`, `sub` and an item that waits `once` are answered by exactly one event. An item that stays `open` and a `listen` are answered by any number of events, until the plugin ends them with `close`. Requests of one step may be carried out at once.
4. `record`, `checkpoint`, `close`, `done` and an item that does not wait take no answer. `done` is the step's last request and nothing may be open after it.
5. An `item` request with the id of an item that is still open replaces that item's data and place.
6. On `cancel` the plugin answers with `done`; the host gives up what was open and delivers none of its replies. A reply nothing waits for changes nothing.
7. On `resume` the plugin says again every open request, from the state alone, and changes nothing. The host needs to keep only the state and the record.
8. A run with nothing open and no `done` has stopped by mistake; the host ends it as failed and says so. A run that only waits has a `listen` open. A plugin that gets the same answer in the same state a second time would go round for ever; the host ends that run as failed too (the answer is compared without what the host numbers afresh: handles, the revision, a model request's usage).
9. The plugin's logic never depends on a model's name. What differs per model is the harness's data, which reaches the plugin as `start`'s `policies` and through `data` requests.

**Events** (`step::Event`):

| Event | Carries |
|---|---|
| `start` | `inputs` (text: the run's inputs by name; a `files` input is a list, never a path: each PDF an attached document `{title, pages}`, any other file one the run holds `{title, handle, media_type, bytes}`, its type read off its content and bounded by it, an SVG at most 1 MiB and a PNG 16 MiB), `policies` (text: the selected harness's `policies.json`), `host {window, vision}`, `via` (what started the run: empty for the chat, else a contribution's id) |
| `reply` | To `call` or `data`: `handle`, `view` (text: an object from each `want` pointer to what it reads; a `*` segment of a pointer reads every element of a list, so `/rows/*/name` is the list of the rows' names), `cut`, `revision?`, `refusal? {code, message}` |
| `model` | To `model`: `answers` (one text per sample that fits the schema; the empty text for an answer too large for the event, which the plugin reads through its handle), `handles`, `refusals` (samples that did not fit, with where they broke), `usage`, and `samples`: each sample's usage in the order asked, so a vote's cost is known per sample |
| `answer` | To `decide`, or to an item that waits `once`: `action`, `values` (text: `{"value": …}` for a decision; an `ItemAnswer` for an item) |
| `input` | To an item that stays `open`: one thing the person did in it. `action` (an action's id, or the id of the part that changed), `values` (text: an `ItemAnswer` holding that one change) |
| `signal` | To `listen`: `name`, `values` (text) |
| `changed` | The document moved by another hand: `revision`; `touched`, each object added, changed or removed as its collection's path and its id (`/drafts/26`), at most 64; `more` when that is not all of them or the host cannot say which. Sent to every run, without a `listen`, before the next event |
| `child` | To `sub`: `outcome`, `result` (text), `ledger` (handle) |
| `cancel`, `resume` | Stop; the host restarted |

**Requests** (`step::Request`):

| Request | The host does |
|---|---|
| `call {id, entry, params, want, dry_run}` | One `Surface::call` as the run's caller, under the run's grant, in the run's turn: any entry of the surface. The plugin has no rights of its own. In `params`, an object `{"$ref": handle, "at"?: pointer}` is replaced by what the handle holds (at the pointer, read as a `want` pointer is) before the call: how content too large for a request, such as a model's answer, is passed on |
| `data {id, file, want}` | Reads a file of the bundle (`data/…`) or of the selected harness (`harness:…`), JSON or text. `file` may also be a handle the run holds (a reply, a model's answer) or `ledger:`, the run's own ledger as `{"decisions": […]}`: another view of what the host keeps |
| `model {id, prompt, values, context, schema, tools, samples}` | One request to the run's model: the harness's `prompts/<prompt>.md` with `{{name}}` placeholders filled from `values` (and `{{step}}`, the name the answer is given under, and `{{fields}}`, the answer's fields as the schema describes them), the `context` handles attached as untrusted data, the harness's `system.md` as the system text, and the answer held to `schemas/<schema>.json` (a workflow `Output` shape, checked with `Output::check_value`). The model answers through `assist.step_result`. `tools` empty: one request, which is the answer, and the model can call nothing else; when that answer is refused for its form (each problem names what to change: the field to remove, add or give otherwise), one more request in the same conversation lets the model send it corrected. An answer cut off at the output limit is refused as that, and the plugin's next attempt is told so. Otherwise the model may read through those entries, each of which the harness's `tools` must list, until its answer fits. Either way it can edit nothing |
| `item {id, layout, data, waits, place}` | Draws the layout `data/items/<layout>.json` with this data at `place`. `waits` is `no`, `once` or `open` |
| `decide {id, decision, recommended}` | Draws the decision as the standard options item |
| `sub {id, plugin, inputs}` | Runs another plugin as a child, under the smaller of the two reaches |
| `listen {id, signals}` | Tells the run of these signals as they happen ([signals](#signals)) |
| `close {id}` | Ends an open item or a listen |
| `record {decisions}` | Appends to the ledger, replacing decisions of the same id |
| `checkpoint {label}` | Closes the run's undo step and opens the next under this label |
| `done {outcome, summary, result}` | Ends the run |

**Limits** (`step::limits`, and the host's `sparksmith_generators::Limits::DEFAULT`):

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
| Module | 4 MiB (a generator's: 1 MiB) | A step plugin is a whole harness; chosen by the module's declared `step`, never its name (`Limits::step_module_bytes`) |

The host checks every output with `Output::check` before it acts on any request of it. An output that fails ends the run as failed, naming the bound.

Requests of one step are carried out in the order given and answered in that order. A reply that arrives after Stop is not delivered. What the last step asks for beside `done` and takes no answer (an item closed, a last item shown, an undo step named) is still carried out.

### Signals

A signal has a name and values. The host has the list; a `listen` or a contribution naming a signal the host does not have is refused by name. The first set, which the slices that serve them (X2 in the design) may extend:

| Signal | When | Values |
|---|---|---|
| `selection` | The person's selection changed | `objects` (ids), `workspace` |
| `workspace` | The person moved to another workspace | `workspace` |
| `project.opened`, `project.saved`, `project.closing` | As named | `revision` |
| `issues` | The Issues list was recomputed | counts by severity |

A signal is told once per window frame at most, with the latest values. `changed` is not a signal: every run gets it.

## The files of a plugin

```
<id>/
  workflow.json            the manifest (below)
  <id>.wasm                the module; absent: the app's step runner runs the manifest's steps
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
    items/<name>.json      item layouts
    …                      what every harness shares: maps, rule templates
```

**The manifest** keeps format 1 and has five optional fields beside a workflow's; `steps` is optional:

| Field | Type | Rule |
|---|---|---|
| `module` | `{file, sha256}` | A `.wasm` file directly in the folder. With it, `steps` and `outputs` are empty, the start inputs are all inputs, and `harnesses` names at least one: the prompts and policies are a harness's files |
| `decisions` | list of `{kind, title, verifiers?}` | At most 128 kinds, each once. A kind without verifiers has unverified answers |
| `harnesses` | list of names | At most 32 folder names, each once. With harnesses, `harness_profile` is refused: each harness carries its own loop settings |
| `fallback` | name | One of `harnesses`: what a model without a harness of its own runs on, with a warning. Absent: such a model runs on the app's generic default, with the same warning |
| `contributes` | list of contributions | [Contributions](#contributions) |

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

`models` are exact ids. `loop` is the object a harness profile holds (`library/assist/harness/*.json`), without its `format` and `name`; the loop reads and checks it when a run starts.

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

**`results.json`** (`plugin::Results`): `harness`, `model`, `context_tokens`, `vision`, `harness_digest`, `module_sha256`, `corpus`, `measured` (`YYYY-MM-DD`), `kinds` (kind → `{right, wrong, person, unverified}`), `dev` and `held` (`{cases, right}`), `medians` (`{requests, input_tokens, output_tokens, seconds}`), and `branches`: the same medians by the path a case took, with the cases on each (part design: `generator`, `from-drawing`, `reused`).

**Which harness a run takes** (`plugin::select`, in this order). No model is refused.

| | Harness | The card says |
|---|---|---|
| 1 | The one the person named for the connection | Its standing (below) |
| 2 | The first that lists the model's exact id, a person's own before the shipped | Its standing |
| 3 | The `fallback` | "Not tuned for your model; runs on the harness made for …" |
| 4 | The app's generic default: the loop settings the app ships for any model, with the prompts, schemas and policies of the first harness the manifest lists. A workflow without harnesses runs on the app's default alone | "Not tuned for your model" |

`Selected::warns` is true for 3 and 4; the result repeats the warning.

**Whether a harness is tuned** (`plugin::standing`): `tuned` when its results name this model, the digest of the harness's files as they are now (`plugin::harness_digest`: every file but `results.json`, by path) and the module that would run; `changed` when results exist for the model but a file or the module differs; `unmeasured` otherwise. The card, the `/` row and Settings show this, never a claim in a file.

## Contributions

`contributes` lists what a plugin adds to the app beside its offer in the chat (`plugin::Contribution`):

```json
{"contributes": [
  {"kind": "command", "id": "renumber", "title": "Renumber designators", "workspace": "schematic", "key": "Ctrl+Alt+R"},
  {"kind": "tool", "id": "teardrops", "title": "Teardrops", "workspace": "pcb"},
  {"kind": "panel", "id": "budget", "title": "Power budget"},
  {"kind": "check", "id": "decoupling", "title": "Decoupling", "signals": ["changed"]},
  {"kind": "importer", "id": "netlist", "title": "Netlist", "extensions": ["net"]}]}
```

| Kind | In the app | For the plugin |
|---|---|---|
| `command` | The palette and the menus, with a key the person can change | Choosing it starts a run; `start.via` is its id |
| `tool` | A ribbon tool of its workspace, with its options beside the canvas | Choosing it starts a run. Its id is a place for the tool's options. In an item there, a `canvas` whose handle is `editor` stands for the editor's own canvas: its drawing is drawn over the design, and with `pointer` each press, drag and release on the design reaches the run while the tool is active |
| `panel`, `browser` | A panel beside the canvas; a section of the Browser | A place: an item names it in `place` by the contribution's id |
| `check` | Its findings in Issues | A run started by its signals, which reports findings through an entry |
| `importer`, `exporter` | File › Import and a dropped file; File › Export | A run with the file as its input |
| `resident` | Nothing by itself | A run started by its signals, which stays with a `listen` open |

Rules of the file: ids are unique in the plugin, and the app knows a contribution as `<plugin id>.<id>`; `workspace` is `part`, `schematic` or `pcb`; only a command or a tool has a `key`; an importer or exporter, and nothing else, has `extensions`; a check or a resident run, and nothing else, has `signals`.

Every contribution is a run of the same `step`, through the same requests. This version reads and checks `contributes`; the design's slices X1 to X6 serve the kinds, and until then the app lists a plugin's contributions as not yet available and runs its chat part.

## Items

A layout (`items::ItemLayout`, `data/items/<name>.json`) is a tree of the app's components. Containers hold other parts, in any arrangement, at most 6 deep and 256 parts in all. Each part reads the item's data by JSON pointers. A part the person answers through has an `id`.

```json
{"format": 1, "name": "pins", "title_at": "/title",
 "parts": [
   {"part": "table", "id": "pins", "at": "/rows", "key": "number", "select": "many", "columns": [
     {"id": "number", "title": "№", "kind": "text"},
     {"id": "direction", "title": "Dir", "kind": "choice", "editable": true,
      "options": ["input", "output", "bidirectional"]},
     {"id": "source", "title": "Source", "kind": "evidence"},
     {"id": "state", "title": "State", "kind": "state"}]},
   {"part": "row", "parts": [
     {"part": "pinmap", "id": "map", "at": "/package", "rows_at": "/rows", "key": "number"},
     {"part": "excerpt", "at": "/open/source", "value_at": "/open/direction"}]}],
 "large": [
   {"part": "row", "parts": [
     {"part": "table", "id": "pins", "at": "/rows", "key": "number", "columns": ["…"]},
     {"part": "tabs", "id": "side", "tabs": [
       {"id": "page", "title": "Datasheet", "parts": [{"part": "excerpt", "at": "/open/source"}]},
       {"id": "package", "title": "Package", "parts": [
         {"part": "canvas", "id": "footprint", "at": "/footprint", "overlay_at": "/marks", "select": "one"},
         {"part": "preview3d", "at": "/body"}]}]}]}],
 "actions": [{"id": "confirm", "title": "Confirm the open rows"},
             {"id": "continue", "title": "Continue", "primary": true}]}
```

| Component | Reads | The person's answer |
|---|---|---|
| `stack`, `row`, `grid`, `section` | Containers: under each other, beside each other, in columns, under a title that folds | — |
| `tabs` | A container showing one tab at a time | `chosen`: the tab |
| `each` | A container that repeats its parts for every element of a list; pointers inside read the element | — |
| `text` | A line of text; `style` is `body`, `heading`, `note` or `code` | — |
| `fields` | An object; each field by its id | `fields` |
| `table` | A list of row objects; a row's `detail` is an evidence object shown under it; with `tree`, a row's `children` are rows under it | `cells`, `chosen` |
| `options` | A list of `{value, title, evidence, preview?}` | `chosen` |
| `excerpt` | An evidence object, and optionally the value it speaks for | — |
| `image` | A handle to a picture the host holds | — |
| `preview2d`, `preview3d` | A handle, or handles drawn over each other | — |
| `canvas` | A handle to a draft or a region of the design (or `editor`, in a tool's item: the editor's own canvas), live and navigable as in the editor; a drawing over it | `chosen`: objects; with `pointer`, each press, drag and release |
| `pinmap` | A package handle and the rows that colour its pins | `chosen` |
| `diff` | Two values or handles | `chosen` (`left` or `right`) |
| `chart` | Rows as bars, lines or points: the `x` column and the `y` columns | `chosen`: the row |
| `drawing` | A drawing (below) | `chosen`: a shape's id |
| `progress` | A list of `{title, done, total, state}` | — |
| `ledger` | Nothing: the host's ledger | — |
| `button`, `separator` | One of the item's actions, placed in the layout; a line | The action |

Column and field kinds: `text`, `number`, `choice` (with `options`), `toggle`, `state` (`ok`, `check`, `open`), `evidence`, `object` (the id of something in the design; choosing it selects it in the editor) and `link` (an `http` or `https` address, shown as its host; the person's click opens it in their own browser, and the app never fetches it); only the first four may be `editable`. An evidence object is the wire's (`source`, `reference`, `page`, `location`, `quote`).

**The answer** (`items::ItemAnswer`): `fields` (by field id, which is unique in the item), `cells` (`{part, row, column, value}`), `chosen` (part id → what is picked; inside an `each` the part id is followed by `/` and the element's index) and `pointer` (`{part, phase, at, hit, keys}`: the point in the design's nanometres, snapped as the editor snaps, and the objects under it). The app checks each changed value against its kind before the plugin sees it. For an item that waits `once`, the whole answer comes as the `values` of an `answer` event with the action's id. For one that stays `open`, each change comes by itself as an `input` event.

**A drawing** (`items::Drawing`) is what a plugin gives where no component shows what it means: a diagram, a waveform, marks over a canvas. It is typed shapes (`line`, `path`, `circle`, `arc`, `label`) with integer coordinates, each in a role of the theme (`ink`, `muted`, `accent`, `ok`, `warn`, `error`, `first`, `second`), at most 4096 shapes. The app draws it with its own renderer, font and colours. A shape with an `id` can be chosen.

**The components the app draws** (`sparksmith_ui::items`, `items::show`): the containers, `text`, `fields`, `table`, `options`, `excerpt`, `progress`, `ledger`, `button` and `separator`, with the toolkit's containers and fields and the app's one list table (`sparksmith_ui::list`), so a table's keys are the app's keymap: Enter or F2 edits a cell, Tab commits it and moves to the next editable one, Esc cancels, and a click edits an editable cell. `excerpt` shows the cited page beside its value, else the citation and the quoted words; in a run's block the page is the document the run was given that the evidence names (`reference`, the document's title, and the 1-based `page`), rendered off the UI thread; an evidence object reads as "p.26 Table 2-3 · esp32-s31.pdf" (`page`, `location`, `reference`); `progress` has Stop, `ledger` Reopen. A value is checked against its kind when it is committed; refused text stays marked under its field or row and is never answered. An item that waits `once` gathers its changes and answers with an action; Enter takes the primary action when no field or table holds the keyboard. One that stays `open` returns each change as an input, keeps its tabs, folds and cursor when its data is replaced, and is read-only once closed, saying why. The views draw what the item's data names with the app's own renderers, through the window's items host (`items::Host`, the app's `AppItemsHost`): `pinmap` paints the package with the pin-mux panel's package view, each pin in its row's state, and a click or the arrows choose a pin; `preview2d` draws a draft's footprint or symbol with the Place palette's thumbnail painters, two candidates over each other in the theme's first and second colours with a legend; `preview3d` shows a component draft's body turning in the palette's part preview; `image` shows a picture the host holds, or an evidence object's page; `diff` sets two values key by key, the differing rows marked, or two candidates side by side, and answers the side picked; `drawing` paints typed shapes in the theme's roles (a filled outline exactly, by the triangulation Layout fills copper with) and answers the shape chosen; `chart` builds its rows as bars, a line or points with the same shape painter and answers the row chosen; `canvas` shows a draft's footprint at a view the person pans and zooms (wheel, drag, `+`/`-`, arrows, `0` fits), the plugin's overlay drawn over it in nanometres, picks objects and, with `pointer`, reports each press, drag and release. A view that moves its choice with the arrows keeps them while it has the keyboard, and in the item's own larger window its picture takes the room there. A layout naming a component the contract does not know is refused by name, and its plugin is listed as unavailable with the reason. The step fixture's `show` input (a layout of its bundle and the data) shows any item through the run block and ends the run with the answer, so each view is tested end to end in the whole app: drawn, answered through what AccessKit names, and the answer read back from the run's record.

**The text form** of an item (`workflow::text_form`), for a client without the window, is drawn from the same layout and data with the same words for values (`items::shown`, `items::state_word`): containers' parts in order under their titles, an `each` once per element; `fields` and `options` as the question with what each answers by; a `table`'s open and to-check rows with the settled ones counted and its editable columns with what they take; an `excerpt` as its citation and quote beside its value; `progress` and the ledger as counts; a view as a note that it needs the window; the actions last, the primary marked.

**Where an item is drawn** (`place`): `chat`, in the run's block of the conversation; `window`, larger, in a pane over the canvas; or the id of a panel or Browser section the plugin contributes. Every item in the conversation has Larger, which opens it in that pane; Back to the chat or Esc (once no field of the pane is being typed in) puts it back. The pane is part of the app's one window, never a window of its own, and shows the layout's `large` arrangement when it has one, else `parts` with the pane's room. The item is one item wherever it is shown, drawn in one place at a time: one data, one state, one answer.

**Items stay.** Every item is a row of the run record with its data, and the conversation draws it again from the record. An item that was answered shows its answer and is read-only ("Answered: continue"). An item whose run ended before it was answered, or whose draft or document is gone, is read-only and says why ("This run was stopped", "This run has ended", "This run failed", "This run is not running").

**A run is one block of the conversation** (`apps/sparksmith/src/run_blocks.rs`). A chat workflow whose manifest names a module runs on `engine::run_plugin` on the run's thread (`apps/sparksmith/src/assistant/plugin_worker.rs`); a workflow without one runs on the steps runner with its cards. The chat is the run's `Person`: the window learns the run from the record's step rows alone, the same rows a finished run is read back from, and a wait waits for an answer in an item or Stop. While the run goes the block is open: every step in order, the items that wait, and Stop. When it ends the block folds to the `done` summary with Undo run, which takes back each of the run's undo steps (its first turn's and one per `checkpoint`) while the design stands where the run left it. Opened, it shows every step: each item (a decision as the standard options item, answered with `choose` and `{"value": …}`), each model request with its prompt, values and context and what it answered, each call with its input and reply. A child run is a block inside its parent's. The chat's model is told only that the run started, then its summary and its result.

**Run limits.** A plugin run takes at most a number of steps and keeps at most a number of MiB of content behind handles (replies, model answers and files read, counted as JSON). Past either it ends failed, naming the limit, its value and Settings › Plugins; nothing panics and nothing kept is cut. The values are the person's, set per plugin in Settings › Plugins and stored by plugin id in `<config>/assist/settings.json` (`settings::PluginLimits`): 10,000 steps and 64 MiB unless the person sets others, from 100 to 1,000,000 steps and from 1 to 1,024 MiB. The run reads them when it starts or goes on after a restart (`RunConfig::plugins`); they are never kept with it. A plugin cannot set or raise its own: its manifest and its harness policies have no field for them and refuse one. The largest runs measured on 5 December 2026 took 99 steps and kept 0.94 MB (part design) and 41 steps and 0.71 MB (the KiCad import of a 60-part board).

## The run record

A run's record is JSON lines in the recording format the loop already writes (`crates/assist/src/model/record/trace.rs`), with one more row per step:

```json
{"record": "step", "n": 4, "event": {"reply": {"…": "…"}}, "state_sha256": "…",
 "requests": [{"call": {"…": "…"}}], "fuel": 2178555, "ms": 1.4}
```

A run that is given a folder keeps two files there after every step: `record.jsonl`, these rows, and `run.json`, what a host needs to go on after a restart: the plugin's id, version and digest, the module's hash, the harness and its digest, the model id, what started the run and its inputs, and the run itself (the state, what is open, the ledger, the content behind handles). A run goes on only on the plugin, module, harness and model it started with.

The record's rows (`engine::measure::{RunRow, ModelRow, EndRow}`, `engine::StepRow`), each named by its `record` field:

| Row | When | Holds |
|---|---|---|
| `run` | First | The arm: plugin, version, bundle, module and harness by hash, the model, its declared capabilities, and when configured the connection's default `reasoning` level and `reasoning_sent` fields |
| `step` | Each step | The event, the requests, the state's hash and size, fuel and time |
| `model` | Before the step that answers a model request | The prompt, schema, samples, values and the context's hashes; every answer whole and where the others broke; the usage, per sample too, and the reasoning (tokens/chars, plus `reasoning_level` and `reasoning_sent` when resolved); the time; whether the cache answered it; `sent_chars`, the filled prompt and context sent; and `turns`, each sample's conversation (`engine::Turn`): every request sent with why it stopped, its tokens (cache written, cache read and `reasoning_tokens` apart), its time and the tools it called (`name!` refused), the calls refused or not run with what the model read back (at most 16, each cut to 2,048 characters), each condensing, and why the conversation ended |
| `end` | Once the run stops, whoever stopped it | The outcome, who ended it (`plugin`, `host` or `waiting`), the plugin's summary or the host's reason in its words, the steps, the wall time, the tokens of every request with cache written and read, and the run's warnings. A run that stopped before its first step (a document it could not attach) writes the `run` row and this one, so it too says what ran and why it ended. A run resumed after a restart appends; its last `end` row holds |

The app keeps each chat run in its data folder (`runs/run-<started>-<n>/` under `UserDirs::data_from_env`: `$XDG_DATA_HOME/sparksmith`, `~/Library/Application Support/sparksmith`, `%LOCALAPPDATA%\sparksmith\data`), never in the project or a repository, since the record holds the model's replies; beside the two files it writes `items.json`, the plugin's title and every item layout of the bundle by name, so the run's items draw the same after the bundle changed or was removed (`RunBlock::from_folder`). A replay feeds the `event` of each step row to the module and must get the same `state_sha256` and `requests`; it calls no model and no entry.

## The bench

Measuring a harness on a corpus (`crates/assist/src/engine/bench.rs`, slice T1).

**A case** is a folder with `case.json` and the files its inputs name:

```json
{"id": "tlv757-dbv", "split": "dev",
 "inputs": {"datasheets": ["tlv757p.pdf"], "part": "TLV75733PDBVR"},
 "truth": [
   {"decision": "package/generator", "value": "tabbed", "source": "the drawing, p.31"},
   {"decision": "pin/*/function/*/direction", "value": "input", "source": "vendor pin data"},
   {"decision": "package/pitch", "value": "950000", "tolerance": 1000, "source": "p.31"}]}
```

`split` is `train` (what a harness is tuned on), `dev` (what a change is judged on) or `held` (what nobody tunes on). A truth names a decision by its id, where `*` stands for one segment; the first that fits holds. `tolerance` is for whole numbers. An optional `"reasoning": {"<prompt>": "off"|"low"|"medium"|"high"}` map overrides the reasoning level for named prompts (taking precedence over the policy method's `reasoning`, the harness `loop.reasoning`, and the connection default).

A case whose run ends before its first step (its files cannot be attached, for example an image-only datasheet for a model without vision) keeps a record of its `run` and `end` rows only; it is scored `failed` with the host's reason (`why`) and nothing spent, and the corpus goes on.

**A mark** per decision with a truth (`bench::mark`): `person` when the person answered it, `unverified` when no verifier passed, else `right` or `wrong` against the truth. A case is right when its run ended made, every truth has its decision, and none is wrong or unverified. The bench's person (`bench::Oracle`) answers a decision that reaches it with the truth, so the run goes on. An item that waits is answered when its data names the decision it stands for (`"decision": id`): with the action whose id is that decision's truth. An item the oracle cannot answer leaves the run waiting. With `--answers recommended` (headless measurement only; the app never answers for the person) it answers every card as the card recommends itself and never with the truth: a decision with its recommended value (the first candidate when that is none of them), an item that waits with its layout's primary action and nothing changed. A decision answered so still counts as `person`. Either way each case's score keeps the cards that came up, in order, with what was chosen and where the answer came from (`cards`: `truth`, `recommended`, `first`, `primary`, `none` for a card left unanswered, or `stall` for one that came back unchanged more than five times: answered no more, it leaves the run waiting, so a loop cannot spend the run's steps).

**The results** (`bench::results`, `write_results`) are the harness's `results.json`: the counts per decision kind over the `dev` and `held` cases, both splits' totals, the medians per case and per path (the `path` of a run's `done` result), the model as declared, the harness's digest, the module's hash, and the corpus's id with the digest of its case files. `bench::table` prints one line per `train` and `dev` case and only the total of `held`.

**The command** runs a corpus on a configured model: `sparksmith plugin-bench WORKFLOW --corpus DIR --out NEW_DIR [--harness NAME] [--cache DIR] [--write-results yes] [--answers truth|recommended] [--record FILE]`, with the model options of `design-part`. Each case runs on a project of its own; its run (`run.json`, `record.jsonl`), its score (`score.json`) and the project the run left, drafts included (`project.sparksmith`, for a check of the part itself) are kept under `NEW_DIR/<case id>/`. It prints the table and the results, and with `--write-results yes` writes `results.json` into the harness that ran (a person's own harness in their folder, else the plugin's). `--record FILE` also writes every model request's reply to FILE, to read what a model actually sent. Nothing is uploaded.

**The cache** (`bench::ModelCache`, `FolderCache`, which keeps each answer with its `turns`): a run given one answers a model request from it when the model, the system text, the prompt file, the values, the context, the schema, the tools and the number of samples are the same as for a request asked before. After a change to a prompt or a policy, a corpus run asks the model only for the requests that changed.

## Inspecting a run

`engine::inspect::inspect(folder, options)` reads a run's folder (an app run's or a bench case's) into one `Inspection`, a timeline the app can show and the command prints. It joins the record, the kept run (the ledger, what was open, the content behind handles) and the bench's `score.json` when there is one:

- **The arm**: plugin, version, harness and module by hash, the model, and what the start told the plugin of the host (vision, window). **The subject**: the bench case, else the run input a plugin's fault rules name (`subject`), else its first text input.
- **Each step**: its stage (the model prompt the step asks or answers, else the last one asked; `start` before any), the event in one line, each request in one line, the model request its event answers (prompt, schema, samples, the how-manieth ask of that prompt, its values as excerpts and their size, its context, the characters sent, the requests sent and tokens with cache and reasoning, time, whether the cache answered, each sample's conversation), the decisions it recorded, and every problem it shows (`inspect::Problem`, below).
- **The cards**: each decision and waiting item shown, what it recommended, and the step, action and values the person answered with.
- **The summary**: the outcome, who ended the run and why, what it spent (steps, model asks, requests, refused samples, refused calls, verifier refusals, condensings, tokens spent and reused from the cache, model and step time, wall time), what was open at the end, the ledger by status, and **where the attempts went**: the same counts per stage, with the asks of a prompt beyond its first as `retries`.
- **One step whole** (`options.step`): its row, the model row it joins, and the content of every handle it names, cut to 64 KiB each.

A record of an older build reads too: what it lacks (the run, model or end rows, the conversations) is named in `notes`. Without an end row, how the run ended comes from its `done`, else the kept run's end, else it is **inferred** from what it left, and marked so: only cards open is `waiting`; with a call or model request open, the guard against a run that goes round for ever counts each answer it lets through (`met` in `run.json`), so as many as the answers the record delivered means the host stopped the next answer (the guard, or a limit for a run long enough to reach one), and one more means the plugin's step failed on it.

**Bounded.** The record is read a line at a time; a line over 32 MiB is skipped and named. A step keeps excerpts only (a message whole up to 1,200 characters), at most 100,000 steps are kept and the rest counted, and a `run.json` over 256 MiB is not read. Text that looks like a secret (an API key, a bearer token) is shown as `[redacted]`.

**Problems** (`inspect::Source`): `model_refusal` (a sample with no fitting answer), `call_refusal` (a call or data read refused, with its code), `verifier` (a recorded answer's verifier that did not pass, with its note), `turn_refusal` (a call refused inside a model request, from the conversations), `note` (a value of a model request the plugin fills with what went wrong before; which values are notes is the plugin's rules'), `end` (the host's reason, or the summary of a run that did not end made), and `fact`, the record's own shape: `decision.overwritten` (a decision answered again with another value by anyone but the person), `request.cut_off` (a request stopped at the output limit), `request.no_tool_call` (a request that ended its turn calling nothing), and with a truth `value.made_up` and `value.wrong`.

## Sorting failures

`engine::faults` sorts every problem of a run into a kind and counts the kinds over a folder of runs, per model, stage and subject.

**The rules are data**, `faults.json` (`faults::Rules`): the app's generic rules in `library/assist/faults.json` (what any host says: schema refusals, output cut off, tools not called, the loop guard, limits, an attachment the model cannot read, a broken wire rule, a decision overwritten, values made up) and a plugin's own in its bundle's `data/faults.json` (what its verifiers and notes say; the part-design plugin's: quotes not on the page, values not in the printed form, the generator refusing values, rows outside the chunk, types against the table, counts, rules naming what their source does not state). A plugin's kinds are tried before the app's, and `--rules` files before both.

```json
{"format": 1, "notes": ["note"], "subject": "part",
 "kinds": [{"kind": "chunk.rows_outside", "title": "Rows outside the chunk asked for",
            "suggests": "Repeat the chunk's first and last row in the prompt …",
            "when": [{"source": "note", "any": ["give only the pins in rows"]},
                     {"source": "verifier", "by": "pin-count", "any": ["The rows from"]}]}]}
```

A kind (`group.name`, lower case, unique in its file) takes a problem when any of its conditions holds: the same `source`, and each of `code` and `by` (the verifier, the note's value, the tool) exact or a prefix ending in `*`, at least one word of `any` and every word of `all` in the message (any case). The first kind that takes a problem holds. A problem no kind takes is `unsorted.<source>` and is listed with an example, so the rules grow from what runs say. An `ignore` kind takes context that is no fault (a note that only repeats the person's choice) and is counted apart. A file is at most 1 MiB, 512 kinds, 32 conditions a kind.

**Nothing is counted twice**: a note or an end whose words repeat a problem the run already showed (the note that repeats the refusal it retries after, a failed run's summary) is left out and counted as a repeat.

**Made-up values** need a truth: given the corpus, each bench case's `case.json` truth is held against the run's ledger (`bench::holds`); a decision not answered by the person whose value is wrong while a verifier passed it is `value.made_up`, wrong with none passing `value.wrong`.

**The result** (`faults::Sorted`): per model the runs and their outcomes; per kind its title, what it suggests changing in the harness, its count, the runs that show it and its count per model; per model, stage, subject and kind the count, the runs (64 named) and an example; what no rule took; and each run's faults with their step and stage.

**The commands**, which read only what runs left, call nothing and send nothing:

- `sparksmith run-inspect RUN_DIR [--step N] [--json]` prints the summary, where the attempts went, the cards and the timeline; `--step N` that step's whole text; `--json` the `Inspection`.
- `sparksmith run-faults DIR... [--corpus DIR] [--rules FILE]... [--top N] [--json]` finds every run folder under the folders (a folder with `record.jsonl`, `run.json` or `score.json`, at most 8 below and 10,000 in all, links not followed), sorts each with the rules of its plugin (installed) and the app's, and prints the runs per model, the top kinds per model, the counts by model, stage and subject, what each kind suggests and what no rule took; `--json` the `Sorted`.

## Who owns what

| Slice | Owns | Does not touch |
|---|---|---|
| E1 host loop | `crates/assist/src/engine/`; `crates/generators` (`invoke_raw`, `Loaded::step`, `describe_harness`); `crates/generator-sdk/src/step.rs`; `crates/step-fixture/`; `crates/assist/src/desk.rs` (`Desk::rehearse` for `dry_run`) | The wire types; the item layouts |
| E2 `steps` module | `generators/steps/` or a like folder for the module's source; the shipped bundle; `crates/assist/src/workflow/runner.rs` (deleted when the tests pass on the module) | `step.rs` |
| E3–E5 items | `crates/ui/src/chat_cards.rs` and `crates/ui/src/items/` for the components and the views; `apps/sparksmith/src/workflow_cards.rs`, `run_blocks.rs` and `items_host.rs`: the run block, the larger pane, the redraw from the record; the text forms | The layout types, except to add a component with its check |
| K0 translator as entries | `crates/kicad`, `crates/automation/src/kicad_import.rs`, `kicad_models/`, the catalog | Everything above |
| P1–P6 part design | `plugins/part-design/`: the plugin's crate and its corpus cases, its bundle in `library/assist/workflows/part-design/`, one module per stage (`pins.rs`, `modes.rs`, `rules.rs`, `marking.rs`, `publish.rs`) handing on through `next`; the engine entries its verifiers call, each in its own module of the catalog | The wire; another stage's module |
| K1, K2 KiCad import | `plugins/kicad-import/`, its bundle in `library/assist/workflows/kicad-import/` | The translator's entries (K0); part design |
| T1, T3 | `crates/assist/src/engine/bench.rs`, the bench's command, the card's tuned line; the record's model and end rows, `inspect.rs`, `faults.rs`, the generic `faults.json` and the inspect and faults commands | The wire |
| X1 to X6 | The places, the signals, the contributions' registration in the app | The wire, except to add a signal's name here |

A slice that needs a wire or file-format change makes it here first, with its test, and says so in its report.
