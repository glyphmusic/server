## 0.20.1 - 2026-12-25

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

## 0.20.0 - 2026-12-24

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

## 0.19.1 - 2026-12-22

- Song, artist and playlist radios stay with the music they started from. Artists you like in general only show up when they are related to that music, so a pop radio no longer gets phonk in between.
- Genres are more precise, so mixes, recommendations and radios fit better. Phonk is recognized from song titles, known artists use Glyph's own genre list instead of rough store genres, and related artists help with the rest.
- When Last.fm does not answer, the server asks again after a few days instead of keeping rough genres for a month. Rough genres saved earlier are looked up again.
- Sharing only a broad genre like Pop or Electronic counts less than sharing a specific one.
- `glyph keys test lastfm` says why Last.fm refused a request.

## 0.19.0 - 2026-12-22

- The CLI is easier to read. Output uses a few colors (green works, yellow needs a look, red failed), aligned rows and a waiting line for slow requests. Pipes and files stay plain, and `--no-color` or `NO_COLOR` turns colors off.
- `glyph help` shows the most used commands in groups and `glyph help all` lists everything. `glyph` alone shows what to do first when nothing is set up on this computer. Use `glyph serve` to start a server with default settings.
- Commands for a running server work without `remote`: `glyph ban`, `unban`, `limits`, `keys`, `cache`, `mcp` and `use`. The long forms still work.
- `glyph setup` asks once which music source keys you want to add instead of asking for every source.
- Guests use enabled full-track providers first and the official YouTube player as a fallback, including on public playlist links. YouTube media streams and all music downloads now require a signed-in account.
- Song lookups answer sooner: a known YouTube video no longer goes through the companion, side work runs after the answer, and guests' sources are searched together.
- Songs played in the apps are kept in the R2 audio cache again. The apps ask for parts of a file, and those plays were never stored, so every play went back to the companion.

## 0.18.7 - 2026-12-21

- Artist biographies now retry missing provider data and choose the best available verified source.
- Artist catalog indexing keeps response times predictable while refreshing cached profiles in the background.
- Provider failures and incomplete Wikipedia results no longer prevent other artist sources from loading.

# Changelog

## 0.18.6 - 2026-12-20

- Artist pages load catalog data, artwork and audience counts in parallel. YouTube descriptions can fill missing biographies.
- The new /v1/tracks/artists endpoint returns Deezer artist credits for up to eight tracks at once.
- Mixes and recommendations take listening preferences for different versions of songs into account.

## 0.18.1 - 2026-12-18

- Exclude offline non-music account sessions (such as Glyph ID and Glyph Browser) from playback device poll lists.

## 0.18.0 - 2026-12-17

- Cover searches start the next provider when a lookup takes too long. Native builds optimize image processing for throughput.

- Resume interrupted YouTube audio and video from the first missing byte. Validate the offset, size and stream identity before joining parts, including during transcoding.
- The companion can retry YouTube lookups and media requests through a local Cloudflare One proxy. The Worker preserves media error codes and retries failed cache reads. Confirmed missing chunks can be filled again.

## 0.17.10 - 2026-12-16

- When you sign in on a new device, you can continue with the account open on id.glyph.my or choose another account.

## 0.17.9 - 2026-12-16

- Fixed missing CORS headers that prevented Glyph from showing plugin download counts and automatically installing seasonal themes such as Jolly.
- YouTube audio and video answer 503 instead of 401/403 when the Companion is off or refuses the Worker. Apps read 401/403 as an expired link and asked again for nothing; now they play the song on the device instead.
- Jams end after 15 minutes with only the host, even during playback. With guests, they end after 15 minutes without playback.

## 0.17.8 - 2026-12-16

- Taste recognizes 49 more genres and uses saved provider tags to refine older results. When an artist has a specific style such as Deep House, their tags no longer repeat the broader House and Electronic categories.
- Signed GitHub Sponsors events create one code per personal sponsorship. Sponsors can retrieve it with a secret Gist. Signed cancellation events end the monthly crown benefit.

## 0.17.7 - 2026-12-15

- Badge pictures and avatar frames now load in the app and dashboard: `GET /v1/badges` and `GET /v1/badges/{sha256}` were not routed to the badge list and returned 404.
- Taste Match no longer needs `show_top`: a public profile with `taste_match` set to everyone or mutual shares its match summary even with the Top songs card off, and `PUT /v1/profile/top` stores the summary without songs then. The match percent now comes only from the private taste summary, not from public song artists. Profile suggestions also list people who only share a match.

## 0.17.6 - 2026-12-15

- Follow requests: with the new `follow_requests` profile setting on, `PUT /v1/profiles/{handle}/follow` only asks (`requested: true`) until the owner answers with `PUT|DELETE /v1/profile/requests/{handle}`. `GET /v1/profile/requests` lists `incoming` and `sent` requests; turning the setting off accepts everyone still waiting. Profiles now also send `requested`, `follow_requests`, `mutual_friends` (up to three people who are friends with both) and `mutual_count`. Needs D1 migration `0036_follow_requests.sql`.
- The `early` badge now only goes to accounts made before 16 December 2026 (before: 1 July 2027).
- Profile badges come from a list the server keeps. Admins add badges with their own picture and an optional avatar frame (`/admin/v1/badges`), so they show in the app without an update. Profiles send `badge_info` next to `badges`; `badges` keeps the old ids and order, so older apps keep working and skip unknown ones. `GET /v1/badges` lists them, `GET /v1/badges/{sha256}` serves the pictures. Older admin apps that set an account's badges no longer remove badges they do not know.
- Cache cleanup on Cloudflare deletes up to 1000 songs at once instead of one by one, so a large pile of old songs is gone within minutes instead of hours. Evictions that stopped halfway resume on the next maintenance run instead of staying charged forever.
- The Worker now finds out once a day whether it runs on the Cloudflare Free or Workers Paid plan. On Paid, artist pages index more albums, searches check more ratings, recommendations look up more artists live and cache cleanup removes up to 20,000 files a minute. Override it with `remote limits --cloudflare-plan auto|free|paid` or in the app's server limits; `/admin/v1/limits` reports the plan as `cloudflare_plan` and the check's result as `cloudflare`.

## 0.17.5 - 2026-12-15

- Admins can grant or remove the Bugcatcher profile badge in the dashboard or with the remote CLI.

- Recommendations learn from removals and early skips in generated playlists and radio. Two different listeners who share feedback can exclude a song from the same context. Small groups have less influence on recommendations, and broad genres like Electronic carry less weight.

- `POST /v1/profile/discover` now also counts fans of a song's artist for a song row (artist in their top artists, or another of the artist's songs in their top songs). The new `song_fans` list marks the rows where the person has the song itself, so apps can show those people first.
- New `PUT /v1/share/match?with=<handle>&score=<n>` stores a Taste Match picture and answers a short `/m/<id>` link. The page shows the picture with Open Graph and Twitter card tags, `/m/<id>/image` serves it. One link per pair of people; sharing again replaces the picture.
- An empty top songs list no longer replaces the one already on the profile, so a device without listening history cannot hide Taste Match.
- Songs kept on Cloudflare that nobody played again (only preloaded or downloaded to a device) are removed after two days instead of after the full cache time. Songs that get played stay as before.
- Downloads (for example a whole playlist saved for offline use) are no longer stored on Cloudflare. The server only passes them through to the device; songs already cached from playback are still sent from the cache.

## 0.17.4 - 2026-12-14

- The new `GET /v1/profile/activity` feed lists incoming follows and when both people first followed each other. Blocked people and private profiles are left out.
- Admin accounts now report whether a profile is private, and an account keeps its last seen time when a device is signed out. Apply D1 migration `0035_account_activity.sql` before updating the Worker.

## 0.17.3 - 2026-12-14

- Playlist search ranks equally relevant matches by saves. The new playlist saves endpoint counts each signed-in listener once and supports removing a save. Requires D1 migration `0034_playlist_saves.sql`.
- Glyph Charts now includes songs gaining listeners over the last 12 hours.

## 0.17.2 - 2026-12-14

### Added

- The admin dashboard estimates how many devices used Glyph without signing in over the last 24 hours. Apply D1 migration `0033_guest_activity.sql` before updating the Worker.
- Playlist checks can rank findings using ratings from signed-in listeners. Each account gets one vote per finding. At least three accounts and two thirds agreement within 90 days are needed to change the order for others. Apply D1 migration `0032_playlist_check_votes.sql` before updating the Worker.

