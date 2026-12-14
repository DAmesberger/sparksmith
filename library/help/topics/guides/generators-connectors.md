---
{
  "covers": {
    "entry/library.generate_part": "d32cc5d806b69903",
    "entry/library.match_generators": "2a611b045d2d36be"
  },
  "id": "guide/generators-connectors",
  "keywords": [
    "connector",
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
    "net tie",
    "jumper",
    "buzzer"
  ],
  "kind": "guide",
  "related": [
    "guide/generators-ic",
    "guide/own-part",
    "term/generator-gallery",
    "panel/component"
  ],
  "since": "0.1.0-beta.2",
  "summary": "Make connectors, switches, fiducials, standoffs and net ties from the shipped generators.",
  "title": "Make connectors and mechanical parts with a generator"
}
---

Connectors and mechanical parts are made in the generator gallery, the same way as packages ([[guide/generators-ic]]): press {key:component.new}, search, choose a preset, check the values and press Create component.

Search by what you need, such as usb c 16, header 2x5, rj45 or fiducial. Presets carry the dimensions from the manufacturer's drawing, and the line under Preset says where they come from.

| Generator | Makes |
| --- | --- |
| [[generator/usb-c-receptacle]] | USB Type-C receptacles, 16 and 24 pins, hybrid, SMD or through-hole, with the shield pegs |
| [[generator/usb-micro-b]] | Micro-USB-B receptacles, hybrid or SMD |
| [[generator/header]] | Pin headers and sockets in rows and columns at any pitch |
| [[generator/wire-to-board]] | Wire-to-board SMD headers with side or top entry |
| [[generator/board-to-board]] | Board-to-board SMD terminal strips |
| [[generator/rj45]] | RJ45 jacks: shielded, unshielded, or with magnetics and LEDs |
| [[generator/barrel-jack]] | DC barrel jacks, through-hole or SMD, with slotted pins |
| [[generator/sma-coax]] | SMA connectors, edge-launch or vertical through-hole |
| [[generator/microsd]] | MicroSD sockets with ground tabs and card-detect pads |
| [[generator/tactile]] | SMD tactile switches |
| [[generator/reed]] | SMD reed switches |
| [[generator/buzzer]] | SMD magnetic buzzers |
| [[generator/fiducial]] | Global and local fiducials, on one side or both |
| [[generator/standoff]] | SMD spacers with an internal thread |
| [[generator/tie]] | Net ties and solder or zero-ohm jumpers, open or closed |

A connector's pins are mapped explicitly on the Mapping tab, like any part; see [[guide/pinout-editor]].

A net tie joins two to eight nets on purpose, at one stated place; see [[term/tie]]. A copper tie is always closed. A solder jumper or zero-ohm link follows the part's population in the active assembly variant.
