# Glyph ID

One account for every Glyph service. A Glyph ID is the existing account
(`@handle`, passkeys, per-device sessions, library sync) with a public identity
layer around it:

- `https://glyph.my/id` — the account page: profile, devices, connected apps,
  storage and sync.
- `https://api.glyph.my/v1/services` — the first-party service catalog.
- OAuth 2.1 with PKCE — "Sign in with Glyph" for apps that are not Glyph itself.
- `GET /v1/account/services` — the apps and assistants connected to an account.

Nothing about the existing account model changes: there is no e-mail address, no
password on the server, no hardware identifier and no new required field. The
same per-device access/refresh tokens continue to work.

## The page

`GET /id` is a server-rendered page in `crates/glyph-server-core/src/site/id.html`.
It is served on the share origin (`SHARE_ORIGIN`, normally `glyph.my`) and has
`noindex`. The API host redirects it there, so the browser's `localStorage`
session is the same one the web player uses (`glyph.web.account`).

Signing in:

1. The page calls `POST /v1/account/login/start`, shows the eight-character
   pairing code and polls `POST /v1/account/login/poll`.
2. On a device that is already signed in, the reader opens
   **Settings › Account** and enters the code under **Add a device**.
3. The approving device attaches the account to the login; the poll returns a
   normal `Session` (access token, refresh token, device id).
4. The page stores it in the web player's `localStorage` key and reloads. The
   browser now appears as a device and can be signed out like any other.

The same page links to `/web/#settings/account` for password or passkey sign-in;
that also writes `glyph.web.account`, so returning to `/id` picks it up.

The page shows:

| Section | Data |
| --- | --- |
| Profile | `@handle`, member since, avatar, public profile link (`/web/profile/<handle>`) |
| Storage | `GET /v1/account/storage`: `used_bytes` of `limit_bytes` |
| Sync | On while signed in; every device uses the existing end-to-end encrypted sync |
| Devices | `GET /v1/devices`, remove another device or sign out all |
| Connected apps | `GET /v1/account/services`, scope chips, revoke |
| Glyph services | `GET /v1/services`, links to every first-party surface |
| Security | links to password, passkeys and recovery; sign out this browser |

All page actions use the normal bearer token. There is no new cookie and no
CSRF token: the API is not ambient-cookie authenticated.

## Scopes

`crates/glyph-server-core/src/accounts/services.rs` defines the scopes. A scope
is only advertised once the server enforces it:

| Scope | Title | Enforced by |
| --- | --- | --- |
| `identity` | Your Glyph ID | `GET /oauth/userinfo` |
| `mcp` | AI assistants | `POST /mcp` (existing relay permissions still apply) |

`glyph` is accepted as the old name of `mcp`, so assistants registered before
Glyph ID keep working. Clients that register without a scope also keep `mcp`.

Future scopes (library, sync, playback) must be added to the catalog and checked
at the routes they unlock before they are advertised.

## OAuth ("Sign in with Glyph")

The issuer lives at the API origin and is independent of the AI relay being
enabled. Discovery:

```text
GET /.well-known/oauth-authorization-server
GET /.well-known/oauth-protected-resource
```

The flow is authorization code with S256 PKCE and public clients:

```text
POST /oauth/register            dynamic client registration (name, redirect_uris, scope)
GET  /oauth/authorize           consent page
POST /oauth/authorize/start     the page sends the @handle
GET  /oauth/authorize/poll      waits for the approval in Glyph, returns the redirect
POST /oauth/token               authorization_code or refresh_token
GET  /oauth/userinfo            Bearer access token, identity scope
POST /oauth/revoke              RFC 7009; revokes the whole grant
```

Registration is limited to HTTPS, loopback HTTP and app-scheme redirect URIs.
The consent page lists the requested scopes. The request is approved in Glyph
(desktop, mobile or web) by matching the shown code, exactly like the existing
AI assistant sign-in. Tokens are opaque, stored only as SHA-256 hashes, and are
revoked with the session:

| Token | Lifetime |
| --- | --- |
| Access | 30 days |
| Refresh | 365 days, rotated on every use |
| Pending code | 5 minutes |
| Authorization request | 10 minutes |

`GET /oauth/userinfo` answers:

```json
{
  "sub": "<pairwise SHA-256 of client and account>",
  "preferred_username": "handle",
  "name": "@handle",
  "picture": "https://glyph.my/v1/profiles/handle/images/<sha>",
  "created_at": 1755000000000,
  "scope": "identity"
}
```

`sub` is different for every client, so two apps cannot correlate the same
person. It stays stable when the handle changes.

A client that wants library access later asks for a new scope; it must be added
and enforced server-side first. Do not grant a scope that no route checks.

## Services

The first-party catalog is code, not a database table, so a service ships with
the server and appears on `/id` as soon as it is added:

| id | Service | Home |
| --- | --- | --- |
| `web` | Glyph Web | `/web/` |
| `apps` | Glyph Apps | `/download` |
| `plugins` | Plugins | `/plugins` |
| `jam` | Jam | `/web/` |
| `docs` | Docs | `https://docs.glyph.my` |
| `share` | Share links | `/` |
| `ai` | AI assistants | docs |

Third-party apps do not need an entry in this list. They register through
`/oauth/register`, appear under **Connected apps** with their own name and
redirect site, and can be revoked per grant. A first-party service that should
appear with a fixed name can be added as a built-in client later; dynamic
clients cannot claim a service id.

## Sync and storage

Glyph ID does not add a second sync system. An account already owns:

- library, playlists, follows, albums, searches, downloads metadata, settings,
  taste data and plugin state in `sync_items`, end-to-end encrypted where the
  apps seal it;
- covers, backgrounds, profile images and plugin blobs under
  `users/<account>/` in R2;
- a per-account storage cap (`ACCOUNT_MAX_MB`, default 50 MB).

The ID page reads `GET /v1/account/storage` and shows the total. There is no
per-category breakdown because the server accounts for bytes per account, not
per sync kind. Signing out a device stops its access; deleting the account
removes all rows and the R2 folder.

Syncing is opt-in by signing in. There is no background upload for guests, and
no setting on the page silently enables it.

## Operator notes

- Accounts (and therefore `/id`) need the Cloudflare Worker with D1. Native
  servers report `accounts: false` and the page cannot sign in.
- Apply migrations before deploying; this feature adds no migration.
- The OAuth issuer and the approval poll stay reachable when the owner turns
  the AI relay off (`mcp_relay = false`). `/mcp`, `/v1/mcp/token` and the
  assistant control routes remain off.
- The page is `noindex` and listed in `robots.txt`; it contains no public data
  before sign-in.
- The approval inbox is the same one AI assistants use. If you disable the
  Integrations screen in the apps, third-party OAuth approvals have no UI; the
  `/id` pairing flow is independent.
- `ACCOUNT_RP_ID` still controls passkeys. Changing it invalidates passkeys, not
  Glyph ID tokens.
