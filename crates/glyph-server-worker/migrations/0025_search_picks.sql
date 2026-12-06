-- Anonymous aggregate search relevance feedback ("satisfied clicks").
-- Counts how often listeners actually play (vs. immediately skip) a song
-- clicked from a search query, with daily per-voter deduplication and no
-- link to individual user accounts.

CREATE TABLE IF NOT EXISTS search_picks (
  query_key TEXT NOT NULL,
  song_key TEXT NOT NULL,
  satisfied REAL NOT NULL DEFAULT 0,
  skipped REAL NOT NULL DEFAULT 0,
  voters INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (query_key, song_key)
);
CREATE INDEX IF NOT EXISTS search_picks_query ON search_picks(query_key, satisfied DESC);
