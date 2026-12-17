//! Native implementations of the core traits.

use async_trait::async_trait;
use glyph_server_core::traits::CacheStats;
use glyph_server_core::{
    Cache, CommandError, CommandRunner, HttpClient, HttpError, HttpRequest, HttpResponse, Method, Runtime,
};
use lru::LruCache;
use sha2::{Digest, Sha256};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Bounds concurrent CPU/memory-intensive blocking jobs (such as cover image
/// decoding) so bursts cannot saturate Tokio's blocking pool or spike RAM.
fn blocking_limit() -> &'static Arc<tokio::sync::Semaphore> {
    static SEM: OnceLock<Arc<tokio::sync::Semaphore>> = OnceLock::new();
    SEM.get_or_init(|| {
        let permits = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 4))
            .unwrap_or(4);
        Arc::new(tokio::sync::Semaphore::new(permits))
    })
}

pub struct TokioRuntime;

#[async_trait]
impl Runtime for TokioRuntime {
    fn now_ms(&self) -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
    }
    async fn sleep(&self, ms: u64) {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
    async fn defer(&self, work: glyph_server_core::Deferred) {
        tokio::spawn(work);
    }
    async fn run_blocking(&self, work: Box<dyn FnOnce() -> Option<Vec<u8>> + Send>) -> Option<Vec<u8>> {
        // Move the owned permit into the blocking closure so cancelling the
        // awaiting HTTP future never releases the permit while decoding runs.
        let permit = blocking_limit().clone().acquire_owned().await.ok()?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        })
        .await
        .ok()
        .flatten()
    }
}

pub struct ReqwestClient {
    client: reqwest::Client,
}

impl ReqwestClient {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::custom(|a| {
                // An open redirect on an allowed host must not reach this
                // machine or its network.
                if a.previous().len() >= 10 || a.url().host().is_some_and(|h| private_host(&h)) {
                    a.stop()
                } else {
                    a.follow()
                }
            }))
            .build()
            .expect("failed to build HTTP client");
        Self { client }
    }
}

#[async_trait]
impl HttpClient for ReqwestClient {
    async fn send(&self, r: HttpRequest) -> Result<HttpResponse, HttpError> {
        // reqwest errors embed the URL (and thus API keys): drop all detail.
        let fail = |_: reqwest::Error| HttpError("request failed".into());
        let mut b = match r.method {
            Method::Post => self.client.post(&r.url),
            _ => self.client.get(&r.url),
        };
        for (k, v) in &r.headers {
            b = b.header(k, v);
        }
        if let Some(body) = r.body {
            b = b.body(body);
        }
        let mut resp = b.send().await.map_err(fail)?;
        let status = resp.status().as_u16();
        // Never hold a huge answer in memory (a hostile file on an allowed host).
        if resp.content_length().is_some_and(|n| n > MAX_RESPONSE_BYTES as u64) {
            return Err(HttpError("response too large".into()));
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(fail)? {
            if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(HttpError("response too large".into()));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(HttpResponse { status, body })
    }
}

/// Upper bound for one buffered upstream answer.
const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

/// Loopback, private, link-local and similar addresses (and `localhost`).
fn private_host(h: &url::Host<&str>) -> bool {
    use std::net::IpAddr;
    let ip = match h {
        url::Host::Domain(d) => {
            let d = d.trim_end_matches('.').to_ascii_lowercase();
            return d == "localhost" || d.ends_with(".localhost") || d.ends_with(".local") || d.ends_with(".internal");
        }
        url::Host::Ipv4(v4) => IpAddr::V4(*v4),
        url::Host::Ipv6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(*v6)),
    };
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified() || v4.is_broadcast()
            || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xfe00) == 0xfc00 || (v6.segments()[0] & 0xffc0) == 0xfe80,
    }
}

/// Spawns helper programs (yt-dlp) and captures their stdout. stderr is
/// drained into a sink so a chatty tool cannot fill its pipe buffer.
pub struct TokioCommands;

fn fast_audio_args(args: &[String]) -> Option<Vec<String>> {
    if !glyph_server_core::media::valid_command(args)
        || args.get(3).map(String::as_str) != Some("--get-url")
        || args.get(6).map(String::as_str) != Some(glyph_server_core::media::AUDIO_FORMAT)
    {
        return None;
    }
    let mut fast = args.to_vec();
    let separator = fast.iter().position(|a| a == "--")?;
    // Audio-only direct files do not need video manifests or next-page data.
    fast.splice(separator..separator, ["--extractor-args".into(), "youtube:skip=hls,dash;player_skip=initial_data".into()]);
    Some(fast)
}

