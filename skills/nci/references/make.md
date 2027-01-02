# Make: do one generation

`nci` below means `node <this skill's folder>/tools/nci.mjs`.

**Start small:** begin the work under 80k of context (Claude: 110k). Read this page, the two in step 1 and your own part of any plan.
From an earlier form or script take only the lines you need; of a tool read the help, not the source.
Look at pictures through `<run>/tools/small <picture>...`.

1. Read `<run>/run.dd.md` (the goal, `scope`, **everything in human_said**, locked, tried, best) and `<run>/instructions.md`.
   Unsure? Ask seat 0 or an earlier seat with `pij send`.
2. Choose where to start: the previous generation, an earlier one, an old commit or from nothing. Look at `best` first. Record the exact file or commit and why in `start_from`. Git has each closed generation
   as `nci/<run>/g00N`. If that file is missing, stop and ask.
3. Do **one** thing. Look at every row of `views` in `run.dd.json`: fixing one thing often breaks the next.
   **The work moved on?** Add a view; film its `before` first, while that place is untouched. A changed view is a new one; `dropped` says why one went.
   **Already good? Say so, show it, change nothing.** That is a full result.
   **Show the idea before you finish it:** send seat 0 quick pictures first. The slow part (save, build, film) waits until the idea holds.
4. Time it as you go:
   - `nci lap <run> --kind make --what "<text>"` records the time since the last mark, at each change of activity.
   - `nci time <run> --kind build --what "<text>" -- <command>` records a command. Lap first, so your own work isn't lost.
     **Over a minute? Add `--wake`, then end your turn.** A message with the result wakes you.
   - A **pass** ends when reviewers have looked at it. Your own rounds of looking and fixing are steps. Never edit
     `meta`; seat 0 starts the next pass.
5. **Leave a gift.** When something slows you down, fix it for everyone after you. Best does the work: a command, a faster preview, a check, a
   clearer error. If a tool could prevent the mistake, change the tool: a line in the instructions gets missed. List tools in `tools_made` with the command to run them.
   If an inherited tool or line is wrong, fix it where it lives.
6. Fill in `generations/<you>/generation.dd.json` with `ddocs`, from the repository's top folder:
   `ddocs set "<file>#work/did" "<text>"`, `ddocs add "<file>#artefacts" '{"path":"front.png","what":"front view"}' --mint lg`
   (`lg` works for every list here; ddocs names any field you left out)
   - `work`: what you did (seat 0 fills in `focus_from`); `against_best` (`better`, `same`, `worse`, `first`, or `unchanged`) and
     where you see it; `commit`, the last one, or `none: <why>`. Being worse is fine; hiding it isn't. `done`: `yes` only if, looking at
     the result, nothing more is worth doing here. Most makers say `yes` too early.
   - `artefacts`: every picture, video and file, saved in your generation's folder. Delete nothing. Each view is compared
     with its own `before`, never your own first pass. After a later pass, make every view again.
   - `inherited`: each tool and instruction you were handed, from whom, and whether it `helped`, went `unused` or `hurt`, and how.
   - `experience`: what helped, what slowed you, what you `wished` you'd had, and the `gift` you left. If you can build what
     you wished for in a few minutes, do. "None: <why>" is a fair answer. A project tool fell short? Say which, what you needed, and the cost.
     `handover`: what the next seat must know **right now**: what you just changed, what is half done or fragile.
     `next`: the one thing you'd look at next, why, and whether you checked it or are guessing.
   - `instruction_changes`: lessons that stay true: add, change or **retire** a line, and why, or one `none` row saying why none.
   - `checks`: settle each one.
7. **Write down what you learned** in `<run>/report.md`, for a different place or face: one entry for each real fix, in the form it shows.
   Name the type, not the thing; it's a guess until a reviewer saw it work. Correct your own entry if it proves wrong; beside somebody
   else's, say what you found. No fix, no entry.
8. Commit your work, every message beginning with `meta/commit_prefix` if the run has one. Run `nci ready <run>`, tell seat 0, and stay open: you fix what reviewers find, then review the next ones.

Never spend money, use outside services or touch other people's files unless the instructions say you may.