### Fixed

- Glyph ID no longer advertises a sitemap for its non-indexable sign-in page. Public product sitemaps remain available.
- Profile search finds handles with missing underscores and minor typing mistakes while keeping exact matches first.

## 0.17.1 - 2026-12-14

- Discover listeners with shared favorites using public profile data. Private listening history and anonymous chart votes stay separate.

- Profiles can store a display name and remember whether the owner finished or skipped setup. Only the owner sees setup status. Apply D1 migration `0031_profile_setup.sql` before updating the Worker.

## 0.17.0 - 2026-12-13

- Search the CLI with `glyph commands [words]`, including a JSON reference for agents. Use `glyph login`, `logout`, `servers`, `accounts`, `stats` and `logs` directly or keep using `glyph remote`. Account searches support `--all` across pages.
- `glyph status --quick` skips usage statistics. Independent status, diagnostic and version checks run concurrently. `glyph doctor --offline` skips external checks.
- Local config edits respect `--dry-run`. Pipe a value with `glyph config set <key> --stdin` and use `--json` for masked settings, previews, diagnostics and component versions.
- Server owners can preview and permanently delete an account with `glyph remote accounts delete <handle>` and `DELETE /admin/v1/accounts/{handle}`. The CLI checks the account ID, asks for the handle and requires `--yes` for scripts. Use `--dry-run` to see the server, storage, devices and follow counts first.
- All account deletion paths remove incoming and outgoing follows, artist follows, community likes and plays, admin access, pending sign-ins and linked sessions together with the account. The existing 30-day handle reservation and operator bans stay in effect.
- Account commands reject invalid handles. `accounts show` includes follows, badges and companion blocks. `accounts badges` now respects `--dry-run`.

## 0.16.4 - 2026-12-13

- Count one confirmed marketplace install per synced account and expose the totals at `GET /v1/plugins/downloads` (cached five minutes). The app and the plugin directory show them next to GitHub stars. Local and unsynced installs stay out of the count.
- Apply D1 migration `0030_plugin_downloads.sql` before updating the Worker. It adds the download table and rebuilds live installs from the plugin mailbox.
- The web background draws its ASCII light in one blurred low-resolution grid at up to 24 fps. It uses less CPU and keeps the titlebar dots crisp.

## 0.16.3 - 2026-12-13

- Calculate Taste Match from positive genre, mood and decade shares plus top artists. Only the overall percentage goes to eligible viewers. Older clients can still send their top songs without a taste summary.
- Check Taste Match visibility for each viewer and return the updated permission immediately after a follow or unfollow.
- Enforce account blocks on profiles, images, search, follows and shared playlists. Remove both follows and pending direct invitations when blocking. Existing playlist memberships are suspended until unblocked.
- Apply D1 migration `0029_profile_privacy.sql` before updating the Worker. It adds the Taste Match audience and account blocks. Restored line breaks in `0021_profile_social.sql` so fresh databases create the social fields and follow table.

## 0.16.2 - 2026-12-12

### Fixed

- Restore signed server downloads and npm installation after the 0.16.1 release stopped before publication.
- The server and CLI include the security changes listed under 0.16.1. Existing owner sessions need a fresh sign-in.

## 0.16.1 - 2026-12-12

No new database migrations. Existing owner sessions need a fresh sign-in.

### Changed

- The repository owner now starts server releases manually after the tagged commit passes checks on `main`. Pushing a tag alone no longer publishes a release.

### Security

- Apply account and device bans to session refreshes and cached searches. Count all sessions against the account limit, regardless of device name.
- Serialize account storage writes and enforce single use for approved logins, supporter codes and signed Companion commands.
- Persist owner sessions across restarts, revoke them on logout and invalidate the session if a refresh token is reused. Existing admin sessions require a fresh login. Worker admin sessions require the D1 binding.
- Separate release builds from signing and check the tagged commit against main. Configure the protected release environment as described in [Releasing](docs/RELEASING.md) before publishing.

## 0.16.0 - 2026-12-12

No database migrations in this release.

### Changed

- Song searches start querying providers while loading ranking data. The first results still include demand and listener feedback.
- Error links now open the dedicated directory at https://errors.glyph.my.
- Split server routes, cover handling and recommendation logic into separate modules.

## 0.15.10 - 2026-12-12

### Changed

- Public playlist and profile search now ranks close matches when a query contains a typo.
- Public playlists and profile listings include the original creation date when known.
- Apps can search Deezer playlists through `GET /v1/search/playlists?q=...`.

### Migration

- Apply D1 migration `0028_playlist_created_at.sql` before deploying the Worker. It adds a nullable creation date to public playlists and fills it from existing sync data when available.

## 0.15.9 - 2026-12-10

No database migrations in this release.

### Added

- Plugin campaigns: `GET /v1/plugins/campaigns` lists official Glyph plugins (id and a from/until window in device local dates) that apps install automatically during the window. The Jolly theme runs from 10 Dec 2026 through 15 Jan 2027.

## 0.15.8 - 2026-12-10

No database migrations in this release.

### Fixed

- Playback and Jam: invalid sound effect values (speed, pitch or reverb outside the allowed range) from a device are dropped instead of being stored and synced to the other devices.

## 0.15.7 - 2026-12-10

No database migrations in this release.

### Added

- Supporter rewards: Buy Me a Coffee webhook (`POST /v1/webhooks/bmc`) with HMAC-SHA256 verification, Resend one-time code delivery (without storing donor emails), automatic refund/cancel/pause revocation, and single-use code redemption (`POST /v1/account/redeem`).
- Profiles now expose `supporter_tier` (`1` to `4`) based on cumulative redeemed donations and memberships.
- Hosting transparency: public `GET /v1/supporters/stats` endpoint, admin ledger and monthly goal endpoints (`GET /admin/v1/supporters`, `PUT /admin/v1/supporters/goal`), and a live "Keep Glyph running." hosting-cost card on glyph.my.
- Site: added Buy Me a Coffee links and `/donate` redirect.

### Changed

- Taste engine: improved recommendation scoring and candidate diversity.

## 0.15.6 - 2026-12-10

No database migrations in this release.

### Added

- Playback devices in a browser can connect to the live playback socket with a single-use 30 second ticket (`POST /v1/devices/playback/live/ticket`), since browsers cannot send an `Authorization` header on a WebSocket. Receipts of playback commands are pushed live to the sender.
- Connected apps are woken over their live socket when an assistant (MCP) request arrives, so they answer immediately instead of waiting for the next pull.
- Site: own link preview images for the changelog, docs, download, ID, plugins and privacy pages, and a refreshed main preview image.

### Changed

- Jam: requests from members (play, skip, queue and the like) reach a connected host straight over the live socket without a database write; joining, leaving and knocking still go through the database. Hosts that do not support it keep working as before.
- Resolving a YouTube-only song with a known video id needs no companion or network call, and the promoted-replacement and cache lookups run at the same time, so repeated resolves are faster.
- Search, lyrics, community charts and demand counters store their cache entries after the answer is sent, and search demand counters and a few other short-lived keys no longer use Workers KV (they used up its free daily writes).
- Empty search results are kept for five minutes instead of being searched again every time.
- Cover requests under `/v1/covers/` use the cover rate limit like `/v1/cover/img`.
- The Worker skips a database write when clearing an "unavailable" mark that does not exist, and the device list update no longer grows storage.
- yt-dlp pool: the yt-dlp and ffmpeg version checks are kept for a while and refreshed after an update, r-dlp answers are read with a size limit and checked for the right request, and the variant stream cache drops the least recently used entry first.

### Fixed

- Spatial (5.1) search: more candidates are tried, stereo uploads that do not look like a surround mix and stems or "channels only" uploads are skipped, and earlier misses are searched again (new cache keys).
- Jam and device live sockets: a device that reconnects after its socket closed is announced again, and each device is stored on its own so devices no longer overwrite one another.
- Playback commands are validated in one place (transfer, volume, seek, queue add, repeat) with the same limits as before.
## 0.15.5 - 2026-12-09

### Added

- **Configurable service domain (`service_domain`, `GLYPH_SERVICE_DOMAIN`, `SERVICE_DOMAIN`)**: matching `glyph-apps`, the server now lets you set the service domain used for site links, docs, error directory, status, product hosts and canonical redirects (`glyph.my` by default). Set it in `server.toml` (`glyph config set service_domain ...`), via `GLYPH_SERVICE_DOMAIN`, or in Cloudflare Worker vars (`SERVICE_DOMAIN`).
- Shared playlists: `CollabPlaylist` now includes pending invites for the playlist owner, and owned playlists with pending direct invites are listed as shared playlists.

