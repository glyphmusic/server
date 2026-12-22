# Glyph CLI

```sh
npm install --global glyph-server
glyph version
glyph commands accounts
glyph doctor --offline
```

Node.js 22+ is required. Installation downloads the exact matching native release,
checks its SHA-256 and version, and supports Windows x64, macOS x64/arm64 and glibc
Linux x64/arm64. Rust is not required. `glyph-server` remains a compatibility alias.

Use `glyph help` for the main commands, `glyph help all` for every command and
`glyph help accounts list` for one command in detail. The [CLI reference](https://docs.glyph.my/self-hosting/cli)
is also available [as Markdown](https://docs.glyph.my/self-hosting/cli.md).

## Your own server

```sh
glyph setup cloudflare
glyph deploy --config glyph-cloudflare/wrangler.json
```

The guided setup uses **your** Cloudflare account, creates a D1 database, applies
the included migrations and deploys the prebuilt Worker. R2 media/image storage
is optional and off unless selected; enable R2 in your own account first. It
never copies Glyph's production domains, database IDs or secrets. The password
is hashed locally; Wrangler stores the hash as a secret. Sign in to your own
Cloudflare account when prompted. No Rust, Git checkout or separate desktop
repository is required.

The setup uses the documented [D1 creation/migration commands](https://developers.cloudflare.com/d1/wrangler-commands/)
and optional [R2 bucket commands](https://developers.cloudflare.com/workers/wrangler/commands/r2/).
For YouTube, deploy your own [companion](https://github.com/glyphmusic/companion)
and use `glyph cloudflare set YTDLP_SERVICE_URL https://companion.example.com`
and `glyph cloudflare secret YTDLP_SERVICE_TOKEN`. Run `glyph deploy` to apply
the URL. Without a companion the key-free sources still work.

To host a native server instead: `glyph setup`, then `glyph serve` or
`glyph service install`. Install yt-dlp and FFmpeg for YouTube/encoded audio;
native r-dlp can be selected through `GLYPH_RDLP_PATH`. Cloudflare accounts/sync
use D1; the native server currently has no account storage backend.

## Manage and inspect

```sh
glyph login https://your-server.example
glyph servers
glyph status --quick
glyph stats
glyph version all
glyph check companion
```

`glyph status --quick` skips usage statistics. Run `glyph status` for the full
overview. Pass `--server <url>` to select another server for one command or
use `glyph use <url>` to change the default. `glyph logout` forgets
the selected login. On a native server, `glyph logs -n 50 -f` follows logs.

Use `glyph check companion --local` to inspect this machine's tools.
Companion checks include the running Glyph version, enabled/ready state and the
installed r-dlp, yt-dlp and FFmpeg versions. Installed tool versions are distinct
from an image tag or an already-loaded persistent worker.

## Accounts

On a Worker with accounts enabled, search by part of a handle or inspect one
account. The longer `glyph remote accounts` form still works.

```sh
glyph accounts list -q ali --all --json
glyph accounts show alice
glyph accounts delete alice --server https://your-server.example --dry-run
```

The last command only previews deletion. Review the server, account ID, device
count, storage and follows. Only the server owner can [permanently delete an
account](https://docs.glyph.my/self-hosting/accounts#delete-an-account).
Scripts and JSON mode require `--yes` for deletion.

## Scripts and AI agents

```sh
glyph commands device limit --json
glyph doctor --offline --json
glyph config set rate_limit_per_min 120 --dry-run --json
glyph config get rate_limit_per_min --json
```

`commands --json` returns the installed command tree as a list with usage,
arguments and options. Check the [exit code](https://docs.glyph.my/self-hosting/cli#exit-codes)
alongside stdout. Most live changes skip prompts with `--json`. Use
`--dry-run` to preview them. Log streaming emits one JSON object per line.

To keep credentials out of shell history, use `glyph login <url> --password-stdin`
or pipe one line to `glyph config set keys.lastfm_api_key --stdin`.

## Change options

```sh
glyph config list                          # own server: every server.toml option
glyph config set rate_limit_per_min 120
glyph config set lastfm_api_key            # asked without echo
glyph cloudflare list                      # Cloudflare: values in wrangler.json
glyph cloudflare set REQUIRE_ACCOUNT true  # then: glyph deploy
glyph cloudflare secret LASTFM_API_KEY     # applies at once
glyph cloudflare domain glyph.example.com
```

`glyph config` uses the local file by default, even after login. Restart the
native server to pick up file changes. Use `--server <url>` to edit live limits
or `--worker-config <path-to-wrangler.json>` for a generated Worker project.
`glyph cloudflare secret` stores a secret directly in Cloudflare.

## Updates

```sh
glyph update                       # npm CLI update
glyph update cli --check
glyph update server --check
glyph update server                # authenticated native-server update
glyph update companion --check
glyph update companion
glyph update r-dlp --check
glyph update r-dlp
glyph update server --worker-config glyph-cloudflare/wrangler.json
glyph check companion --compose-dir /path/to/companion-project
glyph update companion --compose-dir /path/to/companion-project
```

The Worker update applies your configured migrations and deploys the bundled
Worker using your Cloudflare login. A remote native update replaces its verified
binary and reports when a restart is required; verify the running version after
restarting. Docker images should be updated/recreated through their deployment
instead of modifying binaries inside an immutable container. The CLI does not
claim a running process was updated merely because a file was replaced.

r-dlp updates use its own release/checksum manifest and reload the extractor pool
after installation. An old companion without management endpoints must first be
updated through its deployment. npm-managed native processes are upgraded with
`glyph update cli` and restarted through the updated CLI, preserving the old
versioned executable while it is running.

Source, licenses and releases: https://github.com/glyphmusic/server
