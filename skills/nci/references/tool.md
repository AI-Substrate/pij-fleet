# A tool generation

The work itself waits. Your job is one tool: make it, or make it faster. [`make`](make.md) holds as always, with these differences.

1. The form's `tool` section says what it must do, what the job costs `now` and the number to `beat`. **Measure the job yourself before you change anything**, and correct `now` if it's wrong.
2. Make the smallest thing that meets the number: one command with this run's own settings in it, so the next seat types no options and reads no help. It reports once:
   over a minute, its line in the instructions starts with `nci time <run> ... --wake --`.
   Pictures come out through `tools/small`, and only the small path is printed. It says plainly when something fails.
3. Measure the **same job** again. Write the result in `tool/after`, and `yes` or `no` in `tool/met`. Short of the number is an honest answer.
4. Put it in `<run>/tools/` and list it in `tools_made`. It first runs `tools/count-use <its name>`. Give it one line in the instructions.
5. Leave the work as it was: `against_best` stays `unchanged`. `done` is `yes` when the number is met.

**Changing a tool others use?** Old calls must still work, and runs at work get it between generations.

**Reviewing one:** run the tool yourself on a real job. Is it right, is the number true, and would you use it? An `accept` means you ran it.
