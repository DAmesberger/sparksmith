---
{
  "covers": {
    "entry/component.place": "c33c11f7baa52915",
    "entry/layout.place": "af6bf4de9da5fe9d",
    "entry/layout.sync": "2c692f52f8c0092b",
    "entry/library.search": "92afe8b7670199ce",
    "entry/project.issues": "c8b7fbd7ea9a1af3",
    "entry/schematic.connect": "b7e09bfd74ef037e",
    "entry/schematic.pins": "8649c33cede45de9"
  },
  "id": "guide/automation",
  "keywords": [
    "MCP",
    "agent",
    "script",
    "QuickJS",
    "workflow",
    "7 verbs",
    "find",
    "describe",
    "query",
    "apply",
    "act",
    "show",
    "no-script",
    "read_only",
    "dry_run",
    "assembly.ports",
    "assembly.check",
    "assembly.mate",
    "assembly.connect",
    "assembly.bridge_net",
    "batch",
    "build order"
  ],
  "kind": "guide",
  "related": [
    "guide/first-board",
    "guide/ai-setup",
    "guide/multiboard-assembly",
    "panel/assistant"
  ],
  "since": "0.1.0",
  "summary": "For assistants, MCP clients and scripts: the 7-verb unified surface, sandboxed QuickJS dynamic workflows, board build order, and multi-PCB assembly tools.",
  "title": "Build boards and assemblies through MCP and scripts"
}
---

Sparksmith exposes one unified 7-verb surface across the built-in Assistant and external MCP clients (`sparksmith mcp`):

- `find`: search the typed catalog by plain words and optional kind (`query`, `operation`, `show`, `action`).
- `describe`: inspect an entry's parameter schema (`input`, `full`, or `line`) and example call.
- `query`: run any read-only query without mutating the document.
- `apply`: apply 1 to 256 document operations atomically as one undo step at `expected_revision` (supports `dry_run`).
- `act`: run approval-gated file, export, publishing, and multi-board assembly actions.
- `show`: steer the open desktop window (`view.select`, `view.open`) in live mode (`sparksmith mcp --live`).
- `script`: run a sandboxed ES2023 JavaScript workflow `(api, input)` inside QuickJS-ng (`wasmi`) to chain queries, calculations, and batched edits in one turn.

Sandboxed QuickJS dynamic workflows (`script`):

- Scripts receive a frozen `api` object exposing `api.query`, `api.apply`, `api.act`, `api.find`, `api.describe`, `api.show`, `api.log`, and `api.revision`. Every host call passes through the same permission gate, revision check, and approval policy as a direct tool call—zero privilege bypass.
- Pass `read_only: true` for pure analysis scripts that block all edits and actions, or `dry_run: true` to simulate `api.apply` calls without changing the project.
- Execution is bounded by deterministic Wasm fuel, memory, and host-call budgets (up to 128 host calls per invocation), and mutating scripts automatically wrap all edits into one reviewable undo turn.
- Run scripts directly from the terminal with `sparksmith script`, or disable the `script` tool for strict MCP environments with `sparksmith mcp --no-script`.

Single-board schematic-to-PCB build order:

Use [[entry/library.search]] to find the part, then [[entry/component.place]] with its physical choice and properties. Leave out position to let Sparksmith place the symbol in the next free space. Search again after making a generic component. Its value belongs on each instance.

For a group of placed parts, read [[entry/schematic.pins]] with their designators. The rows give the instance, terminal, pad numbers, pin name and connected net. Identify the connections from the intended circuit. Batch the terminal-to-terminal calls to [[entry/schematic.connect]] at the revision you read. To extend a supply net, connect to a pin already on that net.

```example
{"entry":"entry/schematic.pins","params":{"designators":["J1","R1"]}}
```

After the schematic review, [[entry/layout.sync]] carries the placed parts and their nets to the board. Place the parts using [[entry/layout.place]], then route the required nets. A fill needs a net, layer and outline. Use [[entry/project.issues]] after each stage and resolve any finding that prevents the next step.

Multi-PCB assembly automation:

- Query placed mating ports and compatible port pairs across the open multi-board project with [[entry/assembly.ports]].
- Add or update `PortRef`-anchored mechanical mates with [[entry/assembly.mate]], create `DirectMate`, `FlexInterconnect`, or `CableHarness` links with [[entry/assembly.connect]], and record intentional cross-board net joins with [[entry/assembly.bridge_net]].
- Run full SolidCraft kinematic solving, cross-board net graph construction, and 3D collision/keepout ERC with [[entry/assembly.check]]—reachable directly through `query` or inside `script` via `api.query("assembly.check", {})`.
