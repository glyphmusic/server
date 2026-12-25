//! Keep the signed URL and its network route together, including after a seek.
//! Only the companion can use WARP. Never change the host's network settings.
use super::*;
use glyph_errors::codes;
use glyph_server_core::{cache, media};
use std::{io, sync::OnceLock, time::Duration};

const CHUNK: u64 = 1024 * 1024;
// Match r-dlp to avoid an extra redirect on the Google video edge.
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";

/// YouTube turned down a link it had only just issued: that is this network,
/// not the song. For a while every song goes through WARP at once instead of
/// collecting its own refusals first.
const DIRECT_PAUSE: Duration = Duration::from_secs(300);
static DIRECT_DENIED_AT: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

fn note_direct_denied() {
    if proxy().is_none() {
        return;
    }
    let mut at = DIRECT_DENIED_AT.lock().unwrap_or_else(|e| e.into_inner());
    if at.is_none_or(|t| t.elapsed() >= DIRECT_PAUSE) {
        tracing::warn!("YouTube denies this network, using WARP first for five minutes");
    }
    *at = Some(std::time::Instant::now());
}

/// YouTube refuses this network: its links (403) or its lookups ("confirm
/// you're not a bot").
pub(super) fn direct_denied() -> bool {
    proxy().is_some()
        && (crate::ytdlp_pool::bot_checked_within(DIRECT_PAUSE)
            || DIRECT_DENIED_AT.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|t| t.elapsed() < DIRECT_PAUSE))
}

fn proxy() -> Option<&'static str> {
    static PROXY: OnceLock<Option<String>> = OnceLock::new();
    if !companion_mode() {
        return None;
    }
    PROXY
        .get_or_init(|| {
            let raw = std::env::var("GLYPH_WARP_PROXY").ok()?;
            let url = url::Url::parse(raw.trim()).ok()?;
            // Never pass proxy credentials or caller-controlled flags to yt-dlp.
            (url.scheme() == "http"
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none())
            .then(|| url.origin().ascii_serialization())
        })
        .as_deref()
}

pub(super) fn client(warp: bool) -> Option<&'static reqwest::Client> {
    static DIRECT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    static WARP: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    if warp {
        let endpoint = proxy()?;
        WARP.get_or_init(|| media_client(Some(endpoint)).ok())
            .as_ref()
    } else {
        DIRECT.get_or_init(|| media_client(None).ok()).as_ref()
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Failure {
    Lookup,
    Denied,
    Transfer,
    InvalidRange,
    Status(StatusCode),
}

impl Failure {
    fn code(self) -> &'static str {
        match self {
            Self::Lookup => codes::GX_CMP_005,
            Self::Denied => codes::GX_CMP_009,
            Self::InvalidRange => codes::GX_CMP_010,
            _ => codes::GX_SRV_021,
        }
    }

    pub(super) fn response(self) -> Response {
        if let Self::Status(status) = self {
            return plain(status, "YouTube media unavailable");
        }
        let message = match self {
            Self::Lookup => "YouTube media lookup failed",
            Self::Denied => "YouTube denied media access",
            Self::InvalidRange => "Invalid YouTube media range",
            _ => "YouTube media transfer failed",
        };
        let code = self.code();
        let body = serde_json::json!({"code":code,"error_code":code,"message":message});
        Response::builder()
            .status(502)
            .header("content-type", "application/json")
            .header("x-glyph-error-code", code)
            .header("cache-control", "no-store")
            .body(Body::from(body.to_string()))
            .unwrap()
    }
}

struct Source {
    svc: Arc<Services>,
    id: String,
    // None selects audio, Some(false) muxed MP4 and Some(true) adaptive HD.
    video: Option<bool>,
    url: String,
    warp: bool,
    refreshed: bool,
    tried_warp: bool,
    retries: u8,
}

impl Source {
    fn warp_key(&self) -> String {
        format!("ytwarp:{:?}:{}", self.video, self.id)
    }

    async fn direct(&mut self, fresh: bool) -> Result<(), Failure> {
        if fresh {
            self.refreshed = true;
            match self.video {
                None => media::forget_audio_url(&self.svc, &self.id).await,
                Some(hd) => media::forget_video_url(&self.svc, &self.id, hd).await,
            }
        }
        self.url = match self.video {
            None => audio_url(&self.svc, glyph_protocol::ProviderId::YouTube, &self.id).await,
            Some(hd) => video_url(&self.svc, &self.id, hd).await,
        }
        .map_err(|_| Failure::Lookup)?;
        self.warp = false;
        Ok(())
    }

    async fn warp(&mut self) -> Option<()> {
        let found = self.warp_lookup().await;
        if found.is_none() && proxy().is_some() {
            tracing::warn!(id = %self.id, "no YouTube media through WARP");
        }
        found
    }

