-- Profiles: badges, links, colour, and people following people.
ALTER TABLE profiles ADD COLUMN badges TEXT NOT NULL DEFAULT '[]';
-- Links to other services (JSON array of {kind, value}) and the profile colour (#rrggbb).
ALTER TABLE profiles ADD COLUMN links TEXT NOT NULL DEFAULT '[]';
ALTER TABLE profiles ADD COLUMN color TEXT;
CREATE TABLE IF NOT EXISTS user_follows (
  follower_id TEXT NOT NULL,
  followee_id TEXT NOT NULL,
  created_at  INTEGER NOT NULL,
  PRIMARY KEY (follower_id, followee_id)
);
CREATE INDEX IF NOT EXISTS user_follows_followee ON user_follows(followee_id);
