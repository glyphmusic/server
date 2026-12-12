//! Run the HTTP(S) server.

use crate::host::NativeHost;
use crate::logbuf::LogBuffer;
use crate::platform::{LruDiskCache, ReqwestClient, TokioCommands, TokioRuntime};
use crate::settings::Settings;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method as HMethod, StatusCode};
use axum::response::Response;
use axum::Router;
use futures::StreamExt;
use glyph_server_core::ratelimit::MemoryRateLimiter;
use glyph_server_core::{Body as CoreBody, Config, Method, Request, Runtime, Server, Services};
use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

#[derive(Clone)]
struct AppState {
    server: Server,
    trust_proxy: bool,
    /// We terminate TLS ourselves.
    tls: bool,
    /// Built web player for `/web` (settings `web_dir`).
    web_dir: Option<std::path::PathBuf>,
}

pub fn build_server(s: &Settings, logs: Arc<LogBuffer>) -> Server {
    let rt: Arc<dyn Runtime> = Arc::new(TokioRuntime);
    let mut config = Config::new(s.secrets.clone());
    config.rate_limit_per_min = s.rate_limit_per_min;
    config.require_account = s.require_account;
    config.youtube_daily_budget_units = s.youtube_daily_budget_units;
    // YouTube search runs through the local yt-dlp binary.
    config.ytdlp_path = crate::platform::resolve_ytdlp(s.ytdlp_path.as_deref());
    // Clients get /v1/audio/... instead of short-lived provider URLs.
    config.proxy_audio = s.proxy_audio;
    config.server_bearer_hash = s.server_bearer_hash.clone();
    config.service_domain = s.service_domain.clone();
    glyph_server_core::site::set_service_domain(&s.service_domain);
    config.import_max_pages = s.import_max_pages;
    config.playlist_max_tracks = s.playlist_max_tracks;
    config.account_max_mb = s.account_max_mb;
    config.max_accounts = s.max_accounts;
    config.youtube_per_day = s.youtube_per_day;
    config.min_app_version = s.min_app_version.clone();
    config.stable_app_version = s.stable_app_version.clone();
    config.latest_app_version = s.latest_app_version.clone();
    config.bans = Arc::new(crate::settings::load_bans(&crate::settings::bans_path(&s.config_path)));
    config.companion_enabled = !companion_off_flag(s).exists();
    config.admin_password_hash = s
        .admin_password_hash
        .clone()
        .filter(|h| glyph_server_core::admin::auth::is_valid_hash(h));
    let services = Services {
        http: Arc::new(ReqwestClient::new()),
        cache: if companion_mode() {
            // Keep resolved URLs in bounded memory so seeks/refills do not
            // launch r-dlp/yt-dlp again. Audio bytes still live only on Cloudflare;
            // nothing is persisted to the companion's disk.
            Arc::new(LruDiskCache::new(2048, None)) as Arc<dyn glyph_server_core::Cache>
        } else {
            Arc::new(LruDiskCache::new(s.cache_entries, s.cache_dir.clone()))
        },
        limiter: Arc::new(MemoryRateLimiter::new(rt.clone())),
        rt,
        cmds: Arc::new(TokioCommands),
        config,
    };
    Server::new(services).with_host(Arc::new(NativeHost {
        config_path: s.config_path.clone(),
        companion_flag: companion_off_flag(s),
        logs,
        started: Instant::now(),
        update_repo: s.update_repo.clone(),
        bans_path: crate::settings::bans_path(&s.config_path),
        admin_sessions_dir: s.config_path.parent().map(std::path::Path::to_path_buf).unwrap_or_default().join("admin-sessions"),
    }))
}

/// `glyph access` edits `server.toml`; the running server picks the new
/// bearer up within a few seconds instead of needing a restart. An
/// environment variable (GLYPH_SERVER_BEARER) keeps priority.
fn watch_access(server: Server, config_path: std::path::PathBuf) {
    if std::env::var("GLYPH_SERVER_BEARER").is_ok_and(|v| !v.trim().is_empty()) {
        return;
    }
    tokio::spawn(async move {
        let modified = |p: &std::path::Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
        let mut seen = modified(&config_path);
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            let now = modified(&config_path);
            if now == seen { continue; }
            seen = now;
            let Ok(file) = crate::settings::load_file(&config_path, false) else { continue };
            if file.server_bearer_hash != server.services().config.server_bearer_hash {
                tracing::info!("server access {}", if file.server_bearer_hash.is_some() { "token changed" } else { "is public again" });
                server.update_config(|c| c.server_bearer_hash = file.server_bearer_hash);
            }
        }
    });
}

/// Serve until `shutdown` completes.
/// Marker file: while it exists the companion answers 403
/// (`glyph-server companion off` / `on`). Next to the cache, so a Docker
/// volume keeps it across restarts.
/// Companion of a Cloudflare Worker (YTDLP_SERVICE_TOKEN set).
fn companion_mode() -> bool {
    let read = || std::env::var("YTDLP_SERVICE_TOKEN").ok().is_some_and(|t| t.len() >= 32);
    #[cfg(test)]
    {
        return read();
    }
    #[cfg(not(test))]
    {
        static MODE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *MODE.get_or_init(read)
    }
}

pub fn companion_off_flag(s: &Settings) -> std::path::PathBuf {
    let dir = s.cache_dir.clone().unwrap_or_else(|| s.config_path.parent().map(std::path::Path::to_path_buf).unwrap_or_default());
    dir.join("companion.off")
}

static COMPANION_OFF: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

fn youtube_gate(id: &str) -> Arc<tokio::sync::Mutex<()>> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock, Weak};
    static GATES: OnceLock<Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let mut gates = GATES.get_or_init(Default::default).lock().unwrap();
    gates.retain(|_, gate| gate.strong_count() > 0);
    match gates.get(id).and_then(Weak::upgrade) {
        Some(gate) => gate,
        None => {
            let gate = Arc::new(tokio::sync::Mutex::new(()));
            gates.insert(id.to_string(), Arc::downgrade(&gate));
            gate
        }
    }
}

/// Hover warmups, clicks and encoders for the same video share extraction.
/// The cache is checked again after acquiring the per-video gate.
async fn audio_url(svc: &Services, provider: glyph_protocol::ProviderId, id: &str) -> Result<String, glyph_server_core::providers::ProviderError> {
    if provider != glyph_protocol::ProviderId::YouTube {
        return glyph_server_core::media::audio_url(svc, provider, id).await;
    }
    let gate = youtube_gate(id);
    let _guard = gate.lock().await;
    glyph_server_core::media::audio_url(svc, provider, id).await
}

/// Single-flight video resolution through the warmed `r-dlp` worker pool:
/// one ~60-80ms call resolves AND cross-caches 720p, 360p, and matching AAC
/// audio so `/v1/video/youtube/{id}`, `/v1/audio/youtube/{id}` and quality
/// switches hit cache immediately with zero duplicate YouTube calls.
async fn video_url(svc: &Services, id: &str, hd: bool) -> Result<String, glyph_server_core::providers::ProviderError> {
    use glyph_server_core::{media, providers::ProviderError};
    if !media::valid_video_id(id) || !svc.config.provider_enabled(glyph_protocol::ProviderId::YouTube) {
        return Err(ProviderError::NotConfigured);
    }
    if let Some(hit) = media::cached_video_url(svc, id, hd).await {
        return Ok(hit);
    }
    let gate = youtube_gate(id);
    let _guard = gate.lock().await;
    if let Some(hit) = media::cached_video_url(svc, id, hd).await {
        return Ok(hit);
    }
    if crate::ytdlp_pool::enabled() {
        let program = svc.config.ytdlp_path.as_deref().unwrap_or("yt-dlp");
        let max_h = if hd { 720 } else { 360 };
        if let Ok(Ok(resolved)) = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            crate::ytdlp_pool::resolve_video(program, id, max_h),
        )
        .await
        {
            // Cross-populate 720p, 360p and audio from this single r-dlp pass.
            if let Some(ref audio) = resolved.audio_url {
                media::put_audio_url(svc, id, audio).await;
            }
            let hd_url = resolved
                .streams
                .iter()
                .filter(|(h, _)| *h <= 720)
                .max_by_key(|(h, _)| *h)
                .or_else(|| resolved.streams.iter().min_by_key(|(h, _)| *h))
                .map(|(_, u)| u.as_str());
            let sd_url = resolved
                .streams
                .iter()
                .filter(|(h, _)| *h <= 360)
                .max_by_key(|(h, _)| *h)
                .or_else(|| resolved.streams.iter().min_by_key(|(h, _)| *h))
                .map(|(_, u)| u.as_str());
            if let Some(u) = hd_url {
                media::put_video_url(svc, id, true, u).await;
            }
            if let Some(u) = sd_url {
                media::put_video_url(svc, id, false, u).await;
            }
            media::put_video_url(svc, id, hd, &resolved.url).await;
            return Ok(resolved.url);
        }
    }
    media::video_url(svc, id, hd).await
}

