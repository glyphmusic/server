//! Cloudflare Worker host for glyph-server-core.
//!
//! Bindings (see wrangler.toml): KV namespace `GLYPH_KV`, secrets
//! `YOUTUBE_API_KEY`, `JAMENDO_CLIENT_ID`, `SOUNDCLOUD_CLIENT_ID`,
//! `SOUNDCLOUD_CLIENT_SECRET`, `SPOTIFY_CLIENT_ID`, `SPOTIFY_CLIENT_SECRET`,
//! `LASTFM_API_KEY`. Optional: D1 `GLYPH_DB` + var `PUBLIC_ORIGIN` enable
//! accounts and sync, R2 `GLYPH_CACHE` the cover/audio cache, R2
//! `GLYPH_USERS` user uploads, Durable Object `JAM_ROOM` jam pushes.
#![cfg(target_arch = "wasm32")]
mod accounts;
mod abuse;
mod audio_cache;
mod jam_room;
mod storage;
mod history;
mod variants;
mod media;
mod plan;

use async_trait::async_trait;
use futures::StreamExt;
use glyph_server_core::admin::host::{AdminHost, AdminRefreshResult, AdminSession, HostError};
use glyph_server_core::admin::types::{Capabilities, Limits};
use glyph_server_core::bans::BanList;
use glyph_server_core::cache::{MinTtlCache, TieredCache};
use glyph_server_core::companion_auth::{self, Role};
use glyph_server_core::{
    Body, Cache, Config, HttpClient, HttpError, HttpRequest, HttpResponse, Method, NoCommands, Runtime,
    Secrets, Server, Services,
};
use std::sync::Arc;
use std::time::Duration;
use worker::{event, Context, Env, Fetch, Headers, RequestInit, Result};

// ------------------------------------------------------------------ HTTP

struct FetchClient;

#[async_trait(?Send)]
impl HttpClient for FetchClient {
    async fn send(&self, r: HttpRequest) -> std::result::Result<HttpResponse, HttpError> {
        // Error texts are deliberately generic: they must never contain the URL (API keys).
        let fail = |_: worker::Error| HttpError("fetch failed".into());
        let headers = Headers::new();
        for (k, v) in &r.headers {
            headers.set(k, v).map_err(fail)?;
        }
        let mut init = RequestInit::new();
        init.with_method(match r.method {
            Method::Post => worker::Method::Post,
            _ => worker::Method::Get,
        })
        .with_headers(headers);
        if let Some(body) = &r.body {
            init.with_body(Some(worker::js_sys::Uint8Array::from(body.as_slice()).into()));
        }
        let req = worker::Request::new_with_init(&r.url, &init).map_err(fail)?;
        let mut resp = Fetch::Request(req).send().await.map_err(fail)?;
        let status = resp.status_code();
        // Never buffer a huge answer (a hostile file on an allowed host).
        const MAX_RESPONSE_BYTES: u64 = 32 * 1024 * 1024;
        if resp.headers().get("content-length").ok().flatten().and_then(|v| v.parse::<u64>().ok()).is_some_and(|n| n > MAX_RESPONSE_BYTES) {
            return Err(HttpError("response too large".into()));
        }
        let body = resp.bytes().await.map_err(fail)?;
        if body.len() as u64 > MAX_RESPONSE_BYTES {
            return Err(HttpError("response too large".into()));
        }
        Ok(HttpResponse { status, body })
    }
}

// ------------------------------------------------------------------ runtime

/// `ctx`: the request's context, so slow follow-up work can run after the
/// answer (`waitUntil`); none for cron runs, where it runs right away.
struct WorkerRuntime {
    ctx: Option<Arc<Context>>,
}

#[async_trait(?Send)]
impl Runtime for WorkerRuntime {
    fn now_ms(&self) -> u64 {
        worker::js_sys::Date::now() as u64
    }
    async fn sleep(&self, ms: u64) {
        worker::Delay::from(Duration::from_millis(ms)).await;
    }
    async fn defer(&self, work: glyph_server_core::Deferred) {
        match &self.ctx {
            Some(ctx) => ctx.wait_until(work),
            None => work.await,
        }
    }
}

// ------------------------------------------------------------------ caches

/// Cloudflare Cache API: per data center, free, no write quota.
struct CacheApi {
    rt: Arc<dyn Runtime>,
}