    async fn warp_lookup(&mut self) -> Option<()> {
        let proxy = proxy()?;
        self.tried_warp = true;
        let gate = youtube_gate(&self.id);
        let _guard = gate.lock().await;
        let key = self.warp_key();
        if let Some(url) = cache::get_json::<String>(&*self.svc.cache, &key).await {
            self.url = url;
        } else {
            // Skip a missing Docker host proxy quickly. No system-wide proxy,
            // service token, or pre-existing direct URL is passed to WARP.
            let endpoint = url::Url::parse(proxy).ok()?;
            tokio::time::timeout(
                Duration::from_millis(750),
                tokio::net::TcpStream::connect((
                    endpoint.host_str()?,
                    endpoint.port_or_known_default()?,
                )),
            )
            .await
            .ok()?
            .ok()?;
            let format = match self.video {
                None => media::AUDIO_FORMAT,
                Some(false) => media::VIDEO_MUXED_FORMAT,
                Some(true) => media::VIDEO_HD_FORMAT,
            };
            let video = format!("https://www.youtube.com/watch?v={}", self.id);
            let args = [
                "--ignore-config",
                "--no-warnings",
                "--no-playlist",
                "--proxy",
                proxy,
                "--user-agent",
                UA,
                "--socket-timeout",
                "5",
                "--retries",
                "0",
                "--get-url",
                "-f",
                format,
                "--",
                &video,
            ]
            .map(str::to_owned);
            let program = self.svc.config.ytdlp_path.as_deref()?;
            let output = TokioCommands::run_once(program, &args, 9_000).await.ok()?;
            if !crate::platform::usable_audio_url(&output) {
                return None;
            }
            self.url = String::from_utf8(output).ok()?.trim().to_owned();
            let ttl = media::url_ttl_s(
                &url::Url::parse(&self.url).ok()?,
                self.svc.rt.now_ms() / 1000,
            );
            if ttl > 0 {
                cache::put_json(&*self.svc.cache, &key, &self.url, ttl.min(300)).await;
            }
        }
        self.warp = true;
        tracing::info!(id = %self.id, "retrying YouTube media through WARP");
        Some(())
    }

    async fn resolve(&mut self) -> Result<(), Failure> {
        if proxy().is_some() {
            if let Some(url) = cache::get_json::<String>(&*self.svc.cache, &self.warp_key()).await {
                self.url = url;
                self.warp = true;
                return Ok(());
            }
        }
        if crate::ytdlp_pool::is_gone(&self.id) {
            return Err(Failure::Lookup);
        }
        if direct_denied() && self.warp().await.is_some() {
            return Ok(());
        }
        if self.direct(false).await.is_err() && (self.tried_warp || self.warp().await.is_none()) {
            crate::ytdlp_pool::confirm_gone(&self.id);
            return Err(Failure::Lookup);
        }
        Ok(())
    }

    async fn recover(&mut self, failure: Failure) -> Result<(), Failure> {
        tracing::warn!(id = %self.id, warp = self.warp, ?failure, code = failure.code(), "YouTube media interrupted");
        if self.retries >= 4 {
            return Err(failure);
        }
        self.retries += 1;
        if matches!(failure, Failure::Transfer | Failure::InvalidRange) && self.retries <= 2 {
            tokio::time::sleep(Duration::from_millis(150 * self.retries as u64)).await;
            return Ok(());
        }
        if self.warp {
            self.svc.cache.put(&self.warp_key(), vec![], 1).await;
        }
        if !self.warp && matches!(failure, Failure::Denied) {
            if self.refreshed {
                note_direct_denied();
            }
            if direct_denied() && !self.tried_warp && self.warp().await.is_some() {
                return Ok(());
            }
        }
        if !self.refreshed && self.direct(true).await.is_ok() {
            return Ok(());
        }
        if !self.tried_warp
            && matches!(failure, Failure::Denied | Failure::Lookup)
            && self.warp().await.is_some()
        {
            return Ok(());
        }
        Err(failure)
    }

    async fn open(&mut self, range: &str) -> Result<reqwest::Response, Failure> {
        loop {
            let client = client(self.warp).ok_or(Failure::Transfer)?;
            let failure = match client
                .get(&self.url)
                .header("accept-encoding", "identity")
                .header("user-agent", UA)
                .header("range", range)
                .send()
                .await
            {
                Ok(resp) => match resp.status().as_u16() {
                    206 | 200 => return Ok(resp),
                    401 | 403 | 429 => Failure::Denied,
                    404 if !self.refreshed => Failure::Status(StatusCode::NOT_FOUND),
                    404 | 416 => return Err(Failure::Status(resp.status())),
                    _ => Failure::Transfer,
                },
                Err(_) => Failure::Transfer,
            };
            self.recover(failure).await?;
        }
    }
}

