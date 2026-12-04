---
name: linux-desktop
description: "Build, deploy, drive and record Sparksmith in the Linux test desktop on the Linux host (a Docker container with headless sway at 1920x1080 on the Radeon GPU, AT-SPI, VNC, live MCP). Use for Linux GUI test runs, Linux screenshots or recordings, or Linux-specific app bugs, from the Mac or from agents on the Linux host."
---

# Linux desktop

The Linux counterpart of the macOS guest VM (`mac-vm`). One Docker
container, `sparksmith-desktop`, on the Linux host runs a headless **sway**
(wlroots) session at **1920x1080, scale 1**, rendered on the host's Radeon
8060S through `/dev/dri/renderD128` (Mesa RADV for Vulkan, radeonsi for GL).
Every app window tiles to the whole output with no borders, so it is
maximized and window coordinates equal screen coordinates. The container has
a session D-Bus, the AT-SPI bus (switched on, so AccessKit exposes egui's
widgets), a GTK file-chooser portal, wayvnc, grim and wf-recorder.

One CLI, `linux-desktop`, does everything. On the Linux host it drives Docker
directly; on the Mac the same command runs on the Linux host over SSH and copies
screenshots and recordings back (to `$TMPDIR/linux-desktop/`, printed as the
last line). Source: `tools/linux-desktop/` in the Sparksmith repository
(`bin/`, `image/`, this skill).

| Where | CLI | Skill |
| --- | --- | --- |
| Mac | `~/.local/bin/linux-desktop` → the checkout's `tools/linux-desktop/bin/` | `~/.claude/skills/linux-desktop` → the checkout's `tools/linux-desktop/skill` |
| Linux host | `~/.local/bin/linux-desktop` → `~/.local/share/linux-desktop/bin/` (a copy) | `~/.claude/skills/linux-desktop` → the copy's `skill/` |

On the Mac, `LINUX_DESKTOP_HOST` names the Linux host as ssh knows it (an
entry in `~/.ssh/config`); the CLI refuses to run there without it. The
examples below use it too.

After changing `tools/linux-desktop/` on the Mac, run
`linux-desktop install-remote` (copies the folder to the Linux host and installs
it); after changing `image/`, run `linux-desktop image` and `down`/`up`.

## Rules

- **Never touch other Docker containers, networks, volumes or images on
  the Linux host** (other projects run there). Use only
  this CLI, which only names `sparksmith-desktop` and the image
  `sparksmith-linux-desktop`. No `docker system prune`, no `docker rm`
  of anything else, no `pkill` outside the container.
- **Never start Sparksmith on the Mac host.** Linux runs happen here; macOS
  runs in the Mac VM.
- **Full HD only.** The output is fixed at 1920x1080, scale 1, in
  `image/sway.config`. Do not test at another size.
- **Close the app at the end** (`linux-desktop quit`; `quit --force` only when
  it hangs). Stop a recording you started. Leave the container running unless
  you started it for this task alone; `down` stops it.
- One desktop is shared: coordinate with other agents before taking it over
  (check `linux-desktop status` first).
- Long-lived agent sessions on the Linux host run in Rex, never tmux.

## Start, build, deploy

```sh
linux-desktop status                 # container, output, renderer, app, recording
linux-desktop up                     # start (builds the image the first time)
linux-desktop gpu                    # Vulkan and GL drivers seen inside
linux-desktop build [REPO]           # on the Linux host: nix develop -c cargo build --locked --profile ci
                                     #   -p sparksmith -p sparksmith-cli --target-dir REPO/target/linux-desktop
linux-desktop deploy [REPO]          # install the build + REPO/library, then launch
linux-desktop deploy REPO --no-launch
linux-desktop launch [/results/work/board.sparksmith]
linux-desktop quit
```