impl CacheApi {
    fn url(key: &str) -> String {
        let enc: String = url_encode(key);
        format!("https://glyph-cache.invalid/{enc}")
    }
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

std::thread_local! {
    static FAST_CACHE: std::cell::RefCell<std::collections::HashMap<String, (u64, Vec<u8>)>> = std::cell::RefCell::new(std::collections::HashMap::new());
}

#[async_trait(?Send)]
impl Cache for CacheApi {
    async fn get(&self, key: &str) -> Option<Vec<u8>> {
        let now = self.rt.now_ms();
        if let Some(v) = FAST_CACHE.with(|c| {
            let mut m = c.borrow_mut();
            match m.get(key) {
                Some((exp, v)) if *exp > now => Some(v.clone()),
                Some(_) => { m.remove(key); None }
                None => None,
            }
        }) {
            return Some(v);
        }
        // Ephemeral circuit-breakers, demand counters, and provider search caches stay
        // in isolate memory to avoid 12+ Cache API HTTP subrequests during /v1/search.
        if key.starts_with("skip:") || key.starts_with("search:") || key.starts_with("demand:") || key.starts_with("picks:q:") {
            return None;
        }
        let cache = worker::Cache::default();
        let mut resp = cache.get(Self::url(key), false).await.ok()??;
        let bytes = resp.bytes().await.ok()?;
        if bytes.len() <= 65_536 {
            FAST_CACHE.with(|c| {
                let mut m = c.borrow_mut();
                if m.len() >= 1024 { m.retain(|_, (exp, _)| *exp > now); }
                if m.len() < 1024 { m.insert(key.to_string(), (now + 300_000, bytes.clone())); }
            });
        }
        Some(bytes)
    }
    async fn put(&self, key: &str, value: Vec<u8>, ttl_s: u64) {
        let now = self.rt.now_ms();
        let in_mem_only = key.starts_with("skip:") || key.starts_with("search:") || key.starts_with("demand:") || key.starts_with("picks:q:");
        if value.len() <= 65_536 {
            let mem_ttl_ms = if in_mem_only { ttl_s * 1000 } else { ttl_s.min(300) * 1000 };
            FAST_CACHE.with(|c| {
                let mut m = c.borrow_mut();
                if m.len() >= 1024 { m.retain(|_, (exp, _)| *exp > now); }
                if m.len() >= 1024 {
                    // Evict the oldest 256 entries instead of wiping the whole cache.
                    let mut by_exp: Vec<(String, u64)> = m.iter().map(|(k, (exp, _))| (k.clone(), *exp)).collect();
                    by_exp.sort_by_key(|(_, exp)| *exp);
                    for (k, _) in by_exp.into_iter().take(256) {
                        m.remove(&k);
                    }
                }
                m.insert(key.to_string(), (now + mem_ttl_ms, value.clone()));
            });
        }
        if in_mem_only {
            return;
        }
        let cache = worker::Cache::default();
        let Ok(resp) = worker::Response::from_bytes(value) else { return };
        let headers = Headers::new();
        let _ = headers.set("cache-control", &format!("public, max-age={ttl_s}"));
        let _ = headers.set("content-type", "application/octet-stream");
        let _ = cache.put(Self::url(key), resp.with_headers(headers)).await;
    }
}

/// Workers KV: global, eventually consistent. Free plan: 1,000 writes/day,
/// so only long-lived entries are written (see `MinTtlCache`).
struct KvCache {
    kv: worker::kv::KvStore,
}

#[async_trait(?Send)]
impl Cache for KvCache {
    async fn get(&self, key: &str) -> Option<Vec<u8>> {
        self.kv.get(key).bytes().await.ok().flatten()
    }
    async fn put(&self, key: &str, value: Vec<u8>, ttl_s: u64) {
        if let Ok(b) = self.kv.put_bytes(key, &value) {
            // KV requires expiration_ttl >= 60.
            let _ = b.expiration_ttl(ttl_s.max(60)).execute().await;
        }
    }
}

// ------------------------------------------------------------------ wiring

fn secret(env: &Env, name: &str) -> Option<String> {
    env.secret(name)
        .map(|s| s.to_string())
        .or_else(|_| env.var(name).map(|v| v.to_string()))
        .ok()
}

fn build_server(env: &Env, saved: Option<Limits>, bans: Arc<BanList>, ctx: Option<Arc<Context>>) -> Server {
    let rt: Arc<dyn Runtime> = Arc::new(WorkerRuntime { ctx });
    let api: Arc<dyn Cache> = Arc::new(CacheApi { rt: rt.clone() });
    let cache: Arc<dyn Cache> = match env.kv("GLYPH_KV") {
        Ok(kv) => {
            let l2: Arc<dyn Cache> = Arc::new(MinTtlCache {
                inner: Arc::new(KvCache { kv }),
                min_ttl_s: 3600,
            });
            Arc::new(TieredCache { l1: api.clone(), l2 })
        }
        Err(_) => api.clone(),
    };
    let secrets = Secrets {
        youtube_api_key: secret(env, "YOUTUBE_API_KEY"),
        jamendo_client_id: secret(env, "JAMENDO_CLIENT_ID"),
        soundcloud_client_id: secret(env, "SOUNDCLOUD_CLIENT_ID"),
        soundcloud_client_secret: secret(env, "SOUNDCLOUD_CLIENT_SECRET"),
        spotify_client_id: secret(env, "SPOTIFY_CLIENT_ID"),
        spotify_client_secret: secret(env, "SPOTIFY_CLIENT_SECRET"),
        lastfm_api_key: secret(env, "LASTFM_API_KEY"),
    };
    let mut config = Config::new(secrets);
    config.proxy_audio = true;
    config.server_bearer_hash = secret(env, "GLYPH_SERVER_BEARER").map(|t| glyph_server_core::access::token_hash(&t));
    config.supporter.bmc_webhook_secret = secret(env, "BMC_WEBHOOK_SECRET");
    config.supporter.github_sponsors_eur_cents_per_usd = secret(env, "GITHUB_SPONSORS_EUR_CENTS_PER_USD")
        .and_then(|v| v.parse().ok());
    config.supporter.github_sponsors_webhook_secret = secret(env, "GITHUB_SPONSORS_WEBHOOK_SECRET");
    config.supporter.resend_api_key = secret(env, "RESEND_API_KEY");
    config.supporter.resend_from = secret(env, "RESEND_FROM");
    config.status_token = secret(env, "STATUS_ADMIN_TOKEN").map(|t| glyph_server_core::config::StatusToken(t.trim().to_string()));
    if let Some(n) = secret(env, "RATE_LIMIT_PER_MIN").and_then(|v| v.parse().ok()) {
        config.rate_limit_per_min = n;
    }
    glyph_server_core::site::set_browser_public(secret(env, "SITE_BROWSER").is_some_and(|v| v == "1"));
    let service_domain = secret(env, "SERVICE_DOMAIN").or_else(|| secret(env, "GLYPH_SERVICE_DOMAIN")).unwrap_or_default();
    glyph_server_core::site::set_service_domain(&service_domain);
    config.service_domain = service_domain;
    if let Some(n) = secret(env, "RATE_LIMIT_SCALE").and_then(|v| v.parse::<u32>().ok()) {
        config.limit_scale = n.clamp(1, 1_000);
    }
    if let Some(n) = secret(env, "YOUTUBE_DAILY_BUDGET_UNITS").and_then(|v| v.parse().ok()) {
        config.youtube_daily_budget_units = n;
    }
    config.require_account = secret(env, "REQUIRE_ACCOUNT").is_some_and(|v| v != "0" && !v.eq_ignore_ascii_case("false"));
    if let Some(n) = secret(env, "ACCOUNT_MAX_MB").and_then(|v| v.parse::<u32>().ok()) {
        config.account_max_mb = n.clamp(1, 10_000);
    }
    if let Some(n) = secret(env, "MAX_ACCOUNTS").and_then(|v| v.parse::<u32>().ok()) {
        config.max_accounts = n.min(1_000_000);
    }
    // After a change that breaks older apps: they are asked to update (426).
    config.min_app_version = secret(env, "MIN_APP_VERSION").map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    // Limits saved with `glyph-server remote limits` win over wrangler.toml.
    if let Some(l) = &saved {
        config.require_account = l.require_account;
        config.rate_limit_per_min = l.rate_limit_per_min;
        config.youtube_daily_budget_units = l.youtube_daily_budget_units;
        config.import_max_pages = l.import_max_pages;
        config.playlist_max_tracks = l.playlist_max_tracks;
        config.companion_enabled = l.companion_enabled;
        config.mcp_relay = l.mcp_relay;
        config.audio_cache_days = l.audio_cache_days;
        config.audio_cache_max_gb = l.audio_cache_max_gb;
        config.d1_max_mb = l.d1_max_mb;
        config.account_max_mb = l.account_max_mb;
        config.max_accounts = l.max_accounts;
        config.youtube_per_day = l.youtube_per_day;
        config.min_app_version = l.min_app_version.clone();
        config.stable_app_version = l.stable_app_version.clone();
        config.latest_app_version = l.latest_app_version.clone();
        config.cloudflare_plan = l.cloudflare_plan;
    }
    // On Cloudflare: the plan check's result (none yet = Free budget).
    config.cloudflare = Some(saved.as_ref().and_then(|l| l.cloudflare.clone()).unwrap_or_default());
    config.bans = bans;
    let commands: Arc<dyn glyph_server_core::CommandRunner> = match (secret(env, "YTDLP_SERVICE_URL"), CompanionCreds::from_env(env, Role::Service)) {
        // `remote companion off`: YouTube search is off, audio answers 503.
        _ if !config.companion_enabled => Arc::new(NoCommands),
        (Some(url), Some(creds)) if url.starts_with("https://") => {
            config.ytdlp_path = Some(glyph_server_core::config::REMOTE_YTDLP.into());
            // Remote extraction includes the network round trip and metadata lookup.
            Arc::new(RemoteCommands { url, creds })
        }
        _ => Arc::new(NoCommands),
    };
    // Admin API is only enabled when this secret holds an Argon2id hash
    // (`glyph-server hash-password`, or `glyph-server cloudflare setup`).
    config.admin_password_hash = secret(env, "ADMIN_PASSWORD_HASH")
        .filter(|h| glyph_server_core::admin::auth::is_valid_hash(h));
    // Short playlist links (`/p/<id>`); the domain must route `/p/*` to this Worker.
    config.share_origin = secret(env, "SHARE_ORIGIN").filter(|o| o.starts_with("https://"));
    // Bans and exact limits in D1 (requires 0009); per-request quotas in the Cache API.
    let api_cache = api.clone();
    let limiter = Arc::new(abuse::D1Limiter { db: env.d1("GLYPH_DB").ok(), rt: rt.clone(), admin: Arc::new(glyph_server_core::ratelimit::CacheRateLimiter::new(api.clone(), rt.clone())) });
    let cache_bucket = |env: &Env| env.bucket("GLYPH_CACHE").or_else(|_| env.bucket("GLYPH_COVERS")).ok();
    let users_bucket = env.bucket("GLYPH_USERS").or_else(|_| env.bucket("GLYPH_COVERS")).ok();
    let server = Server::new(Services { http: Arc::new(FetchClient), cache, limiter, rt, cmds: commands, config }).with_host(Arc::new(WorkerHost { companion_url:secret(env,"YTDLP_SERVICE_URL"), companion_admin:CompanionCreds::from_env(env, Role::Admin), db: env.d1("GLYPH_DB").ok(), cache: api_cache, bucket: cache_bucket(env) }));
    // Accounts need the D1 database and the public origin (passkeys are bound to it).
    match (env.d1("GLYPH_DB"), secret(env, "PUBLIC_ORIGIN").filter(|o| o.starts_with("https://") || o.starts_with("http://localhost"))) {
        (Ok(db), Some(origin)) => server.with_accounts(glyph_server_core::accounts::Accounts {
            store: Arc::new(accounts::D1Store::new(db)),
            blobs: users_bucket.map(|bucket| Arc::new(accounts::R2Blobs { bucket }) as Arc<dyn glyph_server_core::accounts::store::BlobStore>),
            cache_blobs: cache_bucket(env).map(|bucket| Arc::new(accounts::R2CacheBlobs { bucket, db: env.d1("GLYPH_DB").ok() }) as Arc<dyn glyph_server_core::accounts::store::BlobStore>),
            entropy: Arc::new(accounts::WebCrypto),
            origin: origin.trim_end_matches('/').to_string(),
            extra_origins: secret(env, "ACCOUNT_EXTRA_ORIGINS").map(|v| v.split(',').map(|o| o.trim().to_string()).filter(|o| !o.is_empty()).collect()).unwrap_or_default(),
            rp_id: secret(env, "ACCOUNT_RP_ID"),
            push: env.durable_object(jam_room::BINDING).ok().map(|ns| Arc::new(jam_room::RoomPush { ns }) as Arc<dyn glyph_server_core::accounts::jam::JamPush>),
        }),
        _ => server,
    }
}

/// Secret for one companion role, plus the optional Cloudflare Access
/// service token that lets requests through to the companion's hostname.
#[derive(Clone)]
pub(crate) struct CompanionCreds {
    secret: String,
    access: Option<(String, String)>,
}

impl CompanionCreds {
    /// `YTDLP_SERVICE_TOKEN` (search, resolve, audio) or `COMPANION_ADMIN_TOKEN`
    /// (status, updates); `COMPANION_ACCESS_CLIENT_ID`/`_SECRET` when set.
    pub(crate) fn from_env(env: &Env, role: Role) -> Option<Self> {
        let var = match role { Role::Service => "YTDLP_SERVICE_TOKEN", Role::Admin => "COMPANION_ADMIN_TOKEN" };
        let value = secret(env, var).filter(|t| t.len() >= companion_auth::MIN_TOKEN_LEN)?;
        let access = secret(env, "COMPANION_ACCESS_CLIENT_ID").zip(secret(env, "COMPANION_ACCESS_CLIENT_SECRET"));
        Some(Self { secret: value, access })
    }

