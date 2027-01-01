---
name: nci
description: Run a creative or fuzzy task as a chain of short generations, each done by a fresh seat with a small context, while a long-lived seat 0 runs it and the last few seats stay open to review (nano-context-iteration). Each generation improves the work and also the instructions and tools the next one inherits. Use when the user says "nci", "nano context iteration", "generations", "iterate on this for an hour", "iterate 10 times", or wants many tries at something judged by eye, such as making a face match a picture.
---

# nci: nano-context-iteration

One agent grinding at a creative task fills its context and loses the plot. Here each **generation** (also called an
iteration) is a fresh seat that reads one page, does one short piece of work and hands on. Two things come out of a
run: the work, and instructions and tools that get better each time. **The environment is part of the job, not a side effect: every generation leaves a
gift for the next one.** Agents don't do this unprompted. They work around a problem once, for themselves, and the next
one hits it again. So each says what it inherited and whether that helped, and what it is leaving behind.

## Who does what

- **Seat 0** lives for the whole run. It talks to the prime and the human, sets up, starts each generation, takes small
  looks at the work, accepts reviews, and closes generations. It does not do the work itself.
- **A generation's seat** does the work, suggests changes to the instructions, and fixes what its reviewers find.
- **Previous seats** stay open to review the next ones. With 2 (the default), g001 reviews g002, g001 and g002 review
  g003, then g001 closes and g002 and g003 review g004.
- **Special seats** are optional and have one job each. Examples: one reviewer that stays for the whole run and sees
  every generation; or a new reviewer each time that sees only the target and the result.

Anyone can message anyone in the run with `pij send`. It is not a blind run.

**You are:** setting up or running a run → read [`references/seat-0.md`](references/seat-0.md).
Doing a generation or reviewing one → read [`references/generation.md`](references/generation.md). Read only yours.

## Settings, in the human's words

| They say | Setting |
|---|---|
| "make her look like the picture" | `goal`, kept word for word; it can be loose |
| "for an hour" / "10 times" | `--minutes 60` / `--generations 10` |
| "keep 4 seats" | `--previous 4` (`previous_seat_reviewers`) |
| "Claude Code Opus one round, then Codex Astra one round" | `--maker claude:<model>:1:medium --maker codex:<model>:1:medium` (harness, model, rounds, effort), repeated in that order |
| "a reviewer that sees them all" | a `special_seats` row: `lives: run`, `reviews: yes` |
| "save images here", "I'll review" | `artefacts`, `judge` |

Once started, a run keeps going by itself until the work is done or its budget is used up, whichever comes first. The
budget is a limit, not a target. It never waits for the human between generations.

## The run folder

```
<run>/
  run.dd.json            goal, settings, human_said, locked, open, tried, best, views (.dd.md is the readable copy)
  instructions.md        the one page the next generation reads: `Right now` on top, `Always` below
  history/               the instructions each generation started from
  generations/g001/      generation.dd.json (the closing form) and everything that generation made
```

`.dd.json` files are deterministic documents: change them with `ddocs set` and `ddocs add` **from the repository's top
folder** (elsewhere ddocs can't find the templates), and never edit the `.dd.md`. The
`nci` helper is `node <this skill's folder>/tools/nci.mjs`; run it with `--help` for its commands.

**One page, two lifetimes.** `Right now` is the handover: what is going on at this moment. It is replaced whole for every
generation. `Always` is what any generation needs, and changes only when a lesson will still be true ten generations
from now. Something needed in `Right now` twice belongs in `Always`, or better, in a tool.

**To change what a generation must fill in to close,** edit `.dd/schemas/nci/generation/` in the work's repository:
`template.json` holds the starting form and its checks, `schema.json` says what is required. `nci close` follows both.
Bring a change that proves itself back to this skill.