fn fast_video_request(args: &[String]) -> Option<(&str, u32)> {
    if !glyph_server_core::media::valid_command(args)
        || args.get(3).map(String::as_str) != Some("--get-url")
    {
        return None;
    }
    let max_h = match args.get(6).map(String::as_str) {
        Some(glyph_server_core::media::VIDEO_HD_FORMAT) => 720,
        Some(glyph_server_core::media::VIDEO_MUXED_FORMAT) => 360,
        _ => return None,
    };
    let id = args.last()?.strip_prefix("https://www.youtube.com/watch?v=")?;
    Some((id, max_h))
}

pub(crate) fn usable_audio_url(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else { return false; };
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let Some(line) = lines.next() else { return false; };
    if lines.next().is_some() { return false; }
    url::Url::parse(line).is_ok_and(|url| url.scheme() == "https" && url.host_str().is_some_and(|host| host.ends_with(".googlevideo.com")))
}

#[cfg(test)]
mod audio_command_tests {
    use super::*;
    #[test]
    fn fast_path_is_only_for_fixed_audio_commands() {
        let mk = |fmt: &str| -> Vec<String> {
            ["--ignore-config", "--no-warnings", "--no-playlist-reverse", "--get-url", "--no-playlist", "-f", fmt, "--", "https://www.youtube.com/watch?v=abcdefghijk"]
                .into_iter()
                .map(str::to_string)
                .collect()
        };
        let args = mk(glyph_server_core::media::AUDIO_FORMAT);
        let fast = fast_audio_args(&args).unwrap();
        assert_eq!(&fast[7..9], &["--extractor-args", "youtube:skip=hls,dash;player_skip=initial_data"]);
        assert_eq!(&fast[9..], &args[7..]);
        assert!(fast_video_request(&args).is_none());

        // Video commands must NEVER enter the audio-only r-dlp fast path.
        let hd_args = mk(glyph_server_core::media::VIDEO_HD_FORMAT);
        assert!(fast_audio_args(&hd_args).is_none());
        assert_eq!(fast_video_request(&hd_args), Some(("abcdefghijk", 720)));

        let sd_args = mk(glyph_server_core::media::VIDEO_MUXED_FORMAT);
        assert!(fast_audio_args(&sd_args).is_none());
        assert_eq!(fast_video_request(&sd_args), Some(("abcdefghijk", 360)));

        let mut metadata = args.clone(); metadata[3] = "--dump-json".into();
        assert!(fast_audio_args(&metadata).is_none());
        assert!(usable_audio_url(b"https://a.googlevideo.com/audio\n"));
        assert!(!usable_audio_url(b"https://example.com/audio\n"));
        assert!(!usable_audio_url(b"https://a.googlevideo.com/a\nhttps://a.googlevideo.com/b\n"));
    }
}

#[async_trait]
impl CommandRunner for TokioCommands {
    async fn run(&self, program: &str, args: &[String], timeout_ms: u64) -> Result<Vec<u8>, CommandError> {
        let started = std::time::Instant::now();
        if fast_audio_args(args).is_some() && super::ytdlp_pool::enabled() {
            if let Some(id) = args.last().and_then(|url| url.strip_prefix("https://www.youtube.com/watch?v=")) {
                if let Ok(Ok(output)) = tokio::time::timeout(Duration::from_millis(timeout_ms.min(15_000)), super::ytdlp_pool::resolve(program, id)).await {
                    return Ok(output);
                }
            }
        }
        if let Some((id, max_h)) = fast_video_request(args) {
            if super::ytdlp_pool::enabled() {
                if let Ok(Ok(resolved)) = tokio::time::timeout(
                    Duration::from_millis(timeout_ms.min(10_000)),
                    super::ytdlp_pool::resolve_video(program, id, max_h),
                ).await {
                    return Ok(format!("{}\n", resolved.url).into_bytes());
                }
            }
        }
        if let Some(fast) = fast_audio_args(args) {
            let remaining = timeout_ms.saturating_sub(started.elapsed().as_millis() as u64);
            if let Ok(output) = Self::run_once(program, &fast, remaining.min(15_000)).await {
                if usable_audio_url(&output) { return Ok(output); }
            }
        }
        let remaining = timeout_ms.saturating_sub(started.elapsed().as_millis() as u64);
        if remaining == 0 { return Err(CommandError::Timeout); }
        Self::run_once(program, args, remaining).await
    }