## 0.15.4 - 2026-12-09

### Added

- Playback state of a device can carry its Jam (`jam`: id, members, max, optional join link), so a desktop relaying a phone to Discord can show the phone's Jam.

### Changed

- The surround check asks r-dlp (on this machine or the companion, `POST /internal/surround`) instead of running a full yt-dlp dump per video: one quick player call, so a page of songs is checked in a second or two instead of many seconds. yt-dlp stays the fallback where r-dlp is missing or too old (needs r-dlp 0.3.0).

### Fixed

- Security: passkey RSA checks use `rsa` 0.10, which fixes the Marvin timing advisory (Dependabot).

## 0.15.3 - 2026-12-09

### Fixed

- The surround check never found a 5.1 version: it looked for a field yt-dlp does not have. It now reads yt-dlp's real format fields, and answers kept before the fix are no longer used (new cache keys). A video YouTube keeps refusing counts as stereo for a day instead of keeping its song unfinished.

### Added

- `POST /v1/versions/resolve` and `POST /v1/versions/pick`: official slowed, super slowed, ultra slowed and sped up versions of a song, found once and kept for every listener. What listeners pick ranks first.

### Changed

- Shared playlist invites also return the songs, the people who edit the playlist and who added each song, so the invite pop-up can show the playlist behind it.
- Playback sync and Jam rooms keep at most `MAX_SYNC_UPCOMING` upcoming songs and refuse empty or too big queue adds and unknown repeat modes.

## 0.15.2 - 2026-12-09

### Fixed

- `POST /v1/spatial/check` never finished a song: one video check takes several seconds, so a song ran out of time and started over on every request. Each checked video is now kept on its own, so the next request goes on where the last one stopped. Songs not finished yet are listed in the new `pending` field, so apps ask again. Up to 180 checks per hour per install.

## 0.15.1 - 2026-12-09

### Added

- `POST /v1/spatial/check`: the server looks up which songs have a real 5.1 / 7.1 version and keeps the answer, so every listener gets it at once (capability `spatial`). Only ids and channel counts are stored.

### Changed

- Download page: systems with more than one file (like Linux: AppImage, deb, rpm, tar.gz) open a small menu under the Download button to pick the file.
- `POST /v1/collab/{handle}/{id}/edit` also takes `name` (rename) and `order` (every song id in the new order), so members can rename and reorder a shared playlist.
- `GET /v1/profiles/{handle}/playlists/{id}` now also returns the owner's `avatar`, `members` (`{ handle, avatar }`: who edits the playlist with the owner) and `added_by` (song id -> handle of who added it, songs the owner added left out).

## 0.15.0 - 2026-12-09

### Migrations

- `0026_device_service.sql`: adds `devices.service` (`music`, `browser` or `id`), marks existing Glyph Browser and Glyph ID devices, and indexes the limit per service.
- `0027_playlist_collab.sql`: adds `playlist_members`, `playlist_invites` and `public_playlists` for shared playlists and the playlist search.

### Added

- **Shared playlists**: the owner invites people with a link (`POST /v1/collab/{handle}/{id}/invite`, page `/i/{code}`) or by handle; they accept or decline (`/v1/collab/invites/{code}`), then add and remove songs (`POST /v1/collab/{handle}/{id}/edit`). Each song keeps who added it (`track_added_by`). The owner removes members, a member can leave (`DELETE /v1/collab/{handle}/{id}/members/{member}`), `GET /v1/collab` lists everything, and `GET /v1/profile` has a new `collab` list of the owner's shared playlists. A shared playlist stays readable on the server; all others stay end-to-end encrypted. Needs D1 migration `0027_playlist_collab.sql`. The handle `invites` can no longer be taken.
- **Playlist search (`GET /v1/playlists/search?q=`)**: finds the playlists people show on their public profile. Needs D1 migration `0027_playlist_collab.sql`.

### Changed

- **Device limit per service**: Glyph Music (desktop, phone, Glyph Web) and Glyph Browser each get the account's device limit (default 5) on their own; signing in on the Glyph ID page has no limit. Each device keeps the service it signed in with (`service` in `GET /v1/devices`), so renaming it does not move it. Needs D1 migration `0026_device_service.sql`.

### Fixed

- **Theme mixes (`/v1/taste/theme`) keep to their genre**: songs whose artist is known to be of another genre are dropped, and songs from Deezer's genre chart stay only when their artist is known to fit (that chart is mostly the general chart). The theme cache keys moved to `v2`, so old mixes are made again. No migration.

## 0.14.4 - 2026-12-08

### Added

- **Block an account from the Companion (`POST /admin/v1/accounts/{handle}/companion`, `{ "blocked": true }`)**: its signed-in YouTube audio, download and video streams answer 403 `companion_blocked`. No migration.
- **Short links for the apps (`/x`, `/github`, `/source`, `/issues`, `/releases`, `/plugin-guide`, `/status`; `/source/browser`, `/issues/browser`, `/releases/browser` for Glyph Browser)** and **update feeds (`/updates/music`, `/updates/browser`)**: redirects, so where an app link leads can change without a new app version. No migration.
- **Product subdomains (`id.glyph.my`, `music.glyph.my`, `browser.glyph.my`, `errors.glyph.my`)**: dedicated host-aware routing for Glyph ID at `id.glyph.my/`, a Glyph Browser landing page at `browser.glyph.my/`, product-specific `/download` pages on `music.glyph.my/download` and `browser.glyph.my/download`, distinct titlebar product labels (`glyph | Music`, `glyph | Browser`, `glyph | ID`, `glyph | Docs`, `glyph | Errors`), product-specific SVG favicons (`/favicon-music.svg`, `/favicon-browser.svg`, `/favicon-id.svg`), an ASCII padlock mark on Glyph ID, canonical redirects across `*.glyph.my`, WebAuthn `ACCOUNT_EXTRA_ORIGINS` support across subdomains, public MCP host isolation on `docs.glyph.my` and `errors.glyph.my`, and `GX-BRW-*` browser error codes on `errors.glyph.my` (self-hosted servers keep all local paths working).
- **Glyph ID (`id.glyph.my`)**: self-contained account hub with inline `@handle` rename (live availability check), signed-in devices (inline rename, pairing code approval, remove, sign out all), connected OAuth apps & AI assistant (MCP) management (relay switch, manual MCP token generator, inline session rename & revoke), in-page OAuth 2.1 approval (`id.glyph.my/#oauth=<id>`), same-origin passkeys & password management, one-time recovery code generator, account deletion, storage/sync overview, and `GX-*` error code links. No migration.
- **OAuth 2.1 discovery & consent (`GET /.well-known/openid-configuration`, `GET /oauth/authorize`, `GET /oauth/userinfo`, `POST /oauth/revoke`)**: apps can sign in with Glyph through the OAuth 2.1 + PKCE issuer, ask for `identity` or `mcp`, approve directly via **Approve in Glyph ID** (`id.glyph.my/#oauth=<id>`) alongside backwards-compatible Glyph Web and `@handle` device approval, identify the account by a stable pairwise subject, and revoke grants. `glyph` remains the old name of `mcp`; clients without a scope keep `mcp`. The issuer and approval flow keep working when the AI relay is turned off.
- **Delete an app's data (`DELETE /v1/account/data`, body `{ "app": "music" | "browser" | "all", "confirm_handle" }`)**: removes the synced data of Glyph Music (library, playlists, settings, pictures, plugins) or Glyph Browser (bookmarks), or both, and keeps the Glyph ID. Devices drop their copy on their next sync. No migration.
- **Glyph ID pages**: the account hub is split into pages (Overview, Devices, Connected apps, Security, Apps & data, `#devices` etc.); Apps & data shows whether you are signed in to Glyph Music and Glyph Browser and lets you delete their data; the pages work on phones.
- **Glyph Browser stays hidden until its release**: its page, links, downloads and catalog entry are in the site but only show with the Worker variable `SITE_BROWSER = "1"` (on for the test copy). On `glyph.my` there is no `browser.glyph.my` route, no Browser link and no Browser download yet, and `/browser` answers 404. No migration.
- **Test copy (`debug.glyph.my`, `wrangler deploy --env debug`)**: its own Worker, database, KV and upload bucket; it only lets in Glyph test builds (they carry its access key, `GLYPH_SERVER_BEARER`) and has higher limits.
- **`RATE_LIMIT_SCALE` (Worker variable, default 1)**: multiplies the fixed per-action account limits (sign-in, Jam, profile, ...), for test servers. No migration.
- **Product & service catalog (`GET /v1/services`, `GET /v1/account/services`, `DELETE /v1/account/services/{id}`)**: lists first-party Glyph products (`music`, `browser`, `web`, `id`) and services (`plugins`, `jam`, `docs`, `errors`, `share`, `ai`) with canonical subdomain URLs on `*.glyph.my` and local paths on self-hosted servers.

