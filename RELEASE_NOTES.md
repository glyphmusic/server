# Glyph server 0.13.3 - 2026-12-04

- **Covers as pictures**: `POST /v1/cover/img?size=low|medium|high` makes the 200, 512 and 1000 px versions once and caches them, so covers are one request.
- **Richer profiles**: following, followers, badges, a "Listening now" song, links and a profile colour; admins give badges from the admin API or the `accounts badges` command.
- **Link cards**: shares take the playlist's own picture and the theme colour, and chat apps show a big card.
- **New look for glyph.my** and a faster server dashboard. Needs the D1 migrations `0021_profile_social.sql` and `0022_share_style.sql`.

See CHANGELOG.md for details.
