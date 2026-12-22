//! Resolve playback, music video and download requests.

use super::{parse_body, Request, Response, Server};
use crate::cache::{self, HOUR};
use crate::error::ApiErr;
use crate::providers;
use crate::resolver;
use crate::traits::Services;
use glyph_protocol::{ProviderId, ResolveRequest};

pub(super) async fn resolve(server: &Server, svc: &Services, req: &Request, member: bool) -> Result<Response, ApiErr> {
    let r = parse_body::<ResolveRequest>(req)?;
    if r.track.title.trim().is_empty() || r.track.artist.trim().is_empty() {
        return Err(ApiErr::bad_request("track.title and track.artist are required"));
    }
    let wanted = r.track.clone();
    let youtube_only = r.youtube_only;
    let priority = r.priority.clone();
    // Web players use provider URLs and the YouTube iframe directly.
    let direct = matches!(req.query.get("direct"), Some("1" | "true"));
    let lookup = async {
        if member {
            let mut response = resolver::resolve(svc, r).await;
            if svc.config.proxy_audio && !direct { crate::media::proxy_playback(&mut response); }
            response
        } else {
            resolver::resolve_guest(svc, r, direct).await
        }
    };
    // Not part of the cached answer: hints change independently.
    let (mut resolved, hint) = futures::join!(lookup, crate::hints::lookup(svc, &wanted));
    resolved.youtube_hint = hint;
    if resolved.source.is_some() {
        // The song is waiting for this answer; the mark is for other listeners.
        let (accounts, shared) = (server.accounts.clone(), server.services());
        svc.rt.defer(Box::pin(async move {
            crate::availability::clear(accounts.as_deref(), &shared, &wanted).await;
        })).await;
        resolved.unavailable = false;
    } else if !youtube_only && resolver::has_healthy_provider(svc, &priority).await {
        crate::availability::mark(server.accounts.as_deref(), svc, &wanted, Some("no_source")).await;
        resolved.unavailable = true;
    } else {
        resolved.unavailable = crate::availability::is_unavailable(server.accounts.as_deref(), svc, &wanted).await;
    }
    Ok(Response::json(200, &resolved))
}

pub(super) async fn video_search(svc: &Services, req: &Request) -> Result<Response, ApiErr> {
    let artist = req.query.get("artist").unwrap_or("").trim();
    let title = req.query.get("title").unwrap_or("").trim();
    let explicit_q = req.query.get("q").unwrap_or("").trim();
    let query = if !explicit_q.is_empty() {
        explicit_q.to_string()
    } else if !artist.is_empty() || !title.is_empty() {
        format!("{artist} {title} official music video").trim().to_string()
    } else {
        return Err(ApiErr::bad_request("q or title/artist required"));
    };
    if query.len() > 256 {
        return Err(ApiErr::bad_request("query too long"));
    }
    let cache_key = format!("vidsearch:v1:{}:{}:{}", query.to_lowercase(), artist.to_lowercase(), title.to_lowercase());
    if let Some(hit) = cache::get_json::<glyph_protocol::VideoSearchResponse>(&*svc.cache, &cache_key).await {
        return Ok(Response::json(200, &hit));
    }
    let results = providers::youtube::search_videos(svc, &query, artist, title)
        .await
        .unwrap_or_default();
    let resp = glyph_protocol::VideoSearchResponse { query, results };
    let ttl = if resp.results.is_empty() { 300 } else { HOUR };
    let cache = svc.cache.clone();
    let to_store = resp.clone();
    svc.rt.defer(Box::pin(async move {
        cache::put_json(&*cache, &cache_key, &to_store, ttl).await;
    })).await;
    Ok(Response::json(200, &resp))
}

