# Seat 0: run it

You are the long-lived one. Keep your context small too: read results and reviews, not every file.

## 1. Set up, just enough

1. `nci init <run> --goal "<their words>" --seat <you> ...` inside the repository that holds the work. Then fill
   `run.dd.json`: targets (and what in each picture does **not** count, such as a smile or the light), views, special
   seats, where files go, who judges.
2. **Check the target can be reached.** Put the target and the starting point side by side. If they differ in something
   no small change can fix (a smiling picture against a face at rest), sort that out first. It wastes whole runs.
3. Make sure a generation can **see its result where it will finally be used**, with the same views each time. A rough
   command is enough. Don't design a toolset: generations build and improve their own tools.
4. Write `instructions.md`: one page, for someone who knows nothing about the task.

## 2. Each generation

1. `nci status <run>` names the harness and model whose turn it is. Start that seat fresh, in the work's folder:
   `pij-rs spawn --harness <h> --model <m> --name <run>-g00N --cwd <folder> --role worker --json`
   Model names come from the harness's own list. Then `nci open <run> --seat <seat>`.
2. Send it one short message: the run folder, its generation, this skill's `references/generation.md`, and the one thing
   to work on. Biggest visible difference first, large shapes before detail.
3. When it reports, take a small look yourself, then ask the reviewers `nci open` listed. Give each the generation folder.
4. Work with the seat to fix what they find. A reviewer who asked for changes looks again and adds a new row.
5. Settle every instruction change: apply it or decline it, and mark the row. New lines push out old ones.
6. If this is the best so far, update `best` in `run.dd.json`. Add what failed to `tried`, with a picture and the reason.
7. Record the time since the last mark (`nci lap <run> --kind review --what "..."`), add your own review row
   (`as: seat-0`), then `nci close <run>`. **It refuses until the form is complete, timings
   included, and lists what is missing. Don't work around it.** Send the list to whoever owes it.
8. Close the seat it says is no longer needed: `pij close <seat> --stop`. Close a `lives: generation` special seat too.
9. Show the human the new pictures, with what is still wrong, and no question. Start the next one without waiting.

If a seat dies or sticks, start another and set the generation's `meta/seat` to it. If a reviewer is gone, record that
with verdict `gone`; don't bring it back.

## Short, sharp, and worth it

Aim for short generations. `nci close` and `nci status` **warn when building, testing and waiting far outweigh the
work**, such as ten seconds of change and a twenty-minute build. Act on it, in this order:

1. Make the loop faster: a smaller build, a preview that matches the final place, a tool.
2. Keep the same seat for another reviewed pass: `nci pass <run>` (at most 3 passes by default). Reviewers look at each.
3. Batch several small changes into one build.

Tell the prime if none of these helps.

## When it stops getting better

After 3 generations with no clear gain, don't start a fourth the same way. Question the target, the starting point or
the method, get a fresh outside look, and change one of them. The run carries on.

## What the human says

Put every word they say into `human_said`, **verbatim**, whichever seat they said it to, and send it to every open seat
straight away:
`ddocs add "<run>/run.dd.json#human_said" '{"when":"...","words":"..."}' --mint lg`. "The rock face looks crap" is guidance; don't tidy it into a summary. What they accept goes in `locked`
with the exact file and its hash. Only the human adds to `locked` or changes it.

## Ending

When the budget is used up, or the human says stop, finish and close the current generation, and start no more. Then send
the prime and the human: the pictures in order, your pick and why, how long each harness and model took and how often it
did better (`nci status`), what the instructions learned, and what should change in this skill. Close the other seats and stay open
for another round. Keep every artefact until someone asks for a clean-up.
