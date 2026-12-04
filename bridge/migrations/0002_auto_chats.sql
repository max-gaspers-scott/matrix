-- Phase 4: chats created automatically for new portal rooms.

-- When the mapping was made (ms since epoch). Matrix events older than this
-- are pre-existing history (e.g. mautrix backfill): only the initial copy
-- posts those, the live path skips them.
ALTER TABLE chats ADD COLUMN created_at INTEGER NOT NULL DEFAULT 0;
-- 0 until the owner was added to the chat via POST /user-chats (retried on startup).
ALTER TABLE chats ADD COLUMN owner_added INTEGER NOT NULL DEFAULT 1;
-- When the initial copy (last few messages) is due (ms); NULL = done / not wanted.
ALTER TABLE chats ADD COLUMN copy_after INTEGER;
ALTER TABLE chats ADD COLUMN copy_attempts INTEGER NOT NULL DEFAULT 0;

-- Rooms our puppets are in that must not get a Bens Chat chat: the mautrix
-- management room, personal spaces, rooms unmapped by an admin.
CREATE TABLE ignored_rooms (
    room_id TEXT PRIMARY KEY,
    reason  TEXT NOT NULL
);
