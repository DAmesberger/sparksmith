---
{
  "covers": {
    "entry/layout.autoroute": "928f499150ea0209",
    "entry/layout.unroute": "ae5936a2a28ab0ad"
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
- The router runs in the background. When it finishes, the result is one undo step: the new tracks and vias, and refilled copper fills. The message counts routed nets and vias, and the connections left open. Undo in the message, or {key:edit.undo}, takes it all back.
- If the board changes while the router runs, its result is discarded; run it again.

The order is fixed: differential pairs and fast lanes first, then nets inside a block, then nets inside a floorplan area, then the rest. Corridors and areas from [[guide/floorplan]] steer the routes. A net that blocks another may be ripped up and rerouted, a few at a time; rails with many pads never are. A last pass smooths the copper and keeps only the changes that pass the design rules.

The same menu has Fanout, Tune pairs and Unroute. [[command/pcb.unroute-board]] removes every unlocked track and via in one undo step, in Layout; locked copper stays. Lock what you want to keep before you unroute and route again.

When connections stay open:

- Issues lists each one ([[finding/board.unrouted]]). Route them by hand ([[guide/routing]]), move parts apart, or allow more layers in the rules, then run Autoroute again.
- [[command/pcb.report-stuck-route]], in the command palette ({key:app.palette}), opens a preview of the last run's board as anonymized geometry: no designators, net names, values, part numbers, title or paths. Copy JSON copies it; Send anonymized report sends it to Sparksmith Hub, which needs you to be signed in. Nothing is sent before you press it, and nothing is sent in EU Sovereign mode or from a project locked by an NDA.

Automation calls the same router with [[entry/layout.autoroute]], which can route chosen nets and preview a run without changing the board, and [[entry/layout.unroute]].
