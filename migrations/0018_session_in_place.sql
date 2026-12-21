-- Whether a session works in a folder that was there before it, so nothing removes that folder.
ALTER TABLE sessions ADD COLUMN in_place INTEGER NOT NULL DEFAULT 0;
