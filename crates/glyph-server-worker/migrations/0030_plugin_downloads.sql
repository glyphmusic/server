CREATE TABLE plugin_downloads (
  plugin TEXT NOT NULL,
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  PRIMARY KEY (plugin, user_id)
) WITHOUT ROWID;
CREATE INDEX plugin_downloads_user ON plugin_downloads(user_id);

-- Only live, confirmed installs can be reconstructed from the old mailbox.
-- Deleted entries also acknowledge removal, so their history is ambiguous.
INSERT OR IGNORE INTO plugin_downloads(plugin, user_id)
SELECT lower(json_extract(value, '$.repo')) || '/' || substr(key, 3), users.id
FROM mcp_mailbox JOIN users ON users.id = substr(scope, 9)
WHERE scope GLOB 'plugins:*' AND key GLOB 'p:*' AND expires > unixepoch() * 1000
  AND json_valid(value) AND json_extract(value, '$.source') = 'marketplace'
  AND json_extract(value, '$.id') = substr(key, 3)
  AND coalesce(json_extract(value, '$.deleted'), 0) = 0
  AND json_array_length(value, '$.delivered_devices') > 0
  AND length(json_extract(value, '$.repo')) <= 140
  AND json_extract(value, '$.repo') GLOB '?*/?*'
  AND json_extract(value, '$.repo') NOT GLOB '*/*/*'
  AND json_extract(value, '$.repo') NOT GLOB '*[^a-zA-Z0-9_./-]*';
