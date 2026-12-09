-- Device limits count per service (music app, Glyph Browser); the Glyph ID
-- page has none. The service is fixed at sign-in, so renaming keeps it.
ALTER TABLE devices ADD COLUMN service TEXT NOT NULL DEFAULT 'music';
UPDATE devices SET service = 'browser' WHERE lower(name) LIKE 'glyph browser%';
UPDATE devices SET service = 'id' WHERE lower(name) LIKE 'glyph id%';
CREATE INDEX IF NOT EXISTS devices_user_service ON devices (user_id, service);
