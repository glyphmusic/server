//! Artist tags, popular tracks and similar songs from the shared provider cache.

use super::canonical_artist_key;
use crate::artist::ArtistResponse;
use crate::cache::{self, DAY, HOUR};
use crate::error::ApiErr;
use crate::merge::plain_words;
use crate::providers::{build_url, deezer, fetch_json, lastfm};
use crate::traits::{with_timeout, HttpRequest, Services};
use glyph_protocol::taste::{
    artist_genres, builtin_artist_genres, classify_tags_full, ArtistTags, TasteTagsRequest, TasteTagsResponse,
};
use glyph_protocol::{SimilarResponse, Track};
use serde::Deserialize;
use std::collections::HashSet;

const TAG_FOUND_TTL_S: u64 = 30 * DAY;
const TAG_MISS_TTL_S: u64 = 12 * HOUR;
const TOP_TRACKS_TTL_S: u64 = 7 * DAY;
const TOP_TRACKS_MISS_TTL_S: u64 = 2 * HOUR;
const MAX_TAG_BATCH: usize = 30;

/// Maps Deezer's well-known numeric `genre_id` values to canonical tag strings
/// without extra API round-trips.
fn deezer_genre_name(id: u64) -> Option<&'static str> {
    Some(match id {
        2 => "afrobeats",
        16 => "j-pop",
        52 => "pop",
        84 => "country",
        85 => "alternative",
        98 => "classical",
        106 => "electronic",
        113 => "dance",
        116 => "hip-hop",
        129 => "jazz",
        132 => "pop",
        144 => "reggae",
        152 => "rock",
        153 => "blues",
        165 => "r&b",
        169 => "soul",
        173 => "soundtrack",
        197 => "latin",
        464 => "metal",
        466 => "folk",
        _ => return None,
    })
}

/// Last.fm's XML-to-JSON bridge serializes 1-element lists as a single JSON
/// object and 0-element lists as a whitespace string or empty array.
fn de_one_or_many<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let v = serde_json::Value::deserialize(d)?;
    Ok(match v {
        serde_json::Value::Array(arr) => arr
            .into_iter()
            .filter_map(|x| serde_json::from_value(x).ok())
            .collect(),
        serde_json::Value::Object(_) => serde_json::from_value(v).ok().into_iter().collect(),
        _ => Vec::new(),
    })
}

#[derive(Deserialize)]
struct LfmTopTagsResp {
    toptags: Option<LfmTopTags>,
}
#[derive(Deserialize)]
struct LfmTopTags {
    #[serde(default, deserialize_with = "de_one_or_many")]
    tag: Vec<LfmTag>,
}
#[derive(Deserialize)]
struct LfmTag {
    #[serde(default)]
    name: String,
    #[serde(default, deserialize_with = "crate::providers::de_u64_lenient")]
    count: Option<u64>,
}

#[derive(Deserialize)]
struct LfmSimArtistsResp {
    similarartists: Option<LfmSimArtists>,
}
#[derive(Deserialize)]
struct LfmSimArtists {
    #[serde(default, deserialize_with = "de_one_or_many")]
    artist: Vec<LfmSimArtist>,
}
#[derive(Deserialize)]
struct LfmSimArtist {
    #[serde(default)]
    name: String,
}

async fn fetch_lastfm_tags(svc: &Services, artist: &str) -> (Vec<String>, Vec<String>) {
    let Some(key) = svc.config.secrets.lastfm_api_key.as_deref() else {
        return (Vec::new(), Vec::new());
    };
    let tags_url = build_url(
        "https://ws.audioscrobbler.com/2.0/",
        &[
            ("method", "artist.gettoptags"),
            ("artist", artist),
            ("autocorrect", "1"),
            ("api_key", key),
            ("format", "json"),
        ],
    );
    let sim_url = build_url(
        "https://ws.audioscrobbler.com/2.0/",
        &[
            ("method", "artist.getsimilar"),
            ("artist", artist),
            ("autocorrect", "1"),
            ("limit", "12"),
            ("api_key", key),
            ("format", "json"),
        ],
    );
    let timeout = svc.config.provider_timeout_ms.min(3_500);
    let (tags_res, sim_res) = futures::join!(
        with_timeout(&*svc.rt, timeout, fetch_json::<LfmTopTagsResp>(svc, HttpRequest::get(tags_url))),
        with_timeout(&*svc.rt, timeout, fetch_json::<LfmSimArtistsResp>(svc, HttpRequest::get(sim_url))),
    );
    let tags: Vec<String> = tags_res
        .and_then(Result::ok)
        .and_then(|r| r.toptags)
        .map(|t| {
            let max_count = t
                .tag
                .iter()
                .filter_map(|x| x.count)
                .max()
                .unwrap_or(100);
            let floor = (max_count / 6).clamp(10, 18);
            t.tag
                .into_iter()
                .filter(|x| x.count.unwrap_or(floor) >= floor && !x.name.trim().is_empty())
                .take(18)
                .map(|x| x.name)
                .collect()
        })
        .unwrap_or_default();
    let similar: Vec<String> = sim_res
        .and_then(Result::ok)
        .and_then(|r| r.similarartists)
        .map(|s| {
            s.artist
                .into_iter()
                .map(|a| a.name.trim().to_string())
                .filter(|n| !n.is_empty())
                .take(12)
                .collect()
        })
        .unwrap_or_default();
    (tags, similar)
}

