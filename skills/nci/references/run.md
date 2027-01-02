# Run: open, look, close, repeat

You are seat 0. Keep your context small too. Pictures and your own commands fill it most: look at one small sheet per round, never single
stills. `nci show <run>` says in one go what changed, which reviews are in, what the form lacks and what it cost. Keep messages short. Once started, a run never waits for the
human between generations. Change `run.dd.json` and forms with `ddocs`, from the repository's top folder.

## Each generation

1. Rewrite `Right now` in `instructions.md` from the last seat's `handover`, in about 100 words, ending with this
   generation's focus: the biggest visible difference first, large shapes before detail. A fault
   somebody handed on is a guess until it's checked: say so, and have it checked first. Do this **before** `nci open`,
   which saves the page to `history/`. Something needed in `Right now` twice belongs in `Always`, or better, in a tool.
2. `nci status <run>` names the harness, model and effort whose turn it is. Start that seat fresh, then open:
   `pij-rs spawn --harness <h> --model <m> --effort <e> --name <run>-g00N --cwd <absolute folder> --role worker --trust-folder --json`
   `nci open <run> --seat <seat> ...`. From the second on it also wants the number one slowdown: [`slowest`](slowest.md).
   Model names come from the harness's own list. Send the seat one short message: the run folder, its generation and
   the page `nci open` names. Everything else is on the instructions page.
3. When it shows quick pictures of its idea, look, and ask the reviewers `nci open` listed for a line each. This isn't a pass. Turn what they say
   into one short list, with what must stay. Once the idea holds, it finishes, and they review the pass: give each the folder and the review page.
4. Work with the seat to fix what they find. A reviewer who asked for changes looks again and adds a new row.
5. Close the pass or the generation: [`close`](close.md). It also says when the work is done. If it isn't, start the next generation
   without waiting.

If a seat dies or sticks, start another and set the generation's `meta/seat` to it. If a reviewer is gone, record that
with verdict `gone`; don't bring it back.

## Short, sharp, and worth it

Aim for short generations. `nci close` and `nci status` **warn when building, testing and waiting far outweigh the
work**, such as ten seconds of change and a twenty-minute build. In this order:

1. Make the loop faster: a smaller build, a preview that matches the final place, a tool.
2. If there is more worth doing, keep the same seat for another reviewed pass: `nci pass` (at most 3 by default).
3. Batch several small changes into one build.

Tell the prime if none of these helps.

## Testing something about the run

You or the prime can change how the run works, always between generations. To learn from a change, give it to half of them,
with the same mix of harnesses, places and early and late in each half.
**Don't tell the iteration seats or reviewers about it,** or that anyone is comparing them: they should act normally.

One test is always available. Each generation leaves a `next`: what it would look at next. For half of them, use it as the
next one's focus (`focus_from: previous`). For the other half, choose the focus yourself **before** you open its form or report
(`focus_from: seat-0`). Word it the same way both times and fill in `work/focus_from` yourself. What the human asks for
comes first (`human`) and doesn't count. `nci status` compares them. Don't add generations to make the halves even.

## When it stops getting better

After 3 generations with no clear gain and nobody calling it done, don't start a fourth the same way. Question the target, the starting point or
the method, get a fresh outside look, and change one of them. The run carries on.

## What the human says

Put every word they say into `human_said`, **verbatim**, whichever seat they said it to, and send it to every open seat
straight away:
`ddocs add "<run>/run.dd.json#human_said" '{"when":"...","words":"..."}' --mint lg`. "The rock face looks crap" is guidance; don't tidy it into a summary. What they accept goes in `locked`
with the exact file and its hash. Only the human adds to `locked` or changes it.
