CREATE TABLE IF NOT EXISTS guest_activity (
    slot INTEGER PRIMARY KEY CHECK (slot BETWEEN 0 AND 65535),
    seen INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS guest_activity_seen ON guest_activity(seen);
