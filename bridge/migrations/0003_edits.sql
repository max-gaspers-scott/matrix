-- Phase 5 edits: what an edit needs to rebuild the Bens Chat line.

-- The text the bridge put before the message body, e.g. "(Nov 12) Mom: ".
-- NULL for rows from before this migration and for Bens Chat → Matrix rows.
ALTER TABLE messages ADD COLUMN prefix TEXT;
-- Matrix sender of event_id (Matrix → Bens Chat rows only). Only that sender
-- may edit the message.
ALTER TABLE messages ADD COLUMN sender TEXT;
