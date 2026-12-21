//! Match API paths and dispatch requests after admission.

use super::covers::{apply_track_image_quality, is_data_saver};
use super::{base_headers, discovery, find_cover_meta, parse_body, playback, Body, Request, Response, Server};
use crate::cache::{self, DAY, HOUR};
use crate::error::ApiErr;
use crate::merge::plain_words;
use crate::providers::lrclib;
use crate::search::{encode_event, search_stream_page_with_picks};
use crate::traits::{boxed_stream, Method, Services};
use futures::StreamExt;
use glyph_protocol::{HealthResponse, LyricsResponse, ProviderId, INSTALL_ID_HEADER, PROTOCOL_VERSION};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Route {
    Health,
    PluginCampaigns,
    PluginDownloads,
    Search,
    SearchPick,
    DeezerPlaylists,
    Resolve,
    Lyrics,
    Similar,
    Chart,
    PlaylistCheck,
    CommunityCharts,
    CommunityLike,
    CommunityLikesSync,
    CommunityPlay,
    CommunityClear,
    Import,
    Cover,
    CoverImg,
    Download,
    YouTubeHint,
    SpatialCheck,
    VersionsResolve,
    VersionsPick,
    MatchAlternatives,
    MatchReport,
    TrackArtists,
    TracksAvailability,
    TrackUnavailableReport,
    Artist,
    ArtistFollow,
    ArtistFollowsSync,
    ArtistsMeta,
    VideoSearch,
    VideoResolve,
    TasteTags,
    TasteCollab,
    TasteRecommend,
    TasteTheme,
    TasteOnboarding,
}

pub(super) fn route(path: &str) -> Option<(Route, Method)> {
    Some(match path.trim_end_matches('/') {
        "/v1/health" => (Route::Health, Method::Get),
        "/v1/plugins/downloads" => (Route::PluginDownloads, Method::Get),
        "/v1/plugins/campaigns" => (Route::PluginCampaigns, Method::Get),
        "/v1/search" => (Route::Search, Method::Get),
        "/v1/search/playlists" => (Route::DeezerPlaylists, Method::Get),
        "/v1/search/pick" => (Route::SearchPick, Method::Post),
        "/v1/resolve" => (Route::Resolve, Method::Post),
        "/v1/lyrics" => (Route::Lyrics, Method::Get),
        "/v1/similar" => (Route::Similar, Method::Get),
        "/v1/chart" => (Route::Chart, Method::Get),
        "/v1/community/playlist-check" => (Route::PlaylistCheck, Method::Post),
        "/v1/community/charts" => (Route::CommunityCharts, Method::Get),
        "/v1/community/like" => (Route::CommunityLike, Method::Post),
        "/v1/community/likes" => (Route::CommunityLikesSync, Method::Post),
        "/v1/community/play" => (Route::CommunityPlay, Method::Post),
        "/v1/community/clear" => (Route::CommunityClear, Method::Post),
        "/v1/import/spotify" => (Route::Import, Method::Post),
        "/v1/cover" => (Route::Cover, Method::Post),
        "/v1/cover/img" => (Route::CoverImg, Method::Post),
        "/v1/download" => (Route::Download, Method::Post),
        "/v1/youtube/hint" => (Route::YouTubeHint, Method::Post),
        "/v1/spatial/check" => (Route::SpatialCheck, Method::Post),
        "/v1/versions/resolve" => (Route::VersionsResolve, Method::Post),
        "/v1/versions/pick" => (Route::VersionsPick, Method::Post),
        "/v1/match/alternatives" => (Route::MatchAlternatives, Method::Post),
        "/v1/match/report" => (Route::MatchReport, Method::Post),
        "/v1/tracks/artists" => (Route::TrackArtists, Method::Post),
        "/v1/tracks/availability" => (Route::TracksAvailability, Method::Post),
        "/v1/tracks/unavailable" => (Route::TrackUnavailableReport, Method::Post),
        "/v1/artist" => (Route::Artist, Method::Get),
        "/v1/artist/follow" => (Route::ArtistFollow, Method::Post),
        "/v1/artist/follows" => (Route::ArtistFollowsSync, Method::Post),
        "/v1/artists/meta" => (Route::ArtistsMeta, Method::Post),
        "/v1/video/search" => (Route::VideoSearch, Method::Get),
        "/v1/video/resolve" => (Route::VideoResolve, Method::Get),
        "/v1/taste/tags" => (Route::TasteTags, Method::Post),
        "/v1/taste/collab" => (Route::TasteCollab, Method::Post),
        "/v1/taste/recommend" => (Route::TasteRecommend, Method::Post),
        "/v1/taste/theme" => (Route::TasteTheme, Method::Post),
        "/v1/taste/onboarding" => (Route::TasteOnboarding, Method::Get),
        _ => return None,
    })
}

