# Glyph server 0.20.1 - 2026-12-25

- There is still no macOS build. Servers on a Mac stay on 0.19.1 or run this version with Docker.
- Playlist import works without a Spotify or YouTube key. The server reads public Spotify, YouTube and Apple Music lists with up to 100 songs, and says when a list is longer so that the app reads it itself.
- Playlist import also names the cover of the list, so the web player can bring it along.
- Songs start much faster while YouTube turns down the Companion's network: after the first refusal of a fresh link, all songs use WARP right away for five minutes. Before, every song collected its own refusals first, which took up to a minute and a half.
- When YouTube asks the Companion to prove that it is no bot, song lookups go through WARP right away too, and the 5.1 checks pause for five minutes.
- Videos that YouTube no longer has (deleted, private, age or country limit) are not looked up again for ten minutes.
- The Companion logs every request with its kind, status and time to the first byte, so errors and slow answers can be counted. No videos, addresses or accounts are in these lines.
- When the Companion is not reachable, apps are told exactly that (GX-SRV-009) instead of "media transfer failed".
- Playlist import keeps working on Cloudflare servers while the companion cannot be reached.
- `glyph.my/discord` opens the Glyph Discord server, and the apps show it under Settings > About.
- New: `glyph links` changes, adds or hides the short links (`glyph.my/x`, ...) and the links the apps show under Settings > About while the server runs, without a deploy. The built-in list stays the default.
- New: send a message to every Glyph app, shown there as a dialog. From the app (Server > Messages) or with `glyph announce send "Text"`. It goes to every app that is open right now; with `--keep` people who open Glyph later and have not seen it get it too. Needs the secret `STATUS_ADMIN_TOKEN`.

# Glyph server 0.20.0 - 2026-12-24

- There is no macOS build of this version yet. Servers on a Mac stay on 0.19.1 (`npm install -g glyph-server@0.19.1`) or run 0.20.0 with Docker.
- Signing in no longer fails because of other traffic. It has its own request budget, so browsing as a guest, or other people on the same network, cannot use it up or block it.
- A finished sign-in is no longer lost when the answer does not reach the app: the app can fetch it again for two minutes. Short database hiccups are tried again, and signing in needs far fewer database queries.
- The right password clears earlier wrong tries, and more sign-ins can be started from one network.
- The sign-in page loads its password module from the Glyph server instead of a CDN that some networks and ad blockers stop. It tries again when the server is busy and says how long to wait.
- The Glyph ID page no longer signs people out when the server is only busy.
- Search is much faster on Cloudflare servers with a companion. Songs from YouTube used to arrive only after about six seconds, because the server first waited for an answer that YouTube often does not give to Cloudflare. It now asks the companion right away, and the companion searches YouTube with one request instead of starting yt-dlp. Searching for a song's music videos gets faster the same way. Update the companion too for the full effect.
- Search learns better from what people play. The song people pick for a search now stays lifted until the end of the search, and a much-searched title lifts only the best-known song instead of every cover with the same name. Songs found on YouTube first are listed with their real title instead of the name of the video.
- New: `glyph grace` lifts the automatic limits for testers and AI agents for a while, so they do not run into "too many requests" or the 15-minute block. `glyph grace me`, `glyph grace ip <address>` or `glyph grace account <handle>` with `--for 2h`, `glyph grace list` shows who has one and for how long, `glyph grace remove` ends it early. Bans and sign-in protection stay in force.
- Public profiles can be opened without signing in. Listeners who turn "Public profile" off are visible to signed-in people only.
- Accepting a follow request works again. It always failed with a server error, and so did turning off follow requests while some were open.
- Sync recovers within a minute when a phone loses its connection while saving. Before, the account could answer "busy" for up to ten minutes.
- Song details from MusicBrainz load more reliably: the server waits and asks again when MusicBrainz is busy, and keeps answers for a day.
- When the Companion cannot be reached, apps get a clear answer and play the song on the device instead of seeing a server error.
- Connected devices and Jams try again when their live connection is interrupted for a moment.
- Artist names with letters like the Turkish "İ" can no longer crash a request.
- A failed playlist import shows a readable message.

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
