---
name: nci
description: Run a creative or fuzzy task as a chain of short generations, each done by a fresh seat with a small context, while a long-lived seat 0 runs it and the last few seats stay open to review (nano-context-iteration). Each generation improves the work and also the instructions and tools the next one inherits. Use when the user says "nci", "nano context iteration", "generations", "iterate on this for an hour", "iterate 10 times", or wants many tries at something judged by eye, such as making a face match a picture.
---

# nci: nano-context-iteration

One agent grinding at a creative task fills its context and loses the plot. Here each **generation** is a fresh seat
that reads one page, does one short piece of work and hands on. A run makes two things: the work, and instructions and
tools that get better each time. Agents don't do the second unprompted: they work around a problem for themselves, and
the next one hits it again. So **every generation leaves a gift for the next one**, and says what it was handed and
whether that helped.

## Who does what

- **Seat 0** lives for the whole run. It talks to the human and the prime, and opens, looks at and closes generations. It doesn't do the work.
- **A generation's seat** does the work, in one or more reviewed **passes**, and fixes what its reviewers find.
- **Previous seats** stay open to review the next ones, two by default.
- **Special seats** are optional, with one job each, such as an outside eye that sees every generation.

## Find your page, and read only that one

| Your job | Page |
|---|---|
| Set up a run | [`start`](references/start.md) |
| Run it: open, look, get it reviewed | [`run`](references/run.md) |
| Do a generation | [`make`](references/make.md) |
| Review one | [`review`](references/review.md) |
| Name what slowed the last generation | [`slowest`](references/slowest.md) |
| Make or review a tool | [`tool`](references/tool.md) |
| Close a pass, a generation or the run, and know when it's done | [`close`](references/close.md) |

The helper is `node <this skill's folder>/tools/nci.mjs`, written `nci` in the pages. It names the next page as it goes, and `--help` lists its commands.

## The run folder

```
<project>/nci/<run>/
  run.dd.json         goal, settings, what the human said, what is locked, tried and best
  instructions.md     the one page the next generation reads
  report.md           what was learned, for the next similar run
  history/            the instructions as each generation got them
  generations/g001/   the form, and everything that generation made
  tools/              tools made for this run
  skill/              the nci this run started with; its pages and helper are the ones to use
```

Only the run's records live here; the thing being made stays in its normal place. Git keeps text and tools. Pictures and
films stay on the machine. `.dd.json` files are changed with `ddocs`, run **from the repository's top folder**; never edit the `.dd.md` copies.
