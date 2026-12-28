-- A plugin has one pending slot, containing a snapshot and/or an event digest.
ALTER TABLE fyis ADD COLUMN plugin_snapshot TEXT;
ALTER TABLE fyis ADD COLUMN plugin_digest TEXT;
ALTER TABLE fyis ADD COLUMN plugin_events TEXT;
UPDATE fyis SET plugin_snapshot=body WHERE plugin_project IS NOT NULL AND state='pending';

-- Only the daemon's plugin launcher allocates this job-id namespace. The
-- owner for these jobs is the project/plugin pair, not a seat incarnation.
CREATE UNIQUE INDEX live_plugin_watch ON background_jobs(owner)
    WHERE job_id GLOB 'watch-*' AND state IN ('queued','running');
PRAGMA user_version = 56;
