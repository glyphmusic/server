# Glyph server Unreleased

- The server starts searching music catalogs sooner and still uses listener feedback to rank the results.

# Glyph server 0.15.10 - 2026-12-12

### Changed

- Public playlist and profile search now ranks close matches when a query contains a typo.
- Public playlists and profile listings include the original creation date when known.
- Apps can search Deezer playlists through `GET /v1/search/playlists?q=...`.

### Migration

- Apply D1 migration `0028_playlist_created_at.sql` before deploying the Worker. It adds a nullable creation date to public playlists and fills it from existing sync data when available.
