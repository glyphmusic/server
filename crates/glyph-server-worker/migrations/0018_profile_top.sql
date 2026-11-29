-- Profiles: the most played songs (JSON array), shown while show_top is on.
ALTER TABLE profiles ADD COLUMN show_top INTEGER NOT NULL DEFAULT 0;
ALTER TABLE profiles ADD COLUMN top TEXT;