    /// Headers for one request: a signature instead of the secret itself.
    pub(crate) fn headers(&self, method: &str, url: &str, body: &[u8]) -> Result<Headers> {
        let parsed = worker::Url::parse(url)?;
        let target = match parsed.query() { Some(q) => format!("{}?{q}", parsed.path()), None => parsed.path().to_string() };
        let headers = Headers::new();
        for (name, value) in companion_auth::sign(&self.secret, method, &target, body, worker::js_sys::Date::now() as u64) {
            headers.set(name, &value)?;
        }
        if let Some((id, value)) = &self.access {
            headers.set(companion_auth::ACCESS_ID_HEADER, id)?;
            headers.set(companion_auth::ACCESS_SECRET_HEADER, value)?;
        }
        Ok(headers)
    }
}

struct RemoteCommands { url: String, creds: CompanionCreds }
#[async_trait(?Send)]
impl glyph_server_core::CommandRunner for RemoteCommands {
    async fn run(&self, _program: &str, args: &[String], _timeout_ms: u64) -> std::result::Result<Vec<u8>, glyph_server_core::CommandError> {
        use glyph_server_core::{media::{CommandRequest, CommandResponse, valid_command}, CommandError};
        if !valid_command(args) { return Err(CommandError::Failed); }
        let body = serde_json::to_vec(&CommandRequest { args: args.to_vec() }).map_err(|_| CommandError::Failed)?;
        let url = format!("{}/internal/ytdlp", self.url.trim_end_matches('/'));
        let headers = self.creds.headers("POST", &url, &body).map_err(|_| CommandError::Failed)?;
        headers.set("content-type", "application/json").map_err(|_| CommandError::Failed)?;
        let mut init = RequestInit::new();
        init.with_method(worker::Method::Post).with_headers(headers).with_redirect(worker::RequestRedirect::Manual)
            .with_body(Some(worker::js_sys::Uint8Array::from(body.as_slice()).into()));
        let request = worker::Request::new_with_init(&url, &init).map_err(|_| CommandError::Failed)?;
        let mut resp = Fetch::Request(request).send().await.map_err(|_| CommandError::Failed)?;
        if resp.status_code() != 200 { return Err(CommandError::Failed); }
        let bytes = resp.bytes().await.map_err(|_| CommandError::Failed)?;
        let reply: CommandResponse = serde_json::from_slice(&bytes).map_err(|_| CommandError::Failed)?;
        Ok(reply.stdout.into_bytes())
    }

    /// The companion runs every provider search natively; here only one small
    /// JSON answer is parsed. Busy or offline: `None`, the Worker resolves itself.
    async fn resolve(&self, req: &glyph_protocol::ResolveRequest, prefetch_audio: bool) -> Option<glyph_protocol::ResolveResponse> {
        let body = serde_json::to_vec(req).ok()?;
        let prefetch = if prefetch_audio { "?prefetch=1" } else { "" };
        let url = format!("{}/internal/resolve{prefetch}", self.url.trim_end_matches('/'));
        let headers = self.creds.headers("POST", &url, &body).ok()?;
        headers.set("content-type", "application/json").ok()?;
        let mut init = RequestInit::new();
        init.with_method(worker::Method::Post).with_headers(headers).with_redirect(worker::RequestRedirect::Manual)
            .with_body(Some(worker::js_sys::Uint8Array::from(body.as_slice()).into()));
        let request = worker::Request::new_with_init(&url, &init).ok()?;
        let work = async {
            let mut resp = Fetch::Request(request).send().await.ok()?;
            if resp.status_code() != 200 { return None; }
            serde_json::from_slice(&resp.bytes().await.ok()?).ok()
        };
        glyph_server_core::traits::with_timeout(&WorkerRuntime { ctx: None }, if req.youtube_only || req.queue_check { 55_000 } else { 25_000 }, work).await.flatten()
    }

    async fn import_page(&self, req: &glyph_server_core::import::PageRequest) -> Option<Result<glyph_server_core::import::PageResponse, glyph_server_core::ApiErr>> {
        let work = async {
            let body = serde_json::to_vec(req).ok()?;
            let url = format!("{}/internal/import", self.url.trim_end_matches('/'));
            let headers = self.creds.headers("POST", &url, &body).ok()?;
            headers.set("content-type", "application/json").ok()?;
            let mut init = RequestInit::new();
            init.with_method(worker::Method::Post).with_headers(headers).with_redirect(worker::RequestRedirect::Manual)
                .with_body(Some(worker::js_sys::Uint8Array::from(body.as_slice()).into()));
            let request = worker::Request::new_with_init(&url, &init).ok()?;
            let mut resp = Fetch::Request(request).send().await.ok()?;
            let status = resp.status_code();
            // Cloudflare's own errors: the companion is not reachable, so read the list here.
            if status == 502 || (520..=530).contains(&status) { return None; }
            if status != 200 {
                let message = resp.text().await.ok().filter(|s| s.len() <= 2048 && !s.trim_start().starts_with('<'))
                    // The companion answers `{"code", "error"}`; people only need the text.
                    .map(|s| serde_json::from_str::<serde_json::Value>(&s).ok().and_then(|v| v["error"].as_str().map(String::from)).unwrap_or(s))
                    .unwrap_or_else(|| "companion import failed; check playlist access or retry later".into());
                return Some(Err(glyph_server_core::ApiErr::new(status, "import_failed", message)));
            }
            let bytes = resp.bytes().await.ok()?;
            if bytes.len() > 1024 * 1024 { return None; }
            Some(serde_json::from_slice(&bytes).map_err(|_| glyph_server_core::ApiErr::unavailable("invalid import response")))
        };
        glyph_server_core::traits::with_timeout(&WorkerRuntime { ctx: None }, 55_000, work).await.flatten()
    }

