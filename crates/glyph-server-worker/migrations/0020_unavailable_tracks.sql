-- Globally unavailable tracks: songs Glyph could not obtain/resolve after retries.
-- Cleared automatically whenever a resolve, hint, promotion, or playback succeeds.
CREATE TABLE IF NOT EXISTS unavailable_tracks (
  song_key TEXT PRIMARY KEY NOT NULL,
  reason TEXT,
  fail_count INTEGER NOT NULL DEFAULT 1,
  updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS unavailable_tracks_updated ON unavailable_tracks(updated_at);
