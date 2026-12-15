---
{
  "id": "guide/studio-render",
  "keywords": [
    "studio render",
    "4K",
    "8K",
    "PNG",
    "PBR",
    "Halton",
    "anti-aliasing",
    "Studio Light",
    "Studio Dark",
    "glTF",
    "glb",
    "3D export",
    "render",
    "photorealistic",
    "documentation",
    "marketing"
  ],
  "kind": "guide",
  "related": [
    "guide/view-3d",
    "guide/markings-3d",
    "guide/multiboard-assembly",
    "panel/model-3d",
    "command/file.export-studio-render",
    "command/file.export"
  ],
  "since": "0.2.0-beta.1",
  "summary": "Export tack-sharp 4K and 8K Studio PBR PNG renders with 16x Halton anti-aliasing and textured glTF 2.0 (.glb) models for boards and assemblies.",
  "title": "Export 4K Studio renders and 3D glTF models"
}
---

Sparksmith renders publication-ready board imagery directly from the board's PBR materials, copper, solder mask, silkscreen, and laser-etched package markings ([[guide/markings-3d]]).

Export a Studio PBR PNG render:

- Choose [[command/file.export-studio-render]] from the File menu, or open it from the 3D viewport's Studio popover.
- Resolution and bit depth: Defaults to 4K (`3840×2160`) in 8-bit PNG; you can also choose `1920×1200` or 8K (`7680×4320`), and 8-bit or 16-bit PNG output.
- Environments and lighting: Select Studio Light, Studio Dark, or Dark CAD backdrops together with a studio lighting preset (such as Macro Tent) and AgX studio tone mapping.
- Tack-sharp anti-aliasing: Progressive 16× Halton sub-pixel anti-aliasing resolves fine-pitch leads, silkscreen, and laser markings with strictly edge-to-edge sharp focus and zero depth-of-field blur.
- Framing: Render from the active 3D viewport camera or choose a standard camera preset.
- Background export and clean Stop: Press Export… and pick a `.png` destination. Rendering runs off the UI thread and writes atomically only after all samples complete. Pressing Stop cancels cleanly at the next Halton sample boundary with no partial file left behind.

Export textured glTF 2.0 (`.glb`) models:

- Single board: Choose [[command/file.export]] ({key:file.export}) in the File menu and select `.glb` to write a textured PBR glTF 2.0 model alongside `.solidcraft` and STEP `.step` options.
- Multi-board assembly: In the Multi-Board Assembly workspace ([[guide/multiboard-assembly]]), export a Studio PBR `assembly.glb` containing every placed board, interconnect, and mechanical part for external viewers or documentation.

See [[guide/view-3d]] for interactive 3D navigation and viewport look settings.
