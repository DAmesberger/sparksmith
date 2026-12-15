---
{
  "covers": {
    "command/project.sync": "c855bb3a04cbd0e734df0fb8bc04d915357ad081f5b54c9514dc76267faa6b28"
  },
  "id": "guide/project-sync",
  "keywords": [
    "sync",
    "project sync",
    "cloud",
    "revisions",
    "history",
    "restore",
    "share",
    "visibility",
    "per-board",
    "approvals",
    "E2EE",
    "encryption",
    "escrow",
    "recovery key",
    "co-op room",
    "live co-editing"
  ],
  "kind": "guide",
  "related": [
    "guide/libraries",
    "guide/multiboard-assembly",
    "guide/spot-tool"
  ],
  "since": "0.1.0",
  "summary": "Sync saved projects and per-board revisions to Sparksmith Hub, manage board-scoped approvals and E2EE encryption, and inspect revision history.",
  "title": "Sync and share a project"
}
---

Syncing uploads a saved `.sparksmith` file together with its 3D preview, top and bottom renders, and BOM to your Sparksmith account.

- Choose [[command/project.sync]] in the File menu, or find it in the command palette with {key:app.palette}.
- Before a project's first sync, choose its name and visibility explicitly: Private (only your account), Unlisted link, or Public (publishes a share page). Public and link-shared projects require an SPDX licence.
- Per-board sync heads: In multi-board projects ([[guide/multiboard-assembly]]), each board is tracked independently by its immutable board ID. Syncing compares each board against its own last synced head so unchanged boards are skipped and renaming a board never splits its history.
- Board-scoped approvals and review notes: Revision history, discipline review approvals, and persistent Team Notes pinned with [[guide/spot-tool]] stay scoped to each board's immutable ID and exact revision hash.
- Every revision is identified by its SHA-256 hash and names the revision it was saved over. If a board changed on another machine, Sparksmith never overwrites or merges: it downloads the account's latest copy as a separate file beside yours so you can inspect both.
- Restoring any revision from the history downloads and verifies it into a brand-new file without replacing the project currently open.
- Zero-Knowledge E2EE revision sync: Private projects can enable client-side X25519 end-to-end encryption. Your private key stays in the OS keychain, Sparksmith displays a Recovery Key once during initialization, and organization workspaces that enforce E2EE automatically wrap revisions with the organization's offline escrow public key as well.
- Live Co-Editing (Experimental): Synced non-E2EE projects include an experimental Co-op Room section inside Project Sync for live multi-user sessions.

> E2EE projects support encrypted revision sync and fail-closed refuse plaintext Co-op Rooms (Experimental) and plaintext multi-board Assembly sync so unencrypted design data is never sent to the server.
