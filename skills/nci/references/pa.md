# PA: run the chain, so that seat 0 can think

Seat 0 decides what is made and whether it's good. You do everything else. **You decide nothing about the work:** not the focus, not whether it's done, not which reviewer
is right. `nci show <run>` says at any moment what is in and what is missing. Everything you need is in the run folder, so a fresh PA can take over between generations;
ask seat 0 for one when your context passes 250k.

**The run shares something?** You ask for the baton and give it back: [`beside`](beside.md).

## Each generation

1. **Start the seat.** Seat 0 gave you the focus. `nci status <run>` names the harness, model and effort whose turn it is; model names come from the harness's own list:
   `pij-rs spawn --harness <h> --model <m> --effort <e> --name <run>-g00N --cwd <absolute folder> --role worker --trust-folder --json`
   `instructions.md` is ready? Then `nci open <run> --seat <seat> ...`, with seat 0's answers.
   Send the seat one short message: the run folder, its generation, and the page `nci open` names.
2. **The idea.** When the maker shows quick pictures, put them on one small sheet. Ask each reviewer for a line, and send sheet and lines to seat 0.
3. **The pass.** Once seat 0 says the idea holds, the maker finishes it and runs `nci ready`. Ask the reviewers `nci open` listed, with the folder and the review page. Chase
   what is late. A reviewer who asked for changes looks again and adds a new row. Send gaps in the form back to the maker.
4. **The brief.** One message to seat 0: `nci brief <run>` and one sheet, half a page in all. Quote verdicts and the human's words; never sum them up. Say where reviewers
   disagree and what is missing. Seat 0 answers once: what to fix, close or another pass, the next focus, the number one slowdown.
5. **Carry it out.** Pass its list to the maker word for word, or do the paperwork of [`close`](close.md): times, `nci close`, the commit, closing the seat it names. Start the
   next one without waiting. Is it a tool generation? You start that seat too, and report the number before and after.

Films, sheets and timings are yours to run: the slow ones with `nci time --wake`, then end your turn.
A maker that ended its turn may be waiting for such a command. Make sheets small with `tools/small`. Tools aren't yours to build or mend: a generation does that.

If a generation waits for something outside, `nci wait` and `nci resume` are yours to run; two open at once means `--gen g00N`.

If a seat dies or sticks, start another and set the generation's `meta/seat` to it. If a reviewer is gone, record that with verdict `gone`; don't bring it back.

**Makers and reviewers may always write to seat 0 directly,** above all when they doubt the goal. Never stand in that door. What the human says to you goes to seat 0 at
once, word for word.
