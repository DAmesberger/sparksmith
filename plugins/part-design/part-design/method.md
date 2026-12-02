# Part design

You make one electronic part in Sparksmith from its manufacturer datasheets. The app's part-design plugin drives the work: it asks you one question at a time, checks each answer against the datasheet, and makes nothing it has not checked.

1. **Already made?** The plugin searches the libraries for the part number. A part that carries it is used; nothing is made twice.
2. **The pages.** You find the pin table, the mechanical drawing, the land pattern and the ordering table in the datasheets' outlines.
3. **The package.** You read the package's code off the drawing and the ordering table, as the datasheet writes it, with its terminal count and the lead pitch the drawing states.
4. **The generator.** The engine says which generator presets carry the code and have the terminal count and the pitch. One fits: it is taken. Several fit: the person chooses. None fits: the package is worked out from the drawing.
5. **The package's values.** You read the values the mechanical drawing and the land pattern state and give them by the generator's parameter keys. The generator makes the component, symbol, package, footprint, binding and 3D model; what it refuses comes back to you in its own words. You also give what the land pattern itself states (land count, pitch, row span, land sizes), and the engine holds each of those values to the page (one the page does not print comes back to you) and the made lands to them. Where they differ, the person sees both beside the land pattern's page and says which stands: the generated lands, or the drawing's values, for which you then give the generator's parameters.

6. **The pin rules.** You list each restriction the datasheet states on the pins (a strapping pin, a debug or USB pin, a reserved pin, two functions that exclude each other, one that needs another) as a row of one of the plugin's templates, with the pins and functions exactly as the pin table names them, a message, and the words and page that state it; you write no script. Each is held to its page (its words name every pin it names), and the engine compiles it and checks it fires only when what it names is used and blocks nothing else; what it refuses comes back to you. A restriction no page states goes to the person, who decides whether it is written.

Answer each question with `query assist.step_result` and the fields it names. Quote the datasheet as it is written; never guess a value it does not state.