    /// Spatial check on the companion's warm r-dlp pool. 501 / 404 (no r-dlp,
    /// older companion) or no answer: `None`, the Worker uses yt-dlp.
    async fn surround(&self, video_id: &str) -> Option<std::result::Result<u8, glyph_server_core::CommandError>> {
        use glyph_server_core::CommandError;
        let body = serde_json::to_vec(&serde_json::json!({"id": video_id})).ok()?;
        let url = format!("{}/internal/surround", self.url.trim_end_matches('/'));
        let headers = self.creds.headers("POST", &url, &body).ok()?;
        headers.set("content-type", "application/json").ok()?;
        let mut init = RequestInit::new();
        init.with_method(worker::Method::Post).with_headers(headers).with_redirect(worker::RequestRedirect::Manual)
            .with_body(Some(worker::js_sys::Uint8Array::from(body.as_slice()).into()));
        let request = worker::Request::new_with_init(&url, &init).ok()?;
        let work = async {
            let mut resp = Fetch::Request(request).send().await.ok()?;
            match resp.status_code() {
                200 => {
                    let v: serde_json::Value = serde_json::from_slice(&resp.bytes().await.ok()?).ok()?;
                    Some(Ok(v.get("channels")?.as_u64()?.min(16) as u8))
                }
                502 => Some(Err(CommandError::Failed)),
                _ => None,
            }
        };
        glyph_server_core::traits::with_timeout(&WorkerRuntime { ctx: None }, 12_000, work).await.flatten()
    }

    /// LRCLIB rate-limits Cloudflare egress, so the companion (home
    /// connection) answers first; only a missing/broken companion lets the
    /// Worker look lyrics up itself.
    async fn lyrics(&self, query: &glyph_server_core::LyricsQuery) -> Option<glyph_server_core::LyricsLookup> {
        use glyph_server_core::LyricsLookup;
        let body = serde_json::to_vec(query).ok()?;
        let url = format!("{}/internal/lyrics", self.url.trim_end_matches('/'));
        let headers = self.creds.headers("POST", &url, &body).ok()?;
        headers.set("content-type", "application/json").ok()?;
        let mut init = RequestInit::new();
        init.with_method(worker::Method::Post).with_headers(headers).with_redirect(worker::RequestRedirect::Manual)
            .with_body(Some(worker::js_sys::Uint8Array::from(body.as_slice()).into()));
        let request = worker::Request::new_with_init(&url, &init).ok()?;
        let work = async {
            let mut resp = Fetch::Request(request).send().await.ok()?;
            match resp.status_code() {
                200 => Some(LyricsLookup::Found(serde_json::from_slice(&resp.bytes().await.ok()?).ok()?)),
                404 => Some(LyricsLookup::None),
                // Busy or broken companion: try the local lookup.
                _ => None,
            }
        };
        glyph_server_core::traits::with_timeout(&WorkerRuntime { ctx: None }, 20_000, work).await.flatten()
    }
}

/// Secrets and updates are managed with wrangler / Cloudflare. Limits and the
/// companion switch are saved in D1 (`server_settings`), so `glyph-server
/// remote ...` changes them from any machine.
struct WorkerHost {
    db: Option<worker::D1Database>,
    cache: Arc<dyn Cache>,
    bucket: Option<worker::Bucket>,
    companion_url: Option<String>,
    /// `COMPANION_ADMIN_TOKEN`: status and updates only.
    companion_admin: Option<CompanionCreds>,
}

impl WorkerHost {
    async fn companion_call<T: serde::de::DeserializeOwned>(&self, path: &str, post: bool) -> std::result::Result<T,HostError> {
        let base=self.companion_url.as_deref().filter(|s|s.starts_with("https://")).ok_or_else(||HostError::Unsupported("companion URL is not configured".into()))?;
        let creds=self.companion_admin.as_ref().ok_or_else(||HostError::Unsupported("companion management needs the COMPANION_ADMIN_TOKEN secret on the Worker and the companion".into()))?;
        let work=async {
            let url=format!("{}{path}",base.trim_end_matches('/'));
            let headers=creds.headers(if post {"POST"} else {"GET"},&url,b"")?;
            let mut init=worker::RequestInit::new();
            init.with_method(if post {worker::Method::Post}else{worker::Method::Get}).with_headers(headers).with_redirect(worker::RequestRedirect::Manual);
            let mut response=worker::Fetch::Request(worker::Request::new_with_init(&url,&init)?).send().await?;
            if response.status_code()!=200 {
                let status=response.status_code();
                if status==404 {return Err(worker::Error::RustError("companion management is off: set COMPANION_ADMIN_TOKEN on the companion (and update an older image)".into()));}
                let detail=response.text().await.unwrap_or_default().replace(&creds.secret,"[redacted]").chars().take(512).collect::<String>();
                return Err(worker::Error::RustError(format!("companion management HTTP {status}: {detail}")));
            }
            response.json::<T>().await
        };
        glyph_server_core::traits::with_timeout(&WorkerRuntime { ctx: None },150_000,work).await
            .ok_or_else(||HostError::Failed("companion management timed out; check its status before retrying an update".into()))?
            .map_err(|e|HostError::Failed(format!("companion management failed: {e}")))
    }
}

const SETTINGS_CACHE_KEY: &str = "admin:limits:v2";
/// Each Cloudflare location re-reads D1 at most this often.
const SETTINGS_CACHE_S: u64 = 30;

std::thread_local! {
    static LOCAL_LIMITS: std::cell::RefCell<Option<(u64, Option<Limits>)>> = const { std::cell::RefCell::new(None) };
}

/// Saved limits, or `None` when nothing was saved (wrangler.toml applies).
async fn saved_limits(env: &Env) -> Option<Limits> {
    let now = worker::js_sys::Date::now() as u64;
    if let Some((_, cached)) = LOCAL_LIMITS.with(|c| c.borrow().clone()).filter(|(exp, _)| *exp > now) {
        return cached;
    }
    let rt: Arc<dyn Runtime> = Arc::new(WorkerRuntime { ctx: None });
    let cache = CacheApi { rt };
    if let Some(hit) = glyph_server_core::cache::get_json::<Option<Limits>>(&cache, SETTINGS_CACHE_KEY).await {
        LOCAL_LIMITS.with(|c| *c.borrow_mut() = Some((now + SETTINGS_CACHE_S * 1000, hit.clone())));
        return hit;
    }
    let db = env.d1("GLYPH_DB").ok()?;
    #[derive(serde::Deserialize)]
    struct Row { value: String }
    let row = db.prepare("SELECT value FROM server_settings WHERE key = 'limits'").first::<Row>(None).await;
    let limits = match row {
        Ok(row) => row.map(|r| {
            let decoded = (|| {
                let mut value: serde_json::Value = serde_json::from_str(&r.value).ok()?;
                // Old stored limits must not override an explicit environment gate.
                let object = value.as_object_mut()?;
                if !object.contains_key("require_account") {
                    object.insert("require_account".into(),secret(env, "REQUIRE_ACCOUNT").is_some_and(|v| v != "0" && !v.eq_ignore_ascii_case("false")).into());
                }
                object.insert("youtube_require_account".into(), true.into());
                if !object.contains_key("account_max_mb") {
                    if let Some(n) = secret(env, "ACCOUNT_MAX_MB").and_then(|v| v.parse::<u32>().ok()) {
                        object.insert("account_max_mb".into(), n.clamp(1, 10_000).into());
                    }
                }
                if !object.contains_key("max_accounts") {
                    if let Some(n) = secret(env, "MAX_ACCOUNTS").and_then(|v| v.parse::<u32>().ok()) {
                        object.insert("max_accounts".into(), n.min(1_000_000).into());
                    }
                }
                if !object.contains_key("min_app_version") {
                    if let Some(v) = secret(env, "MIN_APP_VERSION").map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) {
                        object.insert("min_app_version".into(), v.into());
                    }
                }
                serde_json::from_value::<Limits>(value).ok()
            })();
            decoded.unwrap_or_else(|| Limits { require_account: true, ..Default::default() })
        }),
        // Never reopen a protected API if its persisted access policy cannot be
        // loaded. Retain the last policy, otherwise deny anonymous requests.
        Err(_) => return LOCAL_LIMITS.with(|c| c.borrow().as_ref().and_then(|(_, l)| l.clone()))
            .or_else(|| Some(Limits { require_account: true, ..Default::default() })),
    };
    LOCAL_LIMITS.with(|c| *c.borrow_mut() = Some((now + SETTINGS_CACHE_S * 1000, limits.clone())));
    glyph_server_core::cache::put_json(&cache, SETTINGS_CACHE_KEY, &limits, SETTINGS_CACHE_S).await;
    limits
}

const BANS_CACHE_KEY: &str = "admin:bans:v1";

std::thread_local! {
    static LOCAL_BANS: std::cell::RefCell<Option<(u64, Arc<BanList>)>> = const { std::cell::RefCell::new(None) };
}