/// What `/v1/health` advertises (see `glyph_protocol::capability`).
fn capabilities(svc: &Services, accounts: bool, covers: bool) -> Vec<String> {
    use glyph_protocol::capability::*;
    let youtube = svc.config.proxy_audio && svc.config.enabled_providers().contains(&ProviderId::YouTube);
    [
        (accounts, ACCOUNTS),
        (covers, COVERS),
        (accounts, JAM),
        (accounts, SHARE),
        (accounts && svc.config.mcp_relay, MCP_RELAY),
        (accounts, PAIR_KEYS),
        (accounts, E2E_SYNC),
        (youtube, YOUTUBE_AUDIO),
        (youtube, YOUTUBE_ACCOUNT_REQUIRED),
        (true, YOUTUBE_HINTS),
        (true, SPATIAL),
        (true, RATINGS),
        (true, WRONG_SONG),
        (youtube, VIDEO),
        (true, TASTE),
        (true, TASTE_ENGINE),
        (true, TASTE_THEME),
        (true, ARTISTS_META),
        (true, TRACK_AVAILABILITY),
    ]
    .into_iter()
    .filter(|(on, _)| *on)
    .map(|(_, name)| name.to_string())
    .collect()
}

/// Caller identity for Glyph artist follow counting: signed-in account id (so all
/// devices of one account count as 1 follower), else anonymous install id, else IP.
async fn resolve_follow_identity(server: &Server, svc: &Services, req: &Request) -> Result<String, ApiErr> {
    if let Some(acc) = &server.accounts {
        if req.header("authorization").is_some_and(|h| h.starts_with("Bearer ")) {
            if let Some((uid, _)) = acc.abuse_identity(svc, req).await {
                return Ok(format!("acc:{uid}"));
            }
        }
    }
    if let Some(id) = req.header(INSTALL_ID_HEADER).filter(|id| !id.is_empty() && id.len() <= 64) {
        return Ok(format!("id:{id}"));
    }
    if let Some(ip) = req.limit_ip() {
        return Ok(format!("ip:{ip}"));
    }
    Err(ApiErr::bad_request("missing follower identity"))
}

