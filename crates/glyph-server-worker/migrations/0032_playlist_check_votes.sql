CREATE TABLE IF NOT EXISTS playlist_check_votes (
    issue_key TEXT NOT NULL,
    voter_hash TEXT NOT NULL,
    vote INTEGER NOT NULL CHECK (vote IN (-1, 1)),
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (issue_key, voter_hash)
);
CREATE INDEX IF NOT EXISTS playlist_check_by_voter ON playlist_check_votes (voter_hash);