### Changed

- **Website in the app's look**: every page uses the app's font (Figtree, served at `/fonts/figtree.ttf`) and its filled icons, error pages show the status as a small pill instead of `[ 404 ]`, shared lists read "7 songs · 11:50", icon boxes are rounded squares, the ASCII background is blurred like in the app, and the landing page has new product pictures. No migration.
- **One sitemap per host (`/sitemap.xml`)**: `glyph.my`, `music.glyph.my`, `browser.glyph.my` and `id.glyph.my` each list only their own pages, so no page is listed twice or under the wrong host; `llms.txt` is no longer in the sitemap. `api.glyph.my`, other `*.glyph.my` hosts that repeat glyph.my and the test copy (`*.debug.glyph.my`) block all crawlers in `robots.txt` and have no sitemap (404). Self-hosted servers list their own pages. No migration.
- **`GET /admin/v1/jams` returns only `created_at` per room**: no code, host, members or track anymore. Older apps need the update to show this card. No migration.
- **No template artist pictures**: `GET /v1/artist` and `POST /v1/artists/meta` skip YouTube's "no picture" avatars (a flat coloured square with one letter) and take the next real picture instead. No migration.
- **Faster artist pages**: `GET /v1/artist` answers from the stored page at once; checking for new releases, indexing more albums and re-reading song ratings and similar-artist badges now run after the answer (Workers `waitUntil`, a Tokio task on self-hosted servers), and ratings/badges are re-read at most every 6 hours instead of on every request (~120 fewer cache reads per page view).
- **Faster covers**: `POST /v1/cover/img` makes only the asked size, from the CDN's own copy of about that size when there is one (a ~15 KB file for a list row instead of the 1000 px original), and stores it and the cover lookup after the answer.
- **Glyph website (`/`, `/download`, `/id`)**: added a products section on the landing page (Glyph Music, Glyph Browser and Glyph ID), added a Glyph Music / Glyph Browser product switcher to `/download` (`?app=music|browser`), and routed the site's Log in link to `/id`.

## 0.14.3 - 2026-12-06

### Added

- **Search relevance feedback (`POST /v1/search/pick`)**: records anonymous aggregate satisfied and skipped search picks to improve search ranking. Needs D1 migration `0025_search_picks.sql`.
- **Community charts opt-out (`POST /v1/community/clear`)**: lets listeners clear their previous community chart counts.

### Changed

- **Animated background sync (`PUT|GET|DELETE /v1/sync/backgrounds/{name}`)**: now accepts GIF, MP4, and WebM files in addition to PNG, JPEG, and WebP.
- **Jam and web/error/protocol snapshots**: Jam session improvements and refreshed web player, error codes, protocol, and changelog snapshots.

## 0.14.2 - 2026-12-06

### Added

- **Community charts (`GET /v1/community/charts`, `POST /v1/community/like`, `POST /v1/community/likes`, `POST /v1/community/play`)**: aggregates the most saved and most played songs across all Glyph listeners using a hashed voter id (signed-in accounts and anonymous guests without an account), with daily per-listener play caps, unavailable-track filtering, and cleanup on account deletion. Needs D1 migration `0024_community_charts.sql`.

## 0.14.1 - 2026-12-05

### Changed

- **New logo on the website**: glyph.my shows the new Glyph icon (white note with pink dots) in the browser tab, the header, the big note on the landing page and the shared playlist pages.

## 0.14.0 - 2026-12-05

### Changed

- **AI access requests close everywhere (`GET /v1/mcp/pull`)**: the answer now lists the ids of all access requests still open (`pending`). Apps that ask with `pending=1` get an answer right away when a request they show was answered elsewhere or ran out, so the prompt closes on every device.

## 0.13.4 - 2026-12-04

### Added

- **Plugin check on the website (`/plugins/check`)**: paste a GitHub repo or a `glyph-plugin.json` and the page checks it with the same rules as Glyph and the plugin list, shows what the plugin may do, and opens a ready pull request to get it listed. The plugin pages also know script plugins (`main.js`), commands and a plugin's own page.

## 0.13.3 - 2026-12-04

### Added

- **Covers as pictures (`POST /v1/cover/img?size=low|medium|high`)**: one request gives the song's cover as a JPEG. The server downloads the big picture once, makes the 200, 512 and 1000 px versions itself and keeps them cached for 30 days, so later asks for any size need no outside download. It counts as media for rate limits.

- **Richer profiles**: people can follow each other (`PUT|DELETE /v1/profiles/{handle}/follow`), and a profile now shows followers, following, badges and the song playing right now (`PUT /v1/profile/now`, shared only while `show_now` is on). Top artists (`PUT /v1/profile/artists`, while `show_artists` is on) and the section order (`sections`, now stored on the server so viewers see the owner's order) are new too. Badges: `early` for accounts made before July 2027, plus `team`, `plugin` and `supporter`, which an admin gives (`POST /admin/v1/accounts/{handle}/badges` or the `accounts badges` admin command). Owners can also add links (Discord, website, GitHub, X, Instagram) and pick a profile colour (`links` and `color` in `PATCH /v1/profile`). Needs D1 migrations `0021_profile_social.sql` and `0023_profile_now_artists.sql`.
- **Website icons (`GET /v1/favicon?host=`)**: the server fetches a site's small icon for the link buttons on profiles (apple-touch-icon, then icon links, then `/favicon.ico`), shrinks it to a 64 px WebP and keeps it a week. Viewers never load a picture from the linked site, so it cannot see who looks at a profile. Signed-in only, misses limited per account.

- **Link cards look like the playlist**: `POST /v1/share` takes `cover` (the sha256 of the playlist's own picture, uploaded first with `PUT /v1/sync/covers/{sha256}`) and `color` (`#rrggbb`, the sharer's theme accent). Chat apps then show that picture at `/p/<id>/cover` and that colour (`theme-color`); `GET /v1/share/<id>` answers `has_cover` and `color`. Needs D1 migration `0022_share_style.sql`.

### Changed

- **New look for glyph.my**: the landing page, server panel and share pages use the Glyph mark (the note in ASCII dots) and a cleaner layout; share pages show the same header as the site.
- **Bigger link cards**: Glyph links now show a large picture in chat apps (`summary_large_image`) instead of a small one beside the text. The card text is short now: kind, song count and who shared it.
- **Faster dashboard stats**: the storage and account counts are read at the same time and kept for a minute, so the server dashboard opens faster.

Needs D1 migrations `0021_profile_social.sql`, `0022_share_style.sql` and `0023_profile_now_artists.sql`.

## 0.13.2 - 2026-12-02

### Added

- **Synced background pictures (`PUT|GET|DELETE /v1/sync/backgrounds/{name}`)**: custom background pictures from the apps are stored per account (`<16 hex>.<png|jpg|webp>`, content-addressed, at most 4 MB) and counted toward the account storage quota, so every signed-in device shows the same picture.

### Fixed

- **Deezer titles in other scripts**: Deezer requests now send `Accept-Language: en-US`, so edge servers in Japan and elsewhere no longer cache katakana or other transliterated titles for Western tracks. Artist answers are cached under new `artist:v7` keys, so old entries refresh by themselves.
- **Changelog page formatting**: bold text that wraps code spans (for example **Glyph error codes (`errors.glyph.my`, `/errors`)**) now renders correctly instead of showing literal asterisks.

No migration needed.

## 0.13.1 - 2026-12-02

### Added

- **Glyph error codes (`errors.glyph.my`, `/errors`)**: every API error now carries an optional `error_code` (`GX-AREA-NNN`) next to the protocol code, and the server serves the full error directory (HTML, Markdown, JSON, `llms.txt`, `llms-full.txt`, per-code pages) plus MCP tools `lookup_error`, `search_errors` and `list_error_areas`. Built from the shared `release-errors` snapshot, so it works offline and on self-hosted servers.
- **Medium-resolution images**: artists, releases and provider covers now carry a `photo_medium`/`banner_medium`/`cover_medium_url` tier between low and high, matching the shared `images` protocol module. iTunes artist lookup accepts close name variants and can fetch high-resolution cover art for a track.

### Changed

- **Snapshots**: `release-protocol` refreshed to `0.15.1`, new `release-errors` snapshot of `glyphmusic/apps` with a CI check (`scripts/check-errors.mjs`), and refreshed embedded desktop (`0.15.1`), server (`0.13.1`), r-dlp (`0.2.4`) and companion changelogs.

No migration needed.

## 0.13.0 - 2026-12-01

### Added

- **Synced plugins & offline AI plugin delivery (`/v1/plugins/sync/*`, `/v1/sync/plugins/{sha256}`)**: syncs installed plugins and packed `.zip` blobs (in R2, counted toward the account storage quota) across all signed-in devices, and executes plugin MCP tools on the server so AI assistants can install plugins even when devices are offline. No migration needed.
- **Progressive image variants**: uses the shared `images` protocol module for provider cover and artist image sizing.

### Changed

- **Docs MCP & protocol/changelog snapshots**: expanded docs MCP handling, updated `release-protocol` to `0.15.0` and refreshed embedded desktop (`0.15.0`) and server (`0.13.0`) changelogs.

## 0.12.11 - 2026-11-30

### Changed

- **Web player & changelog snapshot**: refreshed embedded web player (`0.14.7` with playback help overlay and toast improvements) and changelogs.

## 0.12.10 - 2026-11-30

### Added

- **Aggregate artist follower counts**: stores anonymous hashed caller follows per artist and returns aggregate Glyph follower counts on artist pages. Needs migration `0019_artist_follows.sql` (run `wrangler d1 migrations apply` before deploying).
- **Shared unavailable-track registry**: records songs that cannot be resolved or played so clients can grey them out, and automatically clears the mark when they resolve or play again. Needs migration `0020_unavailable_tracks.sql` (run `wrangler d1 migrations apply` before deploying).

### Changed

- **Protocol & changelog snapshots**: updated `release-protocol` to `0.14.7` and refreshed embedded desktop (`0.14.7`) and server (`0.12.10`) changelogs.

## 0.12.9 - 2026-11-30

### Added

- **Wear OS device platform (`wearos`)**: accepts `wearos` as a device platform in account sessions so Wear OS watches register distinctly from phones and computers. No migration needed.

### Changed

- **Protocol & changelog snapshots**: updated `release-protocol` to `0.14.6` (including `check_own_plugin` and `install_own_plugin` MCP tools) and refreshed embedded desktop (`0.14.6`) and server (`0.12.9`) changelogs.

## 0.12.8 - 2026-11-29

### Fixed

- **Artist pictures (`GET /v1/artist`, `POST /v1/artists/meta`)**: Deezer's picture is dropped when it is only a song or album cover (it shares the cover's image hash). Pictures now come from Spotify, Deezer, SoundCloud, Audius, Wikipedia, then the artist's own YouTube channel (picture and banner). Banners also come from SoundCloud, Audius and YouTube. Artist answers are cached again under new keys, so old ones refresh by themselves. The image proxy also allows `yt3.googleusercontent.com`. No migration needed.

