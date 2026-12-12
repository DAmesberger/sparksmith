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
    "orbit"
  ],
  "kind": "guide",
  "related": [
    "panel/model-3d",
    "guide/moving-around",
    "guide/dimensions"
  ],
  "since": "0.1.0",
  "summary": "Look at the finished board, turn it, and export a 3D model.",
  "title": "See the board in 3D"
}
---

Layout and 3D show the same board.

- In PCB, choose the 3D tab, or press {key:pcb.toggle-3d}.
- Drag with the right mouse button to turn the board, with the middle button to move it. The wheel zooms. {key:view.fit} shows the whole board.
- Click a face of the cube to look from that side.
- Select a part to see it in Properties. Go back with the Layout tab.

[[command/file.export]] in the File menu writes the board as a .solidcraft, STEP (.step) or GLB (.glb) model.
