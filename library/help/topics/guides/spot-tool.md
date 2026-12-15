---
{
  "id": "guide/spot-tool",
  "keywords": [
    "spot",
    "spot tool",
    "Shift+C",
    "snapshot",
    "AI Chat",
    "Team Note",
    "review",
    "review pin",
    "comment",
    "annotation",
    "3D pin",
    "outdated",
    "composer chip",
    "visual context"
  ],
  "kind": "guide",
  "related": [
    "panel/assistant",
    "guide/ai-setup",
    "guide/project-sync",
    "guide/multiboard-assembly",
    "panel/schematic",
    "panel/layout",
    "panel/model-3d"
  ],
  "since": "0.2.0-beta.2",
  "summary": "Click a point or drag a rectangle in Schematic, PCB 2D, or 3D to attach ephemeral visual context to AI Chat or pin persistent Team Notes on Sparksmith Hub.",
  "title": "Capture canvas spots for AI Chat and Team Notes"
}
---

The unified Spot Tool ([[command/spot.toggle]], shortcut {key:spot.toggle}) works across Schematic ({key:workspace.schematic}), PCB Layout ({key:workspace.pcb}), and 3D ({key:pcb.toggle-3d}) views.

- Press {key:spot.toggle} to arm the crosshair cursor.
- Single-click a point to target one part, pad, net, or 3D surface, or click-drag a rectangle to capture a region.
- An inline popover opens beside the capture with a two-way toggle between AI Chat and Team Note.

AI Chat mode is the default and stays strictly ephemeral:

- Captures a cropped visual snapshot of the spot together with deterministic CAD identifiers (designators, nets, layers, and active findings inside the selection).
- Click Add to chat to queue the capture as a removable `#1`, `#2` chip in the Assistant composer ({key:assistant.toggle}), or enter a prompt and click Send immediately.
- Once your message is sent, the temporary canvas overlay clears automatically. Ephemeral AI Chat spots leave no lingering pins and never modify the `.sparksmith` file.

Team Note mode writes persistent review pins to Sparksmith Hub:

- Uses the same spatial pick to pin a structured review comment to the exact `(board, revision)` on Hub — recording 2D coordinates, layer, and designator in Schematic or PCB, or a 3D surface anchor (`node_key`, `local_pos_mm`, and `normal_dir`) in 3D and multi-board assemblies.
- Team Notes stay silent with zero visual noise when you are signed out or offline.
- If a submission is in flight or fails due to a network drop, the note exposes Pending, Retry, and Copy controls so review text is never lost.
- When board geometry advances to a newer revision, pins authored against an earlier revision show an `Outdated · rev <short>` badge so reviewers can tell current comments from historical ones at a glance.

See [[guide/project-sync]] for board-scoped review history and [[guide/ai-setup]] to configure the AI Assistant.