pub(super) async fn dispatch(
    server: &Server,
    svc: &Arc<Services>,
    route: Route,
    req: Request,
    (accounts, covers): (bool, bool),
    member: bool,
) -> Result<Response, ApiErr> {
    match route {
        Route::PluginDownloads => {
            let accounts = server.accounts.as_ref().ok_or_else(|| ApiErr::unavailable("plugin counts unavailable"))?;
            let key = "plugins:downloads:v1";
            if let Some(hit) = cache::get_json::<std::collections::BTreeMap<String, u64>>(&*svc.cache, key).await {
                return Ok(Response::json(200, &hit));
            }
            let counts = accounts.store.plugin_downloads().await
                .map_err(|_| ApiErr::unavailable("plugin counts unavailable"))?;
            cache::put_json(&*svc.cache, key, &counts, 300).await;
            Ok(Response::json(200, &counts))
        }
        Route::PluginCampaigns => Ok(Response::json(200, &crate::campaigns::response_json())),
        Route::Health => Ok(Response::json(
            200,
            &HealthResponse {
                capabilities: capabilities(svc, accounts, covers),
                playlist_max_tracks: svc.config.playlist_max_tracks,
                server_auth_required: svc.config.server_bearer_hash.is_some(),
                account_required: svc.config.require_account,
                server_version: svc.config.server_version.clone(),
                protocol_version: PROTOCOL_VERSION,
                providers: svc.config.enabled_providers(),
                accounts,
                covers,
                min_app_version: svc.config.min_app_version.clone(),
                stable_app_version: svc.config.stable_app_version.clone(),
                latest_app_version: svc.config.latest_app_version.clone(),
            },
        )),
        Route::Search => {
            let q = req.query.required("q")?.to_string();
            let data_saver = is_data_saver(&req);
            // `page` (0-based) loads further results while scrolling.
            let page = req.query.get("page").and_then(|p| p.parse::<usize>().ok()).unwrap_or(0).min(20);
            let stream = search_stream_page_with_picks(svc.clone(), server.accounts.clone(), q, page).map(move |mut e| {
                if let glyph_protocol::SearchEvent::Results { tracks, .. } = &mut e {
                    apply_track_image_quality(tracks, data_saver);
                }
                encode_event(&e)
            });
            Ok(Response {
                status: 200,
                headers: base_headers("application/x-ndjson; charset=utf-8"),
                body: Body::Stream(boxed_stream(stream)),
            })
        }
        Route::DeezerPlaylists => {
            let query = req.query.required("q")?.trim();
            if !(3..=100).contains(&query.chars().count()) {
                return Err(ApiErr::bad_request("invalid playlist query"));
            }
            let hits = crate::import::deezer_playlists(svc, query).await?;
            Ok(Response::json(200, &hits))
        }
        Route::SearchPick => {
            let r: glyph_protocol::SearchPickRequest = parse_body(&req)?;
            let voter = req
                .header(INSTALL_ID_HEADER)
                .filter(|id| !id.is_empty() && id.len() <= 64)
                .map(|id| format!("id:{id}"))
                .or_else(|| req.limit_ip().map(|ip| format!("ip:{ip}")))
                .unwrap_or_else(|| "anon".into());
            let recorded = crate::search::record_pick(server.accounts.as_deref(), svc, &voter, r).await;
            Ok(Response::json(200, &serde_json::json!({ "recorded": recorded })))
        }
        Route::Resolve => playback::resolve(server, svc, &req, member).await,
        Route::YouTubeHint => {
            // A malformed video id fails here, before any lookup.
            let r: glyph_protocol::YouTubeHintRequest = parse_body(&req)?;
            let track = r.track.clone();
            let voter = req
                .header(INSTALL_ID_HEADER)
                .filter(|id| !id.is_empty() && id.len() <= 64)
                .map(|id| format!("id:{id}"))
                .or_else(|| req.limit_ip().map(|ip| format!("ip:{ip}")))
                .ok_or_else(|| ApiErr::bad_request("missing install id"))?;
            let resp = crate::hints::report(svc, &voter, r).await?;
            if resp.confirmed {
                crate::availability::clear(server.accounts.as_deref(), svc, &track).await;
            }
            Ok(Response::json(200, &resp))
        }
        Route::SpatialCheck => {
            let r: glyph_protocol::SpatialCheckRequest = parse_body(&req)?;
            let voter = req
                .header(INSTALL_ID_HEADER)
                .filter(|id| !id.is_empty() && id.len() <= 64)
                .map(|id| format!("id:{id}"))
                .or_else(|| req.limit_ip().map(|ip| format!("ip:{ip}")))
                .ok_or_else(|| ApiErr::bad_request("missing install id"))?;
            Ok(Response::json(200, &crate::spatial::check(svc, &voter, r).await?))
        }
        Route::VersionsResolve => {
            let r: crate::versions::ResolveRequest = parse_body(&req)?;
            let voter = req
                .header(INSTALL_ID_HEADER)
                .filter(|id| !id.is_empty() && id.len() <= 64)
                .map(|id| format!("id:{id}"))
                .or_else(|| req.limit_ip().map(|ip| format!("ip:{ip}")))
                .ok_or_else(|| ApiErr::bad_request("missing install id"))?;
            Ok(Response::json(200, &crate::versions::resolve(svc, &voter, r).await?))
        }
        Route::VersionsPick => {
            let r: crate::versions::PickRequest = parse_body(&req)?;
            let voter = req
                .header(INSTALL_ID_HEADER)
                .filter(|id| !id.is_empty() && id.len() <= 64)
                .map(|id| format!("id:{id}"))
                .or_else(|| req.limit_ip().map(|ip| format!("ip:{ip}")))
                .ok_or_else(|| ApiErr::bad_request("missing install id"))?;
            Ok(Response::json(200, &crate::versions::pick(svc, &voter, r).await?))
        }
        Route::MatchAlternatives => {
            let r: glyph_protocol::MatchAlternativesRequest = parse_body(&req)?;
            let direct = matches!(req.query.get("direct"), Some("1" | "true"));
            let mut response = crate::match_feedback::alternatives(svc, r, direct).await?;
            if !member {
                for item in &mut response.alternatives {
                    if item.track.source == ProviderId::YouTube { item.preview_url = None; }
                }
            }
            Ok(Response::json(200, &response))
        }
        Route::MatchReport => {
            let r: glyph_protocol::WrongMatchReportRequest = parse_body(&req)?;
            let track = r.track.clone();
            // Prefer verified signed-in account id (strongest sybil resistance),
            // else client IP (so rotating install_id from one host cannot stuff votes),
            // else anonymous install id.
            let mut voter: Option<String> = None;
            if let Some(acc) = &server.accounts {
                if req.header("authorization").is_some_and(|h| h.starts_with("Bearer ")) {
                    if let Some((uid, _)) = acc.abuse_identity(svc, &req).await {
                        voter = Some(format!("acc:{uid}"));
                    }
                }
            }
            let voter = voter
                .or_else(|| req.limit_ip().map(|ip| format!("ip:{ip}")))
                .or_else(|| {
                    req.header(INSTALL_ID_HEADER)
                        .filter(|id| !id.is_empty() && id.len() <= 64)
                        .map(|id| format!("id:{id}"))
                })
                .ok_or_else(|| ApiErr::bad_request("missing voter identity"))?;
            let resp = crate::match_feedback::report(svc, &voter, r).await?;
            if resp.promoted {
                crate::availability::clear(server.accounts.as_deref(), svc, &track).await;
            }
            Ok(Response::json(200, &resp))
        }
        Route::TrackArtists => {
            let ids: Vec<u64> = parse_body(&req)?;
            if ids.is_empty() || ids.len() > 8 || ids.contains(&0) {
                return Err(ApiErr::bad_request("expected 1 to 8 Deezer track IDs"));
            }
            if !svc.config.enabled_providers().contains(&ProviderId::Deezer) {
                return Ok(Response::json(200, &serde_json::json!({})));
            }
            Ok(Response::json(200, &crate::providers::deezer::artist_lines(svc, ids).await))
        }
        Route::TracksAvailability => {
            let r: glyph_protocol::TrackAvailabilityRequest = parse_body(&req)?;
            Ok(Response::json(200, &crate::availability::check_batch(server.accounts.as_deref(), svc, r).await))
        }
        Route::TrackUnavailableReport => {
            let r: glyph_protocol::TrackUnavailableReportRequest = parse_body(&req)?;
            let voter = resolve_follow_identity(server, svc, &req)
                .await
                .unwrap_or_else(|_| "anon".into());
            Ok(Response::json(200, &crate::availability::report(server.accounts.as_deref(), svc, &voter, r).await?))
        }
        Route::Artist => {
            let name = req.query.required("name")?;
            let lang = req.query.get("lang").unwrap_or("en");
            let data_saver = is_data_saver(&req);
            let mut resp = crate::artist::lookup_with_follows(svc, server.accounts.as_deref(), name, lang).await?;
            crate::artist::apply_image_variants(&mut resp, data_saver);
            Ok(Response::json(200, &resp))
        }
        Route::ArtistFollow => {
            let r: crate::artist::ArtistFollowRequest = parse_body(&req)?;
            let voter = resolve_follow_identity(server, svc, &req).await?;
            let resp = crate::artist::set_follow(svc, server.accounts.as_deref(), &voter, r).await?;
            Ok(Response::json(200, &resp))
        }
        Route::ArtistFollowsSync => {
            let r: crate::artist::ArtistFollowsSyncRequest = parse_body(&req)?;
            let voter = resolve_follow_identity(server, svc, &req).await?;
            let resp = crate::artist::sync_follows(svc, server.accounts.as_deref(), &voter, r).await?;
            Ok(Response::json(200, &resp))
        }
        Route::ArtistsMeta => {
            let r: glyph_protocol::ArtistsMetaRequest = parse_body(&req)?;
            let data_saver = is_data_saver(&req);
            let mut resp = crate::artist::batch_meta(svc, r).await?;
            crate::artist::apply_meta_variants(&mut resp.items, data_saver);
            Ok(Response::json(200, &resp))
        }
        Route::VideoSearch => playback::video_search(svc, &req).await,
        Route::VideoResolve => playback::video_resolve(server, svc, &req).await,
        Route::TasteTags => discovery::tags(svc, &req).await,
        Route::TasteCollab => discovery::collab(server, svc, &req).await,
        Route::TasteRecommend => discovery::recommend(server, svc, &req).await,
        Route::TasteTheme => discovery::theme(server, svc, &req).await,
        Route::TasteOnboarding => discovery::onboarding(svc, &req).await,
        Route::CoverImg => crate::cover_img::serve(svc, &req, is_data_saver(&req)).await,
        Route::Cover => {
            let data_saver = is_data_saver(&req);
            let track: crate::trust::Claimed<glyph_protocol::Track> = parse_body::<glyph_protocol::Track>(&req)?.into();
            let (cover, album) = find_cover_meta(svc, track.get()).await;
            let low = cover.as_deref().map(glyph_protocol::images::low_quality_url);
            let medium = if data_saver {
                low.clone()
            } else {
                cover.as_deref().map(glyph_protocol::images::medium_quality_url)
            };
            let url = if data_saver { low.clone() } else { cover };
            Ok(Response::json(200, &serde_json::json!({ "url": url, "low_url": low, "medium_url": medium, "album": album })))
        }
        Route::Download => playback::download(svc, &req).await,
        Route::Lyrics => lyrics(svc, &req).await,
        Route::Similar => discovery::similar(svc, &req).await,
        Route::Chart => discovery::chart(svc, &req).await,
        Route::PlaylistCheck => {
            let r = parse_body(&req)?;
            let voter = resolve_follow_identity(server, svc, &req).await?;
            let resp = crate::community::playlist_check(svc, server.accounts.as_deref(), &voter, r).await?;
            Ok(Response::json(200, &resp))
        }
        Route::CommunityCharts => {
            let data_saver = is_data_saver(&req);
            let limit = req
                .query
                .get("limit")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(crate::community::DEFAULT_LIMIT);
            let mut resp = crate::community::charts(svc, server.accounts.as_deref(), limit).await;
            apply_track_image_quality(&mut resp.most_liked, data_saver);
            apply_track_image_quality(&mut resp.most_played, data_saver);
            apply_track_image_quality(&mut resp.hot, data_saver);
            Ok(Response::json(200, &resp))
        }
        Route::CommunityLike => {
            let r: crate::community::CommunityLikeRequest = parse_body(&req)?;
            let voter = resolve_follow_identity(server, svc, &req).await?;
            crate::community::set_like(svc, server.accounts.as_deref(), &voter, r).await?;
            Ok(Response::json(200, &serde_json::json!({})))
        }
        Route::CommunityLikesSync => {
            let r: crate::community::CommunityLikesSyncRequest = parse_body(&req)?;
            let voter = resolve_follow_identity(server, svc, &req).await?;
            let resp = crate::community::sync_likes(svc, server.accounts.as_deref(), &voter, r).await?;
            Ok(Response::json(200, &resp))
        }
        Route::CommunityPlay => {
            let r: crate::community::CommunityPlayRequest = parse_body(&req)?;
            let voter = resolve_follow_identity(server, svc, &req).await?;
            crate::community::record_play(svc, server.accounts.as_deref(), &voter, r).await?;
            Ok(Response::json(200, &serde_json::json!({})))
        }
        Route::CommunityClear => {
            let voter = resolve_follow_identity(server, svc, &req).await?;
            crate::community::clear_voter(svc, server.accounts.as_deref(), &voter).await?;
            Ok(Response::json(200, &serde_json::json!({})))
        }
        Route::Import => {
            let body: serde_json::Value = parse_body(&req)?;
            let paged = body.get("offset").is_some();
            let mut r: crate::import::PageRequest = serde_json::from_value(body).map_err(|_| ApiErr::bad_request("invalid import request"))?;
            // The operator controls this even if the client supplies a different value.
            r.max_tracks = svc.config.playlist_max_tracks;
            r.validate()?;
            r.url = crate::import::canonical_url(&r.url).ok_or_else(|| ApiErr::bad_request("unsupported import link"))?;
            let response = |page: crate::import::PageResponse| {
                if !paged && page.next_offset.is_some() {
                    return Err(ApiErr::new(409, "import_client_update_required", "update Glyph to import more than 100 songs"));
                }
                Ok(Response::json(200, &page))
            };
            let key = format!("import-page-v2:{}:{}:{}", r.max_tracks, r.url.trim(), r.offset);
            if let Some(hit) = cache::get_json::<crate::import::PageResponse>(&*svc.cache, &key).await {
                return response(hit);
            }
            if r.offset == 0 {
                // Pace multi-playlist transfers gently without handing out
                // 15-minute abuse bans (`admit` already guards raw floods).
                let ip = req.limit_ip().unwrap_or_else(|| "unknown".into());
                let limit = if member { 20 } else { 8 };
                server.admit_rules_or_track(svc, &req, "import", &[(format!("import-start:{ip}"), format!("ip:{ip}"), limit)], false, None).await?;
            }
            let resp = match svc.cmds.import_page(&r).await {
                Some(result) => result?,
                None => {
                    #[cfg(target_arch = "wasm32")]
                    return Err(ApiErr::with_gx(503, "provider_unavailable", glyph_errors::codes::GX_CMP_006, "import companion unavailable; retry later or import locally"));
                    #[cfg(not(target_arch = "wasm32"))]
                    crate::import::page(svc, &r).await?
                }
            };
            cache::put_json(&*svc.cache, &key, &resp, 600).await;
            response(resp)
        }
    }
}

