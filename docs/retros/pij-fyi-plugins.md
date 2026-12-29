# pij-fyi-plugins

**magicWand:** A private daemon fixture with a real SQLite queue and an isolated
state directory that never enters user-home setup. The FYI HTTP tests now run
that path across a restart, with a script exercising the delivery contract.

**difficulties:** D-259-1. The claim, not the last run, is the baseline.
Both typed hooks and queued ride-alongs change the same FYI state; a SQLite
trigger records delivery within either transaction and rolls back with it.
