# Workflow fixtures

`test-step-runner` is the step runner's test fixture: a cut-down copy of the
retired Datasheet → component workflow (part design replaced it on
3 December 2026), so the runner's model, tool, review and result steps and
its MCP prompt are tested. It is never shipped. It goes when the step runner
does, after Datasheet → 3D body becomes a plugin.

`../harness/datasheet.json` is the harness profile the fixture names, read
from the tests as a person's own profile would be; it is not shipped
either.