/// How long a failed lyrics lookup is remembered. Short: a rate-limited
/// minute must not hide lyrics for an hour.
const LYRICS_TROUBLE_TTL: u64 = 300;

/// Tries the companion first (home connection, not rate-limited by LRCLIB),
/// then the local lookup. Upstream trouble yields "no lyrics", never a 5xx.
async fn lyrics(svc: &Arc<Services>, req: &Request) -> Result<Response, ApiErr> {
    {
        let title = req.query.required("title")?;
        let artist = req.query.required("artist")?;
        let album = req.query.optional("album")?;
        let dur = req.query.duration_ms("duration")?;
        let key = format!("lyrics:{}:{}:{}", plain_words(artist), plain_words(title), dur.unwrap_or(0) / 2000);
        let cached: Option<Option<LyricsResponse>> = cache::get_json(&*svc.cache, &key).await;
        let (found, ttl) = match cached {
            Some(v) => (v, 0),
            None => {
                let query = crate::traits::LyricsQuery {
                    title: title.to_string(),
                    artist: artist.to_string(),
                    album: album.map(str::to_string),
                    duration_ms: dur,
                };
                match svc.cmds.lyrics(&query).await {
                    Some(crate::traits::LyricsLookup::Found(l)) => (Some(l), 7 * DAY),
                    // The companion answered: no lyrics for this song.
                    Some(crate::traits::LyricsLookup::None) => (None, HOUR),
                    None => match lrclib::lyrics(svc, title, artist, album, dur).await {
                        Ok(Some(l)) => (Some(l), 7 * DAY),
                        // Misses are cached shortly so repeated plays do not hammer LRCLIB.
                        Ok(None) => (None, HOUR),
                        // Rate limits and outages are expected for data-centre
                        // addresses; stay quiet and retry soon.
                        Err(_) => (None, LYRICS_TROUBLE_TTL),
                    },
                }
            }
        };
        if ttl > 0 || found.is_some() {
            let svc_bg = svc.clone();
            let found_bg = found.clone();
            let title_bg = title.to_string();
            let artist_bg = artist.to_string();
            svc.rt.defer(Box::pin(async move {
                if ttl > 0 {
                    cache::put_json(&*svc_bg.cache, &key, &found_bg, ttl).await;
                }
                if let Some(ref l) = found_bg {
                    crate::rating::note_lyrics_rating(&svc_bg, &title_bg, &artist_bg, l).await;
                }
            })).await;
        }
        match found {
            Some(l) => Ok(Response::json(200, &l)),
            None => Err(ApiErr::not_found("no lyrics found")),
        }
    }
}
