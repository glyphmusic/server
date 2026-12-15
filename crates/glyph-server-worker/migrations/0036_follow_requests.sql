-- Follow requests: with `follow_requests` on, new followers ask first and the owner accepts.
ALTER TABLE profiles ADD COLUMN follow_requests INTEGER NOT NULL DEFAULT 0;
CREATE TABLE IF NOT EXISTS user_follow_requests (
  requester_id TEXT NOT NULL,
  target_id    TEXT NOT NULL,
  created_at   INTEGER NOT NULL,
  PRIMARY KEY (requester_id, target_id)
);
CREATE INDEX IF NOT EXISTS user_follow_requests_target ON user_follow_requests(target_id, created_at);
