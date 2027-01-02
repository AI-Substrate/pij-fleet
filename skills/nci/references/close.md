# Close out: a pass, a generation, a run

Every close-out begins with **is it done?** and ends with what comes next. Seat 0 decides that; the PA, if there is one, does the rest. `nci` lists what is missing and never judges the work: people who looked at it do.

## Is it done?

Ask: **what, by name, is still worth doing?**

- **Nothing to name: done is done.** No more passes, and no generation just to confirm it. Passes and the budget are the most allowed, never a target.
- **The maker's word isn't enough.** Somebody who didn't make it has looked at the result and agrees. Makers stop too early as often as they go on too long.
- **Something is weak:** name it, and give it another pass or another generation.
- **Tired, stuck or out of ideas isn't done.** Change the approach: see "When it stops getting better" in [`run`](run.md).

## A pass

It ends when every reviewer has answered.

1. The maker's entries in `report.md` are true and useful to somebody else. Once a reviewer saw a fix work, "guess" becomes "seen by g00N".
   The maker changes its own entry if a review proved it wrong.
2. The now-pictures were made after the last change, and the time is recorded.
3. Something named is still worth doing: `nci pass <run> --todo "<what, by name>"`. Otherwise close the generation.

## A generation

1. **The gift works:** run the tool yourself, or read the line as someone new.
2. **The page:** settle every instruction change. Put it into `Always` or decline it, then mark the row. New lines push out old ones.
3. **The lists:** if this is the best so far, update `best` in `run.dd.json` (work in parts: keep a best for each part). Add what failed to `tried`,
   with a picture and the reason. The whole generation failed? `nci close <run> --refused "<why>"` does that, and the earlier one stays.
4. Record the time (`nci lap <run> --kind review --what "..."`), add seat 0's review row (`as: seat-0`) in its own words, then `nci close <run>`.
   **It refuses until everything is there, and lists what isn't. Don't work around it.** Send the list to whoever owes it.
5. Only once it has said yes: commit the run folder. Then tell the human, with the new pictures, what is still wrong and no question.
6. Close the seat it names with `pij close <seat> --stop`, and any special seat that lives for one generation.

**Next:** name the number one slowdown: [`slowest`](slowest.md). Then: this part is done, or still weak. In a run with parts a weak part gets another generation, now or later; no part has a set number. When none is weak,
look at the whole once more.

## A run

It ends when nothing is weak after that last look, the budget is used up, or the human says stop.

1. Close the generation that is open, and start no more.
2. Make before/now pictures of the whole.
3. Edit `report.md`, which the makers wrote as they went. Two or three pages, pictures beside the words:
   - Merge repeats into types and count them: "its foot doesn't meet the ground", not "the palm". What came back five times matters most.
   - Fill in the other parts, with the short version last.
   - Say what was seen to work and by whom, what is opinion, and whether the human has judged it.
   - If you took lines from an earlier run's report, mark there which helped and which were wrong.
4. Commit the run folder, then `nci finish <run> --why done|budget|stopped --look "<what the last look showed>" --judge "<what the human still has to judge>"`.
5. Close the seats it names. Stay open yourself for another round.
6. Send the human and the prime: the pictures in order with your pick and why, the report, what they still have to judge, how long each harness and
   model took and how often it did better (`nci status`), which gifts later generations really used, and what should change in this skill.

## Tidying

**Never delete what the run made.** Pictures, films and history stay until the human asks for a clean-up. Scratch and temporary files of this run may go,
by name, never by pattern. Stop only processes this run started, by the pid you saved.
