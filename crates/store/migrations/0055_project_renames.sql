-- Historical slugs stay reserved and record why their project moved.
CREATE TABLE project_renames (
    old_slug TEXT PRIMARY KEY NOT NULL,
    new_slug TEXT NOT NULL,
    why      TEXT NOT NULL,
    actor    TEXT NOT NULL,
    at       INTEGER NOT NULL
) STRICT;

CREATE INDEX project_renames_by_new ON project_renames (new_slug);

-- A writer that resolved a project before a rename must not reintroduce the
-- old key after the rename transaction commits. Streams and tasks already
-- carry foreign keys; these tables predate that constraint.
CREATE TRIGGER claims_project_insert BEFORE INSERT ON claims
WHEN EXISTS (SELECT 1 FROM project_renames WHERE old_slug = NEW.project)
BEGIN SELECT RAISE(ABORT, 'project renamed'); END;
CREATE TRIGGER claims_project_update BEFORE UPDATE OF project ON claims
WHEN EXISTS (SELECT 1 FROM project_renames WHERE old_slug = NEW.project)
BEGIN SELECT RAISE(ABORT, 'project renamed'); END;
CREATE TRIGGER deliveries_project_insert BEFORE INSERT ON deliveries
WHEN EXISTS (SELECT 1 FROM project_renames WHERE old_slug = NEW.project)
BEGIN SELECT RAISE(ABORT, 'project renamed'); END;
CREATE TRIGGER deliveries_project_update BEFORE UPDATE OF project ON deliveries
WHEN EXISTS (SELECT 1 FROM project_renames WHERE old_slug = NEW.project)
BEGIN SELECT RAISE(ABORT, 'project renamed'); END;
CREATE TRIGGER community_pointers_project_insert BEFORE INSERT ON community_pointers
WHEN EXISTS (SELECT 1 FROM project_renames WHERE old_slug = NEW.project)
BEGIN SELECT RAISE(ABORT, 'project renamed'); END;
CREATE TRIGGER community_pointers_project_update BEFORE UPDATE OF project ON community_pointers
WHEN EXISTS (SELECT 1 FROM project_renames WHERE old_slug = NEW.project)
BEGIN SELECT RAISE(ABORT, 'project renamed'); END;
CREATE TRIGGER community_assignments_project_insert BEFORE INSERT ON community_assignments
WHEN EXISTS (SELECT 1 FROM project_renames WHERE old_slug = NEW.project)
BEGIN SELECT RAISE(ABORT, 'project renamed'); END;
CREATE TRIGGER community_assignments_project_update BEFORE UPDATE OF project ON community_assignments
WHEN EXISTS (SELECT 1 FROM project_renames WHERE old_slug = NEW.project)
BEGIN SELECT RAISE(ABORT, 'project renamed'); END;
CREATE TRIGGER community_outputs_project_insert BEFORE INSERT ON community_outputs
WHEN EXISTS (SELECT 1 FROM project_renames WHERE old_slug = NEW.project)
BEGIN SELECT RAISE(ABORT, 'project renamed'); END;
CREATE TRIGGER community_outputs_project_update BEFORE UPDATE OF project ON community_outputs
WHEN EXISTS (SELECT 1 FROM project_renames WHERE old_slug = NEW.project)
BEGIN SELECT RAISE(ABORT, 'project renamed'); END;
CREATE TRIGGER role_requests_project_insert BEFORE INSERT ON role_requests
WHEN EXISTS (SELECT 1 FROM project_renames WHERE old_slug = NEW.project)
BEGIN SELECT RAISE(ABORT, 'project renamed'); END;
CREATE TRIGGER role_requests_project_update BEFORE UPDATE OF project ON role_requests
WHEN EXISTS (SELECT 1 FROM project_renames WHERE old_slug = NEW.project)
BEGIN SELECT RAISE(ABORT, 'project renamed'); END;
CREATE TRIGGER closed_role_requests_project_insert BEFORE INSERT ON closed_role_requests
WHEN EXISTS (SELECT 1 FROM project_renames WHERE old_slug = NEW.project)
BEGIN SELECT RAISE(ABORT, 'project renamed'); END;
CREATE TRIGGER closed_role_requests_project_update BEFORE UPDATE OF project ON closed_role_requests
WHEN EXISTS (SELECT 1 FROM project_renames WHERE old_slug = NEW.project)
BEGIN SELECT RAISE(ABORT, 'project renamed'); END;

PRAGMA user_version = 55;
