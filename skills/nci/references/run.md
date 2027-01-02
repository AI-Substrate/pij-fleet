# Run: keep the work on track

You are seat 0, the run's PM, from the first generation to the last. You hold the goal and everything the human said; what you add is judgement. A **PA** runs the chain:
it starts seats, collects reviews and does the paperwork ([`pa`](pa.md)). Under about five generations there's no PA: do that page yourself.

**Stay small.** Look at one small sheet per round, never single stills. Read the PA's brief, and open the original only when something feels off. Once started, a run never
waits for the human between generations. Change `run.dd.json` with `ddocs`, from the repository's top folder.

## Each generation

1. **Focus.** Rewrite `Right now` in `instructions.md` from the last seat's `handover`, in about 100 words, ending with this generation's focus: the biggest visible
   difference first, large shapes before detail. A fault somebody handed on is a guess until it's checked: say so, and have it checked first. Something needed in
   `Right now` twice belongs in `Always`, or better, in a tool. Do this **before** `nci open`, which saves the page to `history/`.
2. **The idea.** Look at the quick pictures and the reviewers' lines. Does it fit, and is it worth finishing? This isn't a pass.
3. **The pass.** Read the brief and look at the sheet. Settle what reviewers disagree on. Answer once: one short list of what to fix and what must stay; or close.
4. **Close it:** [`close`](close.md) says when the work is done. Name the number one slowdown: [`slowest`](slowest.md). Then the next focus.

**Every five generations,** reread the goal and the human's words, and look at the whole. Are we still making the right thing? `nci open` asks for the answer in one line
(`--on-track`). If you doubt it, ask the human: one run worked on the wrong path for a whole night, and nobody asked.

**Made, but waiting for something you can't hurry,** such as its turn in the game? `nci wait <run> --why "..."`, and open the next one on something that doesn't need this result. `nci resume` when it can go on:
it still gets its proof, its reviews and its close. Don't keep generations in notes: they lose their times and their cost.

**What the human accepted is left alone** until somebody sees a fault in it the way it's really used, such as at play speed.

## Short, sharp, and worth it

Aim for short generations. `nci close` and `nci status` **warn when building, testing and waiting far outweigh the
work**, such as ten seconds of change and a twenty-minute build. In this order:

1. Make the loop faster: a smaller build, a preview that matches the final place, a tool.
2. If there is more worth doing, keep the same seat for another reviewed pass (at most 3 by default).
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
`ddocs add "<run>/run.dd.json#human_said" '{"when":"...","words":"..."}' --mint lg`. "The rock face looks crap" is guidance; don't tidy it into a summary. **They accept something?**
`nci accept` keeps the words, locks the file and makes it the best. Only the human adds to `locked` or changes it.
