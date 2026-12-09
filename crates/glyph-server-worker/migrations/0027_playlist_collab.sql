-- Collaborative playlists and public playlist search.
-- playlist_members: people who may add and remove songs in someone's playlist.
CREATE TABLE IF NOT EXISTS playlist_members (
  owner_id    TEXT NOT NULL,
  playlist_id TEXT NOT NULL,
  member_id   TEXT NOT NULL,
  added_at    INTEGER NOT NULL,
  PRIMARY KEY (owner_id, playlist_id, member_id)
);
CREATE INDEX IF NOT EXISTS playlist_members_member ON playlist_members (member_id);

-- playlist_invites: invitee_id NULL is the open invite link (many people can use it).
CREATE TABLE IF NOT EXISTS playlist_invites (
  code        TEXT PRIMARY KEY,
  owner_id    TEXT NOT NULL,
  playlist_id TEXT NOT NULL,
  invitee_id  TEXT,
  name        TEXT NOT NULL DEFAULT '',
  created_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS playlist_invites_playlist ON playlist_invites (owner_id, playlist_id);
CREATE INDEX IF NOT EXISTS playlist_invites_invitee ON playlist_invites (invitee_id);

-- public_playlists: playlists shown on a public profile, for the search.
CREATE TABLE IF NOT EXISTS public_playlists (
  owner_id    TEXT NOT NULL,
  playlist_id TEXT NOT NULL,
  name        TEXT NOT NULL DEFAULT '',
  name_lc     TEXT NOT NULL DEFAULT '',
  songs       INTEGER NOT NULL DEFAULT 0,
  cover       TEXT,
  updated_at  INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (owner_id, playlist_id)
);
CREATE INDEX IF NOT EXISTS public_playlists_updated ON public_playlists (updated_at);
