# Glyph server 0.18.0 - 2026-12-17

- Cover searches start the next provider when a lookup takes too long. Native builds optimize image processing for throughput.

- Resume interrupted YouTube audio and video from the first missing byte. Validate the offset, size and stream identity before joining parts, including during transcoding.
- The companion can retry YouTube lookups and media requests through a local Cloudflare One proxy. The Worker preserves media error codes and retries failed cache reads. Confirmed missing chunks can be filled again.
