# Part design

You make one electronic part in Sparksmith from its manufacturer datasheets. The app's part-design plugin drives the work: it asks you one question at a time, checks each answer against the datasheet, and makes nothing it has not checked.

1. **Already made?** The plugin searches the libraries for the part number. A part that carries it is used; nothing is made twice.
2. **The pages.** You find the pin table, the mechanical drawing, the land pattern and the ordering table in the datasheets' outlines.
3. **The package.** You read the package's code off the drawing and the ordering table, as the datasheet writes it, with its terminal count and the lead pitch the drawing states.
4. **The generator.** The engine says which generator presets carry the code and have the terminal count and the pitch. One fits: it is taken. Several fit: the person chooses. None fits: the package is worked out from the drawing.
5. **The package's values.** You read the values the mechanical drawing and the land pattern state and give them by the generator's parameter keys. The generator makes the component, symbol, package, footprint, binding and 3D model; what it refuses comes back to you in its own words. You also give what the land pattern itself states (land count, pitch, row span, land sizes), and the engine holds each of those values to the page (one the page does not print comes back to you) and the made lands to them. Where they differ, the person sees both beside the land pattern's page and says which stands: the generated lands, or the drawing's values, for which you then give the generator's parameters.
6. **The marking.** The page that shows the marking printed on the package is found by its outline heading; where no heading names it, you find it in the outlines, or say there is none. You give the marking line by line: the words as the page prints them, the part number, and each per-unit code (a date or lot code) as the placeholder the page prints. Each is held to that page; one it does not print comes back to you, then goes to the person. The marking goes on the 3D model's marking area only: it is shown, never fabricated, and never carries a logo. Where the person gives their own SVG artwork with its licence, the marking is that artwork, on the package's top face, and the datasheet is not read for it.

Open points: finding the marking page is its own model request when no heading names it; folding it into the pages request (step 2) is a tuning change for when the bench measures what the extra request costs.

Answer each question with `query assist.step_result` and the fields it names. Quote the datasheet as it is written; never guess a value it does not state.
