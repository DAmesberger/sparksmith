# Home start screen: architecture and contract

Status: **implemented** (`v0.1.0-beta.3` Wave 3). This page fixes the information architecture, lifecycle, performance guards, and keyboard contract of the desktop Home surface (`WorkspaceStage::Home`), alongside the code contract for inline crash recovery and async project thumbnails. It complements [Right sidebar and feedback: information architecture](sidebar-ia.md).

Vocabulary: **Home** is the full-area start surface (`WorkspaceStage::Home`). **Project** is the full CAD workspace (`WorkspaceStage::Project`) with ribbon, Browser, canvas, Properties card, and Issues bar.

## Problems this solves

- Launching interactively previously opened a blank "Untitled" 60 × 40 mm 2-layer board with empty Browser, Board card, Issues bar, and a floating welcome card over the canvas.
- Crash recovery opened as a blocking modal window that hid the start screen on launch.
- Recent projects printed the folder path twice and showed no board preview.
- Account/credit status lived inside the welcome card header instead of a consistent top-bar slot.

## Decisions

| # | Decision |
| --- | --- |
| H1 | `App` tracks `WorkspaceStage::{Home, Project}` while keeping the backing `Engine` initialized lazily/internally so Live MCP, command dispatch, and `TestFrame` never need `Option<Engine>` plumbing. |
| H2 | Interactive launch with no CLI file argument and no pending `sparksmith://` deep link starts in `WorkspaceStage::Home`. Passing a `.sparksmith` path on the command line, receiving a Finder `open_documents` event, or receiving a `sparksmith://` deep link bypasses Home directly into `WorkspaceStage::Project` and records the opened file in recent projects (`packaging/smoke.sh` invariant). |
| H3 | While in `WorkspaceStage::Home`, `app/chrome.rs` renders only the top App Bar and the full-area Home surface: no PCB ribbon, no Browser, no empty 60 × 40 mm canvas, no Properties card, and no Issues bar. Entering `WorkspaceStage::Project` restores the real Sparksmith ribbon and layout unchanged. |
| H4 | Crash recovery snapshots appear as the first highlighted row(s) of `RECENT` on Home (`Unsaved session · <age> · Restore / Discard`) instead of a blocking launch modal. Choosing another project action from Home defers pending snapshots (`keep_recoveries_for_later`) without deleting them. |
| H5 | Account and AI credit status live in one quiet chip in the top App Bar right cluster (`@handle · €17.00`, `@handle`, or `Sign in`). The chip reads only cached in-memory state on `App` and never invokes OS keyring probes during paint. |
| H6 | Project thumbnails are stored as `320×200` PNGs under `<SPARKSMITH_CACHE_DIR>/thumbnails/<path-hash>.png` keyed by canonical path and mtime. Thumbnail capture runs asynchronously on a throttled background worker strictly off the `File › Save` (`Cmd+S`) critical path; missing entries render a stylized dark-green PCB vector graphic placeholder. |

## Layout

```
┌ App Bar ─────────────────────────────────────────────────────────────────────┐
│ Sparksmith  File  [disabled project icons]  Palette  Assistant   [@handle] ? │
├──────────────────────────────────────────────────────────────────────────────┤
│                                                                              │
│                     [Logo]  What are you building?                           │
│           ┌────────────────────────────────────────────────────────┐         │
│           │ Describe the board: function, connectors, power...     │         │
│           │ [Attach] [Guided | Full auto] hint  EU Hybrid [Start→] │         │
│           └────────────────────────────────────────────────────────┘         │
│           Try  (ESP32-S3 USB-C sensor node) (USB-C PD 20 V) (RP2040)         │
│                                                                              │
│           START                    RECENT                                    │
│           + Blank board      ⌘N    ┌ ! Unsaved session · 2h · Restore/Disc ┐ │
│           ▸ Open project…    ⌘O    ├──────────────┬──────────────┬─────────┤ │
│           ▸ Browse Hub…            │  [PCB thumb] │  [PCB thumb] │  Open   │ │
│           ▸ First board…           │  Board A     │  Board B     │ another │ │
│           ▸ ESP32-S31 example      │  ~/work · 2h │  ~/work · 1d │ project │ │
│                                    └──────────────┴──────────────┴─────────┘ │
└──────────────────────────────────────────────────────────────────────────────┘
```

## Surface contract

- **Hero composer (`apps/sparksmith/src/app/welcome.rs`):** Multi-line prompt editor paired with the shared `sparksmith_ui::ui_kit::mode_segmented_control` (`Guided | Full auto` with tooltips), an attach-reference action, the active AI mode or provider label (never hardcoded to a model ID; clicking opens Settings › AI), and the `Start building →` primary button. Three quick starter chips populate and start the guided `build-board` workflow.
- **Start actions (`START`):** `Blank board`, `Open project…`, `Browse Hub…`, `First board in 5 steps`, and `Open the ESP32-S31 example` (opened as an untitled copy so saving prompts Save As).
- **Recent & Recovery (`RECENT`):**
  - Pending crash recovery sessions render first with a warning border, project title, relative age, instance count, and inline **Restore** / **Discard** actions.
  - Recent projects render as cards showing each project's `320×200` cached PNG thumbnail (or stylized PCB vector graphic fallback), file stem title, and a single formatted folder path + relative age (`~/folder · 2 h ago`). Folder paths are never repeated.
  - Missing files are checked and mtimes read off the UI thread (`apps/sparksmith/src/recent_projects.rs`).

## Keyboard shortcuts

| Shortcut | Behaviour on Home |
| --- | --- |
| `Cmd+N` / `Ctrl+N` | Enters `WorkspaceStage::Project` with a fresh blank board. |
| `Cmd+O` / `Ctrl+O` | Opens the local project file picker (defers pending recovery for next launch). |
| `Cmd+P` / `Ctrl+P` | Opens the Command Palette. |
| `Enter` (in composer, non-empty) | Starts `build-board` in `WorkspaceStage::Project` with the prompt. |
| `Shift+Enter` (in composer) | Inserts a newline in the prompt. |
| `F1` | Opens Offline Help. |

## Code map

- `apps/sparksmith/src/app.rs`: `WorkspaceStage`, `enter_home`, `enter_project`, `sync_workspace_stage`, `home_ai_mode_label`, CLI/Finder bypass, async thumbnail polling.
- `apps/sparksmith/src/app/chrome.rs`: `app_bar`, `account_status_chip`, `workspace_area`, `home_surface`.
- `apps/sparksmith/src/app/welcome.rs`: Home surface layout, composer, `START` column, inline recovery row, `RECENT` cards.
- `apps/sparksmith/src/file_ui.rs`: `RecoverySummary`, inline recovery actions, `dialogs_with_recovery`, `take_saved_path`.
- `apps/sparksmith/src/recent_projects.rs`: Off-thread availability + mtime polling, single-folder formatting, `relative_age`.
- `apps/sparksmith/src/project_thumbnails.rs`: `<SPARKSMITH_CACHE_DIR>/thumbnails/` cache, throttled off-save-path capture, stylized PCB vector placeholder.
