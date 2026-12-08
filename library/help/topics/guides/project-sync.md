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
    "visibility"
  ],
  "kind": "guide",
  "related": [
    "guide/libraries"
  ],
  "since": "0.1.0",
  "summary": "Sync saved projects to your Sparksmith account, inspect revision history, restore older revisions as new files, and choose visibility.",
  "title": "Sync and share a project"
}
---

Syncing uploads a saved `.sparksmith` file together with its 3D preview, top and bottom renders, and BOM to your Sparksmith account.

- Choose [[command/project.sync]] in the File menu, or find it in the command palette with {key:app.palette}.
- Before a project's first sync, choose its name and visibility explicitly: **Private** (only your account), **Unlisted link**, or **Public** (publishes a share page). Public and link-shared projects require an SPDX licence.
- Every revision is identified by its SHA-256 hash and names the revision it was saved over. If the project changed on another machine, Sparksmith never overwrites or merges: it downloads the account's latest copy as a separate file beside yours so you can inspect both.
- Restoring any revision from the history downloads and verifies it into a brand-new file without replacing the project currently open.