`REPO` is a Sparksmith checkout **on the Linux host** (default
`~/dev/dev/sparksmith`, or `LINUX_DESKTOP_REPO`). The build uses its own
target directory, so it never fights a checkout's `target/nix`. Deploy copies
`sparksmith-desktop` and `sparksmith` (the CLI) to `/opt/sparksmith/bin` and
`library/` to `/opt/sparksmith/share/sparksmith/library`, the install layout
the shipped-library search finds (`crates/io/src/shipped.rs`, step 3). The
Nix-built binaries are re-pointed at the container's own loader with
`patchelf` (the container's glibc and Mesa serve them; the image is Arch Linux because
its glibc keeps up with the one nixpkgs-unstable links against. When deploy
names a missing `GLIBC_2.x`, rebuild the image (`linux-desktop image`) and
restart it); deploy fails if a
library is missing.

To test work that only exists on the Mac (unpushed commits), move it to a
worktree on the Linux host without pushing anywhere:

```sh
git bundle create /tmp/x.bundle origin/main..HEAD HEAD
scp /tmp/x.bundle "$LINUX_DESKTOP_HOST:/tmp/"
ssh "$LINUX_DESKTOP_HOST" bash -s <<'EOF'
cd ~/dev/dev/sparksmith && git fetch -q /tmp/x.bundle HEAD:refs/heads/my-test
git worktree add ~/dev/dev/sparksmith-my-test my-test
EOF
linux-desktop build ~/dev/dev/sparksmith-my-test
linux-desktop deploy ~/dev/dev/sparksmith-my-test
```

Remove the worktree and branch when done.

## Files

| Linux host | In the desktop | Use |
| --- | --- | --- |
| `~/linux-desktop/results/` | `/results/` | Screenshots, recordings, test projects (`/results/work/`), reports |
| `~/linux-desktop/results/logs/app.log` | `/results/logs/app.log` | The app's stdout/stderr, one `--- launch` line per start |
| `~/linux-desktop/app/` | `/opt/sparksmith/` | The deployed build (`REVISION` names its commit) |

The tester's home (`/home/tester`, config in `~/.config/sparksmith`) lives in
the container: it survives `quit`/`launch` and is reset by `down`/`up`. Paths
given to the app are container paths.

## See

- **Accessibility first.** `linux-desktop tree [--depth N] [--json]` prints
  the AT-SPI tree of the running app: `[path] role "name" value=… @x,y wxh
  {states} actions=…`. `find TEXT [--role R]` lists matches. TEXT is a
  case-insensitive substring of the accessible name (`--exact` for equality)
  or a path from the tree (`@0.0.3.1`). Hidden elements are left out unless
  `--all`.
- **Screenshots.** `linux-desktop screenshot [NAME]` writes
  `results/NAME.png` (default `screen.png`, overwritten) with the pointer, and
  prints its path (on the Mac, the local copy). View it with the Read tool.
  Reuse one name; keep numbered captures only when visual evidence is asked
  for.
- **Logs.** `linux-desktop logs app` (or `logs 200`) and `logs session`.

## Act

Prefer accessibility actions; use pixels for canvases and anything egui does
not expose.

```sh
linux-desktop press "Help"                 # AT-SPI action (click) on the first match
linux-desktop press "Save" --role button --index 1
linux-desktop focus "Net name"; linux-desktop type "GND"
linux-desktop set-text "Width" "0.25"      # when the field supports it; else focus + type
linux-desktop bounds "OK"                  # centre "X Y" for a pixel click
linux-desktop click X Y [right|middle] [--double]
linux-desktop move X Y
linux-desktop drag X1 Y1 X2 Y2 [right|middle] [--steps N] [--hold SECONDS]
linux-desktop scroll X Y up|down|left|right [N]   # N wheel notches
                                           # --mod ctrl+shift with click, move, drag, scroll
linux-desktop type "text"                  # into the focused field (wtype)
linux-desktop key ctrl+s Escape shift+Tab  # one or more combos; ctrl, shift, alt, super
```

