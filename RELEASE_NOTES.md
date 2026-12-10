# Glyph server 0.15.6 - 2026-12-10

- **Faster Jams**: member requests reach a connected host live without a database write.
- **Faster resolving and search**: YouTube-only songs with a known id resolve without network calls, cache writes happen after the answer, and search demand counters stay out of Workers KV.
- **Spatial search**: more candidates and better filtering of stereo uploads and stems.
- **Live sockets**: browser devices connect with a short-lived ticket, and reconnecting devices are announced again.

See CHANGELOG.md for the complete changes.