### Changed

- **Protocol & changelog snapshots**: updated `release-protocol` to `0.14.4` and refreshed embedded desktop (`0.14.4`) and server (`0.12.8`) changelogs.

## 0.12.7 - 2026-11-29

### Added

- **Top songs on profiles (`PUT /v1/profile/top`, `show_top`)**: the app sends a person's most played songs; a profile shows them while its owner turns `show_top` on (in `GET /v1/profiles/{handle}` as `top`). Needs migration `0018_profile_top.sql` (run `wrangler d1 migrations apply` before deploying).
- **AI assistant access per account (`GET`/`PUT /v1/mcp/access`)**: apps in *Through the server* mode save what assistants may read or change (per area; a `PUT` changes only the areas it names). `/mcp` checks every `tools/list` and `tools/call` against it before the app sees the call. No migration needed.
- **Taste profile in the account**: the apps now sync the taste profile as `taste`, `taste_track`, `taste_artist` and `taste_version` items while the server Taste engine is on, so it is part of `GET /v1/sync/export`. No server change needed.
- **Theme mixes in search (`POST /v1/taste/theme`)**: returns shared cached songs for mood/genre queries (plus optional personalized theme mixes per user) and supports alternate artist query splitting in search.

### Changed

- **Protocol & changelog snapshots**: updated `release-protocol` to `0.14.3` and refreshed embedded desktop (`0.14.3`) and server (`0.12.7`) changelogs.

## 0.12.6 - 2026-11-26

### Fixed

- **Multi-source Explicit & unknown ratings**: songs now resolve a three-state explicit rating (`Explicit`, `Clean`, `Unknown`) combining Deezer explicit codes, Apple Music/iTunes metadata and LRCLIB lyrics scanning (with `/v1/lyrics` feeding back into the shared rating cache), so mislabeled explicit songs are caught while genuinely unrated uploads keep `?`.
- **Service-based artist verification (`POST /v1/artists/meta`, capability `artists_meta`)**: replaced the arbitrary fan-count cutoff with service-level verification signals (Audius, SoundCloud, Deezer, Apple Music/iTunes, Spotify and Wikipedia), served in batched lookups with 14-day caching and without caching transient errors as unverified.
- **Complete server-side artist catalog caching & incremental album updates (`/v1/artist`)**: on first visit, the server indexes popular songs plus discography tracklists, caches total unique song and release counts, genre tags, links and related artist metadata for 30 days, and automatically checks every 12 hours to incrementally merge newly released albums and singles on the server.

### Changed

- **Protocol & changelog snapshots**: updated `release-protocol` to `0.14.1` and refreshed embedded desktop (`0.14.1`) and server (`0.12.6`) changelogs.

## 0.12.5 - 2026-11-25

### Fixed

- **App versions in the admin dashboard**: the list of app releases loads again. When GitHub's API refuses the server (it allows only a few requests per hour without a key, shared by many Cloudflare Workers), the server reads GitHub's release feed instead, and otherwise shows the last list that worked.

## 0.12.4 - 2026-11-25

### Fixed

- **AI assistant sign-in**: an approved sign-in request can no longer be moved to another account by typing a different @handle afterwards, so nobody can get an assistant token for someone else's account.
- **Rate limits for IPv6 clients**: all addresses of one IPv6 /64 network now count as one client, so changing addresses inside it no longer skips the sign-up, sign-in, admin login and API limits.
- **Cover cache**: fetching new covers is limited per client, upstream answers over 32 MB are refused instead of being held in memory, and the self-hosted server no longer follows redirects to this machine or its local network.
- **Admin dashboard**: an admin account can no longer act on another admin when the account lookup fails for a reason other than "not found".
- **Taste suggestions**: artist names sent by apps lose control characters before other users see them.

## 0.12.3 - 2026-11-23

### Added

- **Server-side Taste Engine** (`POST /v1/taste/recommend`, capability `taste_engine`): intent-aware recommendations for Home, Daily Mixes and Radio. It is purely additive: existing endpoints and the wire protocol version are unchanged, so apps that do not know about Taste keep working as before.

## 0.12.2 - 2026-11-22

### Fixed

- **Faster & more reliable music video resolution (`r-dlp` workers & Worker validation)**: the native server now resolves H.264 MP4 video streams and audio together via persistent `r-dlp` workers (when `r-dlp` advertises `video` capability), caching all returned resolutions (`ytvideo:*:v2:*`) in one call with `yt-dlp` fallback; `/v1/video/resolve` defaults to 720p HD with paired audio; and the Cloudflare Worker validates upstream `content-type` (`video/*` / `application/octet-stream`) before streaming.

### Changed

- **Changelog & web player snapshots**: refreshed embedded desktop (`0.13.3`), r-dlp (`0.2.3`) and server (`0.12.2`) changelogs and updated the web player bundle.

## 0.12.1 - 2026-11-22

### Added

- **Music video search, resolution & streaming (`/v1/video/*`, `video` capability)**: added `/v1/video/search`, `/v1/video/resolve` and `/v1/video/youtube/*` stream proxying on both the native server and Cloudflare Worker so desktop, mobile and web clients can search and play music videos with quality selection.

### Changed

- **Protocol & changelog snapshots**: updated `release-protocol` to `0.13.1` and refreshed embedded desktop (`0.13.1`) and server (`0.12.1`) changelogs.