// Preserve suffix requests until the origin has supplied the file size.
fn first_range(range: Option<&str>) -> Result<String, Failure> {
    let bad = Failure::Status(StatusCode::RANGE_NOT_SATISFIABLE);
    let Some(value) = range else {
        return Ok(format!("bytes=0-{}", CHUNK - 1));
    };
    let (a, b) = value
        .strip_prefix("bytes=")
        .and_then(|s| s.split_once('-'))
        .ok_or(bad)?;
    if a.is_empty() {
        return b
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
            .map(|n| format!("bytes=-{n}"))
            .ok_or(bad);
    }
    let start = a.parse::<u64>().map_err(|_| bad)?;
    let limit = start.saturating_add(CHUNK - 1);
    let end = if b.is_empty() {
        limit
    } else {
        b.parse::<u64>().map_err(|_| bad)?.min(limit)
    };
    if end < start {
        return Err(bad);
    }
    Ok(format!("bytes={start}-{end}"))
}

// An edge may answer with the right number of bytes at the wrong offset.
// A clean EOF there would permanently corrupt the cached song.
fn bounds(resp: &reqwest::Response, range: &str) -> Result<(u64, u64, u64), Failure> {
    let bad = Failure::InvalidRange;
    if resp.status() == StatusCode::OK {
        let n = resp.content_length().filter(|n| *n > 0).ok_or(bad)?;
        return Ok((0, n - 1, n));
    }
    let header = resp
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok())
        .ok_or(bad)?;
    let total = media::content_range_total(header).ok_or(bad)?;
    let (start, end) = media::byte_range(range, total).ok_or(bad)?;
    if header != format!("bytes {start}-{end}/{total}")
        || resp.content_length().is_some_and(|n| n != end - start + 1)
    {
        return Err(bad);
    }
    Ok((start, end, total))
}

fn same_file(original: &url::Url, next: &url::Url) -> bool {
    if original == next {
        return true;
    }
    // itag identifies the encoding, lmt the revision. Do not splice a new
    // encode into a stream whose headers have already reached the client.
    ["itag", "lmt"].iter().all(|key| {
        let value = |url: &url::Url| {
            url.query_pairs()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.into_owned())
        };
        value(original).is_some_and(|v| !v.is_empty() && value(next).as_ref() == Some(&v))
    })
}

