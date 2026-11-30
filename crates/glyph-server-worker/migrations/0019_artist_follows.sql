-- Aggregate Glyph follower counts per normalized artist key.
-- Stores only a SHA-256 hash of the caller identity (account id or install id)
-- so one listener counts at most once per artist without exposing user identities.
CREATE TABLE IF NOT EXISTS artist_follows (
  artist_key TEXT NOT NULL,
  voter_hash TEXT NOT NULL,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (artist_key, voter_hash)
);
CREATE INDEX IF NOT EXISTS artist_follows_voter ON artist_follows(voter_hash);
