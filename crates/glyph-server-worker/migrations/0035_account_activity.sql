-- Keep the last authenticated contact when a device is signed out.
-- Live devices already track activity, so normal requests need no extra writes.
ALTER TABLE users ADD COLUMN removed_device_last_seen INTEGER NOT NULL DEFAULT 0;

CREATE TRIGGER remember_device_activity AFTER DELETE ON devices BEGIN
    UPDATE users SET removed_device_last_seen = OLD.last_seen
    WHERE id = OLD.user_id AND removed_device_last_seen < OLD.last_seen;
END;
