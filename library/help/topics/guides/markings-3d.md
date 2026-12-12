---
{
  "covers": {
    "entry/instance.set_marking": "2c0794104adc2725",
    "entry/library.marking_surfaces": "86267001d8dfd939",
    "entry/library.set_marking": "da3a639a426d2d9e"
  },
  "id": "guide/markings-3d",
  "keywords": [
    "marking",
    "top mark",
    "laser marking",
    "part number on the chip",
    "pin 1 dot",
    "polarity mark",
    "qr code",
    "logo",
    "svg",
    "cylindrical",
    "wrap around",
    "electrolytic sleeve",
    "date code",
    "body leads off pads",
    "check bodies",
    "3d model wrong"
  ],
  "kind": "guide",
  "related": [
    "guide/generators-ic",
    "guide/view-3d",
    "term/marking",
    "term/marking-decal",
    "finding/board.body_off_pads",
    "panel/model-3d"
  ],
  "since": "0.1.0-beta.2",
  "summary": "Put text, codes, polarity marks, QR codes and SVG artwork on a part in 3D, and check its body against its pads.",
  "title": "Mark parts in 3D and check their bodies"
}
---

A [[term/marking]] is the lettering on a package: the part number, a value code, a pin-1 dot or a polarity stripe. Markings are drawn in 3D only, as a thin decal on the body. They are never in the saved 3D model or the fabrication files.

- Open the component and choose the 3D tab. Open the Marking section.
- For says what you edit: the marking of every instance, or a Part's top mark, which replaces it on instances of that Part.
- Add item adds one of: Text, Value code, Polarity mark, Colour bands, QR code, Electrolytic µF/V and stripe, or SVG artwork…. A marking holds up to 8 items, and a part up to 4 decals besides the marking (Add decal).

Each item has its own rows:

- Text is a template, {mpn} at first. Insert adds a placeholder: an instance value, the designator, the part number, the manufacturer, or a date code or lot set per instance. Tick Fit the height to the area, or give a Height.
- Polarity mark is a Dot, Bar, Band or Stripe, at the pin 1 corner, the pin 1 end, the centre or the far end. A new one is a dot at the pin-1 corner.
- QR code encodes its Payload, {designator} at first, at a Side of 3 mm and the Recovery level you choose. Its quiet zone is kept clear.
- SVG artwork… imports a drawing of up to 1 MiB. State its Licence; publishing waits for it. Sparksmith ships no logos.

Finish chooses Laser etched, Laser etched (metal), White ink, Ink, Pad print or Engraved; ink gets a colour. Surface chooses the face: the marking area on top, a named area of the package, or a side. Offset, Turn, Scale, Mirror and Clip to the surface place the decal on it.

On a round body, such as a radial capacitor, the surface is a cylinder and the marking wraps around it: Seam sets where it starts, Wrap how far it goes round (up to 360°) and Repeats how often. Angle 0 faces the negative lead. The electrolytic item adds the capacitance, voltage and negative stripe.

The Preview line says what is drawn. Text that does not fit at the Smallest text height is not drawn, and Issues says so ([[finding/marking.does_not_fit]]).

In a schematic, the instance card's Marking section shows where an instance's marking comes from. Hide marking, a Date code, a Lot or Custom text change only that instance; Use library marking goes back. In 3D, the Markings toggle in the Layers popover shows or hides all markings.

Generators mark their packages too: Top marking and Marking text height, and on SOT packages a Pin-1 dot in the marking.

A body is checked against its footprint. Each body's lead contacts are placed on the board as the 3D view places them; a lead that lands outside the middle half of its land is reported as body leads off their pads ([[finding/board.body_off_pads]]). Packages report leads off their lands, leads off the seating plane and bodies below the board in the Component workspace. The command line checks a whole project: sparksmith check-bodies with the project file, and --all to list every part, reports for each whether the pad nearest pin 1's lead is pin 1's.