    async fn surround(&self, video_id: &str) -> Option<Result<u8, CommandError>> {
        if !glyph_server_core::media::valid_video_id(video_id) || super::ytdlp_pool::rdlp_path().is_none() {
            return None;
        }
        match tokio::time::timeout(Duration::from_secs(10), super::ytdlp_pool::surround(video_id)).await {
            Ok(Err(CommandError::Unavailable)) => None,
            Ok(result) => Some(result),
            Err(_) => Some(Err(CommandError::Timeout)),
        }
    }
}

impl TokioCommands {
    pub(crate) async fn run_once(program: &str, args: &[String], timeout_ms: u64) -> Result<Vec<u8>, CommandError> {
        use tokio::io::AsyncReadExt;
        let mut child = tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| CommandError::Unavailable)?;
        let stdout = child.stdout.take().ok_or(CommandError::Failed)?;
        let wait = async {
            let mut out = Vec::new();
            stdout.take(4 * 1024 * 1024 + 1).read_to_end(&mut out).await.map_err(|_| CommandError::Failed)?;
            if out.len() > 4 * 1024 * 1024 { return Err(CommandError::Failed); }
            let status = child.wait().await.map_err(|_| CommandError::Failed)?;
            if status.success() { Ok(out) } else { Err(CommandError::Failed) }
        };
        match tokio::time::timeout(Duration::from_millis(timeout_ms), wait).await {
            Err(_) => Err(CommandError::Timeout),
            Ok(result) => result,
        }
    }
}

/// Candidate names for yt-dlp, in the order they are tried.
pub(crate) const YTDLP_NAMES: [&str; 4] = ["yt-dlp", "yt-dlp.exe", "yt_dlp", "youtube-dl"];

/// Which yt-dlp to run: the configured path if it works, else the first
/// candidate that answers `--version`. `None` = not installed.
pub fn resolve_ytdlp(configured: Option<&str>) -> Option<String> {
    let mut names: Vec<String> = configured.filter(|p| !p.trim().is_empty()).map(|p| p.to_string()).into_iter().collect();
    names.extend(YTDLP_NAMES.iter().map(|s| s.to_string()));
    names.into_iter().find(|n| ytdlp_version(n).is_some())
}

/// The installed yt-dlp version, e.g. `2025.08.11`.
pub fn ytdlp_version(bin: &str) -> Option<String> {
    let out = std::process::Command::new(bin).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!v.is_empty()).then_some(v)
}

/// In-memory LRU with TTL and an optional on-disk layer (one file per key:
/// 8-byte big-endian expiry in ms, then the value).
pub struct LruDiskCache {
    mem: Mutex<LruCache<String, (u64, Vec<u8>)>>,
    dir: Option<PathBuf>,
    rt: TokioRuntime,
    hits: AtomicU64,
    misses: AtomicU64,
}

/// Admin bookkeeping (lockouts, revoked sessions) and rate-limit counters stay
/// in memory only and survive `cache clear`.
fn is_volatile_key(key: &str) -> bool {
    key.starts_with("admin:") || key.starts_with("rl:")
}

