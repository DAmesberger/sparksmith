---
{
  "covers": {
    "entry/functions.suggest": "d909e8b0615b28a9",
    "entry/instance.select_functions": "c5dd642036031d5f",
    "entry/library.explain_rules": "a1a211b40bf4d6d3"
  },
  "id": "guide/pin-mux",
  "keywords": [
    "pin mux",
    "pin multiplexing",
    "pin assignment",
    "alternate function",
    "assign pins",
    "peripheral",
    "UART pins",
    "SPI pins",
    "which pin for USB",
    "suggest pins",
    "pin rule",
    "rhai",
    "forbid",
    "pin conflict",
    "active function label",
    "tri-state",
    "output enable",
    "floating output enable",
    "unspecified drive"
  ],
  "kind": "guide",
  "related": [
    "guide/pinout-editor",
    "guide/firmware-export",
    "term/pin-rule",
    "term/peripheral-resource",
    "panel/schematic"
  ],
  "since": "0.1.0-beta.2",
  "summary": "Tick the peripherals a chip uses, step through suggested pin assignments and check them against the part's pin rules.",
  "title": "Assign pin functions with the pin-mux solver"
}
---

A microcontroller pin often offers several functions, such as GPIO, a UART transmit line or a timer channel. The pin-mux solver chooses pins for the peripherals you use and checks every choice against the part's [[term/pin-rule]] scripts.

- In Schematic ({key:workspace.schematic}), select the chip. Its Properties card has a Pin functions section; the first row says which peripherals are in use. Press Pin assignment… to open the panel.
- Under Peripherals, tick each peripheral the design uses, such as USART1 or SPI1. The search runs off the UI thread and stages the first suggestion; Cancel stops it. A ticked peripheral lists a choice for each of its roles, so you can also pick a pin yourself. Unticking it frees its pins.
- The status row reads Suggestion 1 of N. Press Tab for the next suggestion and Shift+Tab for the previous one, or press Next. Tab works while the pointer is over the panel and no field has focus. At most eight suggestions are ranked; when the search budget runs out, the row says so.
- Suggest assignment chooses pins for every ticked peripheral again. When no assignment fits, the panel says so: choose pins in the Pins list, or press Stage on the Way out it offers.
- The Pins list shows each multi-function pin with its function, mux code and net. A dot marks the pins the suggestion changes. The Package view tints each pad by the peripheral that uses it; point at a pad for its name and function, and click it to find the pin.
- The footer says how many pins change function. Nets, pads and copper stay as they are. Apply writes the staged pins as one undo step; Cancel closes the panel without changes. Enter applies while the pointer is over the panel.

A single pin can also be set in the Pin functions section of the card: each multi-function pin has a list of its functions. Fixed pins are shown, not offered. Once a function is selected, the placed schematic symbol updates its pin label dynamically (for example `IO12 · spi2_clk`) so the active peripheral role stays visible directly on the sheet.

ERC evaluates each active pin function's drive mode against the net it connects to:

- Tri-state outputs (`Drive::TriState`) can share a bus without triggering driver conflicts when enabled dynamically or controlled by an `OutputEnable` pin (`ActiveHigh` or `ActiveLow`). If the output-enable control pin is tied statically to its active rail, ERC treats the pin as an active driver; if the control pin is left floating, ERC raises [[finding/erc.floating_output_enable]].
- Output or bidirectional functions whose drive is left as `Drive::Unspecified` emit [[finding/function.drive_unspecified]] and are checked conservatively for [[finding/erc.driver_conflict]].

Pin rules are short Rhai scripts in the component, written from the datasheet: for example, that the debug pins must not become GPIO, or that only two ADC inputs exist on a small package. A rule returns one of four verdicts:

| Verdict | Effect |
| --- | --- |
| ok() | The assignment passes this rule |
| forbid(message) | The assignment is rejected; Apply stays off and the panel shows the message with Show |
| require(message) | The assignment is incomplete and Issues lists it as an error |
| warn(message) | A note in Issues that never blocks |

Each verdict can name the pins it is about, as a list after the message. Scripts read the assignment only: active("PA9", "usart1_tx") or active("PA9.usart1_tx"), active_count, function, used("USART1"), role, kind, option, excludes and requires. A script has no file, network or print access, at most 4 KiB of text and 10,000 operations per run. A rule that does not compile, fails or runs out of budget is a finding of its own, and the assignment is not checked against it.

To write or change rules, open the component and choose Pins, then Rules; see [[guide/pinout-editor]]. Locating a pin-function issue from Issues ({key:view.issues}) opens this panel at the pin. Unchosen functions are reported as [[finding/config.function_unresolved]], unmet rules as [[finding/config.rule_unmet]] and notes as [[finding/config.rule_note]].

The applied functions are what [[guide/firmware-export]] writes for firmware.
