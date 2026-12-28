ALTER TABLE fyi_plugins ADD COLUMN watch_delay_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE fyi_plugins ADD COLUMN watch_retry_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE fyis ADD COLUMN watch_notice TEXT;
CREATE INDEX unsettled_plugin_watch ON background_jobs(owner)
    WHERE job_id GLOB 'watch-*' AND notified=0;

-- Paths are relative to the daemon's private bg directory. Backfill only
-- recorded event slots: no directory enumeration or filename sweep.
CREATE TABLE plugin_details (
    filename TEXT PRIMARY KEY,
    project TEXT NOT NULL,
    name TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('current','last','obsolete'))
) STRICT;
CREATE INDEX plugin_details_by_state ON plugin_details(state,project,name);
INSERT INTO plugin_details
SELECT id||'.json',plugin_project,plugin_name,
    CASE WHEN state='pending' THEN 'current' WHEN ordinal=1 THEN 'last' ELSE 'obsolete' END
FROM (
    SELECT id,plugin_project,plugin_name,state,
        row_number() OVER (PARTITION BY plugin_project,plugin_name,state ORDER BY settled_at_ms DESC,rowid DESC) ordinal
    FROM fyis WHERE plugin_events IS NOT NULL AND state IN ('pending','delivered')
);

CREATE TRIGGER plugin_detail_claim AFTER UPDATE OF state ON fyis
WHEN NEW.plugin_events IS NOT NULL AND NEW.state='delivered' AND OLD.state='pending'
BEGIN
    UPDATE plugin_details SET state='obsolete'
    WHERE state='last' AND project=NEW.plugin_project AND name=NEW.plugin_name;
    UPDATE plugin_details SET state='last' WHERE filename=NEW.id||'.json';
END;
PRAGMA user_version = 57;
