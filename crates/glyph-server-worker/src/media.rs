//! Streaming Cache API path: audio never passes through KV or a whole-body buffer.
use futures::StreamExt;
use glyph_protocol::ProviderId;
use glyph_server_core::{media, Request, Server};
use worker::{Context, Fetch, Headers, RequestInit, RequestRedirect, Response, Result};

const MAX_CACHE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_VIDEO_BYTES: u64 = 200 * 1024 * 1024;

// Keep diagnostics across the Worker boundary without forwarding an upstream
// error page, signed media URL or arbitrary response headers to the app.
fn companion_error(upstream: &Response) -> Result<Response> {
    use glyph_errors::codes;
    let status = upstream.status_code();
    let (status, code, message) = match status {
        401 | 403 => (503, codes::GX_SRV_009, "Companion unavailable"),
        404 | 413 | 416 | 429 => return Response::error("Media unavailable", status),
        _ => match upstream.headers().get("x-glyph-error-code")?.as_deref() {
            Some(codes::GX_CMP_009) => (502, codes::GX_CMP_009, "YouTube denied media access"),
            Some(codes::GX_CMP_010) => (502, codes::GX_CMP_010, "Invalid YouTube media range"),
            Some(codes::GX_CMP_005) => (502, codes::GX_CMP_005, "YouTube media lookup failed"),
            // Cloudflare's own error page: the Companion is not reachable.
            None if matches!(status, 502 | 520..=530) => return companion_offline(),
            _ => (502, codes::GX_SRV_021, "Media transfer failed"),
        },
    };
    coded_error(status, code, message)
}

/// The companion did not answer at all (offline, or the connection broke):
/// the app plays the song on the device instead.
fn companion_offline() -> Result<Response> {
    coded_error(503, glyph_errors::codes::GX_SRV_009, "Companion unavailable")
}

fn coded_error(status: u16, code: &str, message: &str) -> Result<Response> {
    let mut out = Response::from_json(&serde_json::json!({
        "code": code, "error_code": code, "message": message,
    }))?.with_status(status);
    out.headers_mut().set("x-glyph-error-code", code)?;
    out.headers_mut().set("cache-control", "no-store")?;
    Ok(out)
}

/// Streams `/v1/video/youtube/{id}` directly from the companion with HTTP Range
/// support, bypassing R2 and the 32 MiB audio cache.
pub async fn handle_video(
    req: &worker::Request,
    core: &Request,
    server: &Server,
    env: &worker::Env,
) -> Result<Response> {
    let svc = server.services();
    if let Err(e) = server.admit(core, true).await {
        let r = glyph_server_core::Response::error(e);
        let mut out = Response::from_bytes(r.bytes().unwrap_or_default().to_vec())?.with_status(r.status);
        for (k, v) in &r.headers { out.headers_mut().set(k, v)?; }
        return Ok(out);
    }
    if !matches!(req.method(), worker::Method::Get | worker::Method::Head) {
        return Response::error("GET or HEAD required", 405);
    }
    let Some(id) = core.path.strip_prefix("/v1/video/youtube/").filter(|id| media::valid_video_id(id)) else {
        return Response::error("invalid video id", 400);
    };
    if !svc.config.companion_enabled {
        return Response::error("companion disabled", 503);
    }
    let Some(base) = super::secret(env, "YTDLP_SERVICE_URL").filter(|u| u.starts_with("https://")) else {
        return Response::error("yt-dlp companion not configured", 503);
    };
    let Some(creds) = super::CompanionCreds::from_env(env, glyph_server_core::companion_auth::Role::Service) else {
        return Response::error("yt-dlp companion not configured", 503);
    };
    let hd = core.query.get("stream") == Some("hd");
    let target = if hd {
        format!("{}/internal/video/{id}?stream=hd", base.trim_end_matches('/'))
    } else {
        format!("{}/internal/video/{id}", base.trim_end_matches('/'))
    };
    let headers = creds.headers("GET", &target, b"")?;
    if let Some(range) = req.headers().get("range")? {
        headers.set("range", &range)?;
    }
    let mut init = RequestInit::new();
    init.with_headers(headers).with_redirect(RequestRedirect::Manual);
    let Ok(upstream) = Fetch::Request(worker::Request::new_with_init(&target, &init)?).send().await else {
        return companion_offline();
    };
    let status = upstream.status_code();
    if !matches!(status, 200 | 206) {
        return companion_error(&upstream);
    }
    if let Some(ct) = upstream.headers().get("content-type")? {
        if !(ct.starts_with("video/") || ct.starts_with("application/octet-stream")) {
            return Response::error("upstream did not return video", 502);
        }
    }
    if status == 206 {
        if let Some(cr) = upstream.headers().get("content-range")? {
            if !media::content_range_total(&cr).is_some_and(|n| n <= MAX_VIDEO_BYTES) {
                return Response::error("video exceeds size limit", 413);
            }
        }
    } else if upstream.headers().get("content-length")?.and_then(|s| s.parse::<u64>().ok()).is_some_and(|n| n > MAX_VIDEO_BYTES) {
        return Response::error("video exceeds size limit", 413);
    }
    let out_headers = Headers::new();
    for name in ["content-type", "content-length", "content-range"] {
        if let Some(v) = upstream.headers().get(name)? {
            out_headers.set(name, &v)?;
        }
    }
    out_headers.set("accept-ranges", "bytes")?;
    out_headers.set("cache-control", "no-store")?;
    let resp = upstream.with_status(status).with_headers(out_headers);
    if req.method() == worker::Method::Head {
        head(resp)
    } else {
        Ok(resp)
    }
}

