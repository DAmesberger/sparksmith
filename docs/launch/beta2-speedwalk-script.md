# Beta 2 speedwalk: timed narration script

A 1080p walk through every feature that sets Sparksmith apart, for YouTube and the `v0.1.0-beta.2` release post. Twelve chapters, `0:00` to about `8:15`. The narration is written for Daniel's ElevenLabs voice clone: clear, enthusiastic and technical, in short sentences that read well aloud.

This file is the single source for the narration. [`scripts/assemble_speedwalk_elevenlabs.py`](../../scripts/assemble_speedwalk_elevenlabs.py) reads each chapter's `speedwalk` cue and its `narration` block, synthesizes the narration (cached per chapter), lays it over the chapter clip and writes the master with captions. [`beta2-speedwalk.srt`](beta2-speedwalk.srt) is the caption skeleton at the planned times; the assembler regenerates it from the measured narration lengths.

## Production

- **Picture:** native `1920×1080 @ 30 fps` recordings of the real app, one clip per chapter, named as in each cue (`ch01-cold-open.mp4`, …) and placed in `target/speedwalk/clips/`. Dark theme, the window filling the frame, no other app on screen. Record on the ESP32-S31 reference board (`examples/esp32-s31-devboard`) unless a chapter names another fixture.
- **Voice:** ElevenLabs, model `eleven_multilingual_v2`, Daniel's cloned voice. The key and voice id stay in `~/.config/sparksmith/` (see the assembler's header); nothing is synthesized until someone runs `tts --yes`.
- **Pace:** about 160 words per minute. Each chapter's slot below is its target; `plan` warns when the narration drifts more than 20 % from its slot.
- **Titles:** a lower-third chapter title for the first four seconds of each chapter (IBM Plex Sans, the app's UI font), burned in by the assembler.
- **Loudness:** `-14 LUFS` integrated, `-1.5 dBTP` true peak; captions are muxed as a soft English track and uploaded separately as `.srt`.
- **Claims:** every claim in the narration is something the shipped build does on screen. Where a chapter needs a fixture that is not in the repository yet, the shot list says so; record it only once the fixture exists, or cut the sentence.

```sh
python3 scripts/assemble_speedwalk_elevenlabs.py plan            # offline: words, lengths, cache state
python3 scripts/assemble_speedwalk_elevenlabs.py srt --estimate  # offline: captions at the planned times
python3 scripts/assemble_speedwalk_elevenlabs.py tts --yes       # billed: only uncached chapters are sent
nix shell nixpkgs#ffmpeg -c python3 scripts/assemble_speedwalk_elevenlabs.py mux
```

## Chapters

| # | Start | Slot | Chapter | Help topic behind it |
| --- | --- | --- | --- | --- |
| 1 | 0:00 | 25 s | Cold open | `guide/view-3d`, `guide/pdn-heatmap` |
| 2 | 0:25 | 35 s | One design, three live views | `guide/view-3d`, `guide/layer-view` |
| 3 | 1:00 | 45 s | Twenty-six sandboxed generators | `guide/generators-ic`, `guide/generators-connectors` |
| 4 | 1:45 | 35 s | Markings in 3D and body checks | `guide/markings-3d` |
| 5 | 2:20 | 50 s | Pin tables, the pin-mux solver and Rhai pin rules | `guide/pinout-editor`, `guide/pin-mux` |
| 6 | 3:10 | 50 s | Smart parametric blueprints | `guide/blocks` |
| 7 | 4:00 | 40 s | Board sketch and floorplan | `guide/board-shape`, `guide/floorplan` |
| 8 | 4:40 | 50 s | Push and shove, pairs and the autorouter | `guide/routing`, `guide/pairs`, `guide/autorouter` |
| 9 | 5:30 | 35 s | Layer peel and the live PDN heatmap | `guide/layer-view`, `guide/pdn-heatmap` |
| 10 | 6:05 | 50 s | Manufacturing truth and firmware | `guide/fab-output`, `guide/variants`, `guide/firmware-export` |
| 11 | 6:55 | 40 s | Your AI, your rules | `guide/ai-setup`, `guide/automation` |
| 12 | 7:35 | 40 s | Hub, co-op and the outro | `guide/project-sync`, `guide/kicad-import` |

---

### 1. Cold open

<!-- speedwalk: id=ch01-cold-open start=0:00 target=25 clip=ch01-cold-open.mp4 title="Sparksmith beta 2" -->

**On screen:** black, then the four-layer ESP32-S31 board in the realistic 3D view, slowly orbiting. The layers peel away one by one down to the laminate, then the PDN heatmap blooms across the 3V3 fill (Voltage drop) and the legend appears. Title card fades in.

```narration
This is a real four-layer board, in real copper, in real time. Every layer you see peeling away is a solid, built from the same geometry as the Gerbers. And that glow? That's the voltage drop across the three-volt-three plane, solved live on the GPU. This is Sparksmith beta two. It's free, it's open source, and it runs entirely on your machine. Let me show you everything.
```

### 2. One design, three live views

<!-- speedwalk: id=ch02-one-design start=0:25 target=35 clip=ch02-one-design.mp4 title="One design: Layout, Floorplan, 3D" -->

**On screen:** PCB Layout; select the USB connector; press **D** for 3D: the same part stays selected, Properties unchanged. Back to Layout, then the Floorplan tab. Drag the part a few millimetres in Layout, press **D**: the 3D body has moved. Ctrl+Z once.

```narration
Sparksmith is one design with three views: Layout, Floorplan and 3D. They share one selection, one properties card and one undo history. Press D and you're in 3D, with the same part still selected. Move it in 2D, and the 3D board follows instantly, because both views draw the same board plan. The exact model behind it is Solidcraft's, so the board you export for your enclosure is the board you designed, not an approximation. Copper has real thickness, holes are real holes, and selecting or orbiting never rebuilds a thing.
```

### 3. Twenty-six sandboxed generators

<!-- speedwalk: id=ch03-generators start=1:00 target=45 clip=ch03-generators.mp4 title="26 sandboxed WebAssembly generators" -->

**On screen:** Component workspace, **Ctrl+Shift+N**. Type `qfn 32` in the gallery; pick the 5×5 preset; change the exposed pad; press Create component; the 3D tab opens on the new part. Then the gallery again: `usb c 16`, Create component; orbit the receptacle with its shield pegs. Quick cuts of the crystal, the electrolytic and the RJ45.

```narration
Parts start in the generator gallery. Type what you need, like QFN thirty-two, pick a preset taken from the manufacturer's drawing, and adjust any value. Every field is checked as you type. Press Create, and you get the symbol, the footprint, the courtyard and a photorealistic 3D model, all from the same numbers. Twenty-six generators ship today, from chip passives, gull-wing and QFN packages to USB-C receptacles, RJ45 jacks, crystals and electrolytics. Each one runs as WebAssembly in a sandbox, with no file or network access and a hard limit on work and memory. And every time you open a project, its generated parts are rebuilt and checked against what's stored, so nothing drifts silently.
```

### 4. Markings in 3D and body checks

<!-- speedwalk: id=ch04-markings start=1:45 target=35 clip=ch04-markings.mp4 title="Markings, QR codes and body checks" -->

**On screen:** 3D tab of the WROOM-3 part: Marking section; Add item › QR code with `{designator}`; the laser-etched part number on the can. Then a radial capacitor: the marking wraps round the cylinder (Seam, Wrap). Finally an SOT-23-5 with its pin-1 dot over pad 1, and Issues with no "body leads off their pads".

```narration
Markings are first-class too. Laser-etch the part number from a template, add a polarity dot, a QR code with the designator, or your own SVG artwork with its licence. On a round body, the marking wraps around the cylinder by arc length. Markings are display-only, so they never leak into fabrication files. And every body is checked against its footprint: a lead that lands off its pad, or a pin-one mark over the wrong pad, shows up as an issue before it shows up on your bench. The command line checks a whole project.
```

### 5. Pin tables, the pin-mux solver and Rhai pin rules

<!-- speedwalk: id=ch05-pin-mux start=2:20 target=50 clip=ch05-pin-mux.mp4 title="Pin-mux solver and Rhai pin rules" -->

**On screen:** Component › Pins › Table: Paste table…, map the columns, Preview, Apply; the Unreviewed chip. Pins › Rules: a short rule that warns about the SWD pins; Explain shows "Warns". Schematic: select the MCU, Pin assignment…; tick USART1 and SPI1; press **Tab** twice through the suggestions; the Package view tints the pads; Apply.

```narration
Microcontrollers are where Sparksmith really shines. Paste a pin table straight from the datasheet, map its columns, preview, and apply. Every imported row stays unreviewed until you confirm it, so a guessed pin never slips into a published part. Declare the peripherals, their roles and their mux codes once, in the component. Datasheet restrictions become pin rules: tiny sandboxed Rhai scripts that return ok, forbid, require or warn. Now, in the schematic, open Pin assignment. Tick the peripherals you need, USART one and SPI one, and the solver proposes a complete assignment. Press Tab to step through ranked alternatives. Each suggestion is checked against the rules, and the package view colours every pad by its peripheral. Apply, and it's a single undo step. Nets and copper never move behind your back.
```

### 6. Smart parametric blueprints

<!-- speedwalk: id=ch06-blueprints start=3:10 target=50 clip=ch06-blueprints.mp4 title="Smart parametric blueprints" -->

**On screen:** a hand-drawn buck converter on the schematic; attach the buck blueprint: its slots bind to the drawn parts by netlist topology. In the inspector, Parameters: change the output voltage; Datasheet Checks fires a rule finding with its citation; Suggested Values; press Apply Suggested Values. Cut to PCB: the block's border; drag it; the placement and copper come along. *Fixture needed: a shipped buck blueprint with output-voltage parameter and rules; record once it lands, otherwise cut the voltage sentences.*

```narration
Blueprints capture a proven circuit, like a buck converter, as a smart, parametric block: its parts, its placement, its copper pours and its datasheet rules, all in one reusable piece. Attach one to a schematic you drew by hand, and Sparksmith matches its slots to your parts by netlist topology, not by names. Change a parameter, say the output voltage, and the blueprint's Rhai formulas re-check the design live against the datasheet, with the citation right there in the finding. It even suggests new values for the feedback resistors, snapped to the E-series, but it only applies them when you press Apply Suggested Values. Nothing changes without you. On the board, the block moves as one: its parts, its placement and its copper. Pull it from one board into the next, and it's checked the same way there.
```

### 7. Board sketch and floorplan

<!-- speedwalk: id=ch07-floorplan start=4:00 target=40 clip=ch07-floorplan.mp4 title="Parametric board sketch and floorplan" -->

**On screen:** Board card › Edit outline: drag a width dimension; the outline, the mounting holes held by dimensions and the fills follow. Floorplan tab: + Add Area (Power), + Add Corridor for USB; Colours › Function; Compare 3 Options; Apply Option B.

```narration
The board outline is a parametric sketch. Drag a dimension, and the outline, the mounting holes it holds and the copper fills follow. Round a corner or cut a slot. Then plan before you place. In the Floorplan view, divide the board into colour-coded areas for power, the MCU and USB, and draw routing corridors for your buses. Sparksmith can rough-place parts into their areas, or sample three placement options and score them by wire length and crossings. You pick one, and it's a single undo step. Later, the autorouter reads the same plan, so your intent carries all the way to copper.
```

### 8. Push and shove, pairs and the autorouter

<!-- speedwalk: id=ch08-routing start=4:40 target=50 clip=ch08-routing.mp4 title="Push and shove, pairs, SparkRoute" -->

**On screen:** Route (**R**) through a bundle: tracks and a via shove aside live. The USB pair from the connector, coupled at its gap; Tune adds a meander; High speed › Lengths shows the skew. Unroute the rest; Autoroute; the message counts routed nets; Issues shows no clearance errors.

```narration
Routing feels physical, and it's fast. Push and shove moves neighbouring tracks and vias out of the way as you draw, at forty-five degrees. Differential pairs route together at a gap derived from the stackup's impedance, and Tune adds meanders until the lengths match. For the rest, there's SparkRoute, our autorouter. It routes pairs and fast lanes first, follows your floorplan corridors, rips up and reroutes blockers, and keeps only the edits that pass the design rules. The result is one undo step, with your locked copper untouched. Whatever stays open is listed in Issues, net by net. And if a board gets stuck, you can preview an anonymized reproducer, with every name stripped, and send it to us with one click.
```

### 9. Layer peel and the live PDN heatmap

<!-- speedwalk: id=ch09-pdn start=5:30 target=35 clip=ch09-pdn.mp4 title="Layer peel and live 3D PDN heatmap" -->

**On screen:** 3D, Layers popover: peel top copper, mask and the inner layers. PDN Heatmap › Voltage drop on 3V3; then Current density; narrow the fill in Layout, refill, back to 3D: the hotspot changes. Legend close-up.

```narration
In 3D, peel the stackup layer by layer, down to the inner planes. Then switch on the PDN heatmap. Sparksmith solves the DC voltage drop across a power rail's copper off the UI thread, on the GPU when there is one, and paints it right onto the board. Switch to current density, and the narrow necks light up. Neck a fill down in Layout, refill, and watch the hotspot move. It's a quick, honest comparison of copper shapes, long before you order boards.
```

### 10. Manufacturing truth and firmware

<!-- speedwalk: id=ch10-manufacturing start=6:05 target=50 clip=ch10-manufacturing.mp4 title="Manufacturing truth and firmware pinmap" -->

**On screen:** Production: the pre-flight report; Export writes Gerber X2, Excellon, ODB++ v8.1, pick-and-place, BOM and drawings. Variants: untick a part; the 3D view and the BOM follow. Export Firmware Pinmap…: Device U1, Format Zephyr (.dtsi), the preview with the pinctrl node; switch to C header.

```narration
When it's time to build, the production check runs first, under your fabricator's real profile, and every warning can be waived with a reason that stays in the project. Then one export writes Gerber X2, Excellon drills, an ODB++ archive, pick-and-place, the BOM and the drawings. And in our test suite, every Gerber and ODB++ layer is read back and compared with the design. Assembly variants leave parts off or swap them, and the 3D view, the BOM and the assembly files follow the active variant. And the pins you assigned flow straight into firmware: export a C header, Rust constants or a Zephyr devicetree file for any chip, with every pin, port, peripheral and mux code. Change the design, export again, and your firmware and your board can never disagree.
```

### 11. Your AI, your rules

<!-- speedwalk: id=ch11-ai start=6:55 target=40 clip=ch11-ai.mp4 title="Optional AI: local, BYOK, EU Sovereign" -->

**On screen:** Settings › AI: a local model server, an own API key, and the privacy mode with EU Sovereign, EU Hybrid and Frontier. The assistant panel running a plan-and-route card; a terminal with an MCP client calling the same commands; the window updates.

```narration
AI in Sparksmith is optional, and it's yours. Run a local model, bring your own key, or use Sparksmith AI with EU Sovereign routing, EU Hybrid, or frontier models. The assistant and any MCP agent call the exact same typed commands as the buttons you click, through one front door, with the same checks and the same undo. An agent can plan a floorplan, route a net or run the pre-flight, and every step it takes lands in the same history you can undo. You can even watch it work live in the open window. No AI, no account, no problem: every CAD feature you've seen works fully offline.
```

### 12. Hub, co-op and the outro

<!-- speedwalk: id=ch12-hub-outro start=7:35 target=40 clip=ch12-hub-outro.mp4 title="Hub, co-op and download" -->

**On screen:** Sync Project › Revision history › Compare: the hardware diff with placement deltas. A Hub part with a faulty-part advisory banner in Issues; Report issue… on a Hub part. Import KiCad Project… card. End card: the board in 3D, `sparksmith.io`, MIT OR Apache-2.0.

```narration
When you work with others, Sparksmith Hub syncs exact revisions, with end-to-end encryption for private projects and live co-op. Compare any two revisions in a visual hardware diff. Shared parts carry advisories, so a faulty part warns you before you order, and you can report an issue with one click. Coming from KiCad? Import your project as a new one, with its schematic, its board and a report of anything it could not bring across. Sparksmith is open source, under MIT or Apache. Download beta two at sparksmith dot io, and build something real. I can't wait to see what you make.
```

---

## YouTube description chapters

At the planned times; after `mux`, use `target/speedwalk/youtube-chapters.txt`, which has the measured ones.

```text
0:00 Sparksmith beta 2
0:25 One design: Layout, Floorplan, 3D
1:00 26 sandboxed WebAssembly generators
1:45 Markings, QR codes and body checks
2:20 Pin-mux solver and Rhai pin rules
3:10 Smart parametric blueprints
4:00 Parametric board sketch and floorplan
4:40 Push and shove, pairs, SparkRoute
5:30 Layer peel and live 3D PDN heatmap
6:05 Manufacturing truth and firmware pinmap
6:55 Optional AI: local, BYOK, EU Sovereign
7:35 Hub, co-op and download
```
