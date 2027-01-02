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
- Tools that belong to the project, not the run, change through the project's prime.
- The number can't be met? Close it with `met: no`, say why, and carry on.
