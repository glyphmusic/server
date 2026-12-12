# Glyph server 0.16.1 - 2026-12-12

- Apply account and device restrictions consistently across sessions and cached searches.
- Enforce single use for approved logins, supporter codes and signed Companion commands.
- Persist and revoke owner sessions reliably. Existing owner sessions need a fresh sign-in.
- Separate binary builds from the protected signing and publishing workflow.

No new database migrations. The Worker needs its existing D1 binding.

See CHANGELOG.md for the complete changes.

# Glyph server 0.16.0 - 2026-12-12

- The server starts searching music catalogs sooner and still uses listener feedback to rank the results.
- Error links open the new code directory at https://errors.glyph.my.

No database migrations in this release.

See CHANGELOG.md for the complete changes.
