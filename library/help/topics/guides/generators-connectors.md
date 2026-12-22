---
{
  "covers": {
    "entry/library.generate_part": "d32cc5d806b69903",
    "entry/library.match_generators": "a069870c5304a258"
  },
  "id": "guide/generators-connectors",
  "keywords": [
    "connector",
    "ffc",
    "fpc",
    "zif",
    "ffc-zif",
    "68711614522",
    "mezzanine",
    "receptacle",
    "mating port",
    "MatingPort",
    "usb-c",
    "usb type-c",
    "micro usb",
    "pin header",
    "socket",
    "rj45",
    "ethernet jack",
    "barrel jack",
    "dc jack",
    "sma",
    "microsd",
    "tactile switch",
    "button",
    "fiducial",
    "standoff",
    "bottom_mount",
    "top_mount",
    "net tie",
    "jumper",
    "buzzer"
  ],
  "kind": "guide",
  "related": [
    "guide/generators-ic",
    "guide/multiboard-assembly",
    "guide/own-part",
    "term/generator-gallery",
    "panel/component"
  ],
  "since": "0.1.0-beta.2",
  "summary": "Make connectors with typed MatingPorts, FFC/FPC ZIF sockets, mezzanine receptacles, standoffs, switches, fiducials and net ties from the shipped generators.",
  "title": "Make connectors and mechanical parts with a generator"
}
---

Connectors and mechanical parts are made in the generator gallery, the same way as packages ([[guide/generators-ic]]): press {key:component.new}, search, choose a preset, check the values and press Create component.

Search by what you need, such as `ffc 16`, `usb c 16`, `header 2x5`, `b2b receptacle`, `rj45`, `standoff`, or `fiducial`. Presets carry the dimensions from the manufacturer's drawing, and the line under Preset says where they come from.

Connector and fastener generators automatically emit part-owned 3D `MatingPort`s on their generated packages so boards can mate and interconnect directly in multi-board assemblies (see [[guide/multiboard-assembly]]).

| Generator | Makes |
| --- | --- |
| [[generator/ffc-zif]] | Parametric FFC/FPC ZIF connectors (16 presets including Würth `68711614522`), horizontal and vertical SolidCraft models, mechanical retention tabs, and slot-mouth `MatingPort` |
| [[generator/board-to-board]] | Board-to-board SMD male headers and female mezzanine receptacles (`b2b-receptacle`, `b2b-receptacle-pegs`) with paired `Mezzanine` mating ports |
| [[generator/header]] | Pin headers and sockets in rows and columns at any pitch with `PinHeader` mating ports |
| [[generator/wire-to-board]] | Wire-to-board SMD headers with side or top entry, mechanical mounting tabs, and `WireToBoard` mating port |
| [[generator/standoff]] | SMD spacers with an internal thread and `bottom_mount` / `top_mount` `ThreadedFastener` mating ports |
| [[generator/usb-c-receptacle]] | USB Type-C receptacles, 16 and 24 pins, hybrid, SMD or through-hole, with shield pegs and `PanelIo` mating port |
| [[generator/usb-micro-b]] | Micro-USB-B receptacles, hybrid or SMD, with `PanelIo` mating port |
| [[generator/rj45]] | RJ45 jacks: shielded, unshielded, or with magnetics and LEDs, with `PanelIo` mating port |
| [[generator/barrel-jack]] | DC barrel jacks, through-hole or SMD, with slotted pins and `PanelIo` mating port |
| [[generator/sma-coax]] | SMA connectors, edge-launch or vertical through-hole, with `PanelIo` mating port |
| [[generator/microsd]] | MicroSD sockets with ground tabs, card-detect pads, and `PanelIo` mating port |
| [[generator/tactile]] | SMD tactile switches |
| [[generator/reed]] | SMD reed switches |
| [[generator/buzzer]] | SMD magnetic buzzers |
| [[generator/fiducial]] | Global and local fiducials, on one side or both |
| [[generator/tie]] | Net ties and solder or zero-ohm jumpers, open or closed |

A connector's pins are mapped explicitly on the Mapping tab, like any part; see [[guide/pinout-editor]]. When matching presets programmatically via `library.match_generators`, pass `mounting` (`surface_mount`, `through_hole`, or `mixed`) so SMD and through-hole presets never cross-match; packages not covered by a shipped generator can be authored ground-up with `library.create_custom_package` and `library.author_part_file`.

A net tie joins two to eight nets on purpose, at one stated place; see [[term/tie]]. A copper tie is always closed. A solder jumper or zero-ohm link follows the part's population in the active assembly variant.