## 0.12.0 - 2026-11-21

### Added

- **Wrong-song feedback (`POST /v1/match/alternatives`, `POST /v1/match/report`)**: apps can ask for ranked replacement versions of a song with 30-second previews and report the right one. Votes are stored per hashed listener and the global match only changes once enough distinct listeners agree and the server verifies the candidate itself against its own provider lookup (`wrong_song` capability, `match_feedback.rs`).
- **Active Jams in the admin API**: the admin status lists running Jam rooms (listeners, queue length, running time, host online) for the in-app Server dashboard.

### Changed

- **Site refresh**: new `/` and `/download` pages, and the web player is served with install-as-app support (manifest and icons).
- **Protocol & changelog snapshots**: updated `release-protocol` to `0.13.0` and refreshed embedded desktop (`0.13.0`) and server (`0.12.0`) changelogs.

## 0.11.10 - 2026-11-21

### Fixed

- **No abuse bans during multi-playlist transfers**: raised the per-minute `import-start` pace limit (20/min for signed-in accounts, 8/min for guests) and return a soft `429 rate_limited` instead of handing out 15-minute `temporarily_blocked` abuse bans during batch playlist transfers.

### Changed

- **Protocol & changelog snapshots**: updated `release-protocol` to `0.12.16` and refreshed embedded desktop (`0.12.16`) and server (`0.11.10`) changelogs.

## 0.11.9 - 2026-11-21

### Fixed

- **Faster playlist imports & YouTube misses**: cached SoundCloud resolve metadata across paginated imports, included total track counts in import pagination, and skipped slow `yt-dlp` fallbacks when native YouTube search returns a valid empty result set (e.g. unindexed ISRCs).
- **R2 cache for `quality=high` audio**: `quality=high` companion audio requests now read from and populate the Cloudflare R2 audio cache instead of bypassing it.

### Changed

- **Native server & snapshots**: improved native server handling (`serve.rs`), updated `release-protocol` to `0.12.15` (`sync_kind::LIKED_CLEAR`), and refreshed embedded desktop (`0.12.15`) and server (`0.11.9`) changelogs.

## 0.11.8 - 2026-11-20

### Added

- **Device app version tracking**: records each device's last reported Glyph app version (`app_version` via `User-Agent` / `X-Glyph-App-Version`, D1 migration `0017_device_app_version.sql`) and surfaces it in the admin dashboard and CLI.
- **Admin API blocks & profile reset**: added `/admin/v1/blocks` and `/admin/v1/blocks/clear` to inspect and lift active abuse blocks, rate limits, YouTube daily limits and login lockouts, plus `/admin/v1/accounts/<handle>/profile/reset` to remove a user's profile picture or banner.

### Changed

- **Protocol & changelog snapshots**: updated `release-protocol` to `0.12.14` and refreshed embedded desktop (`0.12.14`) and server (`0.11.8`) changelogs.

## 0.11.7 - 2026-11-20

### Added

- **In-app server admin dashboard & account admin role**: server owners can grant accounts the admin role (`glyph remote accounts admin <handle> [--off]`, cleared on ban) so they can open the **Server** dashboard in the Glyph app to view accounts, storage usage, 30-day daily history snapshots, device limits, bans, server limits and cache stats (keys, updates, logs and granting admin remain owner-only; admins cannot modify other admins).
- **Server-pinned app versions (`stable_app_version`, `latest_app_version`)**: pin which release the app's Stable and Latest update channels offer via `glyph remote limits --stable-version <ver|none> --latest-version <ver|none>`, `server.toml`, environment variables or the in-app dashboard, exposed in `/v1/health`.

### Changed

- **Unified glyph.my site design**: refreshed the landing page (`/`), `/download`, `/plugins`, `/changelog` and docs pages under the shared app-panel stylesheet, titlebar and mobile menu.
- **Protocol & changelog snapshots**: updated `release-protocol` to `0.12.13` and refreshed embedded desktop (`0.12.13`) and server (`0.11.7`) changelogs.

## 0.11.6 - 2026-11-20

### Added

- **Oldest working app version (`min_app_version`)**: after a change that breaks older apps, set `MIN_APP_VERSION` (Worker variable), `min_app_version` in `server.toml`, `GLYPH_MIN_APP_VERSION` (native server), or live via `glyph remote limits --min-app-version <ver|none>` / `glyph config set min_app_version <ver> --server <url>`. `/v1/health` names it, and API calls of older Glyph apps (by their `User-Agent`) get `426` with the code `app_outdated`, so apps from this version on show "Update Glyph". Health, pages and the web player stay open; browsers and other clients are not affected.
- **Account storage limit (`account_max_mb`)**: each account has a total space cap for synced data and pictures (default 50 MB, configurable via admin limits / `--account-max-mb` / `glyph remote accounts storage-limit <mb>` / `ACCOUNT_MAX_MB`), with no separate playlist count cap. `GET /v1/account/storage` reports `{ used_bytes, limit_bytes }`; writes that would exceed the cap return `413` (`account_full`), while deletes always go through.
- **List accounts and cap total accounts in the CLI**: `GET /admin/v1/accounts` and `glyph remote accounts [list]` (`--search`, `--limit`, `--offset`) list all accounts with device count, sync size, last seen, creation date and ban state; `glyph remote accounts show <handle>` now also reports storage used and ban state. Operators can cap total accounts with `max_accounts` (`glyph remote accounts max-accounts <n>`, `glyph remote limits --max-accounts <n>`, `MAX_ACCOUNTS` / `GLYPH_MAX_ACCOUNTS`, `0` = no limit; sign-ups past the cap get `403 account_limit_reached`). `glyph cloudflare` and `glyph config` now also support `MIN_APP_VERSION`, `ACCOUNT_MAX_MB`, `MAX_ACCOUNTS`, `rdlp_path` and `web_dir`.

### Changed

- **User pictures stored as WebP**: playlist covers and profile pictures saved on the server are stored as WebP (`to_webp`), keeping plain lossy WebP uploads as sent and converting other formats to WebP.
- **Remote MCP plugin tools**: updated the server's protocol snapshot so AI assistants connected through the server relay can also use the new plugin management tools (`list_plugins`, `browse_plugins`, `install_plugin`, `uninstall_plugin`, `enable_plugin`).
- **Share links open the web player**: a `/p/<id>` link opened by a person in a browser now goes on to the web player (`/web/p/<id>`) with the list ready to play. Link previews (bots) still get the page with its card, and a server without the web player keeps showing the page. The page no longer tries to open the app by itself; "Open in Glyph" stays as a button.
- **Album names are remembered for everyone**: when an app asks for a song's album (`/v1/cover`), the server keeps the answer (60 days; "nothing found" 6 hours) and gives it to every app that asks for the same song, without asking Deezer or Spotify again. Album names show up faster, and the server makes far fewer lookups.

## 0.11.5 - 2026-11-19

### Changed

- **Whole artist pages (`GET /v1/artist`)**: the answer now also holds the artist's popular songs (`top`, Deezer top 25), the discography (`releases`: id, title, cover, release day, type, newest first) and related artists (`similar`, which was always empty before). It stays in the cache 14 days (key `artist:v2:...`), so one lookup serves every app: the apps no longer search and ask Deezer and Last.fm themselves for each artist page. Deezer's three extra calls run beside the Wikipedia lookup. Older apps ignore the new fields.

## 0.11.4 - 2026-11-16

### Fixed

- **Playback Poll & Room Routing**: skips contacting the Durable Object on `/v1/devices/playback/poll` when the account only has a single online device (`playback.rs`), and routes `playback:` scopes explicitly to `https://playback-room/*` (`jam_room.rs`).
- **Cover & Album Lookup (`POST /v1/cover`)**: extended cover lookup (`find_cover_meta`) to return both `{ url, album }` metadata so clients can backfill missing album names alongside cover art.

### Changed

- **Worker Storage Split (`GLYPH_CACHE` & `GLYPH_USERS`)**: separated cached covers/audio (`glyph-cache` via `GLYPH_CACHE`) from user uploads (`glyph-users` via `GLYPH_USERS`, retaining `GLYPH_COVERS` fallback) and renamed the Worker config to `server` with `preview_urls = true` (`wrangler.toml`, `docs/SELF_HOSTING.md`).
- **Web player (`/web`)**: embeds the `0.12.4` web player (`glyph-web/`) with Web Connect remote device playback, Home quick-pick cards (`ListCard`), album metadata backfill, and reconnect fixes, plus `glyph-protocol` `0.12.4`.

