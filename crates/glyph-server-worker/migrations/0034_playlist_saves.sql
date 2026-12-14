CREATE TABLE playlist_saves (
  source TEXT NOT NULL,
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  PRIMARY KEY (source, user_id)
) WITHOUT ROWID;
CREATE INDEX playlist_saves_user ON playlist_saves(user_id);
