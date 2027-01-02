# Review: look at someone else's generation

Seat 0 gives you a generation's folder, `<run>/generations/<it>/`. Its form is `generation.dd.json`; the goal and what the human said are in `<run>/run.dd.md`.

**Asked about quick pictures?** Judge only the idea: does it fit, is it worth finishing? Answer seat 0 in a line or two, with no row.

**Asked about a finished pass?** Look at the pictures before you read the explanation. Then add a row to `reviews`: `as` (your generation, such as `g002`,
or your special seat's id), your `seat`, the `pass`, and a `verdict` of `accept` or `changes`.

- `work`: is it closer to the goal and to what the human said? Is anything broken that used to be right? Was something in
  `tried` tried again? Accept an honest step; you aren't judging whether the whole goal is met. **If it says `done: yes`,
  accepting means you looked and agree.** If you don't, ask for `changes` and name what is still worth doing.
  Say whether you checked a fault or only suspect it: a guess that two reviewers repeat is still a guess.
- **`<run>/report.md`:** are the maker's new entries true, and useful to somebody on a different place? If you saw the fix work, say so.
- **The gift:** would it have helped you? If your own gift went unused or hurt, find out why and fix it.
- `instructions`: what did you learn that this seat didn't know? Which line misled it, or is no longer needed? Add a row to
  `instruction_changes` for each, with your seat in `by` and `outcome` `pending`; seat 0 settles it.

**Something that moves is never judged from stills alone:** watch it at play speed, then step through the moments that matter. Two of you? One watches it move, the other measures,
and next time you swap: each way finds faults the other misses. Write your verdict before you read the other's.

After a fix, look again and add a **new** row for the same pass.

Add rows from the repository's top folder:
`ddocs add "<folder>/generation.dd.json#reviews" '{"as":"...","seat":"...","pass":1,"verdict":"...","work":"...","instructions":"...","gift":"..."}' --mint lg`
Then tell seat 0 your verdict.
