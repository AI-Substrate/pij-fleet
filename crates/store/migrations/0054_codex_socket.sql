-- Pre-existing and hand-started Codex seats keep pane delivery.
ALTER TABLE seats ADD COLUMN codex_socket TEXT;

-- Widen the evidence constraint without losing replay identities or ordering.
ALTER TABLE delivered_messages RENAME TO delivered_messages_v53;
CREATE TABLE delivered_messages (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    recipient TEXT NOT NULL,
    sender_machine TEXT NOT NULL DEFAULT '',
    msg_id TEXT NOT NULL,
    origin TEXT NOT NULL CHECK (origin IN (
        'typed-to-pane', 'injected-to-transport', 'verified-arrival', 'reader-read', 'codex-socket'
    )),
    delivered_at INTEGER NOT NULL DEFAULT (unixepoch()),
    sender_seat TEXT NOT NULL DEFAULT '',
    UNIQUE (recipient, sender_machine, msg_id, sender_seat)
) STRICT;
INSERT INTO delivered_messages SELECT * FROM delivered_messages_v53;
DROP TABLE delivered_messages_v53;
CREATE INDEX delivered_messages_recipient_order ON delivered_messages (recipient, seq DESC);
PRAGMA user_version = 54;
