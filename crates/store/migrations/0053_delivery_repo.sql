-- A delivery's identity includes the GitHub repository its PR is in.
--
-- Until now a delivery was (project, pr, address): a project whose PRs live in
-- two repositories mixed up PRs that share a number. `pij delivered 99` for one
-- repo reported the other repo's #99 as "already recorded". `repo` is ''
-- for a PR in the project's own repository (every row before this migration,
-- and every `pij delivered` without `--repo`), else the lowercased
-- `owner/name` `--repo` named. SQLite cannot change a primary key in place,
-- so the table is rebuilt with every row kept, each with repo ''.
DROP INDEX IF EXISTS deliveries_by_pm;
DROP INDEX IF EXISTS deliveries_by_address;

ALTER TABLE deliveries RENAME TO deliveries_v52;

CREATE TABLE deliveries (
    project      TEXT NOT NULL,
    repo         TEXT NOT NULL DEFAULT '',
    pr           INTEGER NOT NULL,
    address      TEXT NOT NULL,
    merge_commit TEXT NOT NULL,
    recorded_by  TEXT NOT NULL,
    recorded_at  INTEGER NOT NULL,
    pm           TEXT,
    PRIMARY KEY (project, repo, pr, address)
) STRICT;

INSERT INTO deliveries (project, repo, pr, address, merge_commit, recorded_by, recorded_at, pm)
    SELECT project, '', pr, address, merge_commit, recorded_by, recorded_at, pm FROM deliveries_v52;

DROP TABLE deliveries_v52;

CREATE INDEX deliveries_by_pm ON deliveries (pm, recorded_at, project, repo, pr) WHERE pm IS NOT NULL;

CREATE INDEX deliveries_by_address ON deliveries (project, address, recorded_at);

PRAGMA user_version = 53;
