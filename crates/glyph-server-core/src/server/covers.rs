//! Cover lookup, album metadata and image quality for data saver mode.

use super::Request;
use crate::providers;
use crate::traits::Services;
use glyph_protocol::ProviderId;

/// Cover art for `track`: its own non-YouTube cover when it is on a known cover
/// host, else Deezer (by ISRC then search) or Spotify search, falling back to
/// a YouTube thumbnail only when no square cover was found. Callers redirect to
/// the answer, so a client-chosen URL elsewhere is never returned (no open redirect).
pub async fn find_cover(svc: &Services, track: &glyph_protocol::Track) -> Option<String> {
    find_cover_meta(svc, track).await.0
}

/// How long a found cover/album is remembered for everyone.
const COVER_META_FOUND_TTL_S: u64 = 60 * crate::cache::DAY;
/// How long "nothing found" is remembered (short so transient provider hiccups recover quickly).
const COVER_META_MISSING_TTL_S: u64 = 10 * 60;

pub async fn find_cover_meta(svc: &Services, track: &glyph_protocol::Track) -> (Option<String>, Option<String>) {
    let own = track
        .cover_url
        .clone()
        .filter(|u| glyph_protocol::cover_cache_allowed(u) && providers::deezer::is_valid_deezer_cover(u))
        .map(|u| glyph_protocol::images::high_quality_url(&u));
    let own_album = track.album.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    if let Some(c) = own.as_ref().filter(|u| !crate::merge::is_youtube_cover(u)) {
        if own_album.is_some() {
            return (Some(c.clone()), own_album);
        }
    }
    // The lookup below only depends on the song and its own real cover, so
    // every app asking for the same song shares one answer: album names show
    // at once and providers are asked once per song, not once per user.
    // The song's own album and YouTube thumbnail are only fallbacks, added after.
    let own_real = own.clone().filter(|u| !crate::merge::is_youtube_cover(u));
    let key = format!(
        "covermeta:v2:{}|{}|{}|{}",
        track.isrc.as_deref().map(str::trim).unwrap_or("").to_ascii_uppercase(),
        crate::merge::normalize_artist(&track.artist),
        crate::merge::normalize_title(&track.title),
        own_real.as_deref().unwrap_or(""),
    );
    let found: (Option<String>, Option<String>) = match crate::cache::get_json(&*svc.cache, &key).await {
        Some(hit) => hit,
        None => {
            let mut bare = track.clone();
            bare.cover_url = own_real;
            bare.album = None;
            let found = lookup_cover_meta(svc, &bare, own.is_none()).await;
            let ttl = if found.0.is_some() && found.1.is_some() {
                COVER_META_FOUND_TTL_S
            } else if found.0.is_some() || found.1.is_some() {
                7 * crate::cache::DAY
            } else {
                COVER_META_MISSING_TTL_S
            };
            // Stored after the answer went out.
            let (cache, kept) = (svc.cache.clone(), found.clone());
            svc.rt.defer(Box::pin(async move { crate::cache::put_json(&*cache, &key, &kept, ttl).await })).await;
            found
        }
    };
    let resolved = found
        .0
        .or(own)
        .map(|u| glyph_protocol::images::high_quality_url(&u));
    (resolved, found.1.or(own_album))
}

pub(super) fn is_data_saver(req: &Request) -> bool {
    matches!(req.header(glyph_protocol::DATA_SAVER_HEADER), Some("1" | "true"))
        || matches!(req.query.get("data_saver"), Some("1" | "true"))
}

pub(super) fn apply_track_image_quality(tracks: &mut [glyph_protocol::Track], data_saver: bool) {
    for tr in tracks {
        if let Some(u) = tr.cover_url.as_deref() {
            let high = glyph_protocol::images::high_quality_url(u);
            tr.cover_url = Some(if data_saver {
                glyph_protocol::images::low_quality_url(&high)
            } else {
                high
            });
        }
    }
}

/// Strip `"Artist - Title"` prefix when the title redundantly starts with the artist name.
fn strip_artist_prefix_from_title(artist: &str, title: &str) -> String {
    if let Some((prefix, rest)) = title.split_once(" - ") {
        if !rest.trim().is_empty() && crate::merge::artists_match(artist, prefix) {
            return rest.trim().to_string();
        }
    }
    title.trim().to_string()
}

