# Building a role on a type

How to make a role your community needs: pick its type, give what the type requires, change a default rule when you must, and start a seat in it.

## Pick the type

A role says what a seat is responsible for; its type says how the seat lives. Read the ten with `pij docs get types` (or `pij directory types`) and pick the one whose lifecycle fits:

| If the holder | Type |
|---|---|
| builds one workstream step, then is compacted | coder |
| judges one piece of work at its exact version, then is compacted (by default) | reviewer |
| does one other piece of work, then is closed | worker |
| owns one area while it matters and keeps what it learns written down | knowledge |
| is the only writer of one shared thing | steward |
| reacts to events and rebuilds from current state, keeping nothing it cannot re-derive | watcher |
| is one person's seat into the fleet | human-window |

prime, pa and project-manager are for the seats that hold those positions. Assigning a pa or project-manager role makes its holder a `pa` or `pm`; the prime type grants nothing, only the designation does (`pij docs get concepts#authority-comes-from-position-which-a-roles-type-sets`).

When none fits, pick the nearest and say what you wished existed with `--type-suggestion <text>`.

## Write it

Start from a template when one fits; it supplies the type:

    pij directory templates
    pij directory add <id> --from template:<name> --why "<why the community needs it>"

Otherwise give everything yourself:

    pij directory add qa --why "a QA role" --title QA --type reviewer \
      --holders one --rule "A verdict on every PR." \
      --packet "Review each PR at its head."

`add` refuses a role with no type (`E-RS-TYPE-MISSING`, listing the ten) or an unknown one (`E-RS-TYPE-UNKNOWN`).

## Give what the type requires

Some types need a field of the role (`E-RS-TYPE-FIELD` names it):

- knowledge: `--keeps <artefact>`, the graph or file it keeps current.
- steward: `--sole-writer-of <thing>`, what only it writes.

`pij docs get types/<type>#a-role-of-this-type-must-give` lists them for one type.

## Change a default rule

Each type's rules are `fixed` (every role of the type follows it) or `default` (a role may change it with a reason):

    pij directory edit <id> --why "<why>" --type-change <rule>=<what instead, and why>

A fixed rule, an unknown rule or a change with no reason refuses (`E-RS-TYPE-RULE`). `pij docs get types/<type>#rules` shows each rule's id and mode.

## The seed

Each type has a seed: the opening text for a seat of that type. pij ships one per type; a repo may keep its own in governance:

    pij directory types <type> --seed
    pij directory seed <type> --file <path> --why "<why>"

## Hold it

Start a new seat in the role. pij assembles its first turn (the type's seed and a pointer to its type page, the role's text with its parameters filled, your focus and packet, and the role's memory index), commits it to governance with the holding, and sends it as the seat's first message:

    pij directory show <role> --first-turn [--set <name>=<value>]...
    pij-rs spawn --as role:<role>[/<instance>] [--set <name>=<value>]... [--focus <text>] [--packet <file>]

`show --first-turn` prints what the seat would be told and starts nothing. Or give the role to a seat that is already running; requests queued for the role are delivered to it:

    pij directory assign <role> <seat> --why "<why>"

`pij directory` then shows the role, its type and its holder. Roles written before types: `pij directory retype` proposes a type for each, and `--apply --why <text>` writes them.

To start several roles together, with shared parameters, as one pod: `pij docs get pods`.
