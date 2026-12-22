# Glyph server 0.19.1 - 2026-12-22

- Song, artist and playlist radios stay with the music they started from. Artists you like in general only show up when they are related to that music, so a pop radio no longer gets phonk in between.
- Genres are more precise, so mixes, recommendations and radios fit better. Phonk is recognized from song titles, known artists use Glyph's own genre list instead of rough store genres, and related artists help with the rest.
- When Last.fm does not answer, the server asks again after a few days instead of keeping rough genres for a month. Rough genres saved earlier are looked up again.
- Sharing only a broad genre like Pop or Electronic counts less than sharing a specific one.
- `glyph keys test lastfm` says why Last.fm refused a request.

# Glyph server 0.19.0 - 2026-12-22

- The CLI is easier to read. Output uses a few colors (green works, yellow needs a look, red failed), aligned rows and a waiting line for slow requests. Pipes and files stay plain, and `--no-color` or `NO_COLOR` turns colors off.
- `glyph help` shows the most used commands in groups and `glyph help all` lists everything. `glyph` alone shows what to do first when nothing is set up on this computer. Use `glyph serve` to start a server with default settings.
- Commands for a running server work without `remote`: `glyph ban`, `unban`, `limits`, `keys`, `cache`, `mcp` and `use`. The long forms still work.
- `glyph setup` asks once which music source keys you want to add instead of asking for every source.
- Guests use enabled full-track providers first and the official YouTube player as a fallback, including on public playlist links. YouTube media streams and all music downloads now require a signed-in account.
- Song lookups answer sooner: a known YouTube video no longer goes through the companion, side work runs after the answer, and guests' sources are searched together.
- Songs played in the apps are kept in the R2 audio cache again. The apps ask for parts of a file, and those plays were never stored, so every play went back to the companion.

# Glyph server 0.18.7 - 2026-12-21

- Artist biographies now retry missing provider data and choose the best available verified source.
- Artist catalog indexing keeps response times predictable while refreshing cached profiles in the background.
- Provider failures and incomplete Wikipedia results no longer prevent other artist sources from loading.

# Glyph server 0.18.6 - 2026-12-20

- Artist pages load catalog data, artwork and audience counts in parallel. YouTube descriptions can fill missing biographies.
- The new /v1/tracks/artists endpoint returns Deezer artist credits for up to eight tracks at once.
- Mixes and recommendations take listening preferences for different versions of songs into account.
