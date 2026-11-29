# Glyph server 0.12.7 - 2026-11-29

- **Top songs on profiles (`PUT /v1/profile/top`, `show_top`)**: stores and serves a user's top played songs on public profiles when `show_top` is enabled (requires D1 migration `0018_profile_top.sql`).
- **AI assistant access per account (`GET`/`PUT /v1/mcp/access`)**: persists per-area MCP permissions on the server and enforces them in `/mcp` for `tools/list` and `tools/call`.
- **Theme mixes in search (`POST /v1/taste/theme`)**: cached mood/genre pools and personalized theme mixes for search, plus artist-query splitting.
- **Protocol & changelog snapshots**: updated `release-protocol` to `0.14.3` and refreshed embedded changelogs.

See CHANGELOG.md for details.
