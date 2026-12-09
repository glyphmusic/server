# Glyph server 0.15.4 - 2026-12-09

- **Faster 5.1 check**: spatial audio asks r-dlp with one quick player call instead of a full yt-dlp dump, so a page of songs is checked in a second or two. yt-dlp stays the fallback.
- **Jam on Desktop**: a device's playback state carries its Jam, so a computer relaying a phone to Discord can show the phone's Jam and Join button.
- **Security**: the RSA library used for passkey checks is updated (Marvin timing advisory).

See CHANGELOG.md for the complete changes.