/// Start resolving via `r-dlp` as soon as `/v1/video/resolve` answers so the
/// browser's immediate `<video>` and `<audio>` requests find all streams hot.
fn prefetch_video_url(svc: &Arc<Services>, id: &str) {
    if !glyph_server_core::media::valid_video_id(id) {
        return;
    }
    let (svc, id) = (svc.clone(), id.to_string());
    tokio::spawn(async move {
        let _ = video_url(&svc, &id, true).await;
    });
}

/// The app asks for `/internal/audio/<id>` right after a YouTube resolve.
/// Start r-dlp/yt-dlp now: that request then waits on the same per-video gate
/// and finds the URL cached instead of starting the extraction itself.
fn prefetch_audio_url(svc: &Arc<Services>, resolved: &glyph_protocol::ResolveResponse) {
    use glyph_protocol::{PlaybackSource, ProviderId};
    let youtube = matches!(resolved.source, Some(PlaybackSource::Embed { provider: ProviderId::YouTube, .. } | PlaybackSource::Stream { provider: ProviderId::YouTube, .. }));
    let Some(track) = resolved.matched.as_ref().filter(|t| youtube && t.source == ProviderId::YouTube) else { return };
    if !glyph_server_core::media::valid_video_id(&track.id) { return; }
    let (svc, id) = (svc.clone(), track.id.clone());
    tokio::spawn(async move {
        let _ = audio_url(&svc, ProviderId::YouTube, &id).await;
    });
}

/// Checked asynchronously per request, so switching needs no restart
/// without blocking a Tokio worker thread.
async fn companion_disabled() -> bool {
    match COMPANION_OFF.get() {
        Some(p) => tokio::fs::try_exists(p).await.unwrap_or(false),
        None => false,
    }
}

pub async fn run(s: Settings, logs: Arc<LogBuffer>, shutdown: impl Future<Output = ()> + Send + 'static) -> Result<(), String> {
    let _ = COMPANION_OFF.set(companion_off_flag(&s));
    if s.admin_password_hash.is_some() && !glyph_server_core::admin::auth::is_valid_hash(s.admin_password_hash.as_deref().unwrap_or("")) {
        tracing::warn!("admin.password_hash is not a valid Argon2id hash: the admin API stays OFF (run `glyph-server setup`)");
    }
    let server = build_server(&s, logs);
    if !companion_mode() {
        watch_access(server.clone(), s.config_path.clone());
    }
    if let Some(rdlp) = crate::ytdlp_pool::init_rdlp(s.rdlp_path.as_deref()) { tracing::info!("r-dlp: {rdlp}"); }
    if let Some(program) = server.services().config.ytdlp_path.clone() { crate::ytdlp_pool::warm(program); }
    let enabled = server.services().config.enabled_providers();
    if let Some(dir) = &s.web_dir {
        if !dir.join(glyph_server_core::site::web::INDEX).is_file() {
            tracing::warn!("web_dir {} has no index.html: /web stays empty (build it with `npm run build:web` in glyph-apps/glyph-ui)", dir.display());
        }
    }
    let state = AppState { server, trust_proxy: s.trust_proxy, tls: s.tls.is_some(), web_dir: s.web_dir.clone() };
    let app = Router::new().fallback(handle).with_state(state);
    let make = app.into_make_service_with_connect_info::<SocketAddr>();
    let addr: SocketAddr = s
        .bind
        .parse()
        .map_err(|_| format!("`{}` is not a valid address:port (example: 0.0.0.0:8787)", s.bind))?;

    tracing::info!(
        "glyph-server {} listening on {}{} (providers: {}; admin API {})",
        env!("CARGO_PKG_VERSION"),
        if s.tls.is_some() { "https://" } else { "http://" },
        s.bind,
        enabled.iter().map(|p| p.display_name()).collect::<Vec<_>>().join(", "),
        if s.admin_password_hash.is_some() { "on" } else { "off" }
    );

    let handle = axum_server::Handle::new();
    let h2 = handle.clone();
    tokio::spawn(async move {
        shutdown.await;
        h2.graceful_shutdown(Some(std::time::Duration::from_secs(5)));
    });

    match &s.tls {
        None => axum_server::bind(addr).handle(handle).serve(make).await.map_err(|e| bind_error(&s.bind, e)),
        Some(tls) => {
            use rustls_acme::caches::DirCache;
            use rustls_acme::AcmeConfig;
            let mut cfg = AcmeConfig::new([tls.domain.clone()])
                .cache(DirCache::new(tls.cache_dir.clone()))
                .directory_lets_encrypt(!tls.staging);
            if let Some(email) = &tls.email {
                cfg = cfg.contact_push(format!("mailto:{email}"));
            }
            let mut state = cfg.state();
            let acceptor = state.axum_acceptor(state.default_rustls_config());
            tokio::spawn(async move {
                while let Some(ev) = state.next().await {
                    match ev {
                        Ok(ok) => tracing::info!("certificate: {ok:?}"),
                        Err(e) => tracing::error!("certificate error: {e:?} (is port 443 reachable from the internet and does the domain point here?)"),
                    }
                }
            });
            axum_server::bind(addr).acceptor(acceptor).handle(handle).serve(make).await.map_err(|e| bind_error(&s.bind, e))
        }
    }
}

fn bind_error(bind: &str, e: std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::AddrInUse => format!("{bind} is already in use. Stop the other program or choose another port with --bind."),
        std::io::ErrorKind::PermissionDenied => format!(
            "no permission to listen on {bind}. Ports below 1024 need root/administrator rights (or use a higher port behind a proxy)."
        ),
        _ => format!("server error on {bind}: {e}"),
    }
}

const PROXY_HEADERS: [&str; 5] = ["x-forwarded-for", "forwarded", "x-real-ip", "cf-connecting-ip", "cf-ray"];

fn hv<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get(name).and_then(|v| v.to_str().ok())
}

/// (client ip, secure, local)
pub fn transport(headers: &HeaderMap, peer: SocketAddr, trust_proxy: bool, tls: bool) -> (String, bool, bool) {
    let via_proxy = PROXY_HEADERS.iter().any(|n| headers.contains_key(*n));
    let local = peer.ip().is_loopback() && !via_proxy;
    let mut secure = tls;
    let mut ip = peer.ip().to_string();
    // The compatibility switch trusts only a local reverse proxy. A direct
    // remote caller must never select its own IP or claim HTTPS.
    if trust_proxy && peer.ip().is_loopback() {
        if let Some(v) = hv(headers, "cf-connecting-ip").or_else(|| hv(headers, "x-real-ip")) {
            ip = v.trim().to_string();
        } else if let Some(first) = hv(headers, "x-forwarded-for").and_then(|v| v.split(',').next()) {
            if !first.trim().is_empty() {
                ip = first.trim().to_string();
            }
        }
        if hv(headers, "x-forwarded-proto").map(|p| p.eq_ignore_ascii_case("https")).unwrap_or(false)
            || hv(headers, "cf-visitor").map(|v| v.contains("\"https\"")).unwrap_or(false)
        {
            secure = true;
        }
    }
    ip = ip.parse::<std::net::IpAddr>().unwrap_or(peer.ip()).to_string();
    (ip, secure, local)
}

