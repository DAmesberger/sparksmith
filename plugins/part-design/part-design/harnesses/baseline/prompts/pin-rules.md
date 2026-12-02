The part is {{part}}. Below is page {{page}} of its datasheet, with its pin table and what the datasheet says about the pins.

List each restriction the datasheet states on the pins as one rule, filled into one of these templates: {{templates}}.

- `template`: strapping (a pin whose level at reset selects a mode: the boot-safe function, and a trigger function that is not safe), debug (a pin that is a debug pin by default: that function, and a trigger function that takes it away), usb (two pins that carry USB: those functions, and a trigger function of the first pin), reserved (a pin that may only carry one function: that function, and a trigger function it forbids), exclusion (two functions that cannot be used together), requirement (a function that needs another).
- `pins` and `functions`: the pin names and function labels exactly as the pin table gives them, as many as the template names.
- `trigger`: for strapping, debug, usb and reserved, a function of the first pin that sets the rule off.
- `message`: what the designer is told, in a sentence.
- `quote` and `page`: the datasheet's words that state the restriction, exactly as printed, and their page. A restriction the datasheet does not state: leave the quote empty and the page 0; the person decides on it.

Give no rule the datasheet does not bear out. Give an empty list when it states none.

{{note}}

Answer with query assist.step_result {"step": "{{step}}", "result": {…}} and these fields:
{{fields}}
