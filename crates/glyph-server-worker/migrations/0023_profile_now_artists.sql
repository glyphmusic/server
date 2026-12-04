-- Profiles: song playing now and top artists (each switched on by the owner),
-- the top artist names (JSON array) and the owner's section order (JSON array).
ALTER TABLE profiles ADD COLUMN show_now INTEGER NOT NULL DEFAULT 0;
ALTER TABLE profiles ADD COLUMN show_artists INTEGER NOT NULL DEFAULT 0;
ALTER TABLE profiles ADD COLUMN artists TEXT;
ALTER TABLE profiles ADD COLUMN sections TEXT NOT NULL DEFAULT '[]';
