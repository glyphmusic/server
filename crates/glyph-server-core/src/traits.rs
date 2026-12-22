//! Seams between the core and the host platform.
//!
//! On `wasm32` the futures are `?Send` (JS values are not `Send`); on every
//! other target they are `Send` so axum/tokio can drive them.

use crate::config::Config;
use std::future::Future;
use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
pub trait MaybeSendSync: Send + Sync {}
#[cfg(not(target_arch = "wasm32"))]
impl<T: Send + Sync + ?Sized> MaybeSendSync for T {}
#[cfg(target_arch = "wasm32")]
pub trait MaybeSendSync {}
#[cfg(target_arch = "wasm32")]
impl<T: ?Sized> MaybeSendSync for T {}

#[cfg(not(target_arch = "wasm32"))]
pub type BoxStream<T> = futures::stream::BoxStream<'static, T>;
#[cfg(target_arch = "wasm32")]
pub type BoxStream<T> = futures::stream::LocalBoxStream<'static, T>;

#[cfg(not(target_arch = "wasm32"))]
pub type BoxFut<T> = futures::future::BoxFuture<'static, T>;
#[cfg(target_arch = "wasm32")]
pub type BoxFut<T> = futures::future::LocalBoxFuture<'static, T>;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn boxed_fut<T>(f: impl Future<Output = T> + Send + 'static) -> BoxFut<T> {
    Box::pin(f)
}
#[cfg(target_arch = "wasm32")]
pub(crate) fn boxed_fut<T>(f: impl Future<Output = T> + 'static) -> BoxFut<T> {
    Box::pin(f)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn boxed_stream<T>(s: impl futures::Stream<Item = T> + Send + 'static) -> BoxStream<T> {
    Box::pin(s)
}
#[cfg(target_arch = "wasm32")]
pub(crate) fn boxed_stream<T>(s: impl futures::Stream<Item = T> + 'static) -> BoxStream<T> {
    Box::pin(s)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Put,
    Get,
    Post,
    Options,
    Patch,
    Delete,
    Other,
}

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

impl HttpRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self { method: Method::Get, url: url.into(), headers: Vec::new(), body: None }
    }

    pub fn post_form(url: impl Into<String>, fields: &[(&str, &str)]) -> Self {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields.iter().copied())
            .finish();
        Self {
            method: Method::Post,
            url: url.into(),
            headers: vec![("content-type".into(), "application/x-www-form-urlencoded".into())],
            body: Some(body.into_bytes()),
        }
    }

    pub fn header(mut self, k: &str, v: impl Into<String>) -> Self {
        self.headers.push((k.to_string(), v.into()));
        self
    }
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Opaque transport failure. Implementations must NOT put the request URL in
/// the message (URLs can carry API keys).
#[derive(Debug, Clone)]
pub struct HttpError(pub String);

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for HttpError {}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
pub trait HttpClient: MaybeSendSync {
    async fn send(&self, req: HttpRequest) -> Result<HttpResponse, HttpError>;
}

