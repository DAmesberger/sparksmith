---
{
  "covers": {
    "command/app.check-updates": "0c771bc9779ae870203dc2ec5d9ea65543d621e42f72afa462fa52dd21e06afa"
  },
  "id": "guide/updates",
  "keywords": [
    "update",
    "upgrade",
    "new version",
    "release",
    "check for updates",
    "privacy",
    "github"
  ],
  "kind": "guide",
  "related": [
    "panel/settings"
  ],
  "since": "0.1.0-alpha.2",
  "summary": "How Sparksmith tells you about a new release, updates itself, and what the check sends.",
  "title": "Updates and privacy"
}
---

Sparksmith tells you when a newer release is out. It never updates itself without asking, and the check sends nothing about you or your designs.

## What you see

When a newer release is out, a pill reading **Update to** and the new version appears in the application bar. Nothing opens by itself. Press the pill for the Update window: the new version, its release notes, and these choices:

- **Update now** downloads the new release, checks it and puts it in place of this one. Then **Restart now** closes Sparksmith, asking about unsaved work as Quit does, and starts the new version. Choose Cancel there and the new version starts next time instead.
- **Download** opens the package in your browser, to unpack it yourself.
- **Skip this version** hides the pill until an even newer release is out.
- **Remind me later** hides it for three days.

Help › [[command/app.check-updates]] checks at once and shows the result, also when the automatic check is off. Settings › Updates has **Check for updates automatically** (on at first) and **Check now**.

A pre-release, such as an alpha, is offered the next pre-release and the final release. A final release is offered only final releases.

## Updating in one click

Update now works when Sparksmith runs from its Linux or Windows package:

- Linux, run from the unpacked folder: the folder is replaced as a whole. It keeps its name, and the old copy waits beside it, hidden, until the next start.
- Linux, installed with `install.sh`: Sparksmith's programs, library and menu entry are replaced where `install.sh` put them.
- Windows, run from the unpacked folder: the programs, the library and the other files of the package are replaced inside the folder, the programs last. The old ones wait in a folder starting `.sparksmith-update-` inside it until the next start. Files of your own in that folder stay.

A step that fails undoes the ones before it. When Sparksmith stops partway, because it was closed or the computer went off, it undoes the unfinished update at its next start. Only one Sparksmith updates a copy at a time; a second one says another Sparksmith is updating it.

Before anything is downloaded, Sparksmith checks that it may write there and that there is room. On Linux it also checks that the file system can swap two folders in one step (most Linux file systems can; some network shares can't). When a check fails, the window says why, and Download is the way to update.

Every download is checked before anything changes: its SHA-256 must match the release's `SHA256SUMS.txt`, fetched over HTTPS from the same release. Once the project signs its releases, that list must also carry a valid signature by Sparksmith's release key naming the release. A download that doesn't match is deleted and this copy stays as it was. The running Sparksmith keeps using its own files until it restarts.

Only the release packages check for updates; Sparksmith built from source doesn't. A release package whose files were moved elsewhere checks but can't replace itself: Download gets the package. Versions before 0.1.0-alpha.2 have no update check: download the new package once yourself.

## What is sent

One HTTPS request at each start, and once a day while Sparksmith stays open:

```text
GET api.github.com/repos/DAmesberger/sparksmith/releases?per_page=30
User-Agent: Sparksmith-update-check
Accept: application/vnd.github+json
X-GitHub-Api-Version: 2022-11-28
```

It names no version, no machine and nobody, and carries no cookies or usage data. GitHub sees it like any visit (your IP address, the time). Sparksmith compares the answer with its own version on your computer. Update now then downloads `SHA256SUMS.txt`, its signature and the one package, only from the release's own download links, with the same User-Agent.

- Offline, or no answer within 15 seconds: nothing is shown, and the check is tried again an hour later or at the next start.
- When GitHub asks to wait (its limit for anonymous requests), Sparksmith waits that long, Check now included.
- Turning off **Check for updates automatically** stops the checks; only Check for updates asks.
- The environment variable `SPARKSMITH_UPDATE_CHECK=0` turns every check off, for example on managed computers.
