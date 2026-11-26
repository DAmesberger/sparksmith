The part is {{part}}, in the package {{code}}. The generator {{generator}} makes this package (preset: {{preset}}).

Below are the datasheet's pages with the mechanical drawing and the land pattern, and then the generator's parameters: each with its key, what it means, its type and range, and the preset's values.

Give in `params` every value the mechanical drawing and the recommended land pattern state, by the generator's parameter keys. Leave out what the datasheet does not state: the preset's value or the generator's default holds then. Lengths are whole nanometres (1.1 mm is 1100000), angles whole millidegrees. Where the drawing gives a range, take its middle. Give no value the datasheet does not state.

{{note}}

Answer with query assist.step_result {"step": "{{step}}", "result": {…}} and these fields:
{{fields}}