## 0.11.3 - 2026-11-16

### Fixed

- **Artwork & Deduplication**: prefer non-YouTube cover artwork over YouTube thumbnails when merging search/resolve tracks (`prefer_cover`) and when looking up track covers (keeping YouTube only as a last-resort fallback).
- **Sync Rate Limiting**: gave authenticated `/v1/sync/*` endpoints a dedicated quota without triggering temporary 15-minute global lockout strikes (`admit_rules_checked`), keeping normal authenticated API routes unaffected while rejecting forged tokens with standard limits.

### Changed

- **Web player (`/web`)**: embeds the `0.12.3` web player (`glyph-web/`) with PWA manifest/icons, improved background playback recovery, `429`/sync retry improvements, solid `NowPlayingSheet` background, and startup/canvas guards.
- Updated embedded `glyph-protocol` (`0.12.3`) and repository changelogs.

## 0.11.2 - 2026-11-16

### Changed

- **Web player (`/web`)**: embeds the `0.12.2` web player (`glyph-web/`) with `/v1/cover` lookup for Last.fm/synced tracks, clean `401` token refresh & stale-session recovery on `/v1/account` and `/v1/devices`, progressive playlist/queue loading & offscreen cover unloading, hidden mobile scrollbars, solid mobile bottom bar, and focus/tap box removal.
- Updated embedded protocol (`glyph-protocol` `0.12.2`) and repository changelogs.

## 0.11.1 - 2026-11-16

### Fixed

- **Accounts & Profiles (`/v1/profiles/{handle}/images/{sha256}`)**: allows unauthenticated `<img src>` fetches of stored profile/playlist artwork while keeping private profile JSON and playlists protected behind authentication (`401`).
- **Web player (`/web`)**: embeds the `0.12.1` web player bundle (`glyph-web/`) with YouTube embed compositing fix, Document PiP mini player, queue preloading, batched sync pushes, `/web#mcp-connect=` pairing, and updated landing page screenshots (`?v=0.12.1`).
- **Worker CORS**: allows `PATCH` and `DELETE` preflight methods for MCP session management endpoints.

### Changed

- **Artist metadata & MCP**: adds cached 14-day `GET /v1/artist` endpoint and MCP settings/session protocol updates (`glyph-protocol` 0.12.1).

## 0.11.0 - 2026-11-15

### Added

- **Web player (`/web`)**: serves the Svelte web player (`glyph-web/` static assets on the Cloudflare Worker and optional `--web-dir` / `GLYPH_WEB_DIR` on the native server) with single-page route fallback, a CSP tailored to direct provider playback and the official YouTube embed, and a login link/redirect from the home page.
- **Public charts & accounts**: adds Deezer public chart lookups and `/accounts` password-link and delete endpoints (`LinkPasswordReq`, `LinkDeleteReq`), plus updated profile section ordering (`playlists`, `recent`) and expanded MCP relay schemas (`glyph-protocol` 0.11.0).

### Changed

- Updated landing-page screenshots, plugin/share page SVG icons, and embedded changelogs (including Glyph 0.12.0).
- Dependencies: `lru` 0.19.0 and `toml` 1.2.0+spec-1.1.0; CI and release caching workflows updated (`release-cache.yml`).

## 0.10.0 - 2026-11-14

### Security

- `zip` 9.5.1 for the self-updater (critical advisory GHSA-m665-v7pm-7grj in 9.0.4) and `lru` 0.16.4. The Worker's test tooling uses patched `undici` and `sharp`; neither ships in the Worker.
- CI runs with a read-only token, and the Worker tests check URLs exactly instead of by substring.

### Added

- **Audio behind short links**: `/p/<id>/audio/<n>` (also with a file name or extension, like `/audio/3.m4a`) serves song `n` of a shared link as a plain audio file, named "Artist - Title", so browsers play it and `yt-dlp <link>`, `curl -OJ` and other players can download it. The link page lists the songs as hidden `<audio>` tags for such tools. Listeners need no account of their own: the account that shared the link vouches for them, so its bans and YouTube quota apply. Servers that hand out provider links instead of streaming redirect to the listen page.

### Changed

