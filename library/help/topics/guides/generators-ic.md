---
{
  "covers": {
    "entry/library.generate_part": "d32cc5d806b69903",
    "entry/library.generators": "0f1858a3d3cc6c0d",
    "entry/library.package_from_generator": "3528f263fef87fa5"
  },
  "id": "guide/generators-ic",
  "keywords": [
    "generator",
    "package generator",
    "make a footprint",
    "qfn",
    "soic",
    "sot-23",
    "bga",
    "0603 resistor",
    "chip capacitor",
    "electrolytic",
    "crystal",
    "inductor",
    "module",
    "through hole",
    "preset",
    "wasm",
    "sandbox"
  ],
  "kind": "guide",
  "related": [
    "guide/own-part",
    "guide/generators-connectors",
    "guide/markings-3d",
    "term/generator-gallery",
    "panel/component"
  ],
  "since": "0.1.0-beta.2",
  "summary": "Make a chip, IC or power package with its footprint and 3D model from a shipped generator and its presets.",
  "title": "Make IC, passive and power packages with a generator"
}
---

A generator makes a package from a few values: the footprint's copper, the courtyard, the symbol and the 3D model, all from the same numbers. Sparksmith ships its generators in the library; each runs in a sandbox.

- Press {key:component.new}, or New on the Component ribbon, or New from generator… on the start page. The generator gallery opens.
- Type what you need, such as qfn 16, sot-23 or 0603. A chip narrows the list to one generator. Each generator offers its presets and custom values.
- Choose a preset to fill the values from a datasheet drawing. The line under Preset says whether the values are cited or estimated. Change any field; each is checked as you type, and a value the generator refuses is marked on its field.
- Press Create component. The part is made with its symbol, package, footprint and 3D model, and opens in the Component workspace; Undo in the message takes it back. From the schematic's Place palette, the button reads Create and place.

To change the package of a part you already have, use From generator on the Footprint tab, or Change package… on the 3D tab; the button then reads Use package or Replace package. To change a made part's values, run the gallery again.

| Generator | Makes |
| --- | --- |
| [[generator/chip]] | Chip resistors, capacitors, inductors, ferrites, LEDs and zero-ohm links |
| [[generator/electrolytic]] | SMD aluminium electrolytic capacitors, with the vent cross and the µF and V on the can |
| [[generator/grid]] | BGA, LGA and WLCSP arrays, with depopulated contacts |
| [[generator/gull-wing]] | SOIC, SSOP, TSSOP, MSOP, LQFP and TQFP, two or four sides |
| [[generator/module]] | Castellated and LGA radio modules with their shield can and label |
| [[generator/molded]] | SOD, SMA, SMB, SMC and MELF diodes, and tantalum capacitors |
| [[generator/no-lead]] | DFN and QFN, with exposed pad and wettable flanks |
| [[generator/power-inductor]] | Molded and shielded SMD power inductors |
| [[generator/smd-crystal]] | Ceramic and metal-lid quartz crystals with two or four pads |
| [[generator/tabbed]] | SOT, SOT-223 and DPAK packages, and PLCC LEDs |
| [[generator/tht]] | Axial, radial, DIP and TO through-hole packages |

Each generator's page lists every value with its meaning.

A generator runs as WebAssembly in a sandbox: no file or network access, a fresh start for every call, and a limit on work and memory. When it stops or runs out of its limit, nothing is changed and the message says so.

Each time a project opens, its generated parts are made again and compared with what is stored. A part made by an older version of its generator keeps its revision; the gallery says when the shipped version would make a new one, and placed parts keep theirs until you update them.

Connectors and mechanical parts have their own generators: see [[guide/generators-connectors]]. Markings on the package are in [[guide/markings-3d]].
