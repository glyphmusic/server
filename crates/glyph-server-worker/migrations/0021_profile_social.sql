-- Profiles: badges, links, colour, and people following people.
ALTER TABLE profiles ADD COLUMN badges TEXT NOT NULL DEFAULT '[]';
-- Links to other services (JSON array of {kind, value}) and the profile colour (#rrggbb).
ALTER TABLE profiles ADD COLUMN links TEXT NOT NULL DEFAULT '[]';
ALTER TABLE profiles ADD COLUMN color TEXT;
-- Song playing now and top artists are shown (each switched on by the owner),
-- the top artist names (JSON array) and the owner's section order (JSON array).
ALTER TABLE profiles ADD COLUMN show_now INTEGER NOT NULL DEFAULT 0;
ALTER TABLE profiles ADD COLUMN show_artists INTEGER NOT NULL DEFAULT 0;
ALTER TABLE profiles ADD COLUMN artists TEXT;
ALTER TABLE profiles ADD COLUMN sections TEXT NOT NULL DEFAULT '[]';
CREATE TABLE IF NOT EXISTS user_follows (
  follower_id TEXT NOT NULL,
  followee_id TEXT NOT NULL,
  created_at  INTEGER NOT NULL,
  PRIMARY KEY (follower_id, followee_id)
);
CREATE INDEX IF NOT EXISTS user_follows_followee ON user_follows(followee_id);