async fn handle(State(st): State<AppState>, ConnectInfo(peer): ConnectInfo<SocketAddr>, req: axum::http::Request<Body>) -> Response {
    let (ip, secure, local) = transport(req.headers(), peer, st.trust_proxy, st.tls);
    let method = match *req.method() {
        HMethod::GET | HMethod::HEAD => Method::Get,
        HMethod::POST => Method::Post,
        HMethod::PUT => Method::Put,
        HMethod::OPTIONS => Method::Options,
        HMethod::PATCH => Method::Patch,
        HMethod::DELETE => Method::Delete,
        _ => Method::Other,
    };
    let target = req.uri().path_and_query().map(|p| p.as_str().to_string()).unwrap_or_else(|| "/".into());
    let path_only = req.uri().path().to_string();
    let log_it = path_only != "/admin/v1/logs";
    let headers: Vec<(String, String)> = req
        .headers()
        .iter()
        .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.as_str().to_string(), v.to_string())))
        .collect();
    let method_s = req.method().to_string();
    let body = match axum::body::to_bytes(req.into_body(), glyph_server_core::server::max_body_bytes(&path_only)).await {
        Ok(b) => b.to_vec(),
        Err(_) => return plain(StatusCode::PAYLOAD_TOO_LARGE, "request body too large"),
    };

    if matches!(path_only.as_str(),"/internal/import"|"/internal/ytdlp"|"/internal/resolve"|"/internal/lyrics"|"/internal/surround"|"/internal/status"
        |"/internal/update/check"|"/internal/update/apply"|"/internal/r-dlp/check"|"/internal/r-dlp/apply")
        || path_only.starts_with("/internal/audio/")
        || path_only.starts_with("/internal/video/") {
        return companion(&st.server, &path_only, &target, &headers, method, &body).await;
    }
    let probe = Request::new(method, &target, headers.clone(), vec![], Some(ip.clone())).with_transport(secure, local);
    if let Err(resp) = st.server.check_access(&probe) {
        let resp = glyph_server_core::site::as_page(glyph_server_core::site::page_lang(&probe), resp);
        let mut out = Response::builder().status(resp.status);
        for (k,v) in &resp.headers { out = out.header(k.as_str(),v.as_str()); }
        return out.body(Body::from(resp.bytes().unwrap_or_default().to_vec())).unwrap();
    }
    if companion_mode() && path_only != "/v1/health" {
        return plain(StatusCode::NOT_FOUND, "not found");
    }
    // The web player: its built files, the app page for page addresses.
    if glyph_server_core::site::web::owns(&path_only) {
        return web_player(st.web_dir.as_deref(), &probe).await;
    }
    // Audio/cover streaming happens here, not in the core router (streamed bytes,
    // byte ranges and provider-side redirects).
    if path_only.starts_with("/v1/audio/") || path_only.starts_with("/v1/download/") {
        return media(&st.server, &target, &headers, method, Some(ip), None).await;
    }
    if path_only.starts_with("/v1/video/youtube/") {
        return video_media(&st.server, &target, &headers, method, Some(ip)).await;
    }
    // A song of a short link as a plain audio file (web player, yt-dlp, curl).
    if glyph_server_core::share::audio_target(&path_only).is_some() {
        return match st.server.share_audio(&probe).await {
            Ok((inner, disposition)) => {
                let target = inner.path.clone();
                let mut out = media(&st.server, &target, &headers, method, Some(ip), inner.share_owner).await;
                if out.status().is_success() {
                    if let Ok(v) = HeaderValue::try_from(disposition.as_str()) {
                        out.headers_mut().insert(HeaderName::from_static("content-disposition"), v);
                    }
                }
                out
            }
            Err(resp) => {
                let mut out = Response::builder().status(StatusCode::from_u16(resp.status).unwrap_or(StatusCode::NOT_FOUND));
                for (k, v) in &resp.headers { out = out.header(k.as_str(), v.as_str()); }
                out.body(Body::from(resp.bytes().unwrap_or_default().to_vec())).unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"))
            }
        };
    }

    let resp = st
        .server
        .handle(Request::new(method, &target, headers, body, Some(ip)).with_transport(secure, local))
        .await;
    if path_only == "/v1/video/resolve" && resp.status == 200 {
        if let Some((_, qs)) = target.split_once('?') {
            if let Some(id) = glyph_server_core::params::Query::parse(qs).get("id") {
                prefetch_video_url(&st.server.services(), id);
            }
        }
    }
    if log_it {
        // Path only: no query (search terms), no client address.
        tracing::info!("{method_s} {path_only} -> {}", resp.status);
    }
    let mut out = Response::builder().status(StatusCode::from_u16(resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR));
    for (k, v) in &resp.headers {
        if let (Ok(k), Ok(v)) = (HeaderName::try_from(k.as_str()), HeaderValue::try_from(v.as_str())) {
            out = out.header(k, v);
        }
    }
    let body = match resp.body {
        CoreBody::Bytes(b) => Body::from(b),
        CoreBody::Stream(s) => Body::from_stream(s.map(|chunk| Ok::<Bytes, Infallible>(Bytes::from(chunk)))),
    };
    out.body(body).unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"))
}

/// `/web/*` from `web_dir` (see `glyph_server_core::site::web`). Without a
/// built player this is the site's 404 page.
async fn web_player(dir: Option<&std::path::Path>, req: &Request) -> Response {
    use glyph_server_core::site::web::{self, Target};
    let missing = || {
        let resp = glyph_server_core::site::as_page(
            glyph_server_core::site::page_lang(req),
            glyph_server_core::Response::error(glyph_server_core::ApiErr::not_found("web player not found")),
        );
        let mut out = Response::builder().status(StatusCode::from_u16(resp.status).unwrap_or(StatusCode::NOT_FOUND));
        for (k, v) in &resp.headers { out = out.header(k.as_str(), v.as_str()); }
        out.body(Body::from(resp.bytes().unwrap_or_default().to_vec())).unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"))
    };
    if req.method != Method::Get {
        return plain(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    }
    let Some(dir) = dir else { return missing() };
    let mut file = match web::target(&req.path) {
        Some(Target::Redirect(to)) => {
            return Response::builder().status(StatusCode::MOVED_PERMANENTLY).header("location", to).body(Body::empty())
                .unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"));
        }
        Some(Target::File(f)) => f,
        None => return missing(),
    };
    let mut bytes = tokio::fs::read(dir.join(&file)).await;
    if bytes.is_err() {
        if let Some(index) = web::fallback(&file) {
            file = index.to_string();
            bytes = tokio::fs::read(dir.join(&file)).await;
        }
    }
    let Ok(bytes) = bytes else { return missing() };
    let mut out = Response::builder().status(StatusCode::OK);
    for (k, v) in web::headers(&file) { out = out.header(k, v); }
    out.body(Body::from(bytes)).unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "response build failed"))
}

/// Largest audio payload we hand out (a long mix in M4A/AAC).
const MAX_AUDIO_BYTES: u64 = 32 * 1024 * 1024;
/// Largest video payload we stream through (music video MP4).
const MAX_VIDEO_BYTES: u64 = 200 * 1024 * 1024;

/// Concurrency cap for audio transfers, so a few long tracks cannot exhaust
/// the machine (yt-dlp runs here too).
fn audio_slots() -> &'static Arc<tokio::sync::Semaphore> {
    static SLOTS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    SLOTS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(8)))
}

/// `(provider, id)` of a media path; `None` for anything that is not a
/// well-formed `/v1/audio/<provider>/<id>` or `/v1/download/<provider>/<id>`.
fn audio_target(path: &str) -> Option<(glyph_protocol::ProviderId, String)> {
    let (prefix, id) = if let Some(rest) = path.strip_prefix("/v1/audio/") {
        ("/v1/audio/", rest)
    } else {
        ("/v1/download/", path.strip_prefix("/v1/download/")?)
    };
    debug_assert!(path.starts_with(prefix));
    let (provider, id) = id.split_once('/')?;
    if !glyph_server_core::media::valid_id(id) {
        return None;
    }
    let provider = serde_json::from_value::<glyph_protocol::ProviderId>(serde_json::Value::String(provider.into())).ok()?;
    Some((provider, id.to_string()))
}

/// `/v1/audio/{provider}/{id}` and `/v1/download/{provider}/{id}` for our own
/// clients: the provider URL is resolved here (yt-dlp for YouTube) and the
/// bytes are streamed through, so nothing short-lived ever reaches the app.
/// `share_owner`: played through that account's short link (`/p/<id>/audio/<n>`).
async fn media(server: &Server, path: &str, headers: &[(String, String)], method: Method, ip: Option<String>, share_owner: Option<String>) -> Response {
    use glyph_server_core::media;
    if !matches!(method, Method::Get) {
        return plain(StatusCode::METHOD_NOT_ALLOWED, "GET required");
    }
    let svc = server.services();
    let mut request = Request::new(method, path, headers.to_vec(), vec![], ip);
    request.share_owner = share_owner;
    if let Err(e) = server.admit(&request, true).await {
        let r = glyph_server_core::Response::error(e);
        let mut out = Response::builder().status(r.status);
        for (k, v) in &r.headers { out = out.header(k.as_str(), v.as_str()); }
        return out.body(Body::from(r.bytes().unwrap_or_default().to_vec())).unwrap();
    }
    let path = path.split('?').next().unwrap_or(path);
    let is_download = path.starts_with("/v1/download/");
    let Some((provider, id)) = audio_target(path) else {
        return plain(StatusCode::BAD_REQUEST, "invalid audio path");
    };
    if provider == glyph_protocol::ProviderId::YouTube {
        if let Some(raw) = request.query.get("quality") {
            let Some(variant) = media::AudioVariant::parse(raw) else { return plain(StatusCode::BAD_REQUEST,"invalid audio quality"); };
            // High already means the best original source. Keep standalone
            // playback working without FFmpeg; lower bitrates need encoding.
            if variant != media::AudioVariant::High {
                let Ok(permit)=audio_slots().clone().try_acquire_owned() else { return plain(StatusCode::TOO_MANY_REQUESTS,"busy, retry later"); };
                let response=companion_variant(&svc,&id,variant,permit,false).await;
                if response.status()!=StatusCode::OK {return response;}
                let range=headers.iter().find(|(k,_)|k=="range").map(|(_,v)|v.as_str());
                return slice_variant(response,range).await;
            }
        }
    }
    let url = if is_download && provider != glyph_protocol::ProviderId::YouTube {
        match media::download_url(&svc, provider, &id).await {
            Ok(Some(u)) => u,
            _ => return plain(StatusCode::FORBIDDEN, "download not allowed for this track"),
        }
    } else {
        match audio_url(&svc, provider, &id).await {
            Ok(u) => u,
            Err(_) => return plain(StatusCode::BAD_GATEWAY, "audio source unavailable"),
        }
    };
    let range = headers.iter().find(|(k, _)| k == "range").map(|(_, v)| v.as_str());
    let Ok(permit) = audio_slots().clone().try_acquire_owned() else {
        return plain(StatusCode::TOO_MANY_REQUESTS, "busy, retry later");
    };
    let mut permit = Some(permit);
    let out = fetch_upstream_audio(&url, range, &mut permit).await;
    if provider == glyph_protocol::ProviderId::YouTube {
        return retry_stale_youtube(&svc, &id, range, out, &mut permit).await;
    }
    out
}

