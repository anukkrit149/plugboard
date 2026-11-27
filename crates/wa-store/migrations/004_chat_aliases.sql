-- 004_chat_aliases: owner-chosen names for chats, such as `sales/lead-ravi`.

-- `chat` is the chat's canonical ID, never a display name, so a contact
-- renaming themselves can't take over an alias. Identity merges rewrite it
-- the same way they rewrite `chats.canonical_jid`. One alias per name and one
-- per chat on each account; the same name may exist on different accounts.
CREATE TABLE chat_aliases (
    account     TEXT NOT NULL REFERENCES accounts(label) ON DELETE CASCADE,
    alias       TEXT NOT NULL CHECK (length(alias) BETWEEN 1 AND 32),
    chat        TEXT NOT NULL,
    created_ms  INTEGER NOT NULL,
    PRIMARY KEY (account, alias),
    UNIQUE (account, chat)
) STRICT;
