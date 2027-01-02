# Beside: several things at once

## Several parts in one run

One goal, several pieces, such as four moves of one figure? Name the part when you open: `nci open <run> --part leap ...`. Within a part it's one generation at a time, and makers take turns; parts go side by side.
Each part keeps its own accepted state (`nci accept`). Everything else is shared: what the human said, instructions, tools and reviewers, who see all parts and so notice when one breaks the rule of another.

- A tool or piece that several parts use has **one owner at a time**: say in `Right now` who. Others wait for it or write a wish.
- The last two makers **of the part** review it. Two standing reviewers in `special_seats`, one of each kind, see all parts: worth having from the second part on.
- Start with one part. Add another only when a maker would otherwise stand idle: each open part costs seat 0 and the reviewers attention.
- Parts that share no words, tools or reviewers are better as runs of their own.

## Several runs in one repository

Each run has a card: rows in `scope` of its `run.dd.json`. `nci open` refuses while two runs at work change the same thing.

`ddocs add "<run>/run.dd.json#scope" '{"kind":"changes","what":"river road 0-450"}' --mint lg`

| Kind | What goes in it |
|---|---|
| `changes` | things, folders, or metres along a path |
| `reads` | what it only looks at |
| `batons` | what the runs use in turns, by the name of its pij baton |
| `hands_over` | what goes to which run, and when |
| `decides` | who settles it when two touch: the prime, never one of the runs |

- **nci only compares names.** It can't know that light, weather or a shared material touches everything: each of those belongs to one run.
- **Leave a gap between two stretches.** Films look over the edge, and trees and light reach further. Or both runs look at the seam together at the end.
- **On hold?** `nci pause <run> --why "<for whom>"`, or its card blocks the others. It starts again with `nci open ... --said "<the human's words>"`.

## A turn with something shared

**Does the project have its own command for a turn? Use that,** and leave the steps below to it. Otherwise the PA asks for the baton and gives it back (`pij orchestration baton request`, `return`). Several batons? Every run takes them in the same order.

1. Think, write, review and wait **without** the baton. Have the whole change ready first, and seen in the hardest light or place it must work in, wherever that can be seen without the baton.
2. Save what is there, so that you can go back.
3. Change, save, film. Check that it opens and plays.
4. Return the baton. From here on, a fault is mended with a new change, unless the project can take back one turn alone: your save from before the turn would also throw away the next run's work.

Undo only what your own run made. Who doesn't return a baton is asked first; then the one in `decides` takes it back.

`index.html` shows how long each generation waited and held. **Shorter turns make room for another run,** not more runs.
