# Glyph server 0.17.0 - 2026-12-13

- Search the CLI with `glyph commands [words]`, including a JSON reference for agents. Use `glyph login`, `logout`, `servers`, `accounts`, `stats` and `logs` directly or keep using `glyph remote`. Account searches support `--all` across pages.
- `glyph status --quick` skips usage statistics. Independent status, diagnostic and version checks run concurrently. `glyph doctor --offline` skips external checks.
- Local config edits respect `--dry-run`. Pipe a value with `glyph config set <key> --stdin` and use `--json` for masked settings, previews, diagnostics and component versions.
- Server owners can preview and permanently delete an account with `glyph remote accounts delete <handle>` and `DELETE /admin/v1/accounts/{handle}`. The CLI checks the account ID, asks for the handle and requires `--yes` for scripts. Use `--dry-run` to see the server, storage, devices and follow counts first.
- All account deletion paths remove incoming and outgoing follows, artist follows, community likes and plays, admin access, pending sign-ins and linked sessions together with the account. The existing 30-day handle reservation and operator bans stay in effect.
- Account commands reject invalid handles. `accounts show` includes follows, badges and companion blocks. `accounts badges` now respects `--dry-run`.
