-- Renaming a sender (phone number → contact name, see src/names.rs) looks up
-- that sender's messages.
CREATE INDEX messages_sender ON messages(sender);