/// A cached YouTube URL the upstream refuses is dropped and resolved again once.
async fn retry_stale_youtube(
    svc: &glyph_server_core::Services,
    id: &str,
    range: Option<&str>,
    out: Response,
    permit: &mut Option<tokio::sync::OwnedSemaphorePermit>,
) -> Response {
    if !matches!(out.status().as_u16(), 403 | 404) {
        return out;
    }
    glyph_server_core::media::forget_audio_url(svc, id).await;
    match audio_url(svc, glyph_protocol::ProviderId::YouTube, id).await {
        Ok(url) => fetch_upstream_audio(&url, range, permit).await,
        Err(_) => out,
    }
}

/// `/v1/video/youtube/{id}`: streams a YouTube MP4 video with Range support.
async fn video_media(server: &Server, path: &str, headers: &[(String, String)], method: Method, ip: Option<String>) -> Response {
    use glyph_server_core::media;
    if !matches!(method, Method::Get) {
        return plain(StatusCode::METHOD_NOT_ALLOWED, "GET required");
    }
    let svc = server.services();
    let request = Request::new(method, path, headers.to_vec(), vec![], ip);
    if let Err(e) = server.admit(&request, true).await {
        let r = glyph_server_core::Response::error(e);
        let mut out = Response::builder().status(r.status);
        for (k, v) in &r.headers { out = out.header(k.as_str(), v.as_str()); }
        return out.body(Body::from(r.bytes().unwrap_or_default().to_vec())).unwrap();
    }
    let Some(id) = request.path.strip_prefix("/v1/video/youtube/").filter(|id| media::valid_video_id(id)) else {
        return plain(StatusCode::BAD_REQUEST, "invalid video path");
    };
    let hd = request.query.get("stream") == Some("hd");
    let url = match video_url(&svc, id, hd).await {
        Ok(u) => u,
        Err(_) => return plain(StatusCode::BAD_GATEWAY, "video source unavailable"),
    };
    let range = headers.iter().find(|(k, _)| k == "range").map(|(_, v)| v.as_str());
    let Ok(permit) = audio_slots().clone().try_acquire_owned() else {
        return plain(StatusCode::TOO_MANY_REQUESTS, "busy, retry later");
    };
    let mut permit = Some(permit);
    let out = fetch_upstream_media(&url, range, MAX_VIDEO_BYTES, true, &mut permit).await;
    if matches!(out.status().as_u16(), 403 | 404 | 502) {
        media::forget_video_url(&svc, id, hd).await;
        if let Ok(fresh) = video_url(&svc, id, hd).await {
            return fetch_upstream_media(&fresh, range, MAX_VIDEO_BYTES, true, &mut permit).await;
        }
    }
    out
}

/// Streams one audio response from the provider. Byte ranges are forwarded
/// upstream, so a seek only costs the requested bytes.
/// Full `googlevideo.com` fetches are read in 1 MiB ranges because YouTube
/// throttles non-ranged single-GET audio streams to ~25-35 KB/s.
/// The permit moves into the body only on success, so a retry can reuse it.
async fn fetch_upstream_audio(url: &str, range: Option<&str>, permit: &mut Option<tokio::sync::OwnedSemaphorePermit>) -> Response {
    fetch_upstream_media(url, range, MAX_AUDIO_BYTES, false, permit).await
}

async fn fetch_upstream_media(url: &str, range: Option<&str>, max_bytes: u64, expect_video: bool, permit: &mut Option<tokio::sync::OwnedSemaphorePermit>) -> Response {
    const GOOGLEVIDEO_CHUNK: u64 = 1024 * 1024;
    // Match r-dlp's client User-Agent on googlevideo.com so YouTube answers
    // directly with 206 Partial Content instead of adding a 302 redirect RTT.
    const GOOGLEVIDEO_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
    // Fetch on the extraction host: YouTube signatures can be bound to its IP.
    static CLIENT: std::sync::OnceLock<Result<reqwest::Client, reqwest::Error>> = std::sync::OnceLock::new();
    let client = match CLIENT.get_or_init(|| reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .read_timeout(std::time::Duration::from_secs(20))
        .timeout(std::time::Duration::from_secs(300))
        .pool_idle_timeout(std::time::Duration::from_secs(90))
        .tcp_keepalive(Some(std::time::Duration::from_secs(60)))
        .http2_keep_alive_interval(Some(std::time::Duration::from_secs(30)))
        .http2_keep_alive_while_idle(true)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() < 5 && attempt.url().scheme() == "https" && attempt.url().host_str().is_some_and(|h| h.ends_with(".googlevideo.com")) { attempt.follow() } else { attempt.stop() }
        })).build())
    {
        Ok(c) => c,
        Err(_) => return plain(StatusCode::INTERNAL_SERVER_ERROR, "audio client unavailable"),
    };
    let explicit_range = range.filter(|r| r.len() <= 64 && r.starts_with("bytes="));
    let is_googlevideo = url::Url::parse(url).ok().is_some_and(|u| u.host_str().is_some_and(|h| h.ends_with(".googlevideo.com")));
    let chunked_googlevideo = explicit_range.is_none() && is_googlevideo;
    let mut req = client.get(url).header("accept-encoding", "identity");
    if is_googlevideo {
        req = req.header("user-agent", GOOGLEVIDEO_UA);
    }
    if let Some(r) = explicit_range {
        req = req.header("range", r);
    } else if chunked_googlevideo {
        req = req.header("range", format!("bytes=0-{}", GOOGLEVIDEO_CHUNK - 1));
    }
    let resp = match req.send().await {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            let raw_status = r.status().as_u16();
            tracing::warn!(status = raw_status, expect_video, "upstream media denied request");
            let status = match raw_status {
                401 | 403 | 404 => StatusCode::from_u16(raw_status).unwrap_or(StatusCode::BAD_GATEWAY),
                _ => StatusCode::BAD_GATEWAY,
            };
            return plain(status, "audio upstream denied the request");
        }
        Err(err) => {
            tracing::warn!(error = %err, expect_video, "upstream media fetch failed");
            return plain(StatusCode::BAD_GATEWAY, "audio upstream unavailable");
        }
    };
    let content_type = resp
        .headers()
        .get("content-type")
        .cloned()
        .unwrap_or(HeaderValue::from_static("application/octet-stream"));
    let allowed_ct = content_type.to_str().is_ok_and(|c| {
        if expect_video {
            c.starts_with("video/") || c.starts_with("application/octet-stream")
        } else {
            c.starts_with("audio/") || c.starts_with("video/") || c.starts_with("application/octet-stream")
        }
    });
    if !allowed_ct {
        return plain(
            StatusCode::BAD_GATEWAY,
            if expect_video { "upstream did not return video" } else { "upstream did not return audio" },
        );
    }
    let validators: Vec<_> = ["etag", "last-modified"].into_iter().filter_map(|key|
        resp.headers().get(key).cloned().map(|value| (key, value))).collect();

    if chunked_googlevideo && resp.status() == reqwest::StatusCode::PARTIAL_CONTENT {
        let Some((first_start, first_end, full_total)) = resp
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .and_then(|h| {
                let (bounds, total) = h.strip_prefix("bytes ")?.split_once('/')?;
                let (a, b) = bounds.split_once('-')?;
                let (a, b, t) = (a.parse::<u64>().ok()?, b.parse::<u64>().ok()?, total.parse::<u64>().ok()?);
                (a == 0 && a <= b && b < t).then_some((a, b, t))
            })
        else {
            return plain(StatusCode::BAD_GATEWAY, "invalid upstream content range");
        };
        if full_total > max_bytes {
            return plain(StatusCode::PAYLOAD_TOO_LARGE, "full media object exceeds size limit");
        }
        let mut out = Response::builder()
            .status(StatusCode::OK)
            .header("content-type", content_type)
            .header("cache-control", "no-store")
            .header("accept-ranges", "bytes")
            .header("content-length", full_total);
        for (key, value) in validators { out = out.header(key, value); }
        let permit = permit.take();
        let next_start = first_end + 1;
        // Reuse the resolved edge URL and User-Agent so subsequent chunks do
        // not pay an extra 302 redirect RTT on googlevideo.com.
        let url_owned = resp.url().to_string();
        let client_clone = client.clone();
        let first_stream = resp.bytes_stream().map(move |chunk| {
            chunk.map_err(|_| std::io::Error::other("audio transfer failed"))
        });
        let rest_ranges: Vec<(u64, u64)> = if next_start < full_total {
            (next_start..full_total)
                .step_by(GOOGLEVIDEO_CHUNK as usize)
                .map(|s| (s, (s + GOOGLEVIDEO_CHUNK).min(full_total) - 1))
                .collect()
        } else {
            Vec::new()
        };
        let rest = futures::stream::iter(rest_ranges)
            .map(move |(from, to)| {
                let client = client_clone.clone();
                let url = url_owned.clone();
                async move {
                    let resp = client
                        .get(&url)
                        .header("accept-encoding", "identity")
                        .header("user-agent", GOOGLEVIDEO_UA)
                        .header("range", format!("bytes={from}-{to}"))
                        .send()
                        .await
                        .map_err(|_| std::io::Error::other("audio transfer failed"))?;
                    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
                        return Err(std::io::Error::other("upstream range denied"));
                    }
                    let want = (to - from + 1) as usize;
                    let bytes = resp.bytes().await.map_err(|_| std::io::Error::other("audio transfer failed"))?;
                    if bytes.len() != want {
                        return Err(std::io::Error::other("short upstream range"));
                    }
                    Ok(bytes)
                }
            })
            .buffered(2);
        let mut received = first_start;
        let combined = first_stream.chain(rest).map(move |chunk| {
            let _ = &permit;
            let chunk = chunk?;
            received += chunk.len() as u64;
            if received > full_total {
                return Err(std::io::Error::other("audio exceeded expected size"));
            }
            Ok(chunk)
        });
        return out.body(Body::from_stream(combined)).unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "audio transfer failed"));
    }

    let total = resp.content_length();
    if resp.status() == reqwest::StatusCode::PARTIAL_CONTENT {
        match resp.headers().get("content-range").and_then(|v| v.to_str().ok()).and_then(glyph_server_core::media::content_range_total) {
            Some(size) if size <= max_bytes => {},
            Some(_) => return plain(StatusCode::PAYLOAD_TOO_LARGE, "full media object exceeds size limit"),
            None => return plain(StatusCode::BAD_GATEWAY, "invalid upstream content range"),
        }
    }
    if total.is_some_and(|n| n > max_bytes) {
        return plain(StatusCode::PAYLOAD_TOO_LARGE, "media too large");
    }
    let content_range = resp.headers().get("content-range").cloned();
    let partial = resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
    let mut out = Response::builder()
        .status(if partial { StatusCode::PARTIAL_CONTENT } else { StatusCode::OK })
        .header("content-type", content_type)
        .header("cache-control", "no-store")
        .header("accept-ranges", "bytes");
    for (key, value) in validators { out = out.header(key, value); }
    if let Some(n) = total {
        out = out.header("content-length", n);
    }
    if let Some(cr) = content_range {
        out = out.header("content-range", cr);
    }
    let permit = permit.take();
    let mut received = 0u64;
    let stream = resp.bytes_stream().map(move |chunk| {
        let _ = &permit;
        let chunk = chunk.map_err(|_| std::io::Error::other("audio transfer failed"))?;
        received += chunk.len() as u64;
        if received > max_bytes {
            return Err(std::io::Error::other("media too large"));
        }
        Ok(chunk)
    });
    out.body(Body::from_stream(stream)).unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, "audio transfer failed"))
}

