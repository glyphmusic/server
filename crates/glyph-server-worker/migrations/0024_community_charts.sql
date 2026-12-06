-- Aggregate Glyph community charts: most liked/saved songs and most played songs.
-- Uses only a SHA-256 hash of the caller identity (account id, install id, or IP)
-- so signed-in and anonymous listeners are counted without exposing identities.

CREATE TABLE IF NOT EXISTS community_tracks (
  song_key TEXT PRIMARY KEY,
  track_json TEXT NOT NULL,
  updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS community_likes (
  song_key TEXT NOT NULL,
  voter_hash TEXT NOT NULL,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (song_key, voter_hash)
);
CREATE INDEX IF NOT EXISTS community_likes_voter ON community_likes(voter_hash);

CREATE TABLE IF NOT EXISTS community_plays (
  song_key TEXT NOT NULL,
  voter_hash TEXT NOT NULL,
  day_bucket INTEGER NOT NULL,
  play_count INTEGER NOT NULL DEFAULT 1,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (song_key, voter_hash, day_bucket)
);
CREATE INDEX IF NOT EXISTS community_plays_voter ON community_plays(voter_hash);
CREATE INDEX IF NOT EXISTS community_plays_day ON community_plays(day_bucket);
