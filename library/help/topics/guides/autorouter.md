---
{
  "covers": {
    "entry/layout.autoroute": "dc16aee374815752",
    "entry/layout.unroute": "fb5ee8923039ebfb"
  },
  "id": "guide/autorouter",
  "keywords": [
    "autoroute",
    "autorouter",
    "auto route",
    "route the whole board",
    "route everything",
    "sparkroute",
    "unroute",
    "rip up",
    "remove all tracks",
    "open connections",
    "stuck route",
    "cannot route",
    "fanout",
    "tune pairs"
  ],
  "kind": "guide",
  "related": [
    "guide/routing",
    "guide/floorplan",
    "guide/pairs",
    "finding/board.unrouted",
    "workflow/plan-and-route"
  ],
  "since": "0.1.0-beta.2",
  "summary": "Route every open connection in one step, undo or remove the result, and report a board the router cannot finish.",
  "title": "Route the board automatically"
}
---

The autorouter, SparkRoute, routes the open connections of the whole board under the board's design rules. Copper you routed and locked stays as it is.

- In PCB, choose Layout or Floorplan. On the ribbon's Edit group, open the routing menu and press Autoroute. The command is [[command/pcb.autoroute]]. It needs placed parts and a design-rule profile; without one, the Rules panel opens and says why.
- The router runs in the background. When it finishes, the result is one undo step: any backpropagated pin swaps, the new tracks and vias, and refilled copper fills. The message counts routed nets, vias, applied pin swaps, and any connections left open. Undo in the message, or {key:edit.undo}, takes it all back, including schematic and pin-config updates.
- By default, **Allow pin-swap** is checked in the Autoroute controls: before global routing (and while repairing open nets), SparkRoute may swap unlocked, non-strapping pins within declared swap groups or compatible MCU alternate-function pins when doing so untangles crossings or meaningfully shortens wirelength, keeping the schematic and firmware pin config in sync. Uncheck **Allow pin-swap** to keep pin assignments fixed, or lock individual pins/copper. You can also swap compatible pads interactively in PCB with [[command/pcb.pin-swap]] (right-click a pad → Swap pin…).
- If the board changes while the router runs, its result is discarded; run it again.

The router runs in five monotonic stages: power and ground first, then fine-pitch escapes, then critical signals (RF, differential pairs, fast clocks, length groups, sensitive analog, and fast lanes), then slow signals, and finally gloss smoothing, pour refill, and return-path stitching. Corridors, power plans, and areas from [[guide/floorplan]] steer the routes. A net that blocks another may be ripped up and rerouted within its stage or later stages without disturbing earlier stages; rails with many pads never are. A last pass smooths the copper and keeps only the changes that pass the design rules.

The same menu has Fanout, Tune pairs and Unroute. [[command/pcb.unroute-board]] removes every unlocked track and via in one undo step, in Layout; locked copper stays. Lock what you want to keep before you unroute and route again.

When connections stay open:

- Issues lists each one ([[finding/board.unrouted]]). Route them by hand ([[guide/routing]]), move parts apart, or allow more layers in the rules, then run Autoroute again.
- [[command/pcb.report-stuck-route]], in the command palette ({key:app.palette}), opens a preview of the last run's board as anonymized geometry: no designators, net names, values, part numbers, title or paths. Copy JSON copies it; Send anonymized report sends it to Sparksmith Hub, which needs you to be signed in. Nothing is sent before you press it, and nothing is sent in EU Sovereign mode or from a project locked by an NDA.

Automation calls the same router with [[entry/layout.autoroute]] (including `behavior.allow_pin_swap`, default `true`), which can route chosen nets, step through specific stages (`from_stage` / `through_stage`) with per-stage grades (`stage_grades`), and preview a run without changing the board, [[entry/layout.unroute]], and manual pin swaps with [[entry/layout.pin_swap_candidates]] and [[entry/layout.pin_swap]].