fn companion_env_token(role: glyph_server_core::companion_auth::Role) -> Option<String> {
    use glyph_server_core::companion_auth::{self, Role};
    let read = |var: &str| {
        std::env::var(var)
            .ok()
            .filter(|t| t.len() >= companion_auth::MIN_TOKEN_LEN)
    };
    #[cfg(test)]
    {
        return match role {
            Role::Service => read("YTDLP_SERVICE_TOKEN"),
            Role::Admin => read("COMPANION_ADMIN_TOKEN"),
        };
    }
    #[cfg(not(test))]
    {
        static SERVICE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        static ADMIN: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        match role {
            Role::Service => SERVICE.get_or_init(|| read("YTDLP_SERVICE_TOKEN")).clone(),
            Role::Admin => ADMIN.get_or_init(|| read("COMPANION_ADMIN_TOKEN")).clone(),
        }
    }
}

fn companion_signed_only() -> bool {
    let read = || {
        std::env::var("GLYPH_COMPANION_SIGNED_ONLY")
            .is_ok_and(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
    };
    #[cfg(test)]
    {
        return read();
    }
    #[cfg(not(test))]
    {
        static SIGNED_ONLY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *SIGNED_ONLY.get_or_init(read)
    }
}

/// Who may call a companion path: a request signed with the role's secret
/// (`companion_auth`), or, for service paths while `GLYPH_COMPANION_SIGNED_ONLY`
/// is unset, the older plain bearer token.
fn companion_authorized(path: &str, target: &str, headers: &[(String, String)], method: &str, body: &[u8]) -> Result<(), StatusCode> {
    use glyph_server_core::companion_auth::{self, Role};
    let role = companion_auth::role_of(path);
    let token = companion_env_token(role).ok_or(StatusCode::NOT_FOUND)?;
    let one = |name: &str| {
        let mut values = headers.iter().filter(|(k, _)| k == name).map(|(_, v)| v.as_str());
        let first = values.next();
        if values.next().is_some() { None } else { first }
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    if let Some(sig) = one(companion_auth::SIGNATURE_HEADER) {
        companion_auth::verify(&token, method, target, body, one, now).map_err(|_| StatusCode::UNAUTHORIZED)?;
        static SEEN: std::sync::OnceLock<std::sync::Mutex<companion_auth::ReplayGuard>> = std::sync::OnceLock::new();
        let fresh = SEEN.get_or_init(Default::default).lock().map(|mut g| g.first_use(sig, now)).unwrap_or(false);
        return if fresh { Ok(()) } else { Err(StatusCode::UNAUTHORIZED) };
    }
    let signed_only = companion_signed_only();
    if role == Role::Admin || signed_only {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let expected = format!("Bearer {token}");
    let supplied = one("authorization").map(str::as_bytes).unwrap_or_default();
    let mut diff = expected.len() ^ supplied.len();
    for (i,b) in expected.bytes().enumerate() { diff |= usize::from(b ^ supplied.get(i).copied().unwrap_or(0)); }
    if diff != 0 { return Err(StatusCode::UNAUTHORIZED); }
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::warn!("companion: the Worker sent the plain bearer token; deploy the current Worker, then set GLYPH_COMPANION_SIGNED_ONLY=1");
    }
    Ok(())
}

/// Optional, private companion for the Worker. No arbitrary URLs or tool arguments.
async fn companion(server: &Server, path: &str, target: &str, headers: &[(String, String)], method: Method, body: &[u8]) -> Response {
    use glyph_server_core::media::{valid_command, CommandRequest, CommandResponse};
    let method_name = if method == Method::Get { "GET" } else if method == Method::Post { "POST" } else { "OTHER" };
    match companion_authorized(path, target, headers, method_name, body) {
        Ok(()) => {}
        Err(StatusCode::NOT_FOUND) => return json_err(StatusCode::NOT_FOUND, glyph_errors::codes::GX_SRV_002, "not found"),
        Err(_) => return json_err(StatusCode::UNAUTHORIZED, glyph_errors::codes::GX_CMP_004, "unauthorized"),
    }
    // Management remains reachable while extraction is paused. Credentials
    // above are always checked before probing tools or installing anything.
    if path == "/internal/status" {
        if method != Method::Get {return plain(StatusCode::METHOD_NOT_ALLOWED,"GET required");}
        let svc=server.services();
        let status=crate::diagnostics::snapshot_with(svc.config.ytdlp_path.as_deref(),!companion_disabled().await).await;
        return Response::builder().header("content-type","application/json").header("cache-control","no-store")
            .body(Body::from(serde_json::to_vec(&status).unwrap())).unwrap();
    }
    if let Some((rdlp,apply)) = match path {
        "/internal/update/check" => Some((false,false)), "/internal/update/apply" => Some((false,true)),
        "/internal/r-dlp/check" => Some((true,false)), "/internal/r-dlp/apply" => Some((true,true)), _ => None,
    } {
        if method != Method::Post {return plain(StatusCode::METHOD_NOT_ALLOWED,"POST required");}
        static MANAGEMENT: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
        let Ok(_permit)=MANAGEMENT.get_or_init(||tokio::sync::Semaphore::new(1)).try_acquire() else {return plain(StatusCode::TOO_MANY_REQUESTS,"maintenance already running");};
        let settings=crate::settings::Settings::resolve(Default::default(),None,crate::settings::default_config_path());
        return match crate::diagnostics::maintenance(&settings.update_repo,rdlp,apply).await {
            Ok(result) => Response::builder().header("content-type","application/json").header("cache-control","no-store")
                .body(Body::from(serde_json::to_vec(&result).unwrap())).unwrap(),
            Err(error) => plain(StatusCode::BAD_GATEWAY,&error),
        };
    }
    // Switched off with `glyph-server companion off` (only the Worker, which
    // holds the token, learns about it).
    if companion_disabled().await { return plain(StatusCode::FORBIDDEN, "companion disabled"); }
    static SLOTS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    // Resolves mostly wait on provider APIs; their yt-dlp steps still pass
    // the command slots below.
    static RESOLVE_SLOTS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    static LYRICS_SLOTS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    let slots = if path.starts_with("/internal/audio/") { audio_slots() }
        else if path == "/internal/import" {
            static IMPORT_SLOTS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
            IMPORT_SLOTS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(8)))
        }
        else if path == "/internal/resolve" { RESOLVE_SLOTS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(16))) }
        else if path == "/internal/lyrics" || path == "/internal/surround" { LYRICS_SLOTS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(16))) }
        else { SLOTS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(4))) };
    let Ok(_permit) = slots.clone().try_acquire_owned() else { return plain(StatusCode::TOO_MANY_REQUESTS, "busy, retry later") };
    let svc = server.services();
    if let Some(id) = path.strip_prefix("/internal/audio/") {
        if method != Method::Get || !glyph_server_core::media::valid_video_id(id) { return plain(StatusCode::BAD_REQUEST, "invalid video request"); }
        if let Some((_, quality)) = headers.iter().find(|(k,_)| k == "x-glyph-audio-quality") {
            let Some(variant) = glyph_server_core::media::AudioVariant::parse(quality) else { return plain(StatusCode::BAD_REQUEST, "invalid audio quality"); };
            let background = headers.iter().any(|(k,v)| k == "x-glyph-audio-background" && v == "1");
            if background {
                // Finish bounded preparation even when the Worker's short
                // background-request lifetime ends. Output remains cached for
                // its next attempt instead of restarting the full download.
                let (svc, id) = (svc.clone(), id.to_string());
                return tokio::spawn(async move { companion_variant(&svc, &id, variant, _permit, true).await })
                    .await.unwrap_or_else(|_| plain(StatusCode::BAD_GATEWAY, "background encoder failed"));
            }
            return companion_variant(&svc, id, variant, _permit, background).await;
        }
        let url = match audio_url(&svc, glyph_protocol::ProviderId::YouTube, id).await {
            Ok(u) => u,
            Err(err) => {
                tracing::warn!(%id, error = ?err, "companion audio URL lookup failed");
                return plain(StatusCode::BAD_GATEWAY, "audio lookup failed");
            }
        };
        let mut permit = Some(_permit);
        let range = headers.iter().find(|(k, _)| k == "range").map(|(_, v)| v.as_str());
        let out = fetch_upstream_audio(&url, range, &mut permit).await;
        return retry_stale_youtube(&svc, id, range, out, &mut permit).await;
    }
    if let Some(id) = path.strip_prefix("/internal/video/") {
        if method != Method::Get || !glyph_server_core::media::valid_video_id(id) {
            return plain(StatusCode::BAD_REQUEST, "invalid video request");
        }
        let hd = target.split_once('?').map(|(_, q)| glyph_server_core::params::Query::parse(q).get("stream") == Some("hd")).unwrap_or(false);
        let url = match video_url(&svc, id, hd).await {
            Ok(u) => u,
            Err(err) => {
                tracing::warn!(%id, hd, error = ?err, "companion video URL lookup failed");
                return plain(StatusCode::BAD_GATEWAY, "video lookup failed");
            }
        };
        let mut permit = Some(_permit);
        let range = headers.iter().find(|(k, _)| k == "range").map(|(_, v)| v.as_str());
        let out = fetch_upstream_media(&url, range, MAX_VIDEO_BYTES, true, &mut permit).await;
        if matches!(out.status().as_u16(), 403 | 404 | 502) {
            glyph_server_core::media::forget_video_url(&svc, id, hd).await;
            if let Ok(fresh) = video_url(&svc, id, hd).await {
                return fetch_upstream_media(&fresh, range, MAX_VIDEO_BYTES, true, &mut permit).await;
            }
        }
        return out;
    }
    if method != Method::Post { return plain(StatusCode::METHOD_NOT_ALLOWED, "POST required"); }
    if path == "/internal/import" {
        let Ok(req) = serde_json::from_slice::<glyph_server_core::import::PageRequest>(body) else { return plain(StatusCode::BAD_REQUEST, "invalid import request") };
        let result = tokio::time::timeout(std::time::Duration::from_secs(50), import_jobs::page(&svc, &req)).await;
        return match result {
            Ok(Ok(page)) => Response::builder().header("content-type", "application/json").header("cache-control", "no-store").body(Body::from(serde_json::to_vec(&page).unwrap())).unwrap(),
            Ok(Err(e)) => plain(StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_GATEWAY), &e.body.message),
            Err(_) => plain(StatusCode::GATEWAY_TIMEOUT, "import timed out; retry later"),
        };
    }
    if path == "/internal/lyrics" {
        // LRCLIB rate-limits Cloudflare egress; this machine may ask instead.
        let Ok(query) = serde_json::from_slice::<glyph_server_core::LyricsQuery>(body) else { return plain(StatusCode::BAD_REQUEST, "invalid lyrics request") };
        if query.title.trim().is_empty() || query.artist.trim().is_empty() { return plain(StatusCode::BAD_REQUEST, "title and artist required"); }
        let lookup = glyph_server_core::providers::lrclib::lyrics(&svc, &query.title, &query.artist, query.album.as_deref(), query.duration_ms).await;
        let body = match lookup {
            Ok(Some(l)) => serde_json::to_vec(&l).unwrap(),
            // The Worker caches this as "no lyrics" for this song.
            Ok(None) => return plain(StatusCode::NOT_FOUND, "no lyrics"),
            // Ask the Worker's own lookup as a last resort instead of hiding trouble.
            Err(_) => return plain(StatusCode::SERVICE_UNAVAILABLE, "lyrics upstream failed"),
        };
        return Response::builder().header("content-type", "application/json").header("cache-control", "no-store").body(Body::from(body)).unwrap();
    }
    if path == "/internal/surround" {
        // Spatial check for the Worker: one r-dlp player call per video.
        #[derive(serde::Deserialize)]
        struct SurroundReq { id: String }
        let Ok(req) = serde_json::from_slice::<SurroundReq>(body) else { return plain(StatusCode::BAD_REQUEST, "invalid surround request") };
        if !glyph_server_core::media::valid_video_id(&req.id) { return plain(StatusCode::BAD_REQUEST, "invalid video id"); }
        return match svc.cmds.surround(&req.id).await {
            Some(Ok(channels)) => Response::builder().header("content-type", "application/json").header("cache-control", "no-store")
                .body(Body::from(serde_json::json!({"channels": channels}).to_string())).unwrap(),
            Some(Err(_)) => plain(StatusCode::BAD_GATEWAY, "surround check failed"),
            // No r-dlp here: the Worker falls back to yt-dlp.
            None => plain(StatusCode::NOT_IMPLEMENTED, "r-dlp missing"),
        };
    }
    if path == "/internal/resolve" {
        // The Worker's whole resolve miss path runs here (CPU-limited there).
        let Ok(req) = serde_json::from_slice::<glyph_protocol::ResolveRequest>(body) else { return plain(StatusCode::BAD_REQUEST, "invalid resolve request") };
        if req.track.title.trim().is_empty() || req.track.artist.trim().is_empty() { return plain(StatusCode::BAD_REQUEST, "title and artist required"); }
        let resolved = glyph_server_core::resolver::resolve(&svc, req).await;
        prefetch_audio_url(&svc, &resolved);
        let body = serde_json::to_vec(&resolved).unwrap();
        return Response::builder().header("content-type", "application/json").header("cache-control", "no-store").body(Body::from(body)).unwrap();
    }
    let Ok(command) = serde_json::from_slice::<CommandRequest>(body) else { return plain(StatusCode::BAD_REQUEST, "invalid command") };
    if !valid_command(&command.args) { return plain(StatusCode::BAD_REQUEST, "command denied"); }
    let Some(bin) = svc.config.ytdlp_path.as_deref() else { return plain(StatusCode::SERVICE_UNAVAILABLE, "yt-dlp missing") };
    match svc.cmds.run(bin, &command.args, 20_000).await {
        Ok(bytes) if bytes.len() <= 4 * 1024 * 1024 => {
            let Ok(stdout) = String::from_utf8(bytes) else { return plain(StatusCode::BAD_GATEWAY, "invalid output") };
            let body = serde_json::to_vec(&CommandResponse { stdout }).unwrap();
            Response::builder().header("content-type", "application/json").header("cache-control", "no-store").body(Body::from(body)).unwrap()
        }
        _ => plain(StatusCode::BAD_GATEWAY, "yt-dlp failed"),
    }
}

