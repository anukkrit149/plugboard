-- 001_init: every app.db table. Later migrations only append.

-- Per-install secrets and settings. `audit_salt` keys audit hashes.
CREATE TABLE meta (
    key    TEXT PRIMARY KEY,
    value  BLOB NOT NULL
) STRICT;

CREATE TABLE accounts (
    label             TEXT PRIMARY KEY,
    phone             TEXT,
    status            TEXT NOT NULL DEFAULT '{"state":"unlinked"}',
    last_connected_ms INTEGER,
    undecryptable     INTEGER NOT NULL DEFAULT 0,
    created_ms        INTEGER NOT NULL DEFAULT (CAST(unixepoch('subsec') * 1000 AS INTEGER))
) STRICT;

-- At most four accounts, enforced in the database as well as in code.
CREATE TRIGGER accounts_max_four BEFORE INSERT ON accounts
WHEN (SELECT count(*) FROM accounts) >= 4
BEGIN
    SELECT RAISE(ABORT, 'too many accounts');
END;

CREATE TABLE chats (
    account                TEXT NOT NULL REFERENCES accounts(label) ON DELETE CASCADE,
    jid                    TEXT NOT NULL,
    canonical_jid          TEXT NOT NULL,
    name                   TEXT,
    -- timestamp of the message that set `name`, so older deliveries can't regress it
    name_ms                INTEGER,
    is_group               INTEGER NOT NULL DEFAULT 0,
    last_message_ms        INTEGER,
    disappearing_timer_s   INTEGER,
    PRIMARY KEY (account, jid)
) STRICT;
CREATE INDEX chats_canonical ON chats(account, canonical_jid);

CREATE TABLE contacts (
    account       TEXT NOT NULL REFERENCES accounts(label) ON DELETE CASCADE,
    jid           TEXT NOT NULL,
    display_name  TEXT,
    name_ms       INTEGER,
    PRIMARY KEY (account, jid)
) STRICT;

CREATE TABLE identities (
    account       TEXT NOT NULL REFERENCES accounts(label) ON DELETE CASCADE,
    canonical_id  TEXT NOT NULL,
    phone_jid     TEXT,
    lid           TEXT,
    PRIMARY KEY (account, canonical_id)
) STRICT;
CREATE UNIQUE INDEX identities_phone ON identities(account, phone_jid) WHERE phone_jid IS NOT NULL;
CREATE UNIQUE INDEX identities_lid ON identities(account, lid) WHERE lid IS NOT NULL;

CREATE TABLE messages (
    id                INTEGER PRIMARY KEY,
    account           TEXT NOT NULL REFERENCES accounts(label) ON DELETE CASCADE,
    -- dedupe key: canonical chat and sender (device removed) plus the message id
    canonical_chat    TEXT NOT NULL,
    canonical_sender  TEXT NOT NULL,
    msg_id            TEXT NOT NULL,
    -- wire JIDs exactly as received
    wire_chat         TEXT NOT NULL,
    wire_chat_alt     TEXT,
    wire_sender       TEXT NOT NULL,
    wire_sender_alt   TEXT,
    ts_ms             INTEGER NOT NULL,
    from_me           INTEGER NOT NULL DEFAULT 0,
    kind              TEXT NOT NULL,
    state             TEXT NOT NULL DEFAULT 'present',
    text              TEXT,
    quoted_id         TEXT,
    quoted_text       TEXT,
    media_mime        TEXT,
    media_size        INTEGER,
    media_ref         BLOB,
    origin            TEXT NOT NULL,
    edited_ms         INTEGER,
    revoked_ms        INTEGER,
    expires_at        INTEGER,
    UNIQUE (account, canonical_chat, canonical_sender, msg_id)
) STRICT;
CREATE INDEX messages_chat_ts ON messages(account, canonical_chat, ts_ms);
CREATE INDEX messages_sender ON messages(account, canonical_sender);
CREATE INDEX messages_expiry ON messages(expires_at) WHERE expires_at IS NOT NULL;

-- External-content FTS5 index over message text, kept in sync by triggers.
CREATE VIRTUAL TABLE messages_fts USING fts5(text, content='messages', content_rowid='id');
-- PRAGMA secure_delete does not reach FTS5 segments; this option makes FTS5 zero
-- deleted index entries so purged text is not recoverable from the file.
INSERT INTO messages_fts(messages_fts, rank) VALUES ('secure-delete', 1);
CREATE TRIGGER messages_fts_ai AFTER INSERT ON messages BEGIN
    INSERT INTO messages_fts(rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER messages_fts_ad AFTER DELETE ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, text) VALUES ('delete', old.id, old.text);