/// Exact provider-owned suffixes; redirects are checked again, never followed blindly.
pub fn allowed_upstream(url: &worker::Url, audio: bool) -> bool {
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some_and(|p| p != 443)
    {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let domains: &[&str] = if audio {
        &[
            "dzcdn.net",
            "googlevideo.com",
            "audius.co",
            "audius.org",
            "audiuscontent.net",
            "jamendo.com",
            "jamendo.net",
            "archive.org",
        ]
    } else {
        &[
            "dzcdn.net",
            "deezer.com",
            "scdn.co",
            "spotifycdn.com",
            "ytimg.com",
            "ggpht.com",
            "yt3.googleusercontent.com",
            "lh3.googleusercontent.com",
            "sndcdn.com",
            "audius.co",
            "audius.org",
            "audiuscontent.net",
            "jamendo.com",
            "jamendo.net",
            "archive.org",
            "wikimedia.org",
            "wikipedia.org",
            "musicbrainz.org",
            "coverartarchive.org",
            "mzstatic.com",
        ]
    };
    domains
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

/// Audius content nodes hand audio off to presigned R2 URLs. Only valid as a
/// redirect target: `/v1/upstream` must not proxy arbitrary R2 buckets.
fn presigned_r2(url: &worker::Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.host_str().is_some_and(|h| h.ends_with(".r2.cloudflarestorage.com"))
        && url.query_pairs().any(|(k, _)| k == "X-Amz-Signature")
}

async fn origin(mut url: worker::Url, audio: bool) -> Result<Response> {
    for hop in 0..5 {
        // The caller checks audio-specific domains; all redirect targets must stay on known media hosts.
        if !(allowed_upstream(&url, audio) || (audio && hop > 0 && presigned_r2(&url))) {
            return Response::error("upstream host denied", 502);
        }
        let mut init = RequestInit::new();
        let headers = Headers::new();
        headers.set("accept-encoding", "identity")?;
        headers.set("user-agent", "glyph-server/0.1 (+https://github.com/glyphmusic/server)")?;
        init.with_headers(headers)
            .with_redirect(RequestRedirect::Manual);
        let req = worker::Request::new_with_init(url.as_str(), &init)?;
        let resp = Fetch::Request(req)
            .send()
            .await
            .map_err(|_| worker::Error::RustError("media upstream unavailable".into()))?;
        if matches!(resp.status_code(), 301 | 302 | 303 | 307 | 308) {
            let Some(location) = resp.headers().get("location")? else {
                return Response::error("invalid upstream redirect", 502);
            };
            url = url.join(&location)?;
        } else {
            return Ok(resp);
        }
    }
    Response::error("too many upstream redirects", 502)
}

/// [`origin`], asked again when the connection broke or, for pictures and
/// metadata, when the host is busy. MusicBrainz allows one request a second per
/// address and the Worker shares its addresses, so a short wait often helps.
async fn patient_origin(url: worker::Url, audio: bool) -> Result<Response> {
    for wait_ms in [1_100, 2_300] {
        match origin(url.clone(), audio).await {
            Ok(resp) if audio || !matches!(resp.status_code(), 429 | 503) => return Ok(resp),
            _ => worker::Delay::from(std::time::Duration::from_millis(wait_ms)).await,
        }
    }
    match origin(url, audio).await {
        Ok(resp) => Ok(resp),
        Err(_) => Response::error("media upstream unavailable", 502),
    }
}

pub async fn handle(
    req: &worker::Request,
    core: &Request,
    server: &Server,
    ctx: &Context,
    env: &worker::Env,
) -> Result<Response> {
    let svc = server.services();
    if let Err(e) = server.admit(core, true).await {
        let r = glyph_server_core::Response::error(e);
        let mut out = Response::from_bytes(r.bytes().unwrap_or_default().to_vec())?.with_status(r.status);
        for (k, v) in &r.headers { out.headers_mut().set(k, v)?; }
        return Ok(out);
    }
    if !matches!(req.method(), worker::Method::Get | worker::Method::Head) {
        return Response::error("GET or HEAD required", 405);
    }
    let input = req.url()?;
    let is_download = core.path.starts_with("/v1/download/");
    let is_audio = core.path.starts_with("/v1/audio/") || is_download;
    let mut key = input.clone();
    key.set_query(None);
    // `/p/<id>/audio/<n>` arrives here as its `/v1/audio/...` request.
    key.set_path(&core.path);
    let upstream;
    let range = req.headers().get("range")?;
    if !is_audio {
        let Some(raw) = input
            .query_pairs()
            .find(|(k, _)| k == "url")
            .map(|(_, v)| v.into_owned())
        else {
            return Response::error("url required", 400);
        };
        let Ok(parsed) = worker::Url::parse(&raw) else {
            return Response::error("invalid url", 400);
        };
        if !allowed_upstream(&parsed, false) {
            return Response::error("host denied", 400);
        }
        key.query_pairs_mut().append_pair("url", &raw);
        upstream = Some(parsed);
    } else {
        upstream = None;
    }
    // The original as one R2 object, looked up beside the chunked copy.
    let mut stored: Option<Option<worker::Object>> = None;
    let variant = if let Some(id) = core.path.strip_prefix("/v1/audio/youtube/").or_else(|| core.path.strip_prefix("/v1/download/youtube/")) {
        if !media::valid_video_id(id) { return Response::error("invalid video id",400); }
        if !svc.config.companion_enabled { return Response::error("companion disabled",503); }
        match core.query.get("quality") {
            Some(raw) => {
                let Some(quality)=media::AudioVariant::parse(raw) else { return Response::error("invalid audio quality",400); };
                if let (Ok(db),Ok(bucket))=(env.d1("GLYPH_DB"),env.bucket("GLYPH_CACHE").or_else(|_| env.bucket("GLYPH_COVERS"))) {
                    let original=(quality==media::AudioVariant::High && range.is_some())
                        .then(|| env.bucket("GLYPH_CACHE").or_else(|_| env.bucket("GLYPH_COVERS")).ok()).flatten();
                    let chunks=super::variants::cached(ctx,db,bucket,id,quality,range.as_deref(),req.method()==worker::Method::Head,svc.config.audio_cache_days);
                    let chunks=match original {
                        Some(original) => {
                            let key=format!("audio/youtube/{id}");
                            let (chunks,found)=futures::join!(chunks, async { original.head(&key).await });
                            stored=found.ok();
                            chunks
                        }
                        None => chunks.await,
                    };
                    match chunks {
                        Ok(Some(hit)) => return Ok(hit),
                        Ok(None) => {},
                        Err(_) => worker::console_error!("audio chunk cache lookup failed; using companion"),
                    }
                }
                Some((id.to_string(),quality))
            }
            None => None,
        }
    } else {None};
    // Cloudflare automatically serves byte ranges from complete cached objects.
    let headers = Headers::new();
    if let Some(r) = &range {
        headers.set("range", r)?;
    }
    let mut init = RequestInit::new();
    init.with_headers(headers);
    let cache_req = worker::Request::new_with_init(key.as_str(), &init)?;
    let cache = worker::Cache::default();
    let companion_audio = core.path.starts_with("/v1/audio/youtube/") || core.path.starts_with("/v1/download/youtube/");
    if companion_audio && !svc.config.companion_enabled {
        return Response::error("companion disabled", 503);
    }
    // Edge hits would bypass the current R2 retention and companion switch.
    if let Some(hit) = if companion_audio || is_download { None } else { cache.get(&cache_req, false).await? } {
        let headers = hit.headers().clone();
        headers.set("x-glyph-cache", "HIT")?;
        let hit = hit.with_headers(headers);
        let length = hit.headers().get("content-length")?.and_then(|s| s.parse::<u64>().ok());
        // Stream-backed Cache API objects can return a full 200 even when
        // the lookup requested a range. Slice it explicitly, just like a miss.
        // Without a length, re-fetch rather than hand the decoder a different
        // response shape (and lose MP3's leading-ID3 workaround).
        if range.is_none() || hit.status_code() == 206 || length.is_some() {
            return if req.method() == worker::Method::Head { head(hit) }
                else { range_response(hit, range, length) };
        }
    }
    let mut companion = false;
    let mut cached_upstream: Option<Response> = None;
    let url = if let Some(url) = upstream {
        url
    } else {
        let prefix = if is_download {
            "/v1/download/"
        } else {
            "/v1/audio/"
        };
        let Some((provider, id)) = core
            .path
            .strip_prefix(prefix)
            .and_then(|p| p.split_once('/'))
        else {
            return Response::error("invalid audio path", 400);
        };
        let provider: ProviderId =
            match serde_json::from_value(serde_json::Value::String(provider.into())) {
                Ok(p) => p,
                Err(_) => return Response::error("unknown provider", 400),
            };
        if !media::valid_id(id) {
            return Response::error("invalid track id", 400);
        }
        if is_download && provider != ProviderId::YouTube {
            let raw = match media::download_url(&svc, provider, id).await {
                Ok(Some(u)) => u,
                _ => return Response::error("download not allowed", 403),
            };
            let url = worker::Url::parse(&raw)?;
            if !allowed_upstream(&url, true) {
                return Response::error("download host denied", 502);
            }
            url
        } else if provider == ProviderId::YouTube {
            if !media::valid_video_id(id) {
                return Response::error("invalid video id", 400);
            }
            if !svc.config.companion_enabled {
                return Response::error("companion disabled", 503);
            }
            let Some(base) =
                super::secret(env, "YTDLP_SERVICE_URL").filter(|u| u.starts_with("https://"))
            else {
                return Response::error("yt-dlp companion not configured", 503);
            };
            companion = true;
            worker::Url::parse(&format!(
                "{}/internal/audio/{id}",
                base.trim_end_matches('/')
            ))?
        } else {
            let raw = match media::audio_url(&svc, provider, id).await {
                Ok(u) => u,
                Err(_) => return Response::error("audio source unavailable", 502),
            };
            let url = worker::Url::parse(&raw)?;
            if !allowed_upstream(&url, true) {
                return Response::error("audio host denied", 502);
            }
            url
        }
    };
    // Everything fetched through the companion is kept on Cloudflare (R2), so
    // a song plays once from the companion machine and from R2 after that,
    // even while that machine is off. The companion itself caches nothing.
    // `quality=high` uses the same raw original stream as an unqualified
    // request, so it can read from and (for non-MP4 streams) store in `r2_key`.
    let audio_bucket = env.bucket("GLYPH_CACHE").or_else(|_| env.bucket("GLYPH_COVERS")).ok();
    let raw_companion = companion && variant.as_ref().is_none_or(|(_, q)| *q == media::AudioVariant::High);
    let r2_key = raw_companion.then(|| r2_audio_key(url.path())).flatten();
    let mut from_r2 = false;
    if let (Some(bucket), Some(k)) = (&audio_bucket, &r2_key) {
        let max_age_ms = u64::from(svc.config.audio_cache_days) * 86_400_000;
        let is_head = req.method() == worker::Method::Head;
        // Fast path for Range / HEAD requests: fetch metadata via `head` and read only the requested byte slice from R2.
        if is_head || range.is_some() {
            let found = match stored.take() {
                Some(found) => found,
                None => bucket.head(k).await.ok().flatten(),
            };
            if let Some(meta) = found {
                let age_ms = worker::Date::now().as_millis().saturating_sub(meta.uploaded().as_millis());
                if age_ms <= max_age_ms {
                    if let Ok(db) = env.d1("GLYPH_DB") {
                        let key = k.clone();
                        ctx.wait_until(async move { super::audio_cache::touch(&db, &key).await; });
                    }
                    let content_type = meta.http_metadata().content_type.unwrap_or_else(|| "audio/mp4".into());
                    let total = meta.size();
                    let headers = Headers::new();
                    headers.set("content-type", &content_type)?;
                    headers.set("accept-ranges", "bytes")?;
                    headers.set("cache-control", if companion_audio || is_download { "private, no-store" } else { "public, max-age=3600" })?;
                    headers.set("x-content-type-options", "nosniff")?;
                    headers.set("content-security-policy", "default-src 'none'; sandbox")?;
                    headers.set("referrer-policy", "no-referrer")?;
                    headers.set("x-glyph-cache", "R2")?;
                    if is_head {
                        headers.set("content-length", &total.to_string())?;
                        return Ok(Response::empty()?.with_status(200).with_headers(headers));
                    }
                    if let Some(ref range_hdr) = range {
                        let Some((start, end)) = media::byte_range(range_hdr, total) else {
                            let mut out = Response::error("range not satisfiable", 416)?;
                            out.headers_mut().set("content-range", &format!("bytes */{total}"))?;
                            return Ok(out);
                        };
                        let len = end - start + 1;
                        if let Ok(Some(obj)) = bucket
                            .get(k)
                            .range(worker::Range::OffsetWithLength { offset: start, length: len })
                            .execute()
                            .await
                        {
                            if let Some(body) = obj.body() {
                                headers.set("content-range", &format!("bytes {start}-{end}/{total}"))?;
                                headers.set("content-length", &len.to_string())?;
                                return Ok(Response::from_stream(body.stream()?)?.with_status(206).with_headers(headers));
                            }
                        }
                    }
                }
            }
        } else if let Ok(Some(obj)) = bucket.get(k).execute().await {
            // Older than `audio_cache_days`: fetch again (and replace it).
            let age_ms = (worker::Date::now().as_millis()).saturating_sub(obj.uploaded().as_millis());
            if age_ms <= max_age_ms {
            if let Ok(db) = env.d1("GLYPH_DB") {
                let key = k.clone();
                ctx.wait_until(async move { super::audio_cache::touch(&db, &key).await; });
            }
            let content_type = obj.http_metadata().content_type.unwrap_or_else(|| "audio/mp4".into());
            let size = obj.size();
            if let Some(body) = obj.body() {
                let headers = Headers::new();
                headers.set("content-type", &content_type)?;
                headers.set("content-length", &size.to_string())?;
                cached_upstream = Some(Response::from_stream(body.stream()?)?.with_headers(headers));
                from_r2 = true;
            }
            }
        }
    }
    let companion_url = url.clone();
    // Song data there hardly changes: ask its busy servers once a day.
    let max_age = if url.host_str() == Some("musicbrainz.org") { 86_400 } else { 3_600 };
    let upstream = if let Some(hit) = cached_upstream.take() {
        hit
    } else if companion {
        let Some(creds) = super::CompanionCreds::from_env(env, glyph_server_core::companion_auth::Role::Service)
        else {
            return Response::error("yt-dlp companion not configured", 503);
        };
        let headers = creds.headers("GET", url.as_str(), b"")?;
        if let Some((_,quality))=&variant {
            // High is the original best source, as on the standalone server.
            // Do not wait for an entire download and remux before sending its
            // first bytes. Lower-bitrate representations still use the encoder.
            if *quality != media::AudioVariant::High {
                headers.set("x-glyph-audio-quality",quality.name())?;
            } else if let Some(range) = &range {
                headers.set("range", range)?;
            }
        }
        let mut init = RequestInit::new();
        init.with_headers(headers)
            .with_redirect(RequestRedirect::Manual);
        match Fetch::Request(worker::Request::new_with_init(url.as_str(), &init)?).send().await {
            Ok(resp) => resp,
            Err(_) => return companion_offline(),
        }
    } else {
        patient_origin(url, is_audio).await?
    };
    if upstream.status_code() == 206 && is_audio && range.is_some() {
        let Some(content_range) = upstream.headers().get("content-range")? else { return Response::error("missing upstream range",502); };
        if !media::content_range_total(&content_range).is_some_and(|n| n <= MAX_CACHE_BYTES) {
            return Response::error("invalid upstream range",502);
        }
        let headers = Headers::new();
        for name in ["content-type", "content-length", "content-range"] {
            if let Some(value) = upstream.headers().get(name)? { headers.set(name, &value)?; }
        }
        headers.set("accept-ranges", "bytes")?;
        headers.set("cache-control", "no-store")?;
        // The app only asks for ranges, so its songs would never reach R2.
        let listening = range.as_deref().and_then(range_start).is_some_and(|at| KEEP_FROM.contains(&at));
        if let (true, false, Some(bucket), Some(key), Ok(db)) = (listening, is_download, audio_bucket, r2_key, env.d1("GLYPH_DB")) {
            if let Some(creds) = super::CompanionCreds::from_env(env, glyph_server_core::companion_auth::Role::Service) {
                let (days, cap) = (svc.config.audio_cache_days, u64::from(svc.config.audio_cache_max_gb) * 1_000_000_000);
                ctx.wait_until(async move {
                    if keep_song(&creds, companion_url, &db, &bucket, &key, days, cap).await.is_err() {
                        worker::console_error!("keeping a played song failed; it streams from the companion again");
                    }
                });
            }
        }
        return Ok(upstream.with_status(206).with_headers(headers));
    }
    if upstream.status_code() != 200 {
        if companion { return companion_error(&upstream); }
        let status = match upstream.status_code() {
            401 | 403 | 404 => upstream.status_code(),
            _ => 502,
        };
        return Response::error("media upstream denied the request", status);
    }
    let mut upstream = upstream;
    let mut length = upstream
        .headers()
        .get("content-length")?
        .and_then(|s| s.parse::<u64>().ok());
    if length.is_some_and(|n| n > MAX_CACHE_BYTES) {
        return Response::error("media exceeds 32 MiB limit", 413);
    }
    let content_type = upstream
        .headers()
        .get("content-type")?
        .unwrap_or_else(|| "application/octet-stream".into());
    if is_audio
        && !(content_type.starts_with("audio/")
            || content_type.starts_with("video/")
            || content_type.starts_with("application/octet-stream"))
    {
        return Response::error("upstream did not return audio", 502);
    }
    if !is_audio {
        let mime = content_type.split(';').next().unwrap_or("").trim();
        if !matches!(
            mime,
            "application/json"
                | "text/plain"
                | "image/jpeg"
                | "image/png"
                | "image/gif"
                | "image/webp"
                | "image/avif"
                | "application/octet-stream"
        ) {
            return Response::error("upstream is not metadata or an image", 502);
        }
        // Compressed JSON arrives without a length, and only answers with a
        // known length are cached below: read it first.
        if length.is_none() && mime == "application/json" {
            let headers = upstream.headers().clone();
            let mut body = Vec::new();
            let mut stream = upstream.stream()?;
            while let Some(chunk) = stream.next().await {
                let Ok(chunk) = chunk else { return Response::error("media upstream unavailable", 502) };
                if (body.len() + chunk.len()) as u64 > MAX_CACHE_BYTES {
                    return Response::error("media exceeds 32 MiB limit", 413);
                }
                body.extend_from_slice(&chunk);
            }
            length = Some(body.len() as u64);
            upstream = Response::from_stream(futures::stream::iter([Ok::<_, worker::Error>(body)]))?.with_headers(headers);
        }
    }
    let headers = Headers::new();
    headers.set("content-type", &content_type)?;
    for name in ["etag", "last-modified"] {
        if let Some(value) = upstream.headers().get(name)? { headers.set(name, &value)?; }
    }
    let cache_control = if companion_audio || is_download { "private, no-store".to_string() } else { format!("public, max-age={max_age}") };
    headers.set("cache-control", &cache_control)?;
    headers.set("x-content-type-options", "nosniff")?;
    headers.set("content-security-policy", "default-src 'none'; sandbox")?;
    headers.set("referrer-policy", "no-referrer")?;
    if let Some(n) = length {
        headers.set("content-length", &n.to_string())?;
        headers.set("accept-ranges", "bytes")?;
    }
    // Rebuild to drop cookies, redirects and provider-specific headers.
    let bounded = upstream.stream()?.scan(0u64, |received, chunk| {
        let chunk = chunk.and_then(|v| {
            *received += v.len() as u64;
            if *received > MAX_CACHE_BYTES {
                Err(worker::Error::RustError("media exceeds size limit".into()))
            } else {
                Ok(v)
            }
        });
        futures::future::ready(Some(chunk))
    });
    let mut full = Response::from_stream(bounded)?.with_headers(headers);
    if req.method() == worker::Method::Head {
        return head(full);
    }
    // Downloads land on the device: the server only passes them through and
    // keeps nothing (a big playlist would push out songs people play). Songs
    // already cached from playback are still served from there.
    if !companion_audio && !is_download && length.is_some_and(|n| n > 0 && n <= MAX_CACHE_BYTES) {
        let cached = full.cloned()?;
        let key = key.to_string();
        ctx.wait_until(async move {
            let _ = worker::Cache::default().put(key, cached).await;
        });
    }
    let mut stored_variant = false;
    if let (Some((id,quality)), false, false)=(variant, from_r2, is_download) {
        if length.is_none_or(|n|n>0 && n<=MAX_CACHE_BYTES)
            && (quality != media::AudioVariant::High || content_type.starts_with("audio/mp4")) {
            if let (Ok(db),Ok(bucket))=(env.d1("GLYPH_DB"),env.bucket("GLYPH_CACHE").or_else(|_| env.bucket("GLYPH_COVERS"))) {
                stored_variant = true;
                let mut copy=full.cloned()?;
                let days=svc.config.audio_cache_days;
                let cap=u64::from(svc.config.audio_cache_max_gb)*1_000_000_000;
                ctx.wait_until(async move {
                    if let Ok(bytes)=copy.bytes().await {
                        if bytes.is_empty() || bytes.len() as u64 > MAX_CACHE_BYTES || length.is_some_and(|n| n != bytes.len() as u64){return;}
                        if length.is_none() && !bytes.ends_with(media::VARIANT_COMPLETE_MARKER) { return; }
                        if super::variants::store(&db,&bucket,&id,quality,bytes,days,cap,None).await.is_err(){
                            worker::console_error!("audio variant caching failed; bytes remain reserved");
                        }
                    }
                });
            }
        }
    }
    if let (Some(bucket), Some(k), false, false, false) = (audio_bucket, r2_key, from_r2, stored_variant, is_download) {
        if length.is_some_and(|n| n > 0 && n <= MAX_CACHE_BYTES) {
            let mut copy = full.cloned()?;
            let content_type = content_type.clone();
            let db = env.d1("GLYPH_DB").ok();
            let max_bytes = u64::from(svc.config.audio_cache_max_gb) * 1_000_000_000;
            let days = svc.config.audio_cache_days;
            ctx.wait_until(async move {
                if let (Some(db), Ok(bytes)) = (db, copy.bytes().await) {
                    // Never charge a claimed Content-Length: account actual bytes.
                    if Some(bytes.len() as u64) != length { return; }
                    if super::audio_cache::store(&db, &bucket, &k, bytes, content_type, days, max_bytes).await.is_err() {
                        worker::console_error!("audio cache persistence/maintenance failed; reservation retained");
                    }
                }
            });
        }
    }
    full.headers_mut().set("x-glyph-cache", if from_r2 { "R2" } else { "MISS" })?;
    range_response(full, range, length)
}

/// A range that starts here means somebody listens: songs loaded ahead of
/// time stop after 512 KiB, and one play passes this block only once.
const KEEP_FROM: std::ops::Range<u64> = 1_310_720..2_359_296;

fn range_start(range: &str) -> Option<u64> {
    range.strip_prefix("bytes=")?.split_once('-')?.0.parse().ok()
}

/// Fetches the whole song once and keeps it in R2, so the next play needs
/// neither the companion nor YouTube. Runs after the answer went out.
async fn keep_song(
    creds: &super::CompanionCreds,
    url: worker::Url,
    db: &worker::D1Database,
    bucket: &worker::Bucket,
    key: &str,
    days: u32,
    cap: u64,
) -> Result<()> {
    // One download per song and location, also after a failed one.
    let cache = worker::Cache::default();
    let lease = format!("https://glyph-cache.invalid/keep/{key}");
    if cache.get(lease.as_str(), false).await?.is_some() {
        return Ok(());
    }
    let headers = Headers::new();
    headers.set("cache-control", "public, max-age=600")?;
    cache.put(lease.as_str(), Response::ok("1")?.with_headers(headers)).await?;

    let mut init = RequestInit::new();
    init.with_headers(creds.headers("GET", url.as_str(), b"")?)
        .with_redirect(RequestRedirect::Manual);
    let mut full = Fetch::Request(worker::Request::new_with_init(url.as_str(), &init)?).send().await?;
    let content_type = full.headers().get("content-type")?.unwrap_or_default();
    let length = full.headers().get("content-length")?.and_then(|s| s.parse::<u64>().ok());
    if full.status_code() != 200
        || !(content_type.starts_with("audio/") || content_type.starts_with("video/"))
        || !length.is_some_and(|n| n > 0 && n <= MAX_CACHE_BYTES)
    {
        return Ok(());
    }
    let bytes = full.bytes().await?;
    if Some(bytes.len() as u64) == length {
        super::audio_cache::store(db, bucket, key, bytes, content_type, days, cap).await?;
    }
    Ok(())
}

fn range_response(mut full: Response, range: Option<String>, length: Option<u64>) -> Result<Response> {
    if full.status_code() != 200 { return Ok(full); }
    if let (Some(value), Some(total)) = (range, length) {
        let Some((start, end)) = media::byte_range(&value, total) else {
            let mut out = Response::error("range not satisfiable", 416)?;
            out.headers_mut()
                .set("content-range", &format!("bytes */{total}"))?;
            return Ok(out);
        };
        let headers = full.headers().clone();
        headers.set("content-range", &format!("bytes {start}-{end}/{total}"))?;
        headers.set("content-length", &(end - start + 1).to_string())?;
        let stream = full.stream()?;
        let sliced =
            futures::stream::unfold((stream, 0u64), move |(mut stream, mut pos)| async move {
                while pos <= end {
                    let chunk = match stream.next().await? {
                        Ok(v) => v,
                        Err(e) => return Some((Err(e), (stream, end + 1))),
                    };
                    let offset = pos;
                    pos += chunk.len() as u64;
                    if pos <= start {
                        continue;
                    }
                    let a = start.saturating_sub(offset) as usize;
                    let b = (end + 1 - offset).min(chunk.len() as u64) as usize;
                    return Some((Ok(chunk[a..b].to_vec()), (stream, pos)));
                }
                None
            });
        return Ok(Response::from_stream(sliced)?
            .with_status(206)
            .with_headers(headers));
    }
    Ok(full)
}

fn head(resp: Response) -> Result<Response> {
    let status = resp.status_code();
    let headers = resp.headers().clone();
    Ok(Response::empty()?.with_status(status).with_headers(headers))
}

/// R2 key for audio fetched from the companion (`/internal/audio/<id>` -> `audio/youtube/<id>`).
fn r2_audio_key(path: &str) -> Option<String> {
    let id = path.strip_prefix("/internal/audio/")?.rsplit('/').next()?;
    media::valid_video_id(id).then(|| format!("audio/youtube/{id}"))
}