type VariantCache = std::collections::VecDeque<(String,std::time::Instant,Bytes)>;
fn variant_cache() -> &'static std::sync::Mutex<VariantCache> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<VariantCache>>=std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}
fn variant_response(bytes:Bytes) -> Response {
    Response::builder().header("content-type","audio/mp4").header("content-length",bytes.len())
        .header("cache-control","no-store").header("accept-ranges","bytes").body(Body::from(bytes)).unwrap()
}
async fn slice_variant(response:Response,range:Option<&str>) -> Response {
    let Some(range)=range else{return response;};
    let Ok(bytes)=axum::body::to_bytes(response.into_body(),MAX_AUDIO_BYTES as usize).await else{return plain(StatusCode::BAD_GATEWAY,"audio unavailable");};
    let total=bytes.len() as u64;
    let Some((start,end))=glyph_server_core::media::byte_range(range,total) else {
        return Response::builder().status(416).header("content-range",format!("bytes */{total}")).body(Body::empty()).unwrap();
    };
    let mut out=variant_response(bytes.slice(start as usize..=end as usize));
    *out.status_mut()=StatusCode::PARTIAL_CONTENT;
    out.headers_mut().insert("content-range",format!("bytes {start}-{end}/{total}").parse().unwrap());
    out
}

mod variant_stream;
use variant_stream::companion_variant;
mod import_jobs;

