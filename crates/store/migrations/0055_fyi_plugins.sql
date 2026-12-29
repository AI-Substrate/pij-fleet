CREATE INDEX projects_by_prime ON projects(prime_id) WHERE prime_id IS NOT NULL;
CREATE TABLE fyi_plugins (
    project TEXT NOT NULL REFERENCES projects(slug),
    name TEXT NOT NULL,
    turns INTEGER NOT NULL DEFAULT 0,
    since_ms INTEGER NOT NULL,
    approval TEXT,
    result TEXT,
    warning TEXT,
    unread INTEGER NOT NULL DEFAULT 0,
    delivered TEXT,
    delivered_ms INTEGER,
    PRIMARY KEY(project, name)
) STRICT;

ALTER TABLE fyis ADD COLUMN plugin_project TEXT;
ALTER TABLE fyis ADD COLUMN plugin_name TEXT;
CREATE UNIQUE INDEX plugin_unread ON fyis(plugin_project, plugin_name)
    WHERE state='pending' AND plugin_name IS NOT NULL;

-- Both typed claims and ride-alongs settle the FYI inside their transaction.
CREATE TRIGGER plugin_claim AFTER UPDATE OF state ON fyis
WHEN NEW.plugin_project IS NOT NULL AND NEW.state='delivered'
BEGIN
    UPDATE fyi_plugins SET unread=0, delivered=NEW.body, delivered_ms=NEW.settled_at_ms
    WHERE project=NEW.plugin_project AND name=NEW.plugin_name;
END;
CREATE TRIGGER plugin_hold AFTER INSERT ON fyis
WHEN NEW.plugin_project IS NOT NULL
BEGIN
    UPDATE fyi_plugins SET unread=1 WHERE project=NEW.plugin_project AND name=NEW.plugin_name;
END;

-- An unassigned project parks unread facts until the next designation.
CREATE TRIGGER transfer_plugin_fyis AFTER UPDATE OF prime_id ON projects
WHEN NEW.prime_id IS NOT OLD.prime_id
BEGIN
    UPDATE fyis SET recipient=coalesce(NEW.prime_id,'')
    WHERE state='pending' AND plugin_project=NEW.slug;
    UPDATE fyi_plugins SET delivered=NULL, delivered_ms=NULL, warning=NULL WHERE project=NEW.slug;
END;
PRAGMA user_version = 55;