impl LruDiskCache {
    pub fn new(entries: usize, dir: Option<PathBuf>) -> Self {
        if let Some(d) = &dir {
            let _ = std::fs::create_dir_all(d);
        }
        Self {
            mem: Mutex::new(LruCache::new(NonZeroUsize::new(entries.max(16)).unwrap())),
            dir,
            rt: TokioRuntime,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    fn path(&self, key: &str) -> Option<PathBuf> {
        let d = self.dir.as_ref()?;
        let h = Sha256::digest(key.as_bytes());
        let name: String = h.iter().map(|b| format!("{b:02x}")).collect();
        Some(d.join(name))
    }
}

impl LruDiskCache {
    async fn lookup(&self, key: &str) -> Option<Vec<u8>> {
        let now = self.rt.now_ms();
        {
            let mut m = self.mem.lock().unwrap();
            if let Some((exp, v)) = m.get(key) {
                if *exp > now {
                    return Some(v.clone());
                }
                m.pop(key);
            }
        }
        let p = self.path(key)?;
        let raw = tokio::fs::read(&p).await.ok()?;
        if raw.len() < 8 {
            return None;
        }
        let exp = u64::from_be_bytes(raw[..8].try_into().ok()?);
        if exp <= now {
            let _ = tokio::fs::remove_file(&p).await;
            return None;
        }
        let v = raw[8..].to_vec();
        self.mem.lock().unwrap().put(key.to_string(), (exp, v.clone()));
        Some(v)
    }
}

#[async_trait]
impl Cache for LruDiskCache {
    async fn get(&self, key: &str) -> Option<Vec<u8>> {
        let r = self.lookup(key).await;
        if !is_volatile_key(key) {
            let c = if r.is_some() { &self.hits } else { &self.misses };
            c.fetch_add(1, Ordering::Relaxed);
        }
        r
    }

    async fn stats(&self) -> Option<CacheStats> {
        let disk_entries = match self.dir.clone() {
            Some(d) => Some(
                tokio::task::spawn_blocking(move || {
                    std::fs::read_dir(d).map(|r| r.count() as u64).unwrap_or(0)
                })
                .await
                .unwrap_or(0),
            ),
            None => None,
        };
        Some(CacheStats {
            entries: self.mem.lock().unwrap().len() as u64,
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            disk_entries,
        })
    }

    async fn clear(&self) -> bool {
        self.mem.lock().unwrap().clear_except_volatile();
        if let Some(d) = self.dir.clone() {
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok(rd) = std::fs::read_dir(d) {
                    for e in rd.flatten() {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            })
            .await;
        }
        true
    }

    async fn put(&self, key: &str, value: Vec<u8>, ttl_s: u64) {
        let exp = self.rt.now_ms() + ttl_s * 1000;
        if let Some(p) = self.path(key) {
            // Only persist entries worth keeping across restarts.
            if ttl_s >= 3600 && !is_volatile_key(key) {
                let mut raw = Vec::with_capacity(8 + value.len());
                raw.extend_from_slice(&exp.to_be_bytes());
                raw.extend_from_slice(&value);
                let _ = tokio::fs::write(&p, raw).await;
            }
        }
        self.mem.lock().unwrap().put(key.to_string(), (exp, value));
    }
}


trait ClearExt {
    fn clear_except_volatile(&mut self);
}

impl ClearExt for LruCache<String, (u64, Vec<u8>)> {
    fn clear_except_volatile(&mut self) {
        let keep: Vec<(String, (u64, Vec<u8>))> = self
            .iter()
            .filter(|(k, _)| is_volatile_key(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        self.clear();
        for (k, v) in keep {
            self.put(k, v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirects_to_private_hosts_are_refused() {
        for u in ["http://127.0.0.1/", "http://10.0.0.5/", "http://192.168.1.1/", "http://169.254.169.254/", "http://[::1]/", "http://[fd00::1]/", "http://localhost/", "http://100.64.0.1/"] {
            let url = url::Url::parse(u).unwrap();
            assert!(private_host(&url.host().unwrap()), "{u}");
        }
        for u in ["https://archive.org/", "https://8.8.8.8/", "https://[2606:4700::1111]/"] {
            let url = url::Url::parse(u).unwrap();
            assert!(!private_host(&url.host().unwrap()), "{u}");
        }
    }

    #[tokio::test]
    async fn disk_cache_ttl_and_lru_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let c = LruDiskCache::new(100, Some(dir.path().to_path_buf()));
        c.put("short", b"a".to_vec(), 1).await;
        c.put("long", b"b".to_vec(), 7200).await;
        assert_eq!(c.get("short").await, Some(b"a".to_vec()));
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(c.get("short").await, None);
        // A fresh instance (restart) still sees the long-lived entry.
        let c2 = LruDiskCache::new(100, Some(dir.path().to_path_buf()));
        assert_eq!(c2.get("long").await, Some(b"b".to_vec()));
        assert_eq!(c2.get("short").await, None);

        let mem = LruDiskCache::new(16, None);
        for i in 0..40 {
            mem.put(&format!("k{i}"), vec![1], 100).await;
        }
        assert_eq!(mem.get("k0").await, None);
        assert!(mem.get("k39").await.is_some());
    }
}