END;
CREATE TRIGGER messages_fts_au AFTER UPDATE OF text ON messages BEGIN
    INSERT INTO messages_fts(messages_fts, rowid, text) VALUES ('delete', old.id, old.text);
    INSERT INTO messages_fts(rowid, text) VALUES (new.id, new.text);
END;

-- AUTOINCREMENT: retention deletes must never let a seq be reused.
CREATE TABLE events (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    type        TEXT NOT NULL,
    account     TEXT NOT NULL,
    message_id  INTEGER REFERENCES messages(id) ON DELETE SET NULL,
    payload     TEXT,
    ts_ms       INTEGER NOT NULL
) STRICT;
CREATE INDEX events_ts ON events(ts_ms);
CREATE INDEX events_message ON events(message_id) WHERE message_id IS NOT NULL;

CREATE TABLE grants (
    id          INTEGER PRIMARY KEY,
    token_hash  TEXT NOT NULL UNIQUE,
    project     TEXT NOT NULL,
    can_send    INTEGER NOT NULL DEFAULT 0,
    created_ms  INTEGER NOT NULL DEFAULT (CAST(unixepoch('subsec') * 1000 AS INTEGER)),
    revoked_ms  INTEGER
) STRICT;
-- One active grant per project.
CREATE UNIQUE INDEX grants_active_project ON grants(project) WHERE revoked_ms IS NULL;

CREATE TABLE grant_accounts (
    grant_id  INTEGER NOT NULL REFERENCES grants(id) ON DELETE CASCADE,
    account   TEXT NOT NULL REFERENCES accounts(label) ON DELETE CASCADE,
    position  INTEGER NOT NULL,
    PRIMARY KEY (grant_id, account)
) STRICT;

CREATE TABLE subscriptions (
    id                INTEGER PRIMARY KEY,
    grant_id          INTEGER NOT NULL REFERENCES grants(id) ON DELETE CASCADE,
    name              TEXT NOT NULL,
    filter            TEXT NOT NULL,
    acked_seq         INTEGER NOT NULL DEFAULT 0,
    -- highest seq returned to the consumer; acks may not pass it, across restarts
    delivered_seq     INTEGER NOT NULL DEFAULT 0,
    lease_holder      TEXT,
    lease_expires_ms  INTEGER,
    created_ms        INTEGER NOT NULL DEFAULT (CAST(unixepoch('subsec') * 1000 AS INTEGER)),
    UNIQUE (grant_id, name)
) STRICT;

-- kind 'send_mode' (entry '', value mode), 'allow' (entry chat, value ''),
-- 'rate_limit' (entry limit name, value number).
CREATE TABLE policies (
    account  TEXT NOT NULL REFERENCES accounts(label) ON DELETE CASCADE,
    kind     TEXT NOT NULL CHECK (kind IN ('send_mode', 'allow', 'rate_limit')),
    entry    TEXT NOT NULL DEFAULT '',
    value    TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (account, kind, entry)
) STRICT;

CREATE TABLE outbox (
    id            INTEGER PRIMARY KEY,
    account       TEXT NOT NULL REFERENCES accounts(label) ON DELETE CASCADE,
    chat          TEXT NOT NULL,
    text          TEXT,
    state         TEXT NOT NULL,
    grant_id      INTEGER NOT NULL REFERENCES grants(id),
    decision      TEXT,
    result        TEXT,
    created_ms    INTEGER NOT NULL DEFAULT (CAST(unixepoch('subsec') * 1000 AS INTEGER)),
    updated_ms    INTEGER NOT NULL DEFAULT (CAST(unixepoch('subsec') * 1000 AS INTEGER))
) STRICT;
CREATE INDEX outbox_state ON outbox(state);

-- Hashes and metadata only; never message text or plaintext identifiers.
CREATE TABLE audit_log (
    id         INTEGER PRIMARY KEY,
    ts_ms      INTEGER NOT NULL,
    action     TEXT NOT NULL,
    account    TEXT,
    grant_id   INTEGER,
    chat_hash  TEXT,
    text_hash  TEXT,
    outcome    TEXT NOT NULL
) STRICT;
CREATE INDEX audit_ts ON audit_log(ts_ms);

-- Media downloaded for a grant, so a purge can delete the files and retention
-- can age them out. The daemon picks the path; the sender never does.
CREATE TABLE media_files (
    id          INTEGER PRIMARY KEY,
    message_id  INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    grant_id    INTEGER NOT NULL REFERENCES grants(id) ON DELETE CASCADE,
    path        TEXT NOT NULL UNIQUE,
    created_ms  INTEGER NOT NULL DEFAULT (CAST(unixepoch('subsec') * 1000 AS INTEGER))
) STRICT;
CREATE INDEX media_files_message ON media_files(message_id);