/// The ban list (D1 `server_settings`, key 'bans'), re-read like the limits.
/// The first read creates the list with a random salt, so device address
/// hashes can be compared from then on. `fresh`: past the caches, for a
/// change that saves the whole list again and must not undo another one.
async fn saved_bans(env: &Env, fresh: bool) -> Arc<BanList> {
    let now = worker::js_sys::Date::now() as u64;
    if let Some((_, cached)) = LOCAL_BANS.with(|c| c.borrow().clone()).filter(|(exp, _)| !fresh && *exp > now) {
        return cached;
    }
    let rt: Arc<dyn Runtime> = Arc::new(WorkerRuntime { ctx: None });
    let cache = CacheApi { rt };
    let hit = if fresh { None } else { glyph_server_core::cache::get_json::<BanList>(&cache, BANS_CACHE_KEY).await };
    if let Some(hit) = hit {
        let hit = Arc::new(hit);
        LOCAL_BANS.with(|c| *c.borrow_mut() = Some((now + SETTINGS_CACHE_S * 1000, hit.clone())));
        return hit;
    }
    let Ok(db) = env.d1("GLYPH_DB") else { return Arc::default() };
    #[derive(serde::Deserialize)]
    struct Row { value: String }
    let read = || async {
        db.prepare("SELECT value FROM server_settings WHERE key = 'bans'").first::<Row>(None).await
            .map(|r| r.and_then(|r| serde_json::from_str::<BanList>(&r.value).ok()))
    };
    let list = match read().await {
        Ok(Some(list)) if !list.salt.is_empty() => list,
        Ok(_) => {
            let mut salt = [0u8; 32];
            if getrandom::getrandom(&mut salt).is_err() { return Arc::default(); }
            let fresh = BanList { salt: salt.iter().map(|b| format!("{b:02x}")).collect(), ..Default::default() };
            let value = serde_json::to_string(&fresh).unwrap_or_default();
            // Another location may create it at the same moment: keep the first.
            if let Ok(stmt) = db.prepare("INSERT OR IGNORE INTO server_settings (key, value) VALUES ('bans', ?1)").bind(&[value.into()]) {
                let _ = stmt.run().await;
            }
            match read().await { Ok(Some(list)) => list, _ => fresh }
        }
        // Keep the last known list rather than dropping every ban.
        Err(_) => return LOCAL_BANS.with(|c| c.borrow().as_ref().map(|(_, l)| l.clone())).unwrap_or_default(),
    };
    let list = Arc::new(list);
    LOCAL_BANS.with(|c| *c.borrow_mut() = Some((now + SETTINGS_CACHE_S * 1000, list.clone())));
    glyph_server_core::cache::put_json(&cache, BANS_CACHE_KEY, &*list, SETTINGS_CACHE_S).await;
    list
}

