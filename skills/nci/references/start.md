# Start: set up a run

You are seat 0, and you live for the whole run. Set up just enough; generations build and improve their own tools.

1. **Show the human what you are about to change, and get a yes.** A picture of the exact place, face or page, in one line with
   its name. This is the one question worth waiting for: everyone after you trusts the answer, and a run can spend days on the wrong thing.
2. **Learn from a similar run.** Look for reports in `nci/*/report.md` and read the closest one. Take the few lines that fit into `Always`;
   don't hand the report to generations. Note which lines you took: at the end you say which helped and which were wrong.
3. `nci init <run name> --goal "<their words>" --seat <you> ...`, inside the repository that holds the work. It makes `nci/<run name>/`.
   Settings, in the human's words:

   | They say | Setting |
   |---|---|
   | "make her look like the picture" | `--goal`, kept word for word; it can be loose |
   | "for an hour" / "10 times" | `--minutes 60` / `--generations 10`: the most allowed, never a target |
   | "keep 4 seats" | `--previous 4` |
   | "Opus one round, then Astra one round" | `--maker claude:<model>:1:medium --maker codex:<model>:1:medium` (harness, model, rounds, effort), repeated in that order |
   | (nothing about models) | two different ones in turn, if you can: they catch different faults |
   | "a reviewer that sees them all" | a `special_seats` row: `lives: run`, `reviews: yes` |
   | "I'll review" | `meta/judge` |

4. Fill in `run.dd.json` with `ddocs`, from the repository's top folder: targets (and what in each picture does **not** count, such as a smile or
   the light), views, special seats, what is locked. Give a special seat a readable id, with no `--mint`
   (`{"id":"outside-eye",...}`): it signs its reviews with that.
   **Does another run work in this repository?** Then fill in `scope` too, and show it to the human with the picture: [`beside`](beside.md).
   Must commits here name their job? Put those words in `meta/commit_prefix`, such as `"042 s03:"`; nci then prints each message.
5. **Check the target can be reached.** Put it beside the starting point. If they differ in something no small change can fix
   (a smiling picture against a face at rest), sort that out first.
6. Make sure a generation can **see its result where it will finally be used**, and write how in `views`: a name, what it shows, and its exact
   command, so that it comes out the same each time. Make each one now, before any change, and put the file in its `before`: every before/now picture uses that, never the round before.
   `ddocs add "<run>/run.dd.json#views" '{"name":"bend","what":"round the bend","command":"..."}' --mint lg` (name: small letters, numbers and -). A project tool that reads
   this list can keep each `before` itself. Generations add views as the work moves on, each with its own. Make that **one command** early: it makes every
   view, reports once, and prints only the pictures `tools/small` made; short and rough while trying ideas, full quality for the last look. You or g001 writes it.
7. Write `instructions.md`: one page for someone who knows nothing about the task. It has two parts:
   - `Right now`, the handover, replaced whole for every generation.
   - `Always`, what any generation needs. It changes only when a lesson will still be true ten generations from now.

The run keeps its own copy of these pages, the helper and the form, in `<run>/skill/` and `.dd/schemas/nci-<run name>/`. A newer nci changes
nothing until you run `nci update <run>`, between generations.

To change what a generation must fill in, edit `.dd/schemas/nci-<run name>/generation/`: `template.json` is the
starting form with its checks, `schema.json` says what is required. `nci close` follows both.

## Get a PA

For about five generations or more, start a seat to run the chain, always with `--role worker`; a cheaper model may do. Make it a
Claude Code or Codex seat: nci can measure only those. Put its id in `meta/pa` and send it the run folder and
[`pa`](pa.md). You keep the goal, it does the rest. Write what matters into the run folder, not only into messages: a fresh PA must be able to take over.

Then the first focus: [`run`](run.md).
