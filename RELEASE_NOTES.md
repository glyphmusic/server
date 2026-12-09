# Glyph server 0.15.0 - 2026-12-09

- **Playlists made together**: invite people with a link (`/i/{code}`) or by handle, let them add and remove songs with a note of who added each one, remove members or leave, and list all shared playlists. Playlist search finds the playlists people show on their profile. Needs migrations `0027_playlist_collab.sql`.
- **Device limits per service**: Glyph Music (desktop, phone, Glyph Web) and Glyph Browser each get the account's device limit on their own, and the Glyph ID page has none. Needs migration `0026_device_service.sql`.
- **Theme mixes keep to their genre**, and old mixes are made again.

See CHANGELOG.md for the complete changes.
