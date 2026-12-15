# Glyph server 0.17.5 - 2026-12-15

- Admins can grant or remove the Bugcatcher profile badge in the dashboard or with the remote CLI.
- Recommendations learn from removals and early skips in generated playlists and radio. Two different listeners who share feedback can exclude a song from the same context. Small groups have less influence on recommendations, and broad genres like Electronic carry less weight.
- `POST /v1/profile/discover` now also counts fans of a song's artist for a song row (artist in their top artists, or another of the artist's songs in their top songs). The new `song_fans` list marks the rows where the person has the song itself, so apps can show those people first.
- New `PUT /v1/share/match?with=<handle>&score=<n>` stores a Taste Match picture and answers a short `/m/<id>` link. The page shows the picture with Open Graph and Twitter card tags, `/m/<id>/image` serves it. One link per pair of people; sharing again replaces the picture.
- An empty top songs list no longer replaces the one already on the profile, so a device without listening history cannot hide Taste Match.
- Songs kept on Cloudflare that nobody played again (only preloaded or downloaded to a device) are removed after two days instead of after the full cache time. Songs that get played stay as before.
- Downloads (for example a whole playlist saved for offline use) are no longer stored on Cloudflare. The server only passes them through to the device; songs already cached from playback are still sent from the cache.
