---
{
  "covers": {
    "entry/firmware.export": "8a29636aea0666cc",
    "entry/firmware.export_preview": "8a29636aea0666cc"
  },
  "id": "guide/firmware-export",
  "keywords": [
    "firmware",
    "pinmap",
    "pin map",
    "pin header",
    "gpio defines",
    "c header",
    "rust constants",
    "zephyr",
    "devicetree",
    "dtsi",
    "overlay",
    "pinctrl",
    "export pins for code"
  ],
  "kind": "guide",
  "related": [
    "guide/pin-mux",
    "term/firmware-pin-configuration",
    "command/file.export-firmware"
  ],
  "since": "0.1.0-beta.2",
  "summary": "Write a chip's assigned pins as a C header, Rust constants or a Zephyr devicetree file for the firmware.",
  "title": "Export a firmware pinmap"
}
---

The firmware pinmap writes the pins of one placed chip in a form firmware can include: the function each pin has, its GPIO port and number, its peripheral and role, and its mux code. Assign the functions first, with [[guide/pin-mux]].

- Choose Export Firmware Pinmap… in the File menu, or press Firmware pinmap… in the Firmware section of PCB Production. The command is [[command/file.export-firmware]].
- Choose the Device. Chips with configurable pins come first; each row names the designator, the part and its pin count.
- Choose the Format: C header (.h), Rust (.rs) or Zephyr (.dtsi). The summary counts assigned and configurable pins and peripherals, and File shows the text that will be written.
- Press Export… and choose a new file, or Copy to put the text on the clipboard. Close, or Esc, closes the dialog.

What goes in:

- Each pin with a chosen function, a peripheral role, a pin configuration or a named net. Pins left on their default function appear only in a comment, and no-connect pins are left out.
- A name for each pin, from its net when you named the net, else from the pin. Names are upper case, with other characters turned into an underscore, and at most 64 characters.
- In the Zephyr file, a node for each peripheral with its pinctrl pins, and GPIO properties for the rest. Check its node names against your board's HAL.

Every file says it is a starting point: it sets no clocks or registers, and edits in it are not read back. Export again after the design changes.

The export stops, and says why, when two pins end up with the same name, or when a Rust pin would be named PINS, which is the name of the pin table. Rename one of the nets. It also stops when the active assembly variant fits another chip in this place: choose the default variant, or one that fits this chip.

Automation previews and writes the same files with [[entry/firmware.export_preview]] and [[entry/firmware.export]], which also offer JSON and a user template.
