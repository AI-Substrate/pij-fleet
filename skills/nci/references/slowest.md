# The number one slowdown: name it, then have it fixed

You are seat 0. After every close, before opening the next generation, look at what the last one cost. `nci close` and `nci show <run>` list it; `index.html` has more. Minutes per program overlap: a command that films
and saves counts for both.

**Name one slowdown, not a list,** with its cost in minutes and repeated commands: "filming: 4 minutes and 6 commands a round". Look for:

- the same command typed again by generation after generation;
- one kind of step that takes a large share of the time;
- the same failure twice, or the same help read again and again.

**Is it worth fixing now?** Time lost per generation, times the generations likely left, against the time to build it. Near the end of a run, rarely.
`nci open` wants the answer:

- **Yes:** `nci open <run> --seat <new seat> --slowest filming --costs "4 minutes, 6 commands a round" --tool "one command makes every view, in the background" --beat "1 command, under 2 minutes"`
- **No:** `nci open <run> --seat <seat> --slowest filming --costs "..." --leave "<why not now>"`. A small fix can be part of that generation's job.

Named twice running and still there, it gets a tool generation. Only the human can say otherwise (`--said "<their words>"`).

## You never build or mend a tool yourself

Not even a small one: it fills your context, and that is the run's scarcest thing. A new seat does it. The PA starts it. You say what the tool must do and the number to beat, then check
the result.

## A tool generation

- The work pauses for one generation, which makes a tool or makes one faster. Same seats, reviews and close-out as any other; its maker reads [`tool`](tool.md) too.
- It doesn't count against a budget of generations. It does use time.
- Never two in a row. The next generation uses the tool and says whether it helped.
- The number can't be met? Close it with `met: no`, say why, and carry on.

## A tool that others use too

| Whose tool | Who changes it |
|---|---|
| The run's own, in `<run>/tools/` | a tool generation |
| The project's | its owner; a wish goes through the project's prime |
| nci itself | the seat that looks after nci |

Makers write in `wished` what a tool couldn't do. You keep the real ones in one list, one row for each:
`ddocs add "<run>/run.dd.json#wishes" '{"kind":"wish","tool":"film","needed":"a camera that looks at a named thing","cost":"3 tries, 6 minutes","hit_by":"g007"}' --mint lg`

- **Kinds:** `fault`: it doesn't do what its help says. `wish`: it could do more. `promote`: the run's own tool would help others as well.
- **The same wish again?** Add the generation to `hit_by`, not a new row. That count is your best argument.
- **Send a fault at once,** to the tool's owner, with the command and what came out. Send a wish when a second generation hits it, or when it's the number one slowdown.
  At most one letter after each close: "tool | needed | cost | stopgap". Fill in `sent` (date and time) and `to`.
- **Never wait for the answer.** Use a `stopgap` of your own meanwhile. `nci close` reminds you of what is open.
- **Fixed?** Write the `answer`. Retire the stopgap and every line in the instructions that avoids the old fault. The next generation says whether it `helped`.
- **Films and pictures must still come out the same,** or before and now can't be compared: say so when you ask for a change.
