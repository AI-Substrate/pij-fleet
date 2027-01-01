# A generation: do one, or review one

`nci` below means `node <this skill's folder>/tools/nci.mjs`. Keep what you read small.

## Doing one

1. Read `<run>/run.dd.md` (the goal, **everything in human_said**, locked, tried, best) and `<run>/instructions.md`.
   Stuck or unsure? Ask seat 0 or an earlier seat with `pij send`.
2. Choose where to start: the previous generation, an earlier one, an old commit or from nothing. Look at `best` first;
   the latest isn't always the best. Record the exact file or commit and why in `start_from`. Each closed generation is
   tagged `nci/<run>/g00N` in git. If the file you were told to use is missing, stop and ask; don't use another.
3. Do **one** thing, short and sharp. Look at every standard view: fixing one thing often breaks the next.
   **Already good? Say so, show it, change nothing.** That is a full result. Don't go on for the sake of it.
4. Time it as you go, and never guess afterwards:
   - `nci lap <run> --kind make --what "<text>"` records the time since the last mark. Do it at each change of activity.
   - `nci time <run> --kind build --what "<text>" -- <command>` records a command. Lap first, so your own work isn't lost.
   - A **pass** ends when reviewers have looked at it. Your own rounds of looking and fixing are steps, not passes. Seat 0
     starts the next pass; `nci` keeps everything in `meta`, so never set it yourself.
5. **Leave a gift.** The next seat starts knowing nothing you learned. When something slows you down, don't just work
   round it: fix it for everyone after you. Best is something that does the work (a command, a faster preview, a check, a
   clearer error); next best is one line in the instructions. List tools in `tools_made` with the command to run them.
   If an inherited tool or line is wrong, fix it where it lives, don't route around it.
6. Fill in `generations/<you>/generation.dd.json` with `ddocs`, from the repository's top folder:
   `ddocs set "<file>#work/did" "<text>"`, `ddocs add "<file>#artefacts" '{"path":"front.png","what":"front view"}' --mint lg`
   (`lg` works for a new row in any list here; ddocs only accepts its own prefixes, and names any field you left out)
   - `work`: what you did (seat 0 fills in `focus_from`); `against_best` (`better`, `same`, `worse`, `first`, or `unchanged` if
     you left it as it was) and where you see it; `commit` (the last one, if there are several), or `none: <why>` if git can't hold it or nothing changed. Being
     worse is fine; hiding it isn't. `done`: `yes` if, looking at the result, nothing more is worth doing here; otherwise
     `no`. Tired or stuck isn't done.
   - `artefacts`: every picture, video and file, saved in your generation's folder, also when you changed nothing. Delete nothing.
     For before and now, before is how it was when you started, never your own first pass. After a later pass, make every
     standard view again, so reviewers judge what is there.
   - `inherited`: the tools and instructions you were handed, from whom, and whether each `helped`, went `unused` or
     `hurt`, and how. Be honest: it tells the seats after you what to keep.
   - `experience`: what helped, what slowed you, the one thing you `wished` you'd had, and the `gift` you left. If you can
     build what you wished for in a few minutes, build it now: that is the gift. "None: <why>" is a fair answer.
     `handover`: what the next seat must know about **right now**: what you just changed, what is half done or fragile.
     Lessons that stay true go in `instruction_changes` instead. `next`: the one thing you'd look at next, and why, or
     "None: <why>" if it's done. It stays in the form; seat 0 reads it there.
   - `instruction_changes`: add, change or **retire** a line, and why, or one `none` row saying why none. Ask what would
     have made your start easier.
   - `checks`: settle each one.
7. Commit your work, tell seat 0, and stay open. Fix what reviewers find with seat 0. You will review the next ones.

Never spend money, use outside services or touch other people's files unless the instructions say you may.

## Reviewing one

Look at the pictures before you read the explanation. Then add a row to `reviews`: `as` (your generation, such as `g002`,
or your special seat's id), your `seat`, the `pass`, and a `verdict` of `accept` or `changes`.

- `work`: is it closer to the goal and to what the human said? Is anything broken that used to be right? Was something in
  `tried` tried again? Accept an honest step; you aren't judging whether the whole goal is met. **If it says `done: yes`,
  accepting means you looked and agree.** If you don't, ask for `changes` and name what is still worth doing.
- **The gift:** would it have helped you? If your own gift went unused or hurt, find out why and fix it.
- `instructions`: what did you learn that this seat didn't know? Which line misled it, or is no longer needed? Add a row to
  `instruction_changes` for each, with your seat in `by` and `outcome` `pending`; seat 0 settles it.

After a fix, look again and add a **new** row for the same pass.
