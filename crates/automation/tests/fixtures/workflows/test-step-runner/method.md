# Test step runner

A fixture of the step runner's tests (`crates/automation/tests/fixtures/workflows/README.md`), never shipped. Its steps draft a part from a datasheet so the runner's model, tool, review and result steps all run; this method is only as long as those tests need. Use `find` for an unfamiliar step and `describe` for an entry's schema.

## Procedure

1. **Read.** Read the pages with `query` `assist.document_text`; a drawing with `assist.document_page`.
2. **Find a generator.** Call `query` `library.generators` and take the one that makes the package, with every value the drawing states and the pin table as `pin_table`.
3. **Generate.** Make the part with `apply` `library.generate_part`, then draft it with `apply` `library.draft_closure`. Inspect a draft with `query` `project.inspect`.
4. **Pinout.** Call `query` `library.pinout_schema` once, preview with `query` `library.pinout_preview`, and apply with `apply` `library.pinout_apply`.
5. **Checks.** Run `query` `component.check_drafts`; a part file is checked with `act` `library.check_part_file`.
6. **Report.** Call `query` `library.review_check` with the review report.

## The review report

`{"report": {"part", "summary", "sources", "values", "open_questions"}}`: every value with its document, page, location and confidence, and an open question for each low-confidence value.