fn json_err(status: StatusCode, code: &'static str, msg: &str) -> Response {
    let body = serde_json::json!({ "error": msg, "code": code }).to_string();
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap()
}

fn plain(status: StatusCode, msg: &str) -> Response {
    use glyph_errors::codes;
    let code = match status {
        StatusCode::BAD_REQUEST => codes::GX_SRV_001,
        StatusCode::UNAUTHORIZED => codes::GX_AUTH_001,
        StatusCode::FORBIDDEN => codes::GX_AUTH_019,
        StatusCode::NOT_FOUND => codes::GX_SRV_002,
        StatusCode::METHOD_NOT_ALLOWED => codes::GX_SRV_003,
        StatusCode::PAYLOAD_TOO_LARGE => codes::GX_SRV_004,
        StatusCode::RANGE_NOT_SATISFIABLE => codes::GX_SRV_022,
        StatusCode::TOO_MANY_REQUESTS => codes::GX_SRV_005,
        StatusCode::BAD_GATEWAY => {
            if msg.contains("audio") || msg.contains("video") || msg.contains("range") {
                codes::GX_SRV_021
            } else {
                codes::GX_SRV_011
            }
        }
        StatusCode::SERVICE_UNAVAILABLE => codes::GX_SRV_009,
        StatusCode::GATEWAY_TIMEOUT => codes::GX_CMP_007,
        _ => codes::GX_SRV_012,
    };
    json_err(status, code, msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn url_resolution_coalesces_duplicates_but_runs_different_songs_in_parallel() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Commands { calls: AtomicUsize, barrier: Option<tokio::sync::Barrier> }
        #[async_trait::async_trait]
        impl glyph_server_core::CommandRunner for Commands {
            async fn run(&self, _: &str, _: &[String], _: u64) -> Result<Vec<u8>, glyph_server_core::CommandError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if let Some(barrier) = &self.barrier { barrier.wait().await; }
                else { tokio::time::sleep(std::time::Duration::from_millis(30)).await; }
                Ok(b"https://test.googlevideo.com/audio\n".to_vec())
            }
        }
        let settings = Settings::resolve(Default::default(), None, "test-nonexistent.toml".into());
        let base = build_server(&settings, LogBuffer::new()).services();
        let mut config = base.config.clone(); config.ytdlp_path = Some("fake-yt-dlp".into());
        let commands = Arc::new(Commands { calls: AtomicUsize::new(0), barrier: None });
        let mut svc = Services { http: base.http.clone(), cache: Arc::new(LruDiskCache::new(16, None)),
            limiter: base.limiter.clone(), rt: base.rt.clone(), config, cmds: commands.clone() };
        let (a,b) = tokio::join!(audio_url(&svc, glyph_protocol::ProviderId::YouTube, "sametest001"),
            audio_url(&svc, glyph_protocol::ProviderId::YouTube, "sametest001"));
        assert_eq!(a.unwrap(), b.unwrap());
        assert_eq!(commands.calls.load(Ordering::SeqCst), 1);
        let commands = Arc::new(Commands { calls: AtomicUsize::new(0), barrier: Some(tokio::sync::Barrier::new(2)) });
        svc.cmds = commands.clone();
        let (a,b) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(audio_url(&svc, glyph_protocol::ProviderId::YouTube, "parallel001"),
                audio_url(&svc, glyph_protocol::ProviderId::YouTube, "parallel002"))
        }).await.expect("different videos must not share one global extraction lock");
        assert!(a.is_ok() && b.is_ok());
        assert_eq!(commands.calls.load(Ordering::SeqCst), 2);
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(HeaderName::try_from(*k).unwrap(), HeaderValue::try_from(*v).unwrap());
        }
        h
    }

    #[tokio::test]
    async fn companion_never_exposes_public_audio_routes() {
        struct Restore(Option<String>);
        impl Drop for Restore { fn drop(&mut self) { match &self.0 { Some(v) => std::env::set_var("YTDLP_SERVICE_TOKEN",v), None => std::env::remove_var("YTDLP_SERVICE_TOKEN") } } }
        let _restore = Restore(std::env::var("YTDLP_SERVICE_TOKEN").ok());
        struct RestoreAdmin(Option<String>);
        impl Drop for RestoreAdmin { fn drop(&mut self) { match &self.0 { Some(v) => std::env::set_var("COMPANION_ADMIN_TOKEN",v), None => std::env::remove_var("COMPANION_ADMIN_TOKEN") } } }
        let _restore_admin = RestoreAdmin(std::env::var("COMPANION_ADMIN_TOKEN").ok());
        std::env::remove_var("COMPANION_ADMIN_TOKEN");
        std::env::remove_var("GLYPH_COMPANION_SIGNED_ONLY");
        let token = "test-companion-secret-with-at-least-32-characters";
        let admin = "test-admin-secret-with-at-least-32-characters";
        std::env::set_var("YTDLP_SERVICE_TOKEN",token);
        let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        let signed = |secret: &str, method: &str, path: &str, body: &'static str| {
            let mut b = axum::http::Request::builder().uri(path).method(method);
            for (k, v) in glyph_server_core::companion_auth::sign(secret, method, path, body.as_bytes(), now()) { b = b.header(k, v); }
            b.body(Body::from(body)).unwrap()
        };
        let settings = Settings::resolve(Default::default(), None, "test-nonexistent.toml".into());
        let state = AppState { server: build_server(&settings,LogBuffer::new()),trust_proxy:false,tls:false,web_dir:None };
        // Companion mode must retain URL metadata between range requests.
        // The old NoCache implementation discarded this immediately.
        let cache = state.server.services().cache.clone();
        cache.put("ytaudio:v1:abcdefghijk", b"resolved-url".to_vec(), 60).await;
        assert_eq!(cache.get("ytaudio:v1:abcdefghijk").await, Some(b"resolved-url".to_vec()));
        let peer = "127.0.0.1:5000".parse().unwrap();
        for path in ["/v1/audio/youtube/abcdefghijk", "/v1/download/jamendo/42", "/v1/search?q=test"] {
            let request = axum::http::Request::builder().uri(path).body(Body::empty()).unwrap();
            assert_eq!(handle(State(state.clone()),ConnectInfo(peer),request).await.status(),StatusCode::NOT_FOUND,"{path}");
        }
        let request = axum::http::Request::builder().uri("/v1/health").body(Body::empty()).unwrap();
        assert_eq!(handle(State(state.clone()),ConnectInfo(peer),request).await.status(),StatusCode::OK);
        let request = axum::http::Request::builder().uri("/internal/ytdlp").method("POST").body(Body::from("{}" )).unwrap();
        assert_eq!(handle(State(state.clone()),ConnectInfo(peer),request).await.status(),StatusCode::UNAUTHORIZED);
        // Management needs its own secret; without one it does not exist.
        for path in ["/internal/status","/internal/update/apply","/internal/r-dlp/apply"] {
            let request=axum::http::Request::builder().uri(path).method("POST").header("authorization",format!("Bearer {token}")).body(Body::empty()).unwrap();
            assert_eq!(handle(State(state.clone()),ConnectInfo(peer),request).await.status(),StatusCode::NOT_FOUND,"{path}");
        }
        // Signed service requests pass; replayed or wrongly keyed ones do not.
        assert_eq!(handle(State(state.clone()),ConnectInfo(peer),signed(token,"POST","/internal/ytdlp","{}")).await.status(),StatusCode::BAD_REQUEST);
        let (once, _) = signed(token,"POST","/internal/lyrics","{}").into_parts();
        let replay = || { let mut b = axum::http::Request::builder().uri("/internal/lyrics").method("POST"); for (k,v) in once.headers.iter() { b = b.header(k, v); } b.body(Body::from("{}")).unwrap() };
        assert_eq!(handle(State(state.clone()),ConnectInfo(peer),replay()).await.status(),StatusCode::BAD_REQUEST);
        assert_eq!(handle(State(state.clone()),ConnectInfo(peer),replay()).await.status(),StatusCode::UNAUTHORIZED,"replay");
        assert_eq!(handle(State(state.clone()),ConnectInfo(peer),signed("wrong-secret-with-at-least-32-characters!","POST","/internal/ytdlp","{}")).await.status(),StatusCode::UNAUTHORIZED);
        std::env::set_var("COMPANION_ADMIN_TOKEN",admin);
        assert_eq!(handle(State(state.clone()),ConnectInfo(peer),signed(token,"GET","/internal/status","")).await.status(),StatusCode::UNAUTHORIZED,"the service secret cannot manage");
        let request=axum::http::Request::builder().uri("/internal/status").header("authorization",format!("Bearer {admin}")).body(Body::empty()).unwrap();
        assert_eq!(handle(State(state.clone()),ConnectInfo(peer),request).await.status(),StatusCode::UNAUTHORIZED,"management needs a signed request");
        let request = axum::http::Request::builder().uri("/internal/ytdlp").method("POST").header("authorization",format!("Bearer {token}")).body(Body::from("{}" )).unwrap();
        assert_eq!(handle(State(state.clone()),ConnectInfo(peer),request).await.status(),StatusCode::BAD_REQUEST);

        let request = axum::http::Request::builder().uri("/internal/import").method("POST").body(Body::from("{}" )).unwrap();
        assert_eq!(handle(State(state.clone()),ConnectInfo(peer),request).await.status(),StatusCode::UNAUTHORIZED);
        let bad_import = serde_json::json!({"url":"http://127.0.0.1/private","offset":0}).to_string();
        let request = axum::http::Request::builder().uri("/internal/import").method("POST").header("authorization",format!("Bearer {token}")).body(Body::from(bad_import)).unwrap();
        assert_eq!(handle(State(state.clone()),ConnectInfo(peer),request).await.status(),StatusCode::BAD_REQUEST);

        // `/internal/lyrics` follows the same private contract: token required,
        // title and artist must be present; bad input never reaches LRCLIB.
        let request = axum::http::Request::builder().uri("/internal/lyrics").method("POST").body(Body::from("{}" )).unwrap();
        assert_eq!(handle(State(state.clone()),ConnectInfo(peer),request).await.status(),StatusCode::UNAUTHORIZED);
        let request = axum::http::Request::builder().uri("/internal/lyrics").method("POST").header("authorization",format!("Bearer {token}")).body(Body::from("{}" )).unwrap();
        assert_eq!(handle(State(state.clone()),ConnectInfo(peer),request).await.status(),StatusCode::BAD_REQUEST);
        let blank = serde_json::json!({"title":"  ","artist":"A"}).to_string();
        let request = axum::http::Request::builder().uri("/internal/lyrics").method("POST").header("authorization",format!("Bearer {token}")).body(Body::from(blank)).unwrap();
        assert_eq!(handle(State(state.clone()),ConnectInfo(peer),request).await.status(),StatusCode::BAD_REQUEST);

        // `glyph-server companion off`: 403 for the Worker, `on` restores it.
        let flag = std::env::temp_dir().join(format!("glyph-companion-off-{}", std::process::id()));
        let flag = COMPANION_OFF.get_or_init(|| flag).clone();
        std::fs::write(&flag, b"off\n").unwrap();
        let authed = || axum::http::Request::builder().uri("/internal/ytdlp").method("POST").header("authorization",format!("Bearer {token}")).body(Body::from("{}" )).unwrap();
        assert_eq!(handle(State(state.clone()),ConnectInfo(peer),authed()).await.status(),StatusCode::FORBIDDEN);
        let response=handle(State(state.clone()),ConnectInfo(peer),signed(admin,"GET","/internal/status","")).await;
        assert_eq!(response.status(),StatusCode::OK);
        let status: glyph_server_core::admin::types::CompanionStatus=serde_json::from_slice(&axum::body::to_bytes(response.into_body(),65536).await.unwrap()).unwrap();
        assert!(!status.enabled && !status.ready,"status remains reachable while extraction is paused");
        std::fs::remove_file(&flag).unwrap();
        assert_eq!(handle(State(state.clone()),ConnectInfo(peer),authed()).await.status(),StatusCode::BAD_REQUEST);
        // Once every Worker signs, the plain token is refused.
        std::env::set_var("GLYPH_COMPANION_SIGNED_ONLY","1");
        assert_eq!(handle(State(state.clone()),ConnectInfo(peer),authed()).await.status(),StatusCode::UNAUTHORIZED);
        assert_eq!(handle(State(state),ConnectInfo(peer),signed(token,"POST","/internal/ytdlp","{}")).await.status(),StatusCode::BAD_REQUEST);
        std::env::remove_var("GLYPH_COMPANION_SIGNED_ONLY");
    }

    #[test]
    fn media_paths_are_parsed_strictly() {
        use glyph_protocol::ProviderId;
        assert_eq!(audio_target("/v1/audio/youtube/abcdefghijk"), Some((ProviderId::YouTube, "abcdefghijk".into())));
        assert_eq!(audio_target("/v1/download/jamendo/42"), Some((ProviderId::Jamendo, "42".into())));
        for bad in [
            "/v1/audio/youtube",
            "/v1/audio/youtube/../../etc/passwd",
            "/v1/audio/nosuchprovider/1",
            "/v1/audio//1",
            "/v1/audio/youtube/abc%2Fdef",
        ] {
            assert_eq!(audio_target(bad), None, "{bad}");
        }
    }

    #[test]
    fn transport_proxy_headers_and_local_detection() {
        let lo: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let remote: SocketAddr = "203.0.113.7:5000".parse().unwrap();
        assert_eq!(transport(&headers(&[]), lo, false, false), ("127.0.0.1".into(), false, true));
        assert_eq!(transport(&headers(&[]), remote, false, false), ("203.0.113.7".into(), false, false));
        // A tunnel/proxy on localhost must not make remote callers "local".
        let h = headers(&[("x-forwarded-for", "198.51.100.1"), ("x-forwarded-proto", "https")]);
        assert_eq!(transport(&h, lo, true, false), ("198.51.100.1".into(), true, false));
        // Forwarded headers are ignored without trust_proxy or from non-loopback peers.
        let h_spoof = headers(&[("x-forwarded-for", "1.1.1.1"), ("x-forwarded-proto", "https")]);
        assert_eq!(transport(&h_spoof, remote, false, false), ("203.0.113.7".into(), false, false));
        assert_eq!(transport(&h_spoof, remote, true, false), ("203.0.113.7".into(), false, false));
        let invalid = headers(&[("x-forwarded-for", "not-an-ip")]);
        assert_eq!(transport(&invalid, "127.0.0.1:1".parse().unwrap(), true, false).0, "127.0.0.1");
        assert!(transport(&headers(&[]), remote, false, true).1);
        let cf = headers(&[("cf-connecting-ip", "9.9.9.9"), ("cf-visitor", "{\"scheme\":\"https\"}")]);
        assert_eq!(transport(&cf, "127.0.0.1:1".parse().unwrap(), true, false), ("9.9.9.9".into(), true, false));
    }
    #[tokio::test]
    async fn encoded_variant_ranges_use_the_selected_representation() {
        let response=slice_variant(variant_response(Bytes::from_static(b"abcdefghij")),Some("bytes=3-5")).await;
        assert_eq!(response.status(),StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()["content-range"],"bytes 3-5/10");
        assert_eq!(response.headers()["content-length"],"3");
        assert_eq!(axum::body::to_bytes(response.into_body(),100).await.unwrap(),Bytes::from_static(b"def"));
        let response=slice_variant(variant_response(Bytes::from_static(b"abc")),Some("bytes=9-10")).await;
        assert_eq!(response.status(),StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(response.headers()["content-range"],"bytes */3");
    }

}
