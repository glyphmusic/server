# Glyph ID

One account for every Glyph service. A Glyph ID is the existing account
(`@handle`, passkeys, per-device sessions, library sync) with a public identity
layer around it:

- `https://id.glyph.my`: the Glyph ID account hub: profile, devices, connected apps,
  storage and sync (`https://glyph.my/id` redirects here; self-hosted servers serve `/id` directly).
- `https://music.glyph.my` and `https://browser.glyph.my`: dedicated product sites with
  product-specific `/download` pages.
- `https://api.glyph.my/v1/services`: the first-party service catalog.
- OAuth 2.1 with PKCE: "Sign in with Glyph" for apps that are not Glyph itself.
- `GET /v1/account/services`: the apps and assistants connected to an account.

Nothing about the existing account model changes: there is no e-mail address, no
password on the server, no hardware identifier and no new required field. The
same per-device access/refresh tokens continue to work.

## The page

`crates/glyph-server-core/src/site/id.html` is served at `/` on `id.glyph.my`
(any `id.*` host) and at `/id` on self-hosted servers (with `glyph.my/id`
redirecting to `https://id.glyph.my/`). It carries `noindex` and talks to
same-origin `/v1/*` endpoints.

Signing in:

1. The page calls `POST /v1/account/login/start`, shows the eight-character
   pairing code and polls `POST /v1/account/login/poll`.
2. Users can either approve the code on an already signed-in Glyph Music or
   Glyph Browser device, or click **Password or passkey** to open
   `/account/login/<id>` on the same origin (`id.glyph.my` is included in
   `ACCOUNT_EXTRA_ORIGINS`, with `ACCOUNT_RP_ID = "glyph.my"`).
3. The poll returns a normal `Session` (access token, refresh token, device id),
   which the page stores in `localStorage` (`glyph.web.account`) and reloads.

The page shows:

| Section | Data |
| --- | --- |
| Profile | `@handle`, inline rename (`PATCH /v1/account`) with availability check, member since, avatar, public profile link |
| Storage | `GET /v1/account/storage`: `used_bytes` of `limit_bytes` |
| Sync | On while signed in; every device uses the existing end-to-end encrypted sync |
| Devices | `GET /v1/devices`, inline rename (`PATCH /v1/devices/<id>`), approve a new device pairing code (`POST /v1/account/login/approve`), remove another device or sign out all |
| Connected apps & MCP | `GET /v1/account/services`, scope chips, inline rename (`PATCH /v1/mcp/sessions/<id>`), revoke, MCP relay toggle (`GET/PUT /v1/mcp/access`), manual MCP token creation (`POST /v1/mcp/token`), and OAuth approval card (`#oauth=<id>`) |
| Glyph products & services | `GET /v1/services`, grouped into standalone products (Glyph Music, Glyph Browser, Glyph Web, Glyph ID) and ecosystem services |
| Security | same-origin passkeys & password management (`POST /v1/account/passkey/link`), new recovery code (`POST /v1/account/recovery_code`), sign out this browser, and account deletion (`DELETE /v1/account`) |

All page actions use the normal bearer token. There is no new cookie and no
CSRF token: the API is not ambient-cookie authenticated.

## Account deletion

The signed-in user confirms their handle when deleting their own account.
For `@alice`, `DELETE /v1/account` takes `{"confirm_handle":"alice"}`
and returns HTTP 200 with `{}` on success. A server owner can also
[delete an account through the admin API](SELF_HOSTING.md#delete-an-account).
Dashboard access alone does not grant that permission.

Both paths remove synced data, uploads, shares, linked sessions and follow
connections in both directions. The handle remains reserved for 30 days.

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
GET /.well-known/openid-configuration
GET /.well-known/oauth-protected-resource
```

Note: `docs.glyph.my` and `errors.glyph.my` run public, no-auth MCP servers and do not advertise account OAuth metadata.

The flow is authorization code with S256 PKCE and public clients:

```text
POST /oauth/register            dynamic client registration (name, redirect_uris, scope)
GET  /oauth/authorize           consent page (links to id.glyph.my/#oauth=<id>, Glyph Web, or @handle device approval)
POST /oauth/authorize/start     the page sends the @handle
GET  /oauth/authorize/poll      waits for the approval in Glyph, returns the redirect
POST /oauth/token               authorization_code or refresh_token
GET  /oauth/userinfo            Bearer access token, identity scope
POST /oauth/revoke              RFC 7009; revokes the whole grant
```

Registration is limited to HTTPS, loopback HTTP and app-scheme redirect URIs.
The consent page lists the requested scopes and links directly to `Approve in Glyph ID`
(`https://id.glyph.my/#oauth=<id>` on official hosts, `/id#oauth=<id>` on self-hosted)
plus a backwards-compatible Glyph Web link and `@handle` device approval. Tokens are
opaque, stored only as SHA-256 hashes, and are revoked with the session:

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

The first-party catalog is code, not a database table, so a product or service
ships with the server and appears on `/id` and inside Glyph Browser as soon as
it is added. Each entry includes `kind` (`"product"` or `"service"`) and
`tagline`:

| id | Kind | Name | Home |
| --- | --- | --- | --- |
| `music` | product | Glyph Music | `/download?app=music` |
| `browser` | product | Glyph Browser | `/download?app=browser` |
| `web` | product | Glyph Web | `/web/` |
| `id` | product | Glyph ID | `/id` |
| `plugins` | service | Plugins | `/plugins` |
| `jam` | service | Jam | `/web/` |
| `docs` | service | Docs | `https://docs.glyph.my` |
| `share` | service | Share links | `/` |
| `ai` | service | AI assistants | `https://docs.glyph.my/integrations/mcp` |

Third-party apps do not need an entry in this list. They register through
`/oauth/register`, appear under **Connected apps** with their own name and
redirect site, and can be revoked per grant. A first-party service that should
appear with a fixed name can be added as a built-in client later; dynamic
clients cannot claim a service id.

## Sync and storage

Glyph ID does not add a second sync system. An account already owns:

- library, playlists, follows, albums, searches, downloads metadata, settings,
  taste data, plugin state and Glyph Browser bookmarks (`browser_bookmark`) in
  `sync_items`, end-to-end encrypted where the apps seal it;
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