/// Cover and album across official & indie catalogs (Deezer -> Apple Music/iTunes ->
/// Spotify -> SoundCloud -> Audius, and YouTube thumbnail only as last resort when
/// the track itself has no cover at all).
async fn lookup_cover_meta(
    svc: &Services,
    track: &glyph_protocol::Track,
    allow_youtube_fallback: bool,
) -> (Option<String>, Option<String>) {
    let own = track.cover_url.clone();
    let own_album: Option<String> = None;
    if let Some(isrc) = track.isrc.as_deref() {
        if let Some(found) = crate::traits::with_timeout(&*svc.rt, svc.config.provider_timeout_ms, providers::deezer::by_isrc(svc, isrc))
            .await
            .and_then(Result::ok)
            .flatten()
        {
            let cover = found
                .track
                .cover_url
                .filter(|u| !crate::merge::is_youtube_cover(u) && glyph_protocol::cover_cache_allowed(u));
            let album = found.track.album.filter(|a| !a.trim().is_empty()).or_else(|| own_album.clone());
            if let Some(c) = cover.or_else(|| own.as_ref().filter(|u| !crate::merge::is_youtube_cover(u)).cloned()) {
                return (Some(c), album);
            }
        }
    }
    let clean_title_raw = strip_artist_prefix_from_title(&track.artist, &track.title);
    let want_title = crate::merge::normalize_title(&clean_title_raw);
    let want_loose = crate::merge::loose_title(&clean_title_raw);
    let valid_cover = |u: &str, allow_yt: bool| -> bool {
        glyph_protocol::cover_cache_allowed(u)
            && providers::deezer::is_valid_deezer_cover(u)
            && (allow_yt || !crate::merge::is_youtube_cover(u))
    };
    let pick = |hits: Vec<providers::Candidate>, allow_yt: bool| -> Option<(Option<String>, Option<String>)> {
        let matching: Vec<_> = hits
            .into_iter()
            .filter(|c| crate::merge::artists_match(&track.artist, &c.track.artist))
            .collect();
        let best = matching
            .iter()
            .find(|c| {
                c.track.cover_url.as_deref().is_some_and(|u| valid_cover(u, allow_yt))
                    && crate::merge::normalize_title(&c.track.title) == want_title
                    && !want_title.is_empty()
            })
            .or_else(|| {
                matching.iter().find(|c| {
                    c.track.cover_url.as_deref().is_some_and(|u| valid_cover(u, allow_yt))
                        && crate::merge::title_similarity(&clean_title_raw, &c.track.title) >= 0.85
                })
            })
            .or_else(|| {
                matching
                    .iter()
                    .filter(|c| c.track.cover_url.as_deref().is_some_and(|u| valid_cover(u, allow_yt)))
                    .map(|c| (c, crate::merge::title_similarity(&clean_title_raw, &c.track.title)))
                    .filter(|(_, sim)| *sim >= 0.72)
                    .max_by(|a, b| a.1.total_cmp(&b.1))
                    .map(|(c, _)| c)
            })
            .or_else(|| {
                matching.iter().find(|c| {
                    c.track.album.is_some() && crate::merge::title_similarity(&clean_title_raw, &c.track.title) >= 0.8
                })
            })?;
        let cover = best.track.cover_url.clone().filter(|u| valid_cover(u, allow_yt));
        let album = best.track.album.clone().filter(|a| !a.trim().is_empty());
        Some((cover, album))
    };
    let raw_query = format!("{} {}", track.artist.trim(), clean_title_raw);
    let clean_artist = crate::merge::normalize_artist(&track.artist);
    let clean_query = format!("{clean_artist} {want_loose}");
    let mut queries = vec![raw_query.trim().to_string()];
    if !clean_artist.is_empty() && !want_loose.is_empty() && !clean_query.eq_ignore_ascii_case(raw_query.trim()) {
        queries.push(clean_query);
    }

    let mut fallback_album: Option<String> = own_album;
    // 1. Deezer
    if svc.config.provider_enabled(ProviderId::Deezer) {
        for q in &queries {
            if let Ok(hits) = crate::search::search_provider(svc, ProviderId::Deezer, q).await {
                if let Some((cover, album)) = pick(hits, false) {
                    let resolved_cover = cover.or_else(|| own.as_ref().filter(|u| !crate::merge::is_youtube_cover(u)).cloned());
                    if resolved_cover.is_some() {
                        return (resolved_cover, album.or(fallback_album));
                    }
                    if fallback_album.is_none() {
                        fallback_album = album;
                    }
                }
            }
        }
    }
    // 2. Apple Music / iTunes (keyless, broad official catalog)
    let mut itunes_track = track.clone();
    itunes_track.title = clean_title_raw.clone();
    if let Some(Ok(Some((cover, album)))) = crate::traits::with_timeout(
        &*svc.rt,
        svc.config.provider_timeout_ms,
        providers::itunes::lookup_cover(svc, &itunes_track),
    )
    .await
    {
        return (Some(cover), album.or(fallback_album));
    }
    // 3. Spotify, SoundCloud, Audius (covers official + indie/underground catalogs)
    for provider in [ProviderId::Spotify, ProviderId::SoundCloud, ProviderId::Audius] {
        if !svc.config.provider_enabled(provider) {
            continue;
        }
        for q in &queries {
            if let Ok(hits) = crate::search::search_provider(svc, provider, q).await {
                if let Some((cover, album)) = pick(hits, false) {
                    let resolved_cover = cover.or_else(|| own.as_ref().filter(|u| !crate::merge::is_youtube_cover(u)).cloned());
                    if resolved_cover.is_some() {
                        return (resolved_cover, album.or(fallback_album));
                    }
                    if fallback_album.is_none() {
                        fallback_album = album;
                    }
                }
            }
        }
    }
    // 4. Last resort when the track itself has no cover at all: YouTube thumbnail.
    if allow_youtube_fallback && own.is_none() && svc.config.provider_enabled(ProviderId::YouTube) {
        if let Some(q) = queries.first() {
            if let Ok(hits) = crate::search::search_provider(svc, ProviderId::YouTube, q).await {
                if let Some((Some(cover), album)) = pick(hits, true) {
                    return (Some(cover), album.or(fallback_album));
                }
            }
        }
    }
    (own, fallback_album)
}