pub(super) async fn video_resolve(server: &Server, svc: &Services, req: &Request) -> Result<Response, ApiErr> {
    let id = req.query.required("id")?.trim();
    if !crate::media::valid_video_id(id) {
        return Err(ApiErr::bad_request("invalid video id"));
    }
    if !svc.config.proxy_audio {
        return Err(ApiErr::with_gx(503, "provider_unavailable", glyph_errors::codes::GX_SRV_019, "video streaming is disabled on this server"));
    }
    let mut sd = crate::media::video_path(id, false);
    let mut hd = crate::media::video_path(id, true);
    let mut audio = crate::media::audio_path(ProviderId::YouTube, id);
    if req.query.get("player") == Some("1") {
        let accounts = server.accounts.as_ref().ok_or_else(|| ApiErr::unavailable("accounts unavailable"))?;
        let ticket = accounts.player_ticket(svc, req, id).await?;
        sd.push_str(&format!("?play={ticket}"));
        hd.push_str(&format!("&play={ticket}"));
        audio.push_str(&format!("?play={ticket}"));
    }
    let resp = glyph_protocol::VideoResolveResponse {
        id: id.to_string(),
        title: None,
        channel: None,
        duration_ms: None,
        url: hd.clone(),
        audio_url: Some(audio.clone()),
        mime: Some("video/mp4".into()),
        qualities: vec![
            glyph_protocol::VideoQuality {
                label: "720p".into(),
                height: 720,
                url: hd,
                audio_url: Some(audio.clone()),
                mime: Some("video/mp4".into()),
            },
            glyph_protocol::VideoQuality {
                label: "360p".into(),
                height: 360,
                url: sd,
                audio_url: Some(audio),
                mime: Some("video/mp4".into()),
            },
        ],
    };
    Ok(Response::json(200, &resp))
}

pub(super) async fn download(svc: &Services, req: &Request) -> Result<Response, ApiErr> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Input { Resolve(ResolveRequest), Track(glyph_protocol::Track) }
    let request = match parse_body::<Input>(req)? {
        Input::Resolve(r) => r,
        Input::Track(track) => ResolveRequest { youtube_only: false, queue_check: false, track, priority: vec![] },
    };
    if request.track.title.trim().is_empty() || request.track.artist.trim().is_empty() {
        return Err(ApiErr::bad_request("track.title and track.artist are required"));
    }
    let request: crate::trust::Claimed<ResolveRequest> = request.into();
    let youtube_only = request.get().youtube_only;
    let track = request.get().track.clone();
    let resolved = resolver::resolve(svc, request).await;
    if matches!(resolved.source.as_ref(), Some(glyph_protocol::PlaybackSource::Embed { provider: ProviderId::YouTube, .. } | glyph_protocol::PlaybackSource::Stream { provider: ProviderId::YouTube, .. })) {
        if let Some(matched) = &resolved.matched {
            if crate::media::valid_video_id(&matched.id) {
                return Ok(Response::json(200, &serde_json::json!({"provider":ProviderId::YouTube,
                    "url":crate::media::audio_path(ProviderId::YouTube, &matched.id).replace("/v1/audio/", "/v1/download/")})));
            }
        }
    }
    if youtube_only { return Ok(Response::json(200, &serde_json::Value::Null)); }
    for provider in [ProviderId::Jamendo, ProviderId::Audius, ProviderId::Archive] {
        for t in std::iter::once(&track).chain(resolved.matched.iter()) {
            let id = if t.source == provider { Some(&t.id) } else { t.external_ids.get(&provider) };
            if let Some(id) = id {
                if let Some(Ok(Some(url))) = crate::traits::with_timeout(&*svc.rt, svc.config.provider_timeout_ms, crate::media::download_url(svc, provider, id)).await {
                    let url = if svc.config.proxy_audio { crate::media::audio_path(provider, id).replace("/v1/audio/", "/v1/download/") } else { url };
                    return Ok(Response::json(200, &serde_json::json!({"provider":provider,"url":url})));
                }
            }
        }
    }
    Ok(Response::json(200, &serde_json::Value::Null))
}
