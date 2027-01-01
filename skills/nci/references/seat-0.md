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
4. Write `instructions.md`: one page, for someone who knows nothing about the task. Fill in both parts.
5. Give each special seat a readable id with no `--mint` (`{"id":"outside-eye",...}`): reviewers sign with it in `as`.

## 2. Each generation

1. Rewrite `Right now` in `instructions.md` from the last seat's `handover`, in about 100 words, ending with this
   generation's focus: the biggest visible difference first, large shapes before detail. Do this **before** `nci open`,
   which saves the page to `history/`.
2. `nci status <run>` names the harness, model and effort whose turn it is. Start that seat fresh, then open:
   `pij-rs spawn --harness <h> --model <m> --effort <e> --name <run>-g00N --cwd <absolute folder> --role worker --trust-folder --json`
   `nci open <run> --seat <seat>`
   Model names come from the harness's own list. Send the seat one short message: the run folder, its generation and
   this skill's `references/generation.md`. Everything else is on the page.
3. When it reports, take a small look yourself, then ask the reviewers `nci open` listed. Give each the generation folder.
4. Work with the seat to fix what they find. A reviewer who asked for changes looks again and adds a new row.
5. Check the gift works: run the tool yourself, or read the line as someone new. If two generations were slowed by the
   same thing, nobody fixed it: make that the next generation's first job. Settle every instruction change: apply it to
   `Always` or decline it, and mark the row. New lines push out old ones.
6. If this is the best so far, update `best` in `run.dd.json` (work in parts, such as stretches of a path: keep a best for
   each part, and say on the page which one to compare with). Add what failed to `tried`, with a picture and the reason.
7. Record the time since the last mark (`nci lap <run> --kind review --what "..."`), add your own review row
   (`as: seat-0`), then `nci close <run>`. **It refuses until the form is complete, timings
   included, and lists what is missing. Don't work around it.** Send the list to whoever owes it.
8. Close the seat it says is no longer needed: `pij close <seat> --stop`. Close a `lives: generation` special seat too.
9. Commit the run folder (the closed form, `history/`, `instructions.md`). Show the human the new pictures, with what is
   still wrong, and no question. Start the next one without waiting, unless the work is done (below).

If a seat dies or sticks, start another and set the generation's `meta/seat` to it. If a reviewer is gone, record that
with verdict `gone`; don't bring it back.

## Short, sharp, and worth it

Aim for short generations. `nci close` and `nci status` **warn when building, testing and waiting far outweigh the
work**, such as ten seconds of change and a twenty-minute build. Act on it, in this order:

1. Make the loop faster: a smaller build, a preview that matches the final place, a tool.
2. If there is more worth doing, keep the same seat for another reviewed pass: run `nci pass <run>` yourself (at most 3 by default).
3. Batch several small changes into one build.

Tell the prime if none of these helps.

## Testing something about the run

You or the prime can change how the run works while it goes, always between generations. To learn from a change, give it
to half the generations and not the other half, with the same mix of harnesses, places and early and late in each half.
**Don't tell the iteration seats or reviewers about it,** or that anyone is comparing them: they should act normally.

One test is always available. Each generation leaves a `next`: what it would look at next. For half of them, use it as the
next one's focus (`focus_from: previous`). For the other half, choose the focus yourself **before** you open its form or report
(`focus_from: seat-0`). Word it the same way both times and fill in `work/focus_from` yourself. What the human asks for
comes first (`human`) and doesn't count. `nci status` compares them. Don't add generations to make the halves even.

## Stop when it's done

Passes and the budget are the **most** allowed, never a target. Nobody goes on for the sake of it.

- **Done is done.** A generation says `work/done: yes` from looking at the result, and the reviewers agree by accepting.
  Close it: no more passes, and no second generation just to confirm it.
- In a run with parts, a part that is still weak gets another generation, straight away or later, as you see fit. No part
  has a set number. When none is weak, look at the whole once more; if that is good too, the run is done.
- Being tired, stuck or out of ideas isn't done. That is the next section.

## When it stops getting better

After 3 generations with no clear gain and nobody calling it done, don't start a fourth the same way. Question the target, the starting point or
the method, get a fresh outside look, and change one of them. The run carries on.

## What the human says

Put every word they say into `human_said`, **verbatim**, whichever seat they said it to, and send it to every open seat
straight away:
`ddocs add "<run>/run.dd.json#human_said" '{"when":"...","words":"..."}' --mint lg`. "The rock face looks crap" is guidance; don't tidy it into a summary. What they accept goes in `locked`
with the exact file and its hash. Only the human adds to `locked` or changes it.

## Ending

When the work is done, the budget is used up, or the human says stop, finish and close the current generation, and start no more. Then send
the prime and the human: the pictures in order, your pick and why, how long each harness and model took and how often it
did better (`nci status`), which gifts later generations really used,
what slowed more than one of them, and what should change in this skill. Close the other seats and stay open
for another round. Keep every artefact until someone asks for a clean-up.
