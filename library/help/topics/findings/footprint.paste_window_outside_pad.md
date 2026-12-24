---
{
  "cause": "A solder-paste stencil opening overlaps its pad while extending beyond the pad boundary.",
  "covers": {
    "finding/footprint.paste_window_outside_pad": "71472479b764ce4fea3976023ab221b87fe3eb61d938b244ccf82533fd22f711"
  },
  "fix": "Confirm against the datasheet drawing or fit inside the pad",
  "fixed_by": [
    "entry/library.edit_footprint"
  ],
  "id": "finding/footprint.paste_window_outside_pad",
  "kind": "finding",
  "since": "0.1.0"
}
---

An over-printed or offset solder-paste aperture that still overlaps its pad is an advisory warning rather than a publish blocker, because some component datasheets (such as Sensirion SHT3x and NXP NT3H2111) explicitly specify paste apertures that extend past the copper pad edge. A paste window that does not overlap its pad at all remains a blocking error (`footprint.paste_window_shape`).