struct Transfer {
    source: Source,
    original: url::Url,
    response: reqwest::Response,
    pos: u64,
    chunk_end: u64,
    end: u64,
    total: u64,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl Transfer {
    async fn next(&mut self) -> Result<Option<Bytes>, Failure> {
        if self.pos > self.end {
            return Ok(None);
        }
        let mut need_range = self.pos > self.chunk_end;
        loop {
            if !need_range {
                match self.response.chunk().await {
                    Ok(Some(bytes)) if bytes.len() as u64 <= self.chunk_end + 1 - self.pos => {
                        self.pos += bytes.len() as u64;
                        return Ok(Some(bytes));
                    }
                    _ => self.source.recover(Failure::InvalidRange).await?,
                }
            }
            // Only request the unsent suffix, even if the first body ended
            // without an HTTP error. Never replay an already emitted prefix.
            let end = self.end.min(self.pos + CHUNK - 1);
            let range = format!("bytes={}-{end}", self.pos);
            let resp = self.source.open(&range).await?;
            if !same_file(
                &self.original,
                &url::Url::parse(&self.source.url).map_err(|_| Failure::InvalidRange)?,
            ) {
                return Err(Failure::InvalidRange);
            }
            if bounds(&resp, &range).ok() != Some((self.pos, end, self.total)) {
                self.source.recover(Failure::InvalidRange).await?;
                need_range = true;
                continue;
            }
            self.response = resp;
            self.chunk_end = end;
            need_range = false;
        }
    }
}

pub(super) async fn stream(
    svc: Arc<Services>,
    id: &str,
    video: Option<bool>,
    range: Option<&str>,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Response {
    try_stream(svc, id, video, range, permit)
        .await
        .unwrap_or_else(Failure::response)
}

pub(super) async fn try_stream(
    svc: Arc<Services>,
    id: &str,
    video: Option<bool>,
    range: Option<&str>,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<Response, Failure> {
    if !media::valid_video_id(id)
        || !svc
            .config
            .provider_enabled(glyph_protocol::ProviderId::YouTube)
    {
        return Err(Failure::Status(StatusCode::BAD_REQUEST));
    }
    let mut source = Source {
        svc,
        id: id.to_owned(),
        video,
        url: String::new(),
        warp: false,
        refreshed: false,
        tried_warp: false,
        retries: 0,
    };
    let (response, (pos, chunk_end, total)) = start(&mut source, range).await?;
    let partial = range.is_some() && response.status() == StatusCode::PARTIAL_CONTENT;
    let end = range
        .filter(|_| partial)
        .and_then(|s| media::byte_range(s, total))
        .map_or(total - 1, |(_, n)| n);
    let mut out = Response::builder()
        .header("cache-control", "no-store")
        .header("accept-ranges", "bytes")
        .header("content-length", end - pos + 1);
    if partial {
        out = out
            .status(206)
            .header("content-range", format!("bytes {pos}-{end}/{total}"));
    }
    for key in ["content-type", "etag", "last-modified"] {
        if let Some(value) = response.headers().get(key) {
            out = out.header(key, value);
        }
    }
    let Ok(original) = url::Url::parse(&source.url) else {
        return Err(Failure::Lookup);
    };
    let transfer = Transfer {
        source,
        original,
        response,
        pos,
        chunk_end,
        end,
        total,
        _permit: permit,
    };
    let body = futures::stream::try_unfold(transfer, |mut t| async move {
        match t.next().await {
            Ok(chunk) => Ok(chunk.map(|bytes| (bytes, t))),
            Err(err) => {
                tracing::warn!(id=%t.source.id, offset=t.pos, code=err.code(), "YouTube media recovery exhausted");
                Err(io::Error::other(err.code()))
            }
        }
    });
    Ok(out.body(Body::from_stream(body)).unwrap())
}

async fn start(
    source: &mut Source,
    range: Option<&str>,
) -> Result<(reqwest::Response, (u64, u64, u64)), Failure> {
    let first = first_range(range)?;
    source.resolve().await?;
    loop {
        let resp = source.open(&first).await?;
        let mime = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream");
        if !(mime.starts_with("video/")
            || mime.starts_with("application/octet-stream")
            || (source.video.is_none() && mime.starts_with("audio/")))
        {
            return Err(Failure::Transfer);
        }
        let Ok(b) = bounds(&resp, &first) else {
            source.recover(Failure::InvalidRange).await?;
            continue;
        };
        let limit = if source.video.is_some() {
            MAX_VIDEO_BYTES
        } else {
            MAX_AUDIO_BYTES
        };
        if b.2 > limit {
            return Err(Failure::Status(StatusCode::PAYLOAD_TOO_LARGE));
        }
        return Ok((resp, b));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn seek_resumes_after_truncation_and_rejects_a_shifted_reply() {
        let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/media", origin.local_addr().unwrap());
        let task = tokio::spawn(async move {
            for (requested, returned, body) in [
                ("2-9", "2-9", "cde"),   // connection drops, five bytes still missing
                ("5-9", "4-8", "efghi"), // same length, wrong offset
                ("5-9", "5-9", "fghij"),
            ] {
                let (mut socket, _) = origin.accept().await.unwrap();
                let mut lines = BufReader::new(&mut socket).lines();
                let mut saw_range = false;
                while let Some(line) = lines.next_line().await.unwrap() {
                    if line.is_empty() {
                        break;
                    }
                    saw_range |= line.to_ascii_lowercase() == format!("range: bytes={requested}");
                }
                assert!(saw_range);
                let header=format!("HTTP/1.1 206 Partial Content\r\nContent-Type: audio/mp4\r\nContent-Range: bytes {returned}/12\r\nConnection: close\r\n\r\n{body}");
                socket.write_all(header.as_bytes()).await.unwrap();
            }
        });
        let settings =
            Settings::resolve(Default::default(), None, "unused-test-config.toml".into());
        let mut svc = build_server(&settings, LogBuffer::new()).services();
        let svc_mut = Arc::get_mut(&mut svc).unwrap();
        svc_mut.config.ytdlp_path = Some("unused".into());
        svc_mut.cache = Arc::new(LruDiskCache::new(16, None));
        cache::put_json(&*svc.cache, "ytaudio:v1:resume00001", &url, 60).await;
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let resp = stream(
            svc,
            "resume00001",
            None,
            Some("bytes=2-9"),
            slots.clone().acquire_owned().await.unwrap(),
        )
        .await;
        assert_eq!(resp.status(), 206);
        assert_eq!(resp.headers()["content-range"], "bytes 2-9/12");
        assert_eq!(slots.available_permits(), 0);
        let body = axum::body::to_bytes(resp.into_body(), 32).await.unwrap();
        assert_eq!(body, "cdefghij");
        assert_eq!(slots.available_permits(), 1);
        task.await.unwrap();
    }
}