#[async_trait(?Send)]
impl AdminHost for WorkerHost {
    fn platform(&self) -> &'static str {
        "worker"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { set_limits: self.db.is_some(), ..Capabilities::default() }
    }

    async fn create_admin_session(&self, sid: &str, session: &AdminSession, _now_s: u64) -> std::result::Result<(), HostError> {
        let db = self.db.as_ref().ok_or_else(|| HostError::Unsupported("durable admin sessions need the GLYPH_DB binding".into()))?;
        let key = format!("admin_session:{sid}");
        let value = serde_json::to_string(session).map_err(|_| HostError::Failed("could not encode the admin session".into()))?;
        db.prepare("INSERT INTO server_settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
            .bind(&[key.into(), value.into()])
            .map_err(|_| HostError::Failed("could not prepare durable admin session storage".into()))?
            .run()
            .await
            .map_err(|_| HostError::Failed("could not save the admin session".into()))?;
        Ok(())
    }

    async fn admin_session_active(&self, sid: &str, now_s: u64) -> std::result::Result<bool, HostError> {
        #[derive(serde::Deserialize)]
        struct Row {
            value: String,
        }

        let db = self.db.as_ref().ok_or_else(|| HostError::Unsupported("durable admin sessions need the GLYPH_DB binding".into()))?;
        let key = format!("admin_session:{sid}");
        let row = db
            .prepare("SELECT value FROM server_settings WHERE key = ?1")
            .bind(&[key.into()])
            .map_err(|_| HostError::Failed("could not prepare durable admin session storage".into()))?
            .first::<Row>(None)
            .await
            .map_err(|_| HostError::Failed("could not read the admin session".into()))?;
        let Some(row) = row else { return Ok(false) };
        let session: AdminSession = serde_json::from_str(&row.value)
            .map_err(|_| HostError::Failed("the stored admin session is invalid".into()))?;
        Ok(session.active(now_s))
    }

    async fn rotate_admin_session(
        &self,
        sid: &str,
        generation: u64,
        expires_at: u64,
        now_s: u64,
    ) -> std::result::Result<AdminRefreshResult, HostError> {
        let db = self.db.as_ref().ok_or_else(|| HostError::Unsupported("durable admin sessions need the GLYPH_DB binding".into()))?;
        let key = format!("admin_session:{sid}");
        let next_generation = generation.checked_add(1);
        let changed = if let Some(next) = next_generation {
            db.prepare(
                "UPDATE server_settings SET value=json_set(value,'$.generation',CAST(?2 AS INTEGER)) \
                 WHERE key=?1 AND CAST(json_extract(value,'$.generation') AS INTEGER)=CAST(?3 AS INTEGER) \
                 AND CAST(json_extract(value,'$.expires_at') AS INTEGER)=CAST(?4 AS INTEGER) \
                 AND json_extract(value,'$.revoked')=0 AND CAST(json_extract(value,'$.expires_at') AS INTEGER)>CAST(?5 AS INTEGER)",
            )
            .bind(&[
                key.clone().into(),
                (next as f64).into(),
                (generation as f64).into(),
                (expires_at as f64).into(),
                (now_s as f64).into(),
            ])
            .map_err(|_| HostError::Failed("could not prepare admin refresh rotation".into()))?
            .run()
            .await
            .map_err(|_| HostError::Failed("could not rotate the admin refresh token".into()))?
            .meta()
            .map_err(|_| HostError::Failed("could not inspect admin refresh rotation".into()))?
            .and_then(|meta| meta.changes)
            .unwrap_or(0)
        } else {
            0
        };
        if let (1, Some(next)) = (changed, next_generation) {
            return Ok(AdminRefreshResult::Rotated(next));
        }

        // A failed compare against an otherwise active family is reuse. This
        // unconditional update also wins races with a concurrent valid rotate.
        let revoked = db
            .prepare(
                "UPDATE server_settings SET value=json_set(value,'$.revoked',json('true')) \
                 WHERE key=?1 AND json_extract(value,'$.revoked')=0 \
                 AND CAST(json_extract(value,'$.expires_at') AS INTEGER)>CAST(?2 AS INTEGER)",
            )
            .bind(&[key.into(), (now_s as f64).into()])
            .map_err(|_| HostError::Failed("could not prepare admin session revocation".into()))?
            .run()
            .await
            .map_err(|_| HostError::Failed("could not revoke the reused admin session".into()))?
            .meta()
            .map_err(|_| HostError::Failed("could not inspect admin session revocation".into()))?
            .and_then(|meta| meta.changes)
            .unwrap_or(0);
        Ok(if revoked == 1 { AdminRefreshResult::Reused } else { AdminRefreshResult::Invalid })
    }

    async fn revoke_admin_session(&self, sid: &str) -> std::result::Result<(), HostError> {
        let db = self.db.as_ref().ok_or_else(|| HostError::Unsupported("durable admin sessions need the GLYPH_DB binding".into()))?;
        let key = format!("admin_session:{sid}");
        db.prepare("UPDATE server_settings SET value=json_set(value,'$.revoked',json('true')) WHERE key=?1")
            .bind(&[key.into()])
            .map_err(|_| HostError::Failed("could not prepare admin session revocation".into()))?
            .run()
            .await
            .map_err(|_| HostError::Failed("could not revoke the admin session".into()))?;
        Ok(())
    }

    async fn companion_status(&self) -> std::result::Result<glyph_server_core::admin::types::CompanionStatus,HostError> {
        self.companion_call("/internal/status",false).await
    }
    async fn companion_update(&self, rdlp: bool, apply: bool) -> std::result::Result<glyph_server_core::admin::types::MaintenanceResponse,HostError> {
        self.companion_call(match (rdlp,apply) {
            (false,false)=>"/internal/update/check",(false,true)=>"/internal/update/apply",
            (true,false)=>"/internal/r-dlp/check",(true,true)=>"/internal/r-dlp/apply",
        },true).await
    }
    async fn persist_bans(&self, bans: &BanList) -> std::result::Result<(), HostError> {
        let db = self.db.as_ref().ok_or_else(|| HostError::Unsupported("needs the GLYPH_DB binding".into()))?;
        let value = serde_json::to_string(bans).map_err(|_| HostError::Failed("could not encode bans".into()))?;
        db.prepare("INSERT INTO server_settings (key, value) VALUES ('bans', ?1) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
            .bind(&[value.into()])
            .map_err(|_| HostError::Failed("could not save bans".into()))?
            .run()
            .await
            .map_err(|_| HostError::Failed("could not save bans".into()))?;
        // This location sees the change at once, the others within SETTINGS_CACHE_S.
        let now = worker::js_sys::Date::now() as u64;
        LOCAL_BANS.with(|c| *c.borrow_mut() = Some((now + SETTINGS_CACHE_S * 1000, Arc::new(bans.clone()))));
        glyph_server_core::cache::put_json(self.cache.as_ref(), BANS_CACHE_KEY, bans, SETTINGS_CACHE_S).await;
        Ok(())
    }

    async fn mark_guest(&self, slot: u16, now: u64) {
        let Some(db) = &self.db else { return };
        // Coalesce repeat traffic at the edge before touching shared storage.
        let key = format!("guest-slot:{slot}");
        if self.cache.get(&key).await.is_some() { return; }
        let Ok(stmt) = db.prepare("INSERT INTO guest_activity(slot, seen) VALUES (?1, ?2) ON CONFLICT(slot) DO UPDATE SET seen=excluded.seen WHERE seen < excluded.seen")
            .bind(&[u32::from(slot).into(), (now as f64).into()]) else { return };
        if stmt.run().await.is_ok() {
            self.cache.put(&key, vec![1], 3600).await;
        }
    }

    async fn guest_slots(&self, since: u64) -> Option<u32> {
        self.db.as_ref()?.prepare("SELECT COUNT(*) AS n FROM guest_activity WHERE seen >= ?1")
            .bind(&[(since as f64).into()]).ok()?.first::<u32>(Some("n")).await.ok().flatten()
    }

    async fn storage(&self) -> Option<glyph_server_core::admin::types::StorageUsage> {
        Some(history::usage(self.db.as_ref()?).await)
    }

    async fn history(&self) -> Vec<glyph_server_core::admin::types::DayStats> {
        match &self.db {
            Some(db) => history::read(db).await,
            None => Vec::new(),
        }
    }

    async fn record_block(&self, entry: &glyph_server_core::admin::types::TrackedBlock, now: u64) -> bool {
        let Some(db) = &self.db else { return false };
        // Debounce D1 writes per (block id, severity) so a flood of 429s from an
        // already-blocked client does not exhaust the daily D1 write budget.
        let gate_key = format!("block-seen:{}:{}", entry.block.id, entry.block.reason.severity());
        if glyph_server_core::cache::get_json::<u64>(self.cache.as_ref(), &gate_key).await.is_some_and(|exp| exp >= entry.block.expires_at.saturating_sub(15_000)) {
            return true;
        }
        glyph_server_core::cache::put_json(self.cache.as_ref(), &gate_key, &entry.block.expires_at, 60).await;
        let mut list = read_active_blocks(db, now).await;
        glyph_server_core::admin::types::upsert_block(&mut list, entry.clone(), now);
        write_active_blocks(db, &list).await;
        true
    }

    async fn active_blocks(&self, now: u64) -> Option<Vec<glyph_server_core::admin::types::TrackedBlock>> {
        let db = self.db.as_ref()?;
        Some(read_active_blocks(db, now).await)
    }

    async fn remove_block(&self, id: &str, now: u64) -> Option<glyph_server_core::admin::types::TrackedBlock> {
        let db = self.db.as_ref()?;
        let mut list = read_active_blocks(db, now).await;
        let pos = list.iter().position(|x| x.block.id == id)?;
        let removed = list.remove(pos);
        write_active_blocks(db, &list).await;
        for sev in 1..=4u8 {
            let gate_key = format!("block-seen:{id}:{sev}");
            self.cache.put(&gate_key, vec![], 1).await;
        }
        Some(removed)
    }

    async fn persist_limits(&self, l: &Limits) -> std::result::Result<(), HostError> {
        let db = self.db.as_ref().ok_or_else(|| HostError::Unsupported("needs the GLYPH_DB binding".into()))?;
        let value = serde_json::to_string(l).map_err(|_| HostError::Failed("could not encode limits".into()))?;
        // Keep the plan check's result: it is written only by `plan::check`.
        db.prepare("INSERT INTO server_settings (key, value) VALUES ('limits', ?1) ON CONFLICT(key) DO UPDATE SET value = json_set(excluded.value,'$.cloudflare',json_extract(server_settings.value,'$.cloudflare'))")
            .bind(&[value.into()])
            .map_err(|_| HostError::Failed("could not save limits".into()))?
            .run()
            .await
            .map_err(|_| HostError::Failed(
                "could not save limits (run: npx wrangler d1 migrations apply glyph --remote)".into(),
            ))?;
        // This location sees the change at once, the others within SETTINGS_CACHE_S.
        let now = worker::js_sys::Date::now() as u64;
        LOCAL_LIMITS.with(|c| *c.borrow_mut() = Some((now + SETTINGS_CACHE_S * 1000, Some(l.clone()))));
        glyph_server_core::cache::put_json(self.cache.as_ref(), SETTINGS_CACHE_KEY, &Some(l.clone()), SETTINGS_CACHE_S).await;
        if let Some(bucket) = &self.bucket {
            if !audio_cache::inventory(db, bucket).await.map_err(|_| HostError::Failed("limits saved; storage inventory pending".into()))? {
                return Err(HostError::Failed("limits saved; storage inventory continues in scheduled maintenance".into()));
            }
            audio_cache::trim(db, bucket, l.audio_cache_days, audio_cache::target(u64::from(l.audio_cache_max_gb)*1_000_000_000), plan::budget(Some(l)).trim_batches()).await
                .map_err(|_| HostError::Failed("limits saved; audio cleanup pending".into()))?;
        }
        Ok(())
    }
}

async fn read_active_blocks(db: &worker::D1Database, now: u64) -> Vec<glyph_server_core::admin::types::TrackedBlock> {
    #[derive(serde::Deserialize)]
    struct Row { value: String }
    let mut list: Vec<glyph_server_core::admin::types::TrackedBlock> = match db
        .prepare("SELECT value FROM server_settings WHERE key = 'active_blocks'")
        .first::<Row>(None)
        .await
    {
        Ok(Some(r)) => serde_json::from_str(&r.value).unwrap_or_default(),
        _ => Vec::new(),
    };
    list.retain(|x| x.block.expires_at > now);
    list
}

async fn write_active_blocks(db: &worker::D1Database, list: &[glyph_server_core::admin::types::TrackedBlock]) {
    let Ok(value) = serde_json::to_string(list) else { return };
    if let Ok(stmt) = db
        .prepare("INSERT INTO server_settings (key, value) VALUES ('active_blocks', ?1) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
        .bind(&[value.into()])
    {
        let _ = stmt.run().await;
    }
}

// Retention also runs for cold objects that nobody requests again.
#[event(scheduled)]
async fn scheduled(_event: worker::ScheduledEvent, env: Env, _ctx: worker::ScheduleContext) {
    let Ok(db) = env.d1("GLYPH_DB") else { return; };
    history::record(&db, worker::Date::now().as_millis()).await;
    if storage::maintain(&db).await.is_err() {
        worker::console_error!("D1 storage cleanup/measurement failed");
    }
    // Daily Cloudflare plan check; that run does nothing else.
    if plan::check(&db).await { return; }
    let Ok(bucket) = env.bucket("GLYPH_CACHE").or_else(|_| env.bucket("GLYPH_COVERS")) else { return; };
    let limits = saved_limits(&env).await;
    let days = limits.as_ref().map(|l| l.audio_cache_days).unwrap_or(15);
    let cap = u64::from(limits.as_ref().map(|l| l.audio_cache_max_gb).unwrap_or(10))*1_000_000_000;
    let budget = plan::budget(limits.as_ref());
    // Start a fresh all-object recount once an hour. Minute ticks continue
    // interrupted pages/eviction without starting another full inventory.
    let now = worker::Date::now().as_millis();
    let reset = db.prepare("UPDATE audio_cache_inventory SET ready=0,cursor=NULL,scan_id=?1 WHERE id=1 AND ready=1 AND finished<=?2")
        .bind(&[(now as f64).into(),(now.saturating_sub(3_600_000) as f64).into()]);
    let Ok(reset) = reset else { return; };
    if reset.run().await.is_err() { return; }
    // JSON batch accounting keeps each page to a handful of D1 queries.
    for _ in 0..budget.inventory_pages() {
        match audio_cache::inventory(&db, &bucket).await {
            Ok(true) => {
                if audio_cache::trim(&db, &bucket, days, audio_cache::target(cap), budget.trim_batches()).await.is_err() {
                    worker::console_error!("scheduled storage eviction failed; bytes remain charged");
                }
                #[derive(serde::Deserialize,serde::Serialize)]
                struct Usage { bytes: u64, files: u64, protected: u64, reserved: u64 }
                if let Ok(Some(usage)) = db.prepare("SELECT COALESCE(SUM(size),0) AS bytes,COUNT(*) AS files,COALESCE(SUM(CASE WHEN key NOT GLOB 'audio/*' AND key NOT GLOB 'covers/*' THEN size ELSE 0 END),0) AS protected,COALESCE(SUM(CASE WHEN state<>'ready' THEN size ELSE 0 END),0) AS reserved FROM audio_cache").first::<Usage>(None).await {
                    worker::console_log!("storage bytes={} files={} protected={} reserved={} target={}", usage.bytes,usage.files,usage.protected,usage.reserved,audio_cache::target(cap));
                }
                return;
            }
            Ok(false) => continue,
            Err(_) => {
                // Even under D1 pressure, evict known regenerable objects.
                let _ = audio_cache::trim(&db, &bucket, days, audio_cache::target(cap), budget.trim_batches()).await;
                worker::console_error!("scheduled storage inventory failed; known cache cleanup attempted");
                return;
            }
        }
    }
}

fn to_core_method(m: worker::Method) -> Method {
    match m {
        worker::Method::Get | worker::Method::Head => Method::Get,
        worker::Method::Post => Method::Post,
        worker::Method::Put => Method::Put,
        worker::Method::Options => Method::Options,
        worker::Method::Patch => Method::Patch,
        worker::Method::Delete => Method::Delete,
        _ => Method::Other,
    }
}

#[event(fetch)]
async fn fetch(req: worker::Request, env: Env, ctx: Context) -> Result<worker::Response> {
    console_error_panic_hook::set_once();
    // A browser gets the site's error page instead of Cloudflare's when a request fails.
    let page = req.url().ok().and_then(|url| {
        let headers: Vec<(String, String)> = req.headers().entries().filter(|(k, _)| k == "accept" || k == "accept-language").collect();
        glyph_server_core::site::page_lang(&glyph_server_core::Request::new(to_core_method(req.method()), url.path(), headers, vec![], None))
    });
    let https = req.url().is_ok_and(|u| u.scheme() == "https");
    match serve(req, env, ctx).await {
        // HSTS: browsers stay on HTTPS (http:// already moves there, see
        // canonical_address). Not on WebSocket upgrades; immutable headers
        // (a passed-through fetch) are left as they are.
        Ok(mut resp) if https && resp.status_code() != 101 => {
            let _ = resp.headers_mut().set("strict-transport-security", "max-age=31536000");
            Ok(resp)
        }
        // Apps get a JSON error they can read.
        Err(e) => {
            worker::console_error!("request failed: {e}");
            let api = page.is_none();
            let mut resp = glyph_server_core::site::as_page(page, glyph_server_core::Response::error(glyph_server_core::ApiErr::new(500, "internal", "request failed")));
            if api {
                resp.headers.push(("access-control-allow-origin".into(), "*".into()));
            }
            core_to_worker(resp)
        }
        r => r,
    }
}

/// The one address search engines should index: `www.<domain>` and plain
/// `http://` on the site hosts move to `https://<domain>` / `https://docs.<domain>`.
fn canonical_address(url: &worker::Url) -> Option<worker::Url> {
    let host = url.host_str()?;
    let d = glyph_server_core::site::service_host();
    let www = format!("www.{d}");
    let to_host = if host == www {
        d.as_str()
    } else if url.scheme() == "http"
        && (host == d
            || host == format!("docs.{d}")
            || host == format!("errors.{d}")
            || host == format!("id.{d}")
            || host == format!("music.{d}")
            || host == format!("browser.{d}"))
    {
        host
    } else {
        return None;
    };
    let mut to = url.clone();
    to.set_scheme("https").ok()?;
    to.set_host(Some(to_host)).ok()?;
    Some(to)
}

/// A core response (error page, JSON error) as a Worker response.
fn core_to_worker(resp: glyph_server_core::Response) -> Result<worker::Response> {
    let headers = Headers::new();
    for (k, v) in &resp.headers { headers.set(k, v)?; }
    Ok(worker::Response::from_bytes(resp.bytes().unwrap_or_default().to_vec())?.with_status(resp.status).with_headers(headers))
}

/// `/web/*`: a file of the web player from the `ASSETS` binding (wrangler.toml
/// `[assets]`, filled by `scripts/snapshot-web.mjs`). Page addresses that are
/// not files get the app page (single-page app); headers come from the core
/// (`site::web`). Without a built player this is the site's 404 page.
async fn web_player(req: &worker::Request, env: &Env, request: &glyph_server_core::Request) -> Result<worker::Response> {
    use glyph_server_core::site::web::{self, Target};
    let page = glyph_server_core::site::page_lang(request);
    let missing = || core_to_worker(glyph_server_core::site::as_page(page, glyph_server_core::Response::error(glyph_server_core::ApiErr::not_found("web player not found"))));
    if !matches!(req.method(), worker::Method::Get | worker::Method::Head) {
        return core_to_worker(glyph_server_core::Response::error(glyph_server_core::ApiErr::new(405, "method_not_allowed", "wrong HTTP method for this endpoint")));
    }
    let mut file = match web::target(&request.path) {
        Some(Target::Redirect(to)) => {
            let mut url = req.url()?;
            url.set_path(to);
            return worker::Response::redirect_with_status(url, 301);
        }
        Some(Target::File(f)) => f,
        None => return missing(),
    };
    let Ok(assets) = env.assets("ASSETS") else { return missing() };
    let mut resp = assets.fetch(format!("https://assets.local/{file}"), None).await?;
    if resp.status_code() == 404 {
        if let Some(index) = web::fallback(&file) {
            file = index.to_string();
            resp = assets.fetch(format!("https://assets.local/{file}"), None).await?;
        }
    }
    if resp.status_code() != 200 {
        return missing();
    }
    let body = resp.bytes().await?;
    let headers = Headers::new();
    for (k, v) in web::headers(&file) { headers.set(&k, &v)?; }
    Ok(worker::Response::from_bytes(body)?.with_headers(headers))
}

async fn serve(mut req: worker::Request, env: Env, ctx: Context) -> Result<worker::Response> {
    let ctx = Arc::new(ctx);
    let service_domain = secret(&env, "SERVICE_DOMAIN").or_else(|| secret(&env, "GLYPH_SERVICE_DOMAIN")).unwrap_or_default();
    glyph_server_core::site::set_service_domain(&service_domain);
    let url = req.url()?;
    if let Some(to) = canonical_address(&url).filter(|_| matches!(req.method(), worker::Method::Get | worker::Method::Head)) {
        return worker::Response::redirect_with_status(to, 301);
    }
    let target = match url.query() {
        Some(q) => format!("{}?{}", url.path(), q),
        None => url.path().to_string(),
    };
    let headers: Vec<(String, String)> = req.headers().entries().collect();
    let ip = req.headers().get("cf-connecting-ip").ok().flatten();
    let method = to_core_method(req.method());
    let mut body = Vec::new();
    if matches!(method, Method::Post | Method::Put | Method::Patch | Method::Delete) {
        let max = glyph_server_core::server::max_body_bytes(url.path());
        if req.headers().get("content-length")?.and_then(|s| s.parse::<usize>().ok()).is_some_and(|n| n > max) {
            return worker::Response::error("request body too large", 413);
        }
        let mut stream = req.stream()?;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if body.len() + chunk.len() > max { return worker::Response::error("request body too large", 413); }
            body.extend_from_slice(&chunk);
        }
    }

    let admin_change = url.path().starts_with("/admin/v1/") && !matches!(method, Method::Get);
    let (limits, bans) = futures::join!(saved_limits(&env), saved_bans(&env, admin_change));
    let server = build_server(&env, limits, bans, Some(ctx.clone()));
    // Deployed Workers are HTTPS-only; `wrangler dev` serves http://localhost.
    let secure = url.scheme() == "https";
    let local = matches!(url.host_str(), Some("localhost") | Some("127.0.0.1") | Some("[::1]"));
    let mut request = glyph_server_core::Request::new(method, &target, headers, body, ip).with_transport(secure, local);
    // Cloudflare edge metadata is trusted; arbitrary CF-* client headers are not.
    request.approximate_location = req.cf().and_then(|cf| {
        let parts: Vec<String> = [cf.region(), cf.country()].into_iter().flatten().filter(|s| !s.is_empty() && s != "XX" && s != "T1").collect();
        (!parts.is_empty()).then(|| parts.join(", ").chars().filter(|c| !c.is_control()).take(100).collect())
    });
    if let Err(resp) = server.check_access(&request) {
        let resp = glyph_server_core::site::as_page(glyph_server_core::site::page_lang(&request), resp);
        let headers = Headers::new();
        for (k,v) in &resp.headers { headers.set(k,v)?; }
        return Ok(worker::Response::from_bytes(resp.bytes().unwrap_or_default().to_vec())?.with_status(resp.status).with_headers(headers));
    }
    if request.path.starts_with("/v1/video/youtube/") {
        return media::handle_video(&req, &request, &server, &env).await;
    }
    if request.path.starts_with("/v1/audio/") || request.path.starts_with("/v1/download/") || request.path == "/v1/upstream" {
        return media::handle(&req, &request, &server, &ctx, &env).await;
    }
    // The web player (glyph.my/web): its built files from the static assets.
    if glyph_server_core::site::web::owns(&request.path) {
        if let Some(to) = glyph_server_core::site::moved_page(&request, server.services().config.share_origin.as_deref()) {
            return worker::Response::redirect_with_status(worker::Url::parse(&to)?, 301);
        }
        return web_player(&req, &env, &request).await;
    }
    // A song of a short link as a plain audio file (web player, yt-dlp, curl):
    // from R2 when cached, else through the companion (and into R2).
    if glyph_server_core::share::audio_target(&request.path).is_some() {
        return match server.share_audio(&request).await {
            Ok((inner, disposition)) => {
                let resp = media::handle(&req, &inner, &server, &ctx, &env).await?;
                if !(200..300).contains(&resp.status_code()) {
                    return Ok(resp);
                }
                let headers = resp.headers().clone();
                headers.set("content-disposition", &disposition)?;
                Ok(resp.with_headers(headers))
            }
            Err(resp) => {
                let headers = Headers::new();
                for (k, v) in &resp.headers { headers.set(k, v)?; }
                Ok(worker::Response::from_bytes(resp.bytes().unwrap_or_default().to_vec())?.with_status(resp.status).with_headers(headers))
            }
        };
    }
    // Edge-cache full NDJSON /v1/search responses (3 min TTL) on public servers:
    // 1 subrequest on cache hit returns the whole search in ~50 ms across all isolates.
    let public_search = !server.services().config.require_account && server.services().config.server_bearer_hash.is_none();
    let search_edge_key = (public_search && request.path == "/v1/search" && matches!(method, Method::Get))
        .then(|| {
            let q = request.query.get("q").map(|s| glyph_server_core::search::query_key(s)).unwrap_or_default();
            let page = request.query.get("page").unwrap_or("0");
            let ds = request.header("x-glyph-data-saver").unwrap_or("");
            (!q.is_empty()).then(|| CacheApi::url(&format!("search-ndjson:v1:{q}:p{page}:ds{ds}")))
        })
        .flatten();
    if let Some(ck) = &search_edge_key {
        let cache = worker::Cache::default();
        if let Ok(Some(mut hit)) = cache.get(ck.clone(), false).await {
            if let Ok(bytes) = hit.bytes().await {
                if !bytes.is_empty() {
                    if let Err(err) = server.admit(&request, false).await {
                        return core_to_worker(glyph_server_core::Response::error(err));
                    }
                    let headers = Headers::new();
                    headers.set("content-type", "application/x-ndjson; charset=utf-8")?;
                    headers.set("cache-control", "no-store")?;
                    headers.set("x-content-type-options", "nosniff")?;
                    headers.set("x-glyph-protocol", &glyph_protocol::PROTOCOL_VERSION.to_string())?;
                    headers.set("access-control-allow-origin", "*")?;
                    headers.set("x-glyph-cache", "hit")?;
                    return Ok(worker::Response::from_bytes(bytes)?.with_status(200).with_headers(headers));
                }
            }
        }
    }

    let path = request.path.clone();
    let resp = server.handle(request).await;
    if let Some((_, live)) = resp.headers.iter().find(|(k, _)| k == glyph_server_core::accounts::playback::LIVE_HEADER) {
        let (user, device) = live.split_once(' ').unwrap_or_default();
        return jam_room::connect(&env, &format!("playback:{user}"), &format!("device {device}")).await;
    }
    // A checked jam member's WebSocket goes to the jam's room.
    if let Some((_, live)) = resp.headers.iter().find(|(k, _)| k == glyph_server_core::accounts::jam::LIVE_HEADER) {
        let code = path.strip_prefix("/v1/jam/").and_then(|r| r.strip_suffix("/live")).and_then(glyph_protocol::jam::normalize_code);
        return match code {
            Some(code) => jam_room::connect(&env, &code, live).await,
            None => worker::Response::error("bad jam code", 400),
        };
    }

    let out = match resp.body {
        Body::Bytes(b) => worker::Response::from_bytes(b)?,
        Body::Stream(s) => {
            if let (Some(ck), 200) = (search_edge_key, resp.status) {
                let buf = std::rc::Rc::new(std::cell::RefCell::new(Vec::<u8>::with_capacity(8192)));
                let buf_done = buf.clone();
                let (done_tx, done_rx) = futures::channel::oneshot::channel::<Vec<u8>>();
                let done_tx = std::rc::Rc::new(std::cell::RefCell::new(Some(done_tx)));
                ctx.wait_until(async move {
                    if let Ok(bytes) = done_rx.await {
                        if !bytes.is_empty() && bytes.len() <= 512_000 {
                            if let Ok(r) = worker::Response::from_bytes(bytes) {
                                let h = Headers::new();
                                let _ = h.set("cache-control", "public, max-age=180");
                                let _ = h.set("content-type", "application/x-ndjson; charset=utf-8");
                                let _ = worker::Cache::default().put(ck, r.with_headers(h)).await;
                            }
                        }
                    }
                });
                let tee = s.map(move |chunk| {
                    let has_done = chunk.windows(14).any(|w| w == b"\"event\":\"done\"");
                    {
                        let mut b = buf_done.borrow_mut();
                        if b.len() + chunk.len() <= 512_000 {
                            b.extend_from_slice(&chunk);
                        }
                        if has_done {
                            if let Some(tx) = done_tx.borrow_mut().take() {
                                let _ = tx.send(std::mem::take(&mut *b));
                            }
                        }
                    }
                    Ok::<Vec<u8>, worker::Error>(chunk)
                });
                worker::Response::from_stream(tee)?
            } else {
                worker::Response::from_stream(s.map(|chunk| Ok::<Vec<u8>, worker::Error>(chunk)))?
            }
        }
    };
    let headers = Headers::new();
    for (k, v) in &resp.headers {
        headers.set(k, v)?;
    }
    Ok(out.with_status(resp.status).with_headers(headers))
}