#[derive(Deserialize)]
struct DzSearchArtistResp {
    #[serde(default)]
    data: Vec<DzArtistEntry>,
}
#[derive(Deserialize)]
struct DzArtistEntry {
    #[serde(default, deserialize_with = "crate::providers::de_u64_lenient")]
    id: Option<u64>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    nb_fan: Option<u64>,
}
#[derive(Deserialize)]
struct DzAlbumsResp {
    #[serde(default)]
    data: Vec<DzAlbumGenre>,
}
#[derive(Deserialize)]
struct DzAlbumGenre {
    #[serde(default, deserialize_with = "crate::providers::de_u64_lenient")]
    genre_id: Option<u64>,
}
#[derive(Deserialize)]
struct DzRelatedResp {
    #[serde(default)]
    data: Vec<DzRelatedArtist>,
}
#[derive(Deserialize)]
struct DzRelatedArtist {
    #[serde(default)]
    name: String,
}
#[derive(Deserialize)]
pub(super) struct DzTopTracksResp {
    #[serde(default)]
    pub(super) data: Vec<deezer::DzTrack>,
}

async fn fetch_deezer_tags(svc: &Services, artist: &str) -> (Vec<String>, Vec<String>) {
    let timeout = svc.config.provider_timeout_ms.min(3_000);
    let search_url = build_url("https://api.deezer.com/search/artist", &[("q", artist), ("limit", "6")]);
    let Some(Ok(found)) = with_timeout(
        &*svc.rt,
        timeout,
        fetch_json::<DzSearchArtistResp>(svc, HttpRequest::get(search_url)),
    )
    .await
    else {
        return (Vec::new(), Vec::new());
    };
    let want = plain_words(artist);
    let best = found
        .data
        .into_iter()
        .filter(|a| plain_words(&a.name) == want)
        .max_by_key(|a| a.nb_fan.unwrap_or(0));
    let Some(id) = best.and_then(|a| a.id) else {
        return (Vec::new(), Vec::new());
    };
    let alb_url = build_url(&format!("https://api.deezer.com/artist/{id}/albums"), &[("limit", "10")]);
    let rel_url = build_url(&format!("https://api.deezer.com/artist/{id}/related"), &[("limit", "12")]);
    let (alb_res, rel_res) = futures::join!(
        with_timeout(&*svc.rt, timeout, fetch_json::<DzAlbumsResp>(svc, HttpRequest::get(alb_url))),
        with_timeout(&*svc.rt, timeout, fetch_json::<DzRelatedResp>(svc, HttpRequest::get(rel_url))),
    );
    let mut tags = Vec::new();
    if let Some(Ok(albums)) = alb_res {
        let mut counts: Vec<(&'static str, usize)> = Vec::new();
        let mut total_tagged = 0usize;
        for a in albums.data {
            if let Some(name) = a.genre_id.and_then(deezer_genre_name) {
                total_tagged += 1;
                if let Some((_, c)) = counts.iter_mut().find(|(n, _)| *n == name) {
                    *c += 1;
                } else {
                    counts.push((name, 1));
                }
            }
        }
        let max_c = counts.iter().map(|(_, c)| *c).max().unwrap_or(0);
        // Order by discography dominance; drop single-album outliers when a clear primary genre exists.
        counts.sort_by(|a, b| b.1.cmp(&a.1));
        for (name, c) in counts {
            if total_tagged >= 4 && max_c >= 3 && c == 1 {
                continue;
            }
            tags.push(name.to_string());
        }
    }
    let similar = rel_res
        .and_then(Result::ok)
        .map(|r| {
            r.data
                .into_iter()
                .map(|a| a.name.trim().to_string())
                .filter(|n| !n.is_empty())
                .take(12)
                .collect()
        })
        .unwrap_or_default();
    (tags, similar)
}

/// Reuse raw tags from the existing 30-day cache, including older entries
/// that only exposed broad genres. No provider refresh is needed.
pub(super) fn refine_artist_tags(norm: &str, item: &mut ArtistTags) {
    item.genres = artist_genres(norm, &item.genres, &item.tags);
    if item.moods.is_empty() && !item.genres.is_empty() {
        item.moods = classify_tags_full(&item.genres, &item.artist).1;
    }
}

/// Fetches (or returns cached) canonical genres, moods, eras, tags, and similar
/// artists for a single artist name.
pub async fn lookup_artist_tags(svc: &Services, artist: &str) -> ArtistTags {
    let trimmed = artist.trim();
    let norm = canonical_artist_key(trimmed);
    if norm.is_empty() {
        return ArtistTags { artist: trimmed.to_string(), ..Default::default() };
    }
    let key = format!("tastetag:v1:{norm}");
    if let Some(mut hit) = cache::get_json::<ArtistTags>(&*svc.cache, &key).await {
        hit.artist = trimmed.to_string();
        refine_artist_tags(&norm, &mut hit);
        return hit;
    }

    let ((lfm_tags, lfm_sim), (dz_tags, dz_sim)) = futures::join!(
        fetch_lastfm_tags(svc, trimmed),
        fetch_deezer_tags(svc, trimmed),
    );
    let mut raw_tags = lfm_tags;
    raw_tags.extend(dz_tags);
    let (genres, moods, eras, tags) = classify_tags_full(&raw_tags, trimmed);

    let mut similar = Vec::new();
    let mut seen_sim: HashSet<String> = HashSet::new();
    seen_sim.insert(norm.clone());
    for name in lfm_sim.into_iter().chain(dz_sim) {
        let sk = canonical_artist_key(&name);
        if !sk.is_empty() && seen_sim.insert(sk) {
            similar.push(name);
            if similar.len() >= 15 {
                break;
            }
        }
    }

    let mut item = ArtistTags {
        artist: trimmed.to_string(),
        genres,
        moods,
        eras,
        tags,
        similar,
    };
    refine_artist_tags(&norm, &mut item);
    let ttl = if item.genres.is_empty() && item.tags.is_empty() && item.similar.is_empty() {
        TAG_MISS_TTL_S
    } else {
        TAG_FOUND_TTL_S
    };
    cache::put_json(&*svc.cache, &key, &item, ttl).await;
    item
}

/// Reads cached artist tags (or built-in fallback) without triggering upstream network calls.
pub(super) async fn cached_or_builtin_tags(svc: &Services, artist: &str) -> Option<ArtistTags> {
    let norm = canonical_artist_key(artist);
    if norm.is_empty() {
        return None;
    }
    let key = format!("tastetag:v1:{norm}");
    if let Some(mut hit) = cache::get_json::<ArtistTags>(&*svc.cache, &key).await {
        refine_artist_tags(&norm, &mut hit);
        return Some(hit);
    }
    let gs = builtin_artist_genres(&norm)?;
    let raw: Vec<String> = gs.iter().map(|s| (*s).to_string()).collect();
    let (genres, moods, eras, tags) = classify_tags_full(&raw, artist);
    Some(ArtistTags {
        artist: artist.to_string(),
        genres,
        moods,
        eras,
        tags,
        similar: Vec::new(),
    })
}

/// `POST /v1/taste/tags`: batch genre/mood/era/similar tag lookup.
pub async fn tags_batch(svc: &Services, req: TasteTagsRequest) -> Result<TasteTagsResponse, ApiErr> {
    let mut unique: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in req.artists {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > 120 {
            continue;
        }
        let k = canonical_artist_key(trimmed);
        if !k.is_empty() && seen.insert(k) {
            unique.push(trimmed.to_string());
            if unique.len() >= MAX_TAG_BATCH {
                break;
            }
        }
    }
    let items = futures::future::join_all(unique.iter().map(|a| lookup_artist_tags(svc, a))).await;
    Ok(TasteTagsResponse { items })
}

/// Fetches popular cover-rich tracks for an artist from cache (`artist:v1:*` or
/// `tastetop:v1:*`) or Deezer top tracks (cached 7 days).
pub(super) async fn fetch_artist_top_tracks(svc: &Services, artist: &str, limit: usize) -> Vec<Track> {
    let trimmed = artist.trim();
    let norm = canonical_artist_key(trimmed);
    if norm.is_empty() {
        return Vec::new();
    }
    // Reuse existing cached artist pages (14-day cache) before making any external call.
    let page_key = crate::artist::artist_key("en", trimmed);
    if let Some(page) = cache::get_json::<ArtistResponse>(&*svc.cache, &page_key).await {
        if !page.top.is_empty() {
            return page.top.into_iter().take(limit).collect();
        }
    }
    let top_key = format!("tastetop:v1:{norm}");
    if let Some(cached) = cache::get_json::<SimilarResponse>(&*svc.cache, &top_key).await {
        return cached.tracks.into_iter().take(limit).collect();
    }
    let timeout = svc.config.provider_timeout_ms.min(2_800);
    let search_url = build_url("https://api.deezer.com/search/artist", &[("q", trimmed), ("limit", "5")]);
    let Some(Ok(found)) = with_timeout(
        &*svc.rt,
        timeout,
        fetch_json::<DzSearchArtistResp>(svc, HttpRequest::get(search_url)),
    )
    .await
    else {
        return Vec::new();
    };
    let want = plain_words(trimmed);
    let best = found
        .data
        .into_iter()
        .filter(|a| plain_words(&a.name) == want)
        .max_by_key(|a| a.nb_fan.unwrap_or(0));
    let Some(id) = best.and_then(|a| a.id) else {
        cache::put_json(&*svc.cache, &top_key, &SimilarResponse { tracks: Vec::new() }, TOP_TRACKS_MISS_TTL_S).await;
        return Vec::new();
    };
    let top_url = build_url(&format!("https://api.deezer.com/artist/{id}/top"), &[("limit", "12")]);
    let tracks: Vec<Track> = with_timeout(
        &*svc.rt,
        timeout,
        fetch_json::<DzTopTracksResp>(svc, HttpRequest::get(top_url)),
    )
    .await
    .and_then(Result::ok)
    .map(|r| r.data.into_iter().map(|t| deezer::to_candidate(t).track).collect())
    .unwrap_or_default();
    let ttl = if tracks.is_empty() { TOP_TRACKS_MISS_TTL_S } else { TOP_TRACKS_TTL_S };
    cache::put_json(&*svc.cache, &top_key, &SimilarResponse { tracks: tracks.clone() }, ttl).await;
    tracks.into_iter().take(limit).collect()
}

/// Fetches similar tracks using the same `similar:{artist}:{title}` cache as `/v1/similar`.
pub(super) async fn fetch_similar_tracks_cached(svc: &Services, artist: &str, title: &str) -> Vec<Track> {
    let key = format!("similar:{}:{}", plain_words(artist), plain_words(title));
    if let Some(hit) = cache::get_json::<SimilarResponse>(&*svc.cache, &key).await {
        return hit.tracks;
    }
    let timeout = svc.config.provider_timeout_ms.min(3_200);
    let tracks = match with_timeout(&*svc.rt, timeout, lastfm::similar(svc, artist, title)).await {
        Some(Ok(t)) => {
            cache::put_json(&*svc.cache, &key, &SimilarResponse { tracks: t.clone() }, DAY).await;
            t
        }
        _ => Vec::new(),
    };
    tracks
}

/// Fetches cached Deezer chart tracks (reusing `/v1/chart` 1-hour cache).
pub(super) async fn fetch_chart_cached(svc: &Services) -> Vec<Track> {
    const KEY: &str = "chart:v1:deezer";
    if let Some(hit) = cache::get_json::<SimilarResponse>(&*svc.cache, KEY).await {
        return hit.tracks;
    }
    let timeout = svc.config.provider_timeout_ms.min(3_000);
    match with_timeout(&*svc.rt, timeout, deezer::chart(svc)).await {
        Some(Ok(cands)) => {
            let tracks: Vec<Track> = cands.into_iter().map(|c| c.track).collect();
            cache::put_json(&*svc.cache, KEY, &SimilarResponse { tracks: tracks.clone() }, HOUR).await;
            tracks
        }
        _ => Vec::new(),
    }
}
