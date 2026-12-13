//! Mocks for unit tests.

use crate::cache::MemoryCache;
use crate::config::{Config, Secrets};
use crate::ratelimit::MemoryRateLimiter;
use crate::traits::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub struct MockRuntime {
    now: AtomicU64,
    /// When true, `sleep` completes immediately (to trigger timeouts).
    pub instant_sleep: std::sync::atomic::AtomicBool,
}

impl MockRuntime {
    pub fn advance(&self, ms: u64) {
        self.now.fetch_add(ms, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl Runtime for MockRuntime {
    fn now_ms(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
    async fn sleep(&self, _ms: u64) {
        if !self.instant_sleep.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
    }
}

/// Routes: first rule whose `needle` is contained in the URL wins.
#[derive(Default)]
pub struct MockHttp {
    pub rules: Mutex<Vec<(String, u16, String)>>,
    pub calls: Mutex<Vec<String>>,
    pub last_headers: Mutex<Vec<(String, String)>>,
    /// URLs containing this never answer (for timeout tests).
    pub hang_on: Mutex<Option<String>>,
}

impl MockHttp {
    pub fn on(&self, needle: &str, status: u16, body: &str) -> &Self {
        self.rules.lock().unwrap().push((needle.into(), status, body.into()));
        self
    }
    pub fn call_count(&self, needle: &str) -> usize {
        self.calls.lock().unwrap().iter().filter(|u| u.contains(needle)).count()
    }
}

#[async_trait::async_trait]
impl HttpClient for MockHttp {
    async fn send(&self, req: HttpRequest) -> Result<HttpResponse, HttpError> {
        self.calls.lock().unwrap().push(req.url.clone());
        *self.last_headers.lock().unwrap() = req.headers.clone();
        let hang = self.hang_on.lock().unwrap().clone();
        if let Some(h) = hang {
            if req.url.contains(&h) {
                std::future::pending::<()>().await;
            }
        }
        let rules = self.rules.lock().unwrap();
        for (needle, status, body) in rules.iter() {
            if req.url.contains(needle.as_str()) {
                return Ok(HttpResponse { status: *status, body: body.clone().into_bytes() });
            }
        }
        Ok(HttpResponse { status: 404, body: b"{}".to_vec() })
    }
}

/// Helper programs (yt-dlp). Rules are matched against the joined arguments;
/// the first hit wins, unmatched calls behave like a program printing `{}`.
#[derive(Default)]
pub struct MockCommands {
    pub rules: Mutex<Vec<(String, String)>>,
    pub calls: Mutex<Vec<String>>,
    /// Argument substring for which the program is reported as missing.
    pub missing: Mutex<Option<String>>,
    /// Argument substring for a transient extraction failure.
    pub failed: Mutex<Option<String>>,
    /// Lyrics answer of the mocked companion: unset = no companion at all,
    /// `Some(None)` = "this song has no lyrics".
    pub lyrics_answer: Mutex<Option<Option<glyph_protocol::LyricsResponse>>>,
    /// r-dlp surround answers by video id; empty = no r-dlp.
    pub surround: Mutex<Vec<(String, u8)>>,
}

impl MockCommands {
    /// Makes the mocked companion answer lyrics with `answer` (`None` = it
    /// knows the song has none). Without a call there is no companion.
    pub fn companion_lyrics(&self, answer: Option<glyph_protocol::LyricsResponse>) -> &Self {
        *self.lyrics_answer.lock().unwrap() = Some(answer);
        self
    }
}

impl MockCommands {
    pub fn on(&self, needle: &str, stdout: &str) -> &Self {
        self.rules.lock().unwrap().push((needle.into(), stdout.into()));
        self
    }

    pub fn call_count(&self, needle: &str) -> usize {
        self.calls.lock().unwrap().iter().filter(|c| c.contains(needle)).count()
    }
}

#[async_trait::async_trait]
impl CommandRunner for MockCommands {
    async fn run(&self, program: &str, args: &[String], _timeout_ms: u64) -> Result<Vec<u8>, CommandError> {
        let joined = args.join(" ");
        self.calls.lock().unwrap().push(format!("{program} {joined}"));
        if self.failed.lock().unwrap().as_deref().is_some_and(|m| joined.contains(m)) {
            return Err(CommandError::Failed);
        }
        if self.missing.lock().unwrap().as_deref().is_some_and(|m| joined.contains(m)) {
            return Err(CommandError::Unavailable);
        }
        let rules = self.rules.lock().unwrap();
        for (needle, out) in rules.iter() {
            if joined.contains(needle.as_str()) {
                return Ok(out.clone().into_bytes());
            }
        }
        Ok(b"{}".to_vec())
    }

    async fn surround(&self, video_id: &str) -> Option<Result<u8, CommandError>> {
        let known = self.surround.lock().unwrap();
        if known.is_empty() {
            return None;
        }
        self.calls.lock().unwrap().push(format!("r-dlp surround {video_id}"));
        Some(Ok(known.iter().find(|(id, _)| id == video_id).map(|(_, c)| *c).unwrap_or(2)))
    }

    async fn lyrics(&self, _query: &LyricsQuery) -> Option<LyricsLookup> {
        let guard = self.lyrics_answer.lock().unwrap();
        match guard.as_ref()? {
            Some(l) => Some(LyricsLookup::Found(l.clone())),
            None => Some(LyricsLookup::None),
        }
    }
}

pub struct Harness {
    pub http: Arc<MockHttp>,
    pub cmds: Arc<MockCommands>,
    pub rt: Arc<MockRuntime>,
    pub svc: Arc<Services>,
}

pub fn all_secrets() -> Secrets {
    Secrets {
        youtube_api_key: Some("YT_SECRET_KEY".into()),
        jamendo_client_id: Some("JAM_SECRET".into()),
        soundcloud_client_id: Some("SC_ID".into()),
        soundcloud_client_secret: Some("SC_SECRET".into()),
        spotify_client_id: Some("SP_ID".into()),
        spotify_client_secret: Some("SP_SECRET".into()),
        lastfm_api_key: Some("LF_SECRET".into()),
    }
}

pub fn harness(secrets: Secrets) -> Harness {
    let http = Arc::new(MockHttp::default());
    let cmds = Arc::new(MockCommands::default());
    let rt = Arc::new(MockRuntime::default());
    let cache: Arc<dyn Cache> = Arc::new(MemoryCache::new(rt.clone(), 1000));
    let svc = Arc::new(Services {
        http: http.clone(),
        cache,
        limiter: Arc::new(MemoryRateLimiter::new(rt.clone())),
        rt: rt.clone(),
        cmds: cmds.clone(),
        config: Config::new(secrets),
    });
    Harness { http, cmds, rt, svc }
}

/// Like [`harness`], but with yt-dlp available (YouTube search on).
pub fn harness_with_ytdlp(secrets: Secrets) -> Harness {
    let h = harness(secrets);
    let mut config = h.svc.config.clone();
    config.ytdlp_path = Some("yt-dlp".into());
    let svc = Arc::new(Services {
        http: h.svc.http.clone(),
        cache: h.svc.cache.clone(),
        limiter: h.svc.limiter.clone(),
        rt: h.svc.rt.clone(),
        cmds: h.svc.cmds.clone(),
        config,
    });
    Harness { http: h.http, cmds: h.cmds, rt: h.rt, svc }
}

pub fn track(id: &str, source: glyph_protocol::ProviderId, title: &str, artist: &str, secs: u64) -> glyph_protocol::Track {
    glyph_protocol::Track {
        id: id.into(),
        source,
        title: title.into(),
        artist: artist.into(),
        album: None,
        duration_ms: Some(secs * 1000),
        cover_url: None,
        isrc: None,
        permalink: None,
        external_ids: Default::default(),
        explicit: false,
        explicit_rating: None,
        popularity: None,
    }
}

pub fn test_user(id: &str, handle: &str) -> crate::accounts::store::User {
    crate::accounts::store::User {
        id: id.into(),
        handle: handle.into(),
        created_at: 1,
        device_limit: 5,
        device_limit_set: 0,
        rev: 0,
        purged_rev: 0,
        recovery_hash: "r".into(),
        handle_changed_at: 0,
        pw_salt: None,
        pw_hash: None,
    }
}