Read the tree or a screenshot again after acting. Pointer input is one
gesture of a wlr virtual pointer (`bin/pointer.py`, piped into the desktop, so a
running container needs no new image); `--mod` holds modifiers on the virtual
keyboard meanwhile, and `--hold` keeps the button down at the end of a drag so
that another shell can take a screenshot of it. Do not use `swaymsg seat … cursor`
for drags or the wheel: sway sends no motion while a button is down and no axis
events. Keys go through `wtype`. The session keeps a virtual pointer and an idle
virtual keyboard attached (the headless seat has no devices of its own), so
`swaymsg -t get_seats` shows capabilities 3. xdotool works only for X11
(Xwayland) windows, and ydotool is unavailable (no `/dev/uinput` on
the Linux host). Element paths change when the window's content changes: find
again rather than reusing an old `@path`. On Linux the
app's shortcuts use Ctrl where macOS uses ⌘.

`type` with long text: wtype gives each distinct character of a string its
own key code, in first-seen order, so the 14th distinct character lands on
Backspace's code and the 15th on Tab's. egui names a key it cannot name by
its position, so the app sees a Backspace or Tab press beside the typed
character. A physical keyboard never does this. Type long text with
`set-text`, or in short pieces of fewer than 14 distinct characters.

File dialogs are GTK's portal file chooser (xdg-desktop-portal-gtk), a
separate floating window; `apps` lists it and `--app portal` addresses it.
`key` does not reach the portal: GTK ignores wtype's named keys there,
with or without modifiers (ctrl+a, ctrl+l, BackSpace, Delete, Home, End,
the arrows, Return; tried with delays too). Only `type` text arrives,
inserted at the cursor. To open a file, `type /results/work/x.sparksmith`
(a leading `/` opens the location field by itself), then
`press Open --app portal --role button --exact` (or Select, as the dialog
names it). To save, set the Name field whole through AT-SPI instead of
typing into it: `set-text @<path of the "text" node> /results/work/x.sparksmith --app portal`
(find the path with `tree --app portal`; the field starts with its base
name selected, so typing would only replace that part), then
`press Save --app portal --role button --exact`. GTK reports a floating dialog's element boxes
relative to its window, not the screen: `status` shows the window's origin;
prefer `press` there.

## Live MCP

Turn on **Help › Connect AI assistants… → Let AI assistants edit this
project** in the window (off at every start), then:

```sh
linux-desktop mcp                          # stdio: sparksmith mcp --live inside the desktop
claude mcp add sparksmith-linux -- linux-desktop mcp    # from the Mac or the Linux host
```

The bridge runs inside the container next to the window, so it finds the
window's port and token itself.

## Record

```sh
linux-desktop record-start NAME            # results/NAME.mp4: H.264, 1920x1080, 30 fps
linux-desktop record-stop                  # prints duration, size and the path
```

Videos stay out of the repository. Close dialogs and settle the window before
starting a take.

## Watch (VNC)

`linux-desktop vnc` prints the tunnel: `ssh -N -L 5901:127.0.0.1:5901
$LINUX_DESKTOP_HOST`, then a VNC viewer on `127.0.0.1:5901`. The port is published on
the Linux host's loopback only and has no password; macOS Screen Sharing does not
connect to a password-less server, so use TigerVNC or RealVNC Viewer.

## Recovery

- `up` says the session did not start: `linux-desktop logs session`; `down`
  then `up`.
- No GPU (`gpu` lists only llvmpipe): check `/dev/dri/renderD128` on
  the Linux host. `up --software` runs on llvmpipe on purpose.
- The app has no window after launch: `logs app`; a missing shipped library
  names where it looked.
- `quit` says the app is still running: a question is open (unsaved changes);
  screenshot it and answer it, or `quit --force`.
- Expected harmless session log line: `Failed to get backend DRM FD`
  (the headless output has no scanout device; clients still get dmabuf).