/// Key/value cache with per-entry TTL (seconds). Best effort: a miss is always
/// acceptable and write errors are swallowed by the implementation.
#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
pub trait Cache: MaybeSendSync {
    async fn get(&self, key: &str) -> Option<Vec<u8>>;
    async fn put(&self, key: &str, value: Vec<u8>, ttl_s: u64);
    /// Optional statistics (native only).
    async fn stats(&self) -> Option<CacheStats> {
        None
    }
    /// Drop cached data (admin keys such as lockouts survive). False = unsupported.
    async fn clear(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CacheStats {
    pub entries: u64,
    pub hits: u64,
    pub misses: u64,
    pub disk_entries: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateDecision {
    Allowed,
    Limited { retry_after_s: u64 },
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
pub trait RateLimiter: MaybeSendSync {
    /// Count one hit for `key`; allow at most `limit` hits per `window_s`.
    async fn check(&self, key: &str, limit: u32, window_s: u64) -> RateDecision;
    /// Like [`check`](Self::check), for counters most requests hit: may be
    /// approximate where exact counting costs a database write per request.
    /// Not for sign-in attempts or budgets.
    async fn check_often(&self, key: &str, limit: u32, window_s: u64) -> RateDecision {
        self.check(key, limit, window_s).await
    }
    /// Administrative recovery must remain usable when database growth stops.
    async fn check_admin(&self, key: &str, limit: u32, window_s: u64) -> RateDecision {
        self.check(key, limit, window_s).await
    }
    /// Read a temporary abuse lockout without extending it.
    async fn blocked(&self, key: &str) -> Option<u64>;
    /// Record a rejected request; repeated violations trigger a temporary ban.
    async fn penalize(&self, key: &str);
    /// Lift temporary abuse lockouts/strikes whose `token_hash("ban:{k}")` or
    /// `token_hash("strikes:{k}")` is listed in `hashes`.
    async fn unblock_hashes(&self, _hashes: &[String]) {}
    /// Check `(quota_key, principal, limit)` rules in order for `window_s`.
    /// Returns `Err((true, retry_after_s, principal))` if `principal` is
    /// blocked, or `Err((false, retry_after_s, principal))` if rate-limited.
    async fn admit_rules(&self, rules: &[(String, String, u32)], window_s: u64) -> Result<(), (bool, u64, String)> {
        self.admit_rules_checked(rules, window_s, true).await
    }
    /// Same as [`admit_rules`](Self::admit_rules), but when `penalize` is false
    /// hitting the window cap returns `429 rate_limited` without recording
    /// strikes toward a temporary global lockout. Existing bans still apply.
    async fn admit_rules_checked(&self, rules: &[(String, String, u32)], window_s: u64, penalize: bool) -> Result<(), (bool, u64, String)> {
        for (quota_key, principal, limit) in rules {
            if let Some(retry) = self.blocked(principal).await {
                return Err((true, retry, principal.clone()));
            }
            if let RateDecision::Limited { retry_after_s } = self.check(quota_key, *limit, window_s).await {
                if penalize {
                    self.penalize(principal).await;
                    if let Some(retry) = self.blocked(principal).await {
                        return Err((true, retry, principal.clone()));
                    }
                }
                return Err((false, retry_after_s, principal.clone()));
            }
        }
        Ok(())
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
pub trait Runtime: MaybeSendSync {
    fn now_ms(&self) -> u64;
    async fn sleep(&self, ms: u64);
    /// Runs `work` after the answer went out where the platform allows it
    /// (Workers `waitUntil`, a Tokio task); otherwise right away.
    async fn defer(&self, work: Deferred) {
        work.await;
    }
    /// Runs CPU-bound work off the async worker pool where supported (Tokio
    /// `spawn_blocking` on native; inline on single-threaded WASM).
    async fn run_blocking(&self, work: Box<dyn FnOnce() -> Option<Vec<u8>> + Send>) -> Option<Vec<u8>> {
        work()
    }
}

/// Work for [`Runtime::defer`].
#[cfg(not(target_arch = "wasm32"))]
pub type Deferred = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>>;
/// Work for [`Runtime::defer`].
#[cfg(target_arch = "wasm32")]
pub type Deferred = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'static>>;

/// Why a helper program could not be run. Display strings are safe to send
/// to clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandError {
    /// The platform has no process support (Workers) or the binary is missing.
    Unavailable,
    Timeout,
    /// The program ran and failed (non-zero exit or unreadable output).
    Failed,
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
pub trait CommandRunner: MaybeSendSync {
    /// Run `program` with `args`, capture stdout and give up after `timeout_ms`.
    async fn run(&self, program: &str, args: &[String], timeout_ms: u64) -> Result<Vec<u8>, CommandError>;

    /// Resolve a song on the companion machine instead of here: the Worker's
    /// CPU budget cannot afford several provider searches per request.
    /// `None` = no companion or it failed; resolve locally.
    async fn resolve(&self, _req: &glyph_protocol::ResolveRequest, _prefetch_audio: bool) -> Option<glyph_protocol::ResolveResponse> {
        None
    }

    /// Imports must stay off the Worker's CPU budget. Failure is explicit;
    /// callers must not restart the provider traversal inside the Worker.
    async fn import_page(&self, _req: &crate::import::PageRequest) -> Option<Result<crate::import::PageResponse, crate::ApiErr>> {
        None
    }

    /// Look lyrics up on the companion machine. Cloudflare egress is
    /// rate-limited by LRCLIB, so the Worker asks this machine (home
    /// connection) first and only falls back to its own lookup on `None`.
    async fn lyrics(&self, _query: &LyricsQuery) -> Option<LyricsLookup> {
        None
    }

    /// Channels of the video's best multichannel AAC-LC stream (2 = stereo)
    /// through r-dlp: one player call, far faster than a yt-dlp dump.
    /// `None` = no r-dlp here (or too old); the caller uses yt-dlp.
    async fn surround(&self, _video_id: &str) -> Option<Result<u8, CommandError>> {
        None
    }
}

/// Lyrics request passed to the companion (`POST /internal/lyrics`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LyricsQuery {
    pub title: String,
    pub artist: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// What the companion answered. `None` from the trait means "no companion or
/// it failed"; [`LyricsLookup::None`] is a definitive "this song has no lyrics".
#[derive(Debug, Clone)]
pub enum LyricsLookup {
    Found(glyph_protocol::LyricsResponse),
    None,
}

/// Used where no process can be spawned (Cloudflare Workers).
pub struct NoCommands;

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
impl CommandRunner for NoCommands {
    async fn run(&self, _program: &str, _args: &[String], _timeout_ms: u64) -> Result<Vec<u8>, CommandError> {
        Err(CommandError::Unavailable)
    }
}

/// Everything a request handler needs.
#[derive(Clone)]
pub struct Services {
    pub http: Arc<dyn HttpClient>,
    pub cache: Arc<dyn Cache>,
    pub limiter: Arc<dyn RateLimiter>,
    pub rt: Arc<dyn Runtime>,
    /// Helper programs (yt-dlp); `NoCommands` where there are none.
    pub cmds: Arc<dyn CommandRunner>,
    pub config: Config,
}

/// Run `fut`, giving up after `ms` milliseconds. When both finish in the
/// same poll the future wins, so a fast answer never loses to a sleep that
/// also completed (the test runtime's instant sleep relies on this).
pub async fn with_timeout<T>(rt: &dyn Runtime, ms: u64, fut: impl Future<Output = T>) -> Option<T> {
    let mut fut = Box::pin(fut);
    let mut sleep = Box::pin(rt.sleep(ms));
    std::future::poll_fn(|cx| {
        if let std::task::Poll::Ready(v) = fut.as_mut().poll(cx) {
            return std::task::Poll::Ready(Some(v));
        }
        if let std::task::Poll::Ready(()) = sleep.as_mut().poll(cx) {
            return std::task::Poll::Ready(None);
        }
        std::task::Poll::Pending
    })
    .await
}
