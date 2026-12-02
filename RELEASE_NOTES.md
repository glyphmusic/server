# Glyph server 0.13.1 - 2026-12-02

- **Glyph error codes**: every API error now includes an optional `error_code` (`GX-AREA-NNN`), and the server serves the full error directory at `errors.glyph.my` and `/errors` (HTML, Markdown, JSON, `llms.txt`, per-code pages) with MCP tools `lookup_error`, `search_errors` and `list_error_areas`.
- **Medium-resolution images**: artists, releases and covers now have a medium tier between low and high, with better iTunes artist matching and cover art.
- **Snapshots**: `release-protocol` 0.15.1, new `release-errors` snapshot with a CI check, refreshed embedded changelogs.

No migration needed. See CHANGELOG.md for details.
