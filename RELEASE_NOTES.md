# Glyph server 0.12.10 - 2026-11-30

- **Aggregate artist follower counts**: anonymous hashed Glyph follower counts per artist (requires D1 migration `0019_artist_follows.sql`).
- **Shared unavailable-track registry**: globally tracks temporarily unresolvable/unplayable songs and clears them automatically on recovery (requires D1 migration `0020_unavailable_tracks.sql`).
- **Protocol & changelog snapshots**: updated `release-protocol` to `0.14.7` and refreshed embedded changelogs.

See CHANGELOG.md for details.
