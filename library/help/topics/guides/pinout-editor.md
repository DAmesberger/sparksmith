---
{
  "covers": {
    "entry/library.assign_terminals": "5c64246ba0ee3906",
    "entry/library.pinout_apply": "aca5b2dae0c711ad",
    "entry/library.pinout_preview": "5f4b2c73daf0f23d"
  },
  "id": "guide/pinout-editor",
  "keywords": [
    "pin table",
    "pinout",
    "paste pins",
    "paste from datasheet",
    "pin list",
    "alternate functions",
    "mux code",
    "peripherals",
    "add peripheral",
    "map pins to pads",
    "terminal mapping",
    "pin to pad",
    "unreviewed pins",
    "write a pin rule",
    "overline",
    "subscript",
    "superscript",
    "rich text",
    "IEEE",
    "IEC",
    "pin stub glyph",
    "micro-pills",
    "voltage domain",
    "strapping",
    "tri-state",
    "output enable",
    "enable polarity",
    "reserved",
    "PinElectrical"
  ],
  "kind": "guide",
  "related": [
    "guide/own-part",
    "guide/pin-mux",
    "panel/component",
    "term/device-binding",
    "term/pinout-document"
  ],
  "since": "0.1.0-beta.2",
  "summary": "Fill a component's pin table from a datasheet, declare its peripherals and pin rules, and map pins to pads.",
  "title": "Edit pins, peripherals and pin rules of a component"
}
---

In the Component workspace ({key:workspace.component}), the ribbon has the tabs Details, Symbol, Pins, Footprint, Mapping and 3D. Pins holds the electrical side of the part, and Mapping ties it to the package.

Pins has three views: Table, Peripherals and Rules.

- Table lists every terminal with the columns #, Name, Type, GPIO, Functions, Pads and Src. The design default function is bold, and each function is tinted by its peripheral; + adds a function. Filter by text, or with the All, Multi-function, Unreviewed, Power and NC chips.
- Select a row to edit its Pin Metadata card: the terminal's name, class (including `Reserved` for `RSVD` pins), GPIO port and index, and pin options (pull, speed, initial level, Schmitt trigger). For each function, configure its label, direction, signal kind, `Drive` (`None`, `Push-pull`, `Open-drain`, `Open-source`, `Tri-state`, or `Unspecified`), optional `Output enable` control pin and `Enable polarity` (`Active low` or `Active high`, valid with `Tri-state` and checked by [[finding/function.output_enable]]), `PinElectrical` ratings (voltage domain and min/max bounds, current, max rate, edge time, and datasheet citation), peripheral role, mux code, and source. Design default marks the function a pin has until someone chooses another.

Pin names and schematic labels support KiCad rich-text syntax: `~{...}` draws an overline for active-low signals, `_{...}` draws subscripts, and `^{...}` draws superscripts — for example `~{OE}`, `R/~{W}`, `V_{CC}`, and `D^{+}`.

Schematic symbols derive visual indicators automatically from each pin's metadata without manual drawing:

- IEEE/IEC pin stub glyphs: open-drain and open-source pins show a diamond, tri-state pins show an inverted triangle, active-low pins show an inversion bubble, and clock inputs show a chevron.
- Optional voltage-domain and strapping micro-pills: compact pin badges such as `1.8V`, `3.3V`, `5V-TOL`, `STRAP`, `OD`, `3-ST`, and `RSVD` highlight electrical domains and boot-strap constraints directly beside the pin on the schematic sheet.

To fill the table from a datasheet, press Paste table… on the toolbar.

- Paste the rows, copied from the datasheet's pin table. The separator is detected, or choose Tab, Comma or Semicolon; tick First row holds captions if it does.
- Name the Datasheet; revision and page are optional. Give each column its meaning: Number, Name, Function, Default, Mux / AF, Pin type, GPIO port or GPIO index, or Ignore. Split cells at separates several functions in one cell, and Split role at and Split mux code at take the role and mux code out of a function name.
- Press Preview. It lists the pins, peripherals, changes and findings; Locate shows where a finding is. Untick a row to leave it out, then press Apply.
- Every imported row is unreviewed. Check each against the datasheet and press Confirm row on its card, or Confirm N shown rows for the filtered list. Publishing waits for rows flagged uncertain ([[finding/pinout.uncertain]]); unreviewed rows are a warning ([[finding/pinout.unreviewed]]).

A paste brings pins, functions and peripherals, not rules.

Peripherals lists the hardware blocks, such as USART1 or SPI1. Press Add peripheral, give it a label and a kind, such as uart or spi, and add its roles. A role has a signal, a capacity and Required when used. Each role lists the pin functions that offer it; a function offers a role when its card names that peripheral and role. The pin-mux solver works from these declarations; see [[guide/pin-mux]].

Rules holds the part's [[term/pin-rule]] scripts.

- Press Add rule. The new rule starts as ok(); its card gives it a label.
- Write the script in the canvas. A line that does not compile is marked, and the note under the editor says when the script compiles and how much of its 4096 bytes it uses. Script reference lists what a script can read.
- Explain tries the rules: choose a function for each pin and read whether the choice is allowed, rejected, incomplete or noted, and each rule's verdict. These choices are for trying only and change nothing.

Mapping binds each electrical terminal to the package's terminals and their pads. The canvas shows Electrical terminal beside Package terminal / copper pads. On the card's Package terminals table, choose the terminal for each designation. Pins are mapped explicitly, never by name. A package terminal with no electrical terminal is reported as [[finding/binding.mapping_missing]], and one mapped twice as [[finding/binding.mapping_duplicate]].

[[command/component.publish]] makes the revision that schematics can use, once its findings allow it.
