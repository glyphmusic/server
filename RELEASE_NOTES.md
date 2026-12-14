# Glyph server 0.17.2 - 2026-12-14

### Added

- The admin dashboard estimates how many devices used Glyph without signing in over the last 24 hours. Apply D1 migration `0033_guest_activity.sql` before updating the Worker.
- Playlist checks can rank findings using ratings from signed-in listeners. Each account gets one vote per finding. At least three accounts and two thirds agreement within 90 days are needed to change the order for others. Apply D1 migration `0032_playlist_check_votes.sql` before updating the Worker.

### Fixed

- Glyph ID no longer advertises a sitemap for its non-indexable sign-in page. Public product sitemaps remain available.
- Profile search finds handles with missing underscores and minor typing mistakes while keeping exact matches first.
