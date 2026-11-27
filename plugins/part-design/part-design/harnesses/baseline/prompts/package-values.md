The part is {{part}}, in the package {{code}}. The generator {{generator}} makes this package (preset: {{preset}}).

Below are the datasheet's pages with the mechanical drawing and the land pattern, and then the generator's parameters: each with its key, what it means, its type and range, and the preset's values.

Give two things.

In `params`: every value the mechanical drawing and the recommended land pattern state, by the generator's parameter keys. Leave out what the datasheet does not state: the preset's value or the generator's default holds then. Lengths are whole nanometres (1.1 mm is 1100000), angles whole millidegrees. Where the drawing gives a range, take its middle. Give no value the datasheet does not state.

In `stated`: what the recommended land pattern itself states, in millimetres as printed, so the made lands can be held to it. Its fields, each left out when the land pattern does not state it: `count` (the terminal lands, an exposed pad not counted), `pitch` as {"value": …}, `row_span` as {"value": …} (the centre distance of two opposite rows), `pad` as {"width": …, "length": …} (one terminal land), `exposed_pad` as {"width": …, "length": …}.

{{note}}

Answer with query assist.step_result {"step": "{{step}}", "result": {…}} and these fields:
{{fields}}