- Site pages (`/`, `/download`, `/changelog`, `/plugins`) asked for on another host than the share origin (such as `api.glyph.my`) move there, and plugin pages name their canonical address, so search engines index each page once.
- The Worker now answers every path on `glyph.my` (real 404s instead of Cloudflare's 522) and moves `www.glyph.my` to `glyph.my`. `robots.txt` leaves out `/cdn-cgi/`.
- Dependencies: `axum` 0.8, `clap_mangen` 0.3, `dirs` 7, current `tokio`. Release builds pin `worker-build` 0.8.7, which matches the `worker` crate.

## 0.9.0 - 2026-10-25

### Added

- **MCP server for the docs**: `https://docs.glyph.my/mcp` (and `/docs/mcp` on every server) lets AI agents search and read the documentation without signing in. Tools: `search_docs` (best-matching sections with snippet, address and path), `read_doc` (a page or one section as Markdown) and `list_docs` (every page with its description). It reads the same GitHub cache as the docs site, so a docs push shows up within about a minute. `llms.txt` names the endpoint.

## 0.8.0 - 2026-10-23

### Security

- Release files are verified and signed together before publication. Concurrent builds cannot overwrite archives or checksums of a published release.

### Added

- **Explicit rating for YouTube results**: before a search ends, YouTube results no rating source knows are looked up at Deezer and sent again with the Deezer id and its explicit flag. Answers are cached (found: 90 days, not found: 7 days), at most 25 lookups and 6 seconds per search. `/v1/health` lists `ratings`, so the apps stop asking Deezer themselves.

- **Pairing that hands over the library's key**: `/v1/account/login/start` takes an optional `pake` message from the new device, and `/v1/account/login/approve` returns it to the approving device, so the apps can pass the end-to-end encryption key between each other. Pairing codes may have four more characters that only the apps know; the server reads the first eight. `/v1/health` lists `pair_keys`.
- **End-to-end encrypted sync**: the apps send `sealed`, `sealed_playlist` and `keyring` items the server stores without reading. Encrypted playlists get the same revision check as plain ones, so edits from two devices are merged instead of one being lost; `/v1/health` lists `e2e_sync`. No migration is needed.
- **YouTube only for accounts**: `glyph remote limits --youtube-require-account true` (or the Worker variable `YOUTUBE_REQUIRE_ACCOUNT`) keeps YouTube audio and downloads for signed-in accounts, which carry quotas and bans; guests keep every other source.
- `/v1/health` lists `capabilities` by name (`jam`, `mcp_relay`, `youtube_audio`, `youtube_account_required`, ...), so apps test for a feature instead of a version.
- AI assistants connected through the server see only the tools the user allows in the app (Settings â€º AI assistants); the app refuses the rest.

### Changed

- **Signed companion requests**: the Worker signs each companion request (HMAC with a timestamp) instead of sending `YTDLP_SERVICE_TOKEN`; the companion refuses changed, old and repeated requests. Status and updates need a second secret, `COMPANION_ADMIN_TOKEN`, on the Worker and the companion. Optional `COMPANION_ACCESS_CLIENT_ID`/`_SECRET` let the Worker pass Cloudflare Access in front of the companion. Update the companion before the Worker.
- **Signed releases**: `glyph update`, r-dlp updates and the npm installer install a release only when `SHA256SUMS.txt.minisig` is a valid signature by the Glyph release key for that repository and version.
- **YouTube hints**: the server looks the song up in its own catalog (Deezer) and checks the reported video against it, not against the client's title or length. The artist must own the channel and both lengths must be known; an artist's "- Topic" upload replaces an earlier confirmed one. Hints confirmed under the old rules are ignored.

### Fixed

- **Shared resolver cache**: a client could name any provider id for a song (directly, through a shared playlist or a jam), and the server cached that match for every other user for 30 days, together with the client's cover, link and ids. Matches on client-named ids now reach only that client, cached answers keep only what the server's own search found, and older cache entries are no longer read.
- `/v1/cover` and the cover of `/p/<id>` links answer only covers from known image hosts.
- Requests with malformed provider ids, ISRCs, links or overlong texts are cleaned before any lookup.

## 0.7.0 - 2026-10-23

A plugin page on glyph.my, bans for server operators and a CLI that scripts and AI agents can drive.

### Added

- **Plugin page**: glyph.my/plugins lists every Glyph plugin, listed ones from glyphmusic/plugins and community ones with the GitHub topic glyph-plugin. Your browser loads the list straight from GitHub. Search it (forgiving, so typos still match), order it by most stars, recently updated or name, and see each plugin's GitHub stars. Each plugin has its own page (/plugins/<id>) with its colours and details, the background glows in the theme's colours, and **Install in Glyph** opens the app on that plugin, ready to install. The page says clearly that plugins are made by other people and installed at your own risk. Extensions show what they may do (their code, permissions and the web hosts they contact, settings and menus they add); plugins with code offer **Install in Glyph** only once they are listed.
- **Bans**: `glyph remote ban account|device|ip|hardware|install`, `glyph remote ban list` and `glyph remote unban`. Banning an account also bans the last address and the hardware of its devices; `--days` lifts a ban on its own, `--reason` keeps a note. Banned clients get 403 on every request. Devices keep only a salted hash of their last address (migration `0016_device_ban_marks.sql`), never the address.
- `glyph remote accounts revoke <handle> [device]` signs out one device or all of them; `accounts show` lists device ids and hardware hashes.
- `glyph remote limits --youtube-per-day <n>`: YouTube songs per account (guests: per address) and day.
- `glyph remote stats` (accounts, active users over 1/7/30 days, bans, cache) and `glyph status` (CLI, selected server and its state at a glance).
- `glyph remote list` and `glyph remote use <url>` switch between servers you are logged in to.
- `--json` on `glyph status`, `glyph remote ...`, `glyph config ... --server` and `glyph companion` for scripts and AI agents (errors too, with any command), `--dry-run` to see a change first, `--yes` to skip the question changes ask on a terminal.
- `glyph completions bash|zsh|fish|powershell|elvish` and `glyph man`.

### Changed

- `glyph help` and every `glyph <command> --help` end with a link to the CLI reference (https://docs.glyph.my/self-hosting/cli) and its Markdown version for AI agents. The reference now lists every command and flag and has a table of common tasks.
- **CLI, easier to follow**: `glyph companion off --server <url>` switches whether a server uses its companion; plain `glyph companion off` still switches the companion machine itself (`glyph remote companion` keeps working). `glyph config ... --server <url>` changes a running server's live settings and `--worker-config wrangler.json` a Cloudflare project, next to `server.toml`. The help groups the commands by where they act, lists the npm-only Cloudflare commands as `[npm package]` and hides `self-update`, `check-update` and `hash-password` (they still work).
- `glyph access` applies within a few seconds on a running server; no restart.
- Errors name the next step (`help: ...`) and exit with a code per kind of problem: 3 not logged in, 4 unreachable, 5 denied, 6 not found, 7 cancelled.

### Fixed

- **Far fewer D1 reads**: every sync push cleaned up old deleted items by reading all of an account's synced items, which used up the D1 free tier's daily reads. An index (migration `0015_sync_tombstone_index.sql`) makes the cleanup read only the items it removes.

## 0.6.1 - 2026-10-22

### Changed

- Device states (what plays where) live in each account's Durable Object instead of D1. Changes reach the other devices over their live connection at once, and reports no longer write to the database.
- Abuse limits count ordinary requests in the Cache API; D1 only stores bans, strikes and exact limits such as sign-ins and budgets. A Cloudflare deployment now writes a small fraction of what it did to D1.
- glyph.my/changelog lists Glyph 0.6.1.

### Fixed

- When D1 stopped accepting writes (for example the free plan's daily limit), the Worker answered every request, site and docs included, with 429. It now falls back to the Cache API limiter.

## 0.6.0 - 2026-10-21

### Changed

- The download page explains that a new Android APK installs over the old one; uninstalling first is no longer needed.
- glyph.my/changelog lists Glyph 0.6.0.

## 0.5.0 - 2026-10-21

Live jams, device control and the Android app.

### Added

- **Your devices**: apps signed in to the same account can see each other and send playback commands. Commands only reach devices of the same account and expire on their own; offline or busy devices turn them down.
- **Live jams**: `GET /v1/jam/{code}/live` (WebSocket) pushes changes to everyone in a jam the moment they happen, through one Durable Object per jam (`JAM_ROOM`, created on deploy). It stores nothing and stays within the Cloudflare free plan (at most 70,000 pushes and connections per day); past that, the apps fall back to asking every few seconds.
- Jam invite links at glyph.my/jam/... for the QR code in the app.

### Changed

- Jams use much less Worker CPU: waiting for changes reads a small revision key instead of the whole jam, and `POST /v1/jam/{code}/now` sends only the host's position for seeks and regular updates.
- The download page and changelog include the Android app.

## 0.4.1 - 2026-10-20

### Changed

- The sign-in page for AI assistants now matches the look of the desktop app.

## 0.4.0 - 2026-10-20

Documentation, a public changelog and easier configuration.

### Added

- **Documentation** at docs.glyph.my, with search (Ctrl+K or /) and versions of every page for AI tools. Changes to the docs go live within a minute.
- **This changelog**: every release of the app, server, companion and r-dlp in one place.
- **AI assistants** can reach your desktop app through your server, with a secure sign-in that you confirm in the app. Owners switch it with `glyph remote mcp on|off`.
- `glyph config` reads and changes `server.toml` with checks and defaults; API keys are never printed.
- `glyph cloudflare` changes a Cloudflare deployment's settings, secrets and custom domain.
- A questions section on the landing page.

### Changed

- "Transfer music" in the app can read SoundCloud links through the server, so the app needs no SoundCloud key.
- YouTube search is faster: the server asks YouTube directly first and accepts a hint from the app to skip the search entirely.

## 0.3.0 - 2026-10-19

Glyph on npm, and self-hosting made simple.

### Added

- Install the `glyph` command line tool with npm (`glyph-server` package).
- `glyph` can check and update every part of Glyph: CLI, server, companion and r-dlp.
- A guided setup for hosting your own Glyph on your own Cloudflare account.
- An option to allow only signed-in accounts on your server.
- Safe updates for the Docker companion, checked before they go live.

### Changed

- Faster audio streaming with less waiting on the first bytes.
- Building from source no longer needs other repositories.

## 0.2.6 - 2026-10-19

### Fixed

- Lyrics broke when the lyrics service rate-limited the server. They now come from your companion first.
- Missing lyrics or radio suggestions return an empty answer instead of an error, and failed lookups are retried later.

## 0.2.5 - 2026-10-19

### Added

- Support for the faster r-dlp YouTube resolver, with yt-dlp as fallback.
- The "Only YouTube" option from the app is respected: no other sources, no previews.

### Changed

- YouTube downloads take the same route as playback, including quality choice and recovery from expired links.

## 0.2.4 - 2026-10-19

### Fixed

- Songs stuck on a 30-second preview: the server tries full sources again before falling back to a cached preview.
- Wrong artists for some YouTube videos, and searches that gave up after a temporary error.

### Changed

- Less work per request on the Worker, so it stays fast and well within its limits.

## 0.2.3 - 2026-10-18

### Changed

- The companion now does the heavy searching, so the Worker only handles one small answer per song.

### Fixed

- Requests that hung and hit Cloudflare's CPU limits.
- Audius songs failing to play or download.

## 0.2.2 - 2026-10-18

Faster YouTube and smoother seeking.

### Added

- **Share links**: short Glyph links for songs, artists and playlists, with rich previews.
- Matching by ISRC on YouTube, so the right song is found more often (for example Blender's "LUVME" no longer falls back to a preview).

### Changed

- Several YouTube lookups run in parallel, and duplicate lookups are shared.
- High-quality YouTube audio starts streaming right away instead of after a full download.
- Seeking only fetches the part of the song you need.
- Downloaded songs can be checked for updates without delaying playback.
- Releases come with a single checksum file.

### Fixed

- A crash with some long, non-English cache keys.
- Wrong or mismatched videos picked for a song.
- One network error no longer turns off YouTube for ten minutes.

## 0.2.0 - 2026-10-18

### Added

- Builds for five platforms, with checksums.
- Protection against abuse and limits on heavy work per account.
- Several audio qualities per song, and a persistent audio cache.

### Changed

- The download page offers the Windows installer when there is one.

### Fixed

- The updater looked in the wrong repository.
- Missing images, favicon and download page on the website.

## 0.1.0

### Added

- The first server: search across providers, streaming audio, optional accounts and sync, running on Cloudflare with a companion on your own machine.
