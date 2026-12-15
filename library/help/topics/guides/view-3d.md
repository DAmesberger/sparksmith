---
{
  "covers": {
    "command/file.export": "1e5a172112459c6083e7542687e73704c3ab6026488b53a9b26c1f7cfe5affae",
    "command/pcb.3d": "9504e6b0b2fef4da7581cd861e4e9412d975f0f0f1f102bbf07c6ad42da188d7"
  },
  "id": "guide/view-3d",
  "keywords": [
    "3d",
    "render",
    "preview",
    "looks like",
    "model",
    "solidcraft",
    "orbit",
    "PBR",
    "laser marking",
    "top mark",
    "realistic look",
    "studio render",
    "assembly",
    "mechanical"
  ],
  "kind": "guide",
  "related": [
    "panel/model-3d",
    "guide/studio-render",
    "guide/markings-3d",
    "guide/multiboard-assembly",
    "guide/mechanical-codesign",
    "guide/moving-around",
    "guide/dimensions"
  ],
  "since": "0.1.0",
  "summary": "Inspect the board in tack-sharp PBR 3D with laser-etched IC markings, orbit the model, and export 3D files or Studio renders.",
  "title": "See the board in 3D"
}
---

Layout and 3D show the same board.

- In PCB, choose the 3D tab, or press {key:pcb.toggle-3d}.
- Press {key:view.look} to switch between standard CAD shading and the tack-sharp PBR Realistic look with studio lighting.
- Package markings — including laser-etched and ink IC markings resolved from `PartDefinition::top_mark` — render crisply on component bodies in 3D; see [[guide/markings-3d]].
- Drag with the right mouse button to turn the board, with the middle button to move it. The wheel zooms. {key:view.fit} shows the whole board.
- Click a face of the cube to look from that side.
- Select a part to see it in Properties. Go back with the Layout tab.

[[command/file.export]] ({key:file.export}) in the File menu writes the board as a `.solidcraft`, STEP (`.step`), or textured glTF 2.0 (`.glb`) model. For 4K and 8K Studio PBR PNG renders and multi-board `.glb` export, see [[guide/studio-render]]. For multi-board 3D assemblies with Explode and Mechanical X-Ray, see [[guide/multiboard-assembly]]; for two-way SolidCraft `.sc` co-design, see [[guide/mechanical-codesign]].
