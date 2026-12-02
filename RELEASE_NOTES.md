# Glyph server 0.13.2 - 2026-12-02

- **Synced background pictures**: `/v1/sync/backgrounds/{name}` stores custom background pictures per account (up to 4 MB, PNG/JPEG/WebP, counted toward the storage quota) so all signed-in devices show the same one.
- **Deezer in English**: provider requests pin `Accept-Language: en-US` so edge servers no longer cache transliterated titles; artist pages refresh under new cache keys.
- **Changelog page**: bold text with code spans renders correctly.

No migration needed. See CHANGELOG.md for details.
