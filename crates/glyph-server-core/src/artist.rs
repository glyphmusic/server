//! Artist metadata, service-based verification, and server-side full catalog cache.
//!
//! - **Service-based verification** (no arbitrary fan-count threshold): an artist
//!   is verified when a platform with native verification flags confirms them
//!   (Audius `is_verified`, SoundCloud `badges.verified`) or when at least two
//!   independent official catalog/encyclopedia services confirm an exact-name
//!   artist profile (Deezer official discography, Apple Music/iTunes, Spotify,
//!   Wikipedia music biography).
//! - **Complete server-side catalog caching**: on the first visit to an artist,
//!   the server indexes popular tracks plus tracks from the artist's releases
//!   (bounded per call for Worker subrequest safety), computes `total_songs` and
//!   `total_releases`, and caches the result for 30 days. After 12 hours, the
//!   server performs a lightweight 1-request album-list check and incrementally
//!   fetches tracks only for newly added releases.

use crate::accounts::{store::Voter, Accounts};
use crate::cache::{self, DAY};
use crate::merge::{normalize_title, plain_words};
use crate::providers::{self, build_url, fetch_json};
use crate::traits::{with_timeout, HttpRequest, RateDecision, Services};
use futures::stream::{self, StreamExt};
use glyph_protocol::{ArtistMetaItem, ArtistsMetaRequest, ArtistsMetaResponse, ExplicitRating, Track};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub const ARTIST_TTL: u64 = 30 * DAY;
pub const ARTIST_META_TTL: u64 = 14 * DAY;
pub const NOT_FOUND_TTL: u64 = DAY;

/// How often a cached artist checks Deezer for newly released albums/singles.
pub const RELEASE_CHECK_INTERVAL_MS: u64 = 12 * 3600 * 1000;
/// Minimum interval between incremental catalog-indexing passes on huge discographies.
const INDEX_COOLDOWN_MS: u64 = 15_000;
/// How often a cached artist page re-reads the song ratings and the similar
/// artists' badges (about 120 cache reads), instead of on every request.
const HYDRATE_INTERVAL_MS: u64 = 6 * 3600 * 1000;
const BIO_RETRY_MS: u64 = 6 * 3600 * 1000;

// Per-request bounds (albums indexed, album pages, uncached meta) come from
// `svc.config.budget()`: smaller on the Cloudflare Free plan.

const MAX_META_BATCH: usize = 25;
const VERIFY_TIMEOUT_MS: u64 = 3_500;
const ALBUM_CONCURRENCY: usize = 6;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ArtistResponse {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bio: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photo: Option<String>,
    /// Fast low-resolution portrait URL (~160-250 px) for instant preview & data saver.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photo_low: Option<String>,
    /// Medium-resolution portrait URL (~480-544 px) loaded between low and high.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub photo_medium: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banner: Option<String>,
    /// Fast low-resolution banner URL (~480 px) for instant preview & data saver.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banner_low: Option<String>,
    /// Medium-resolution banner URL (~1060 px) loaded between low and high.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banner_medium: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fans: Option<u64>,
    /// Distinct Glyph listeners currently following this artist (included in `fans`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glyph_fans: Option<u64>,
    #[serde(default)]
    pub verified: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub similar: Vec<String>,
    /// Related artists with portrait URL and service-verified badge when known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub similar_artists: Vec<ArtistMetaItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<ArtistLink>,
    /// The artist's popular songs first, followed by unique songs from their discography.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub top: Vec<Track>,
    /// The discography, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub releases: Vec<ArtistRelease>,
    /// Cached total unique song count across the artist's indexed catalog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_songs: Option<u32>,
    /// Cached total releases count in the discography.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_releases: Option<u32>,
    /// Whether all known releases have been indexed into this cached record.
    #[serde(default)]
    pub catalog_complete: bool,
}

/// One release of the artist (Deezer album id).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ArtistRelease {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_low_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_medium_url: Option<String>,
    /// `YYYY-MM-DD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released: Option<String>,
    /// `album`, `ep`, `single`, `compile`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_type: Option<String>,
    /// Number of tracks on this release, when indexed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracks: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ArtistLink {
    pub label: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedArtist {
    checked_at_ms: u64,
    #[serde(default)]
    last_index_ms: u64,
    #[serde(default)]
    deezer_id: Option<u64>,
    #[serde(default)]
    indexed_release_ids: Vec<String>,
    #[serde(default)]
    known_release_ids: Vec<String>,
    /// When ratings and similar-artist badges were last put into `response`.
    #[serde(default)]
    hydrated_at_ms: u64,
    #[serde(default)]
    bio_checked_at_ms: Option<u64>,
    response: ArtistResponse,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedArtistMeta {
    name: String,
    #[serde(default)]
    photo: Option<String>,
    #[serde(default)]
    photo_low: Option<String>,
    #[serde(default)]
    photo_medium: Option<String>,
    verified: bool,
}

/// Normalizes all image URLs on an [`ArtistResponse`] into 3 quality tiers
/// (`low`, `medium`, `high`). When `data_saver` is `true`, every image field is
/// replaced with its low-resolution version so data-saver clients only ever
/// download low-resolution images.
pub fn apply_image_variants(resp: &mut ArtistResponse, data_saver: bool) {
    if let Some(u) = resp.photo.as_deref() {
        let high = glyph_protocol::images::high_quality_url(u);
        let low = resp
            .photo_low
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| glyph_protocol::images::low_quality_url(&high));
        let medium = resp
            .photo_medium
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| glyph_protocol::images::medium_quality_url(&high));
        resp.photo_low = Some(low.clone());
        resp.photo_medium = Some(if data_saver { low.clone() } else { medium });
        resp.photo = Some(if data_saver { low } else { high });
    }
    if let Some(u) = resp.banner.as_deref() {
        let high = glyph_protocol::images::high_quality_url(u);
        let low = resp
            .banner_low
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| glyph_protocol::images::low_banner_url(&high));
        let medium = resp
            .banner_medium
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| glyph_protocol::images::medium_banner_url(&high));
        resp.banner_low = Some(low.clone());
        resp.banner_medium = Some(if data_saver { low.clone() } else { medium });
        resp.banner = Some(if data_saver { low } else { high });
    }
    for rel in &mut resp.releases {
        if let Some(u) = rel.cover_url.as_deref() {
            let high = glyph_protocol::images::high_quality_url(u);
            let low = glyph_protocol::images::low_quality_url(&high);
            let medium = glyph_protocol::images::medium_quality_url(&high);
            rel.cover_low_url = Some(low.clone());
            rel.cover_medium_url = Some(if data_saver { low.clone() } else { medium });
            rel.cover_url = Some(if data_saver { low } else { high });
        }
    }
    for tr in &mut resp.top {
        if let Some(u) = tr.cover_url.as_deref() {
            let high = glyph_protocol::images::high_quality_url(u);
            tr.cover_url = Some(if data_saver {
                glyph_protocol::images::low_quality_url(&high)
            } else {
                high
            });
        }
    }
    apply_meta_variants(&mut resp.similar_artists, data_saver);
}

/// Normalizes portrait URLs on a batch of [`ArtistMetaItem`]s into 3 quality tiers.
pub fn apply_meta_variants(items: &mut [ArtistMetaItem], data_saver: bool) {
    for item in items {
        if let Some(u) = item.photo.as_deref() {
            let high = glyph_protocol::images::high_quality_url(u);
            let low = item
                .photo_low
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| glyph_protocol::images::low_quality_url(&high));
            let medium = item
                .photo_medium
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| glyph_protocol::images::medium_quality_url(&high));
            item.photo_low = Some(low.clone());
            item.photo_medium = Some(if data_saver { low.clone() } else { medium });
            item.photo = Some(if data_saver { low } else { high });
        }
    }
}

const MUSIC_WORDS: &[&str] = &[
    "musician", "singer", "rapper", "band", "duo", "trio", "group", "dj", "producer", "songwriter", "composer",
    "vocalist", "guitarist", "drummer", "pianist", "record", "hip hop", "music", "musiker", "sänger", "sängerin",
    "komponist", "produzent", "рэп", "репер", "певец", "певица", "музыкант", "группа", "исполнитель", "продюсер",
    "композитор", "диджей", "автор песен",
];

pub(crate) fn is_musical(desc: &str) -> bool {
    let d = desc.to_lowercase();
    MUSIC_WORDS.iter().any(|w| d.contains(w))
}

pub(crate) fn names_match(name: &str, title: &str) -> bool {
    let base = title.split(" (").next().unwrap_or(title);
    crate::merge::artist_names_match(name, base)
}

fn meta_key(name: &str) -> String {
    format!("artist-meta:v4:{}", plain_words(name))
}

pub(crate) fn artist_key(lang: &str, name: &str) -> String {
    format!("artist:v10:{}:{}", lang.to_ascii_lowercase(), plain_words(name))
}

/// Request body for `POST /v1/artist/follow`.
#[derive(Debug, Clone, Deserialize)]
pub struct ArtistFollowRequest {
    pub name: String,
    pub on: bool,
}

/// Response body for `POST /v1/artist/follow`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ArtistFollowResponse {
    pub glyph_fans: u64,
}

/// Request body for `POST /v1/artist/follows` (sync the caller's full followed list).
#[derive(Debug, Clone, Deserialize)]
pub struct ArtistFollowsSyncRequest {
    #[serde(default)]
    pub names: Vec<String>,
}

/// Response body for `POST /v1/artist/follows`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ArtistFollowsSyncResponse {
    pub count: usize,
}

const MAX_FOLLOW_SYNC: usize = 500;
const FOLLOW_TOGGLES_PER_MIN: u32 = 60;
const FOLLOW_SYNCS_PER_HOUR: u32 = 12;

/// Privacy-preserving fixed-length hash of a follower identity (`acc:<uid>`, `id:<install>`, `ip:<ip>`).
pub fn follow_voter_hash(identity: &str) -> String {
    Sha256::digest(identity.as_bytes())
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Follower hash for a signed-in Glyph account id (used when deleting an account).
pub fn account_voter_hash(user_id: &str) -> String {
    follow_voter_hash(&format!("acc:{user_id}"))
}

fn normalize_follow_artist(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 160 {
        return None;
    }
    let key = plain_words(trimmed);
    (!key.is_empty() && key.len() <= 160).then_some(key)
}

/// Combines external audience numbers across providers without double-counting overlapping
/// listeners, picking the strongest real signal (Spotify monthly listeners/followers,
/// YouTube Music audience/subscribers, YouTube subscribers, SoundCloud/Audius followers,
/// Last.fm listeners, Deezer fans).
pub(crate) fn combine_external_fans(candidates: &[Option<u64>]) -> Option<u64> {
    candidates.iter().copied().flatten().filter(|&n| n > 0).max()
}

fn apply_glyph_fans(resp: &mut ArtistResponse, glyph_fans: u64) {
    let total = resp.fans.unwrap_or(0).saturating_add(glyph_fans);
    resp.fans = (total > 0).then_some(total);
    resp.glyph_fans = (glyph_fans > 0).then_some(glyph_fans);
}

async fn live_glyph_fans(accounts: Option<&Accounts>, name: &str) -> u64 {
    let Some(acc) = accounts else { return 0 };
    let Some(key) = normalize_follow_artist(name) else { return 0 };
    acc.store.artist_follow_count(&key).await.unwrap_or(0)
}

/// `POST /v1/artist/follow`: record or remove a Glyph follow for one artist.
pub async fn set_follow(
    svc: &Services,
    accounts: Option<&Accounts>,
    voter_identity: &str,
    req: ArtistFollowRequest,
) -> Result<ArtistFollowResponse, crate::ApiErr> {
    let Some(artist_key) = normalize_follow_artist(&req.name) else {
        return Err(crate::ApiErr::bad_request("invalid artist name"));
    };
    let voter = Voter::new(voter_identity);
    let vh = &voter.hash;
    if let RateDecision::Limited { retry_after_s } = svc.limiter.check(&format!("artist-follow:{vh}"), FOLLOW_TOGGLES_PER_MIN, 60).await {
        return Err(crate::ApiErr::rate_limited(retry_after_s));
    }
    let glyph_fans = match accounts {
        Some(acc) => acc
            .store
            .set_artist_follow(&artist_key, &voter, req.on, svc.rt.now_ms())
            .await
            .unwrap_or(0),
        None => 0,
    };
    Ok(ArtistFollowResponse { glyph_fans })
}

/// `POST /v1/artist/follows`: replace the caller's counted Glyph followed artists.
pub async fn sync_follows(
    svc: &Services,
    accounts: Option<&Accounts>,
    voter_identity: &str,
    req: ArtistFollowsSyncRequest,
) -> Result<ArtistFollowsSyncResponse, crate::ApiErr> {
    let voter = Voter::new(voter_identity);
    let vh = &voter.hash;
    if let RateDecision::Limited { retry_after_s } = svc.limiter.check(&format!("artist-follows-sync:{vh}"), FOLLOW_SYNCS_PER_HOUR, 3600).await {
        return Err(crate::ApiErr::rate_limited(retry_after_s));
    }
    let mut seen = HashSet::new();
    let keys: Vec<String> = req
        .names
        .iter()
        .filter_map(|n| normalize_follow_artist(n))
        .filter(|k| seen.insert(k.clone()))
        .take(MAX_FOLLOW_SYNC)
        .collect();
    let count = keys.len();
    if let Some(acc) = accounts {
        let _ = acc.store.sync_artist_follows(&voter, &keys, svc.rt.now_ms()).await;
    }
    Ok(ArtistFollowsSyncResponse { count })
}

/// MD5 of empty input: Deezer serves its generic grey placeholder under this hash.
const DEEZER_EMPTY_HASH: &str = "d41d8cd98f00b204e9800998ecf8427e";

/// Extracts the 32-hex MD5 image hash from a Deezer CDN artist or cover URL.
pub(crate) fn deezer_image_hash(url: &str) -> Option<&str> {
    let rest = url
        .split_once("/images/artist/")
        .or_else(|| url.split_once("/images/cover/"))
        .map(|(_, r)| r)?;
    let hash = rest.split('/').next()?;
    if hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_hexdigit()) && !hash.eq_ignore_ascii_case(DEEZER_EMPTY_HASH) {
        Some(hash)
    } else {
        None
    }
}

/// Returns `true` when a Deezer artist picture URL is a blank placeholder or shares
/// its MD5 hash with one of the artist's album/track covers (Deezer substitutes an
/// album cover as `artist.picture_xl` whenever an artist has no uploaded portrait).
pub(crate) fn is_deezer_fake_cover<'a>(dz_photo: &str, mut cover_urls: impl Iterator<Item = &'a str>) -> bool {
    if !dz_photo.contains("/images/artist/") {
        return false;
    }
    let Some(artist_hash) = deezer_image_hash(dz_photo) else {
        return true;
    };
    cover_urls.any(|c| deezer_image_hash(c).is_some_and(|h| h.eq_ignore_ascii_case(artist_hash)))
}

/// SHA-256 of Deezer's blank artist picture (grey person icon) at 56x56.
const DEEZER_BLANK_56_SHA256: &str = "45783de2828b2c9d870849dc03eb00393e2458acea79a81b0b8e6843378a2c5f";

/// Deezer keeps a normal-looking picture hash for many artists without a photo,
/// but its CDN redirects that hash to the blank picture. The URL alone cannot
/// tell, so load the tiny 56x56 variant and compare it with the blank one.
/// Any error counts as "not blank" so a network hiccup never drops a real photo.
async fn deezer_photo_is_blank(svc: &Services, url: &str) -> bool {
    if !url.contains("/images/artist/") {
        return false;
    }
    let Some(hash) = deezer_image_hash(url) else { return true };
    let small = format!("https://cdn-images.dzcdn.net/images/artist/{hash}/56x56-000000-80-0-0.jpg");
    match with_timeout(&*svc.rt, VERIFY_TIMEOUT_MS, svc.http.send(HttpRequest::get(small))).await {
        Some(Ok(r)) if r.status == 200 => {
            Sha256::digest(&r.body).iter().map(|b| format!("{b:02x}")).collect::<String>() == DEEZER_BLANK_56_SHA256
        }
        _ => false,
    }
}

/// YouTube gives channels without a picture a template: one flat colour with a
/// single white letter. Loads a tiny copy of a YouTube picture and checks it.
/// Errors count as "real" so a network hiccup never drops a real photo.
async fn youtube_photo_is_template(svc: &Services, url: &str) -> bool {
    if !(url.contains("ggpht.com/") || url.contains("googleusercontent.com/")) {
        return false;
    }
    let base = url.split('=').next().unwrap_or(url);
    let small = format!("{base}=s48-c");
    match with_timeout(&*svc.rt, VERIFY_TIMEOUT_MS, svc.http.send(HttpRequest::get(small))).await {
        Some(Ok(r)) if r.status == 200 => image::load_from_memory(&r.body).is_ok_and(|img| is_template_picture(&img)),
        _ => false,
    }
}

/// Keeps `photo` only when it is not a YouTube "no picture" template.
async fn real_youtube_photo(svc: &Services, photo: Option<String>) -> Option<String> {
    match photo {
        Some(u) if youtube_photo_is_template(svc, &u).await => None,
        other => other,
    }
}

/// One flat colour, or one flat coloured background with a single white letter.
pub(crate) fn is_template_picture(img: &image::DynamicImage) -> bool {
    let small = img.resize_exact(32, 32, image::imageops::FilterType::Triangle).to_rgb8();
    let bg = small.get_pixel(0, 0).0;
    let near = |p: [u8; 3], q: [u8; 3], d: u8| p.iter().zip(q).all(|(a, b)| a.abs_diff(b) <= d);
    if ![(31, 0), (0, 31), (31, 31)].iter().all(|&(x, y)| near(small.get_pixel(x, y).0, bg, 12)) {
        return false;
    }
    let total = small.pixels().len();
    let flat = small.pixels().filter(|p| near(p.0, bg, 14)).count();
    if flat * 100 >= total * 98 {
        return true;
    }
    // The letter avatars sit on a coloured background; white logos on black
    // or grey are real pictures.
    let bg_colour = bg.iter().max().unwrap_or(&0) - bg.iter().min().unwrap_or(&0);
    let bg_light = bg.iter().map(|c| u16::from(*c)).sum::<u16>() / 3;
    if bg_colour < 22 || bg_light < 45 || flat * 100 < total * 75 {
        return false;
    }
    small.pixels().filter(|p| !near(p.0, bg, 14)).all(|p| {
        let mut ts = Vec::with_capacity(3);
        for k in 0..3 {
            let room = 255 - i16::from(bg[k]);
            let step = i16::from(p.0[k]) - i16::from(bg[k]);
            if room < 24 {
                if step.abs() > 20 {
                    return false;
                }
            } else {
                ts.push(f32::from(step) / f32::from(room));
            }
        }
        let (lo, hi) = ts.iter().fold((f32::MAX, f32::MIN), |(l, h), t| (l.min(*t), h.max(*t)));
        ts.is_empty() || (lo > -0.12 && hi < 1.12 && hi - lo < 0.18)
    })
}

/// Service-level verification signals (no fan-count threshold).
#[derive(Default)]
struct VerifySignals {
    audius_verified: Option<bool>,
    soundcloud_verified: Option<bool>,
    deezer_official: Option<bool>,
    itunes_official: Option<bool>,
    spotify_official: Option<bool>,
    wiki_musical: bool,
}

/// Decides artist verification solely from service responses.
/// Returns `None` when upstream calls failed so callers never cache a transient error as `false`.
fn evaluate_verified(s: &VerifySignals) -> Option<bool> {
    if s.audius_verified == Some(true) || s.soundcloud_verified == Some(true) {
        return Some(true);
    }
    let catalog_confirmations = usize::from(s.deezer_official == Some(true))
        + usize::from(s.itunes_official == Some(true))
        + usize::from(s.spotify_official == Some(true))
        + usize::from(s.wiki_musical);
    if catalog_confirmations >= 2 {
        return Some(true);
    }
    let answered = usize::from(s.audius_verified.is_some())
        + usize::from(s.soundcloud_verified.is_some())
        + usize::from(s.deezer_official.is_some())
        + usize::from(s.itunes_official.is_some())
        + usize::from(s.spotify_official.is_some())
        + usize::from(s.wiki_musical);
    if answered >= 2 || (answered >= 1 && s.deezer_official == Some(false) && s.itunes_official != Some(true)) {
        Some(false)
    } else {
        None
    }
}

#[derive(Deserialize)]
struct DzSearchResp {
    #[serde(default)]
    data: Vec<DzArtistItem>,
}

#[derive(Deserialize)]
struct DzArtistItem {
    #[serde(default, deserialize_with = "crate::providers::de_u64_lenient")]
    id: Option<u64>,
    #[serde(default)]
    name: String,
    link: Option<String>,
    picture: Option<String>,
    picture_medium: Option<String>,
    picture_big: Option<String>,
    picture_xl: Option<String>,
    #[serde(default, deserialize_with = "crate::providers::de_u64_lenient")]
    nb_fan: Option<u64>,
    #[serde(default, deserialize_with = "crate::providers::de_u64_lenient")]
    nb_album: Option<u64>,
}

struct DzFound {
    name: String,
    photo: Option<String>,
    fans: Option<u64>,
    nb_album: Option<u64>,
    link: Option<String>,
    id: Option<u64>,
}

async fn lookup_deezer(svc: &Services, name: &str) -> Result<Option<DzFound>, crate::providers::ProviderError> {
    let url = build_url("https://api.deezer.com/search/artist", &[("q", name), ("limit", "10")]);
    let resp: DzSearchResp = fetch_json(svc, HttpRequest::get(url)).await?;
    let best = resp
        .data
        .into_iter()
        .filter(|a| crate::merge::artist_names_match(&a.name, name))
        .max_by_key(|a| (a.nb_album.unwrap_or(0) > 0, a.nb_fan.unwrap_or(0)));
    Ok(best.map(|best| {
        let photo = best.picture_xl.or(best.picture_big).or(best.picture_medium).or(best.picture);
        DzFound {
            name: best.name,
            photo,
            fans: best.nb_fan,
            nb_album: best.nb_album,
            link: best.link,
            id: best.id,
        }
    }))
}

#[derive(Deserialize)]
struct DzList<T> {
    #[serde(default = "Vec::new")]
    data: Vec<T>,
    #[serde(default)]
    next: Option<String>,
}

#[derive(Deserialize)]
struct DzRelease {
    #[serde(default, deserialize_with = "crate::providers::de_u64_lenient")]
    id: Option<u64>,
    #[serde(default)]
    title: String,
    cover_xl: Option<String>,
    cover_big: Option<String>,
    release_date: Option<String>,
    record_type: Option<String>,
}

#[derive(Deserialize)]
struct DzRelatedArtist {
    #[serde(default)]
    name: String,
    picture_xl: Option<String>,
    picture_big: Option<String>,
    picture_medium: Option<String>,
}

async fn fetch_deezer_albums(svc: &Services, id: u64, max_pages: usize) -> Vec<ArtistRelease> {
    let base = format!("https://api.deezer.com/artist/{id}/albums");
    let mut raw: Vec<ArtistRelease> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    for page in 0..max_pages {
        let index = (page * 100).to_string();
        let url = build_url(&base, &[("limit", "100"), ("index", &index)]);
        let Ok(list) = fetch_json::<DzList<DzRelease>>(svc, HttpRequest::get(url)).await else {
            break;
        };
        let count = list.data.len();
        for r in list.data {
            let Some(rid) = r.id.map(|v| v.to_string()) else { continue };
            let title = r.title.trim().to_string();
            if title.is_empty() || !seen_ids.insert(rid.clone()) {
                continue;
            }
            let cover_url = [r.cover_xl, r.cover_big]
                .into_iter()
                .flatten()
                .find(|u| providers::deezer::is_valid_deezer_cover(u))
                .map(|u| glyph_protocol::images::high_quality_url(&u));
            let cover_low_url = cover_url.as_deref().map(glyph_protocol::images::low_quality_url);
            let cover_medium_url = cover_url.as_deref().map(glyph_protocol::images::medium_quality_url);
            raw.push(ArtistRelease {
                id: rid,
                title,
                cover_url,
                cover_low_url,
                cover_medium_url,
                released: r.release_date.filter(|d| d.len() == 10 && !d.starts_with("0000")),
                record_type: r.record_type,
                tracks: None,
            });
        }
        if count < 100 || list.next.is_none() {
            break;
        }
    }
    raw.sort_by(|a, b| b.released.cmp(&a.released));
    let mut seen_titles = HashSet::new();
    raw.retain(|r| seen_titles.insert(r.title.to_lowercase()));
    raw
}

async fn fetch_deezer_top_limit(svc: &Services, id: u64, limit: usize) -> Vec<Track> {
    let lim = limit.to_string();
    let url = build_url(&format!("https://api.deezer.com/artist/{id}/top"), &[("limit", lim.as_str())]);
    fetch_json::<DzList<providers::deezer::DzTrack>>(svc, HttpRequest::get(url))
        .await
        .map(|l| l.data.into_iter().map(|t| providers::deezer::to_candidate(t).track).collect())
        .unwrap_or_default()
}

async fn fetch_deezer_top(svc: &Services, id: u64) -> Vec<Track> {
    fetch_deezer_top_limit(svc, id, 50).await
}

async fn fetch_deezer_related(svc: &Services, id: u64) -> Vec<(String, Option<String>)> {
    let url = build_url(&format!("https://api.deezer.com/artist/{id}/related"), &[("limit", "20")]);
    fetch_json::<DzList<DzRelatedArtist>>(svc, HttpRequest::get(url))
        .await
        .map(|l| {
            l.data
                .into_iter()
                .filter_map(|a| {
                    let name = a.name.trim().to_string();
                    if name.is_empty() {
                        return None;
                    }
                    let photo = a.picture_xl.or(a.picture_big).or(a.picture_medium);
                    Some((name, photo))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Fetches tracks of a single Deezer album/EP/single release.
async fn fetch_release_tracks(svc: &Services, release: &ArtistRelease) -> Option<Vec<Track>> {
    let url = build_url(&format!("https://api.deezer.com/album/{}/tracks", release.id), &[("limit", "100")]);
    let list: DzList<providers::deezer::DzTrack> = fetch_json(svc, HttpRequest::get(url)).await.ok()?;
    let tracks: Vec<Track> = list
        .data
        .into_iter()
        .map(|t| {
            let mut tr = providers::deezer::to_candidate(t).track;
            if tr.album.as_deref().is_none_or(|a| a.trim().is_empty()) {
                tr.album = Some(release.title.clone());
            }
            if tr.cover_url.is_none() {
                tr.cover_url = release.cover_url.clone();
            }
            tr
        })
        .collect();
    Some(tracks)
}

/// Priority when selecting which releases to index first: Albums -> EPs -> Singles -> Compilations.
fn release_priority(record_type: Option<&str>) -> u8 {
    match record_type.map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("album") => 0,
        Some("ep") => 1,
        Some("single") => 2,
        _ => 3,
    }
}

/// Merges `incoming` tracks into `target`, deduplicating by ISRC or normalized title
/// while preserving `target`'s existing order (popular tracks stay first) and
/// upgrading explicitness ratings when an explicit edition exists.
fn merge_artist_tracks(target: &mut Vec<Track>, incoming: Vec<Track>) {
    let mut by_isrc: HashMap<String, usize> = HashMap::new();
    let mut by_title: HashMap<String, usize> = HashMap::new();
    for (i, t) in target.iter().enumerate() {
        if let Some(isrc) = t.isrc.as_ref().filter(|s| !s.is_empty()) {
            by_isrc.insert(isrc.to_ascii_uppercase(), i);
        }
        let nt = normalize_title(&t.title);
        if !nt.is_empty() {
            by_title.entry(nt).or_insert(i);
        }
    }
    for tr in incoming {
        let isrc_key = tr.isrc.as_ref().filter(|s| !s.is_empty()).map(|s| s.to_ascii_uppercase());
        let nt = normalize_title(&tr.title);
        let existing_idx = isrc_key
            .as_ref()
            .and_then(|i| by_isrc.get(i).copied())
            .or_else(|| (!nt.is_empty()).then(|| by_title.get(&nt).copied()).flatten());
        if let Some(idx) = existing_idx {
            let cur = &mut target[idx];
            if cur.id == tr.id && tr.artist.len() > cur.artist.len() && tr.artist.contains(", ") {
                cur.artist.clone_from(&tr.artist);
            }
            let merged = cur.rating().merge(tr.rating());
            if merged != cur.rating() || (merged == ExplicitRating::Explicit && !cur.explicit) {
                cur.set_rating(merged);
            }
            if cur.album.is_none() {
                cur.album = tr.album;
            }
            if cur.cover_url.is_none() {
                cur.cover_url = tr.cover_url;
            }
            if cur.isrc.is_none() {
                cur.isrc = tr.isrc;
            }
        } else {
            let idx = target.len();
            if let Some(i) = isrc_key {
                by_isrc.insert(i, idx);
            }
            if !nt.is_empty() {
                by_title.insert(nt, idx);
            }
            target.push(tr);
        }
    }
}

/// Fetches tracklists for up to `max_albums` unindexed releases, merges unique songs
/// into `tracks`, updates `release.tracks` counts and `indexed_ids`, and returns
/// `true` when all releases are now indexed.
async fn index_releases(
    svc: &Arc<Services>,
    releases: &mut [ArtistRelease],
    indexed_ids: &mut Vec<String>,
    tracks: &mut Vec<Track>,
    max_albums: usize,
) -> bool {
    let done_set: HashSet<String> = indexed_ids.iter().cloned().collect();
    let mut todo_indices: Vec<usize> = releases
        .iter()
        .enumerate()
        .filter(|(_, r)| !done_set.contains(&r.id))
        .map(|(i, _)| i)
        .collect();
    if todo_indices.is_empty() {
        return true;
    }
    todo_indices.sort_by_key(|&i| (release_priority(releases[i].record_type.as_deref()), i));
    let batch: Vec<(usize, ArtistRelease)> = todo_indices
        .iter()
        .take(max_albums)
        .map(|&i| (i, releases[i].clone()))
        .collect();
    let futs: Vec<_> = batch
        .into_iter()
        .map(|(idx, rel)| {
            let svc = Arc::clone(svc);
            async move {
                let fetched = fetch_release_tracks(&svc, &rel).await;
                (idx, rel.id, fetched)
            }
        })
        .collect();
    let mut results: Vec<_> = stream::iter(futs).buffer_unordered(ALBUM_CONCURRENCY).collect().await;
    // Merge newest releases in deterministic order.
    results.sort_by_key(|(idx, _, _)| *idx);
    let mut fetched_any_failed = false;
    for (idx, rid, res) in results {
        match res {
            Some(album_tracks) => {
                releases[idx].tracks = Some(album_tracks.len() as u32);
                merge_artist_tracks(tracks, album_tracks);
                if !indexed_ids.contains(&rid) {
                    indexed_ids.push(rid);
                }
            }
            None => {
                fetched_any_failed = true;
            }
        }
    }
    !fetched_any_failed && indexed_ids.len() >= releases.len()
}

/// Hydrates `similar_artists` from the lightweight `artist-meta:v1:` cache (0 upstream calls).
async fn hydrate_similar_meta(svc: &Arc<Services>, items: &mut [ArtistMetaItem]) {
    if items.is_empty() {
        return;
    }
    let keys: Vec<(usize, String)> = items
        .iter()
        .enumerate()
        .map(|(i, item)| (i, meta_key(&item.name)))
        .collect();
    let futs: Vec<_> = keys
        .into_iter()
        .map(|(i, k)| {
            let svc = Arc::clone(svc);
            async move { (i, cache::get_json::<CachedArtistMeta>(&*svc.cache, &k).await) }
        })
        .collect();
    let hits: Vec<_> = stream::iter(futs).buffer_unordered(12).collect().await;
    for (i, hit) in hits {
        if let Some(m) = hit {
            items[i].verified = Some(m.verified);
            if m.photo.is_some() {
                items[i].photo = m.photo;
                items[i].photo_low = m.photo_low.or_else(|| {
                    items[i].photo.as_deref().map(glyph_protocol::images::low_quality_url)
                });
                items[i].photo_medium = m.photo_medium.or_else(|| {
                    items[i].photo.as_deref().map(glyph_protocol::images::medium_quality_url)
                });
            }
        }
    }
}

struct WikiArtist {
    bio: String,
    url: String,
    original_img: Option<String>,
    thumb_img: Option<String>,
}

async fn lookup_wikipedia(svc: &Services, name: &str, lang: &str) -> Option<WikiArtist> {
    let lang = if matches!(lang, "en" | "de" | "ru") { lang } else { "en" };
    let mut langs = vec![lang];
    if lang != "en" {
        langs.push("en");
    }
    for l in langs {
        if let Some(res) = lookup_wikipedia_in(svc, name, l).await {
            return Some(res);
        }
    }
    None
}

async fn lookup_wikipedia_in(svc: &Services, name: &str, lang: &str) -> Option<WikiArtist> {
    let search_url = build_url(
        &format!("https://{lang}.wikipedia.org/w/api.php"),
        &[("action", "query"), ("list", "search"), ("srsearch", name), ("srlimit", "5"), ("format", "json")],
    );
    let found: Value = fetch_json(svc, HttpRequest::get(search_url)).await.ok()?;
    let titles: Vec<String> = found["query"]["search"]
        .as_array()?
        .iter()
        .filter_map(|h| h["title"].as_str().map(str::to_string))
        .collect();

    for title in titles.into_iter().filter(|t| names_match(name, t)) {
        let mut summary_url = match url::Url::parse(&format!("https://{lang}.wikipedia.org/api/rest_v1/page/summary/")) {
            Ok(u) => u,
            Err(_) => continue,
        };
        if let Ok(mut segs) = summary_url.path_segments_mut() {
            segs.pop_if_empty().push(&title.replace(' ', "_"));
        }
        let Ok(s) = fetch_json::<Value>(svc, HttpRequest::get(summary_url.as_str())).await else { continue };
        if s["type"].as_str() == Some("disambiguation") {
            continue;
        }
        let description = s["description"].as_str().unwrap_or("").trim();
        let bio = s["extract"].as_str().unwrap_or("").trim().to_string();
        if !is_musical(if description.is_empty() { bio.split('.').next().unwrap_or("") } else { description }) {
            continue;
        }
        if bio.is_empty() {
            continue;
        }
        let page = s["content_urls"]["desktop"]["page"].as_str().unwrap_or("").to_string();
        let original_img = s["originalimage"]["source"].as_str().map(str::to_string);
        let thumb_img = s["thumbnail"]["source"].as_str().map(str::to_string);
        return Some(WikiArtist { bio, url: page, original_img, thumb_img });
    }
    None
}

struct ArtistProfiles {
    wiki: Option<WikiArtist>,
    youtube: Option<providers::youtube::YouTubeArtist>,
    lastfm: Option<providers::lastfm::ArtistInfo>,
    // Keep unavailable providers distinct from a successful search with no match.
    audius: Option<Option<providers::audius::AudiusArtist>>,
    soundcloud: Option<Option<providers::soundcloud::SoundCloudArtist>>,
}

impl ArtistProfiles {
    fn biography(&self) -> Option<String> {
        let sc = self.soundcloud.as_ref().and_then(Option::as_ref);
        let au = self.audius.as_ref().and_then(Option::as_ref);
        let candidates = [
            self.wiki.as_ref().map(|w| w.bio.as_str()),
            self.lastfm.as_ref().and_then(|a| a.bio.as_deref()),
            sc.filter(|a| a.verified).and_then(|a| a.description.as_deref()),
            au.filter(|a| a.is_verified).and_then(|a| a.bio.as_deref()),
            self.youtube.as_ref().and_then(|a| a.description.as_deref()),
            sc.and_then(|a| a.description.as_deref()),
            au.and_then(|a| a.bio.as_deref()),
        ];
        let text = candidates.into_iter().flatten().map(str::trim).find(|s| !s.is_empty())?;
        Some(text.chars().take(2000).collect())
    }

    fn lastfm_link(&self, name: &str) -> Option<ArtistLink> {
        if self.wiki.is_some() || self.lastfm.as_ref()?.bio.is_none() {
            return None;
        }
        let mut url = url::Url::parse("https://www.last.fm/music/").ok()?;
        url.path_segments_mut().ok()?.pop_if_empty().push(name).push("+wiki");
        Some(ArtistLink { label: "Last.fm".into(), url: url.into() })
    }
}

/// Channel text lives on the browse page even when another service supplied
/// both images. Fetch it alongside the catalog, never after all other providers.
async fn artist_profiles(svc: &Services, name: &str, lang: &str) -> ArtistProfiles {
    use glyph_protocol::ProviderId;
    let rt = &*svc.rt;
    let (wiki, youtube, audius, soundcloud, lastfm) = futures::join!(
        with_timeout(rt, VERIFY_TIMEOUT_MS, lookup_wikipedia(svc, name, lang)),
        with_timeout(rt, VERIFY_TIMEOUT_MS, providers::youtube::lookup_artist(svc, name, true)),
        with_timeout(rt, VERIFY_TIMEOUT_MS, providers::audius::lookup_artist(svc, name)),
        async {
            if !svc.config.provider_enabled(ProviderId::SoundCloud) { return None; }
            with_timeout(rt, VERIFY_TIMEOUT_MS, providers::soundcloud::lookup_artist(svc, name)).await
        },
        async {
            if !svc.config.provider_enabled(ProviderId::LastFm) { return None; }
            with_timeout(rt, VERIFY_TIMEOUT_MS, providers::lastfm::artist_info(svc, name)).await
        },
    );
    ArtistProfiles {
        wiki: wiki.flatten(),
        youtube: youtube.and_then(Result::ok).flatten(),
        audius: audius.and_then(Result::ok),
        soundcloud: soundcloud.and_then(Result::ok),
        lastfm: lastfm.and_then(Result::ok).flatten(),
    }
}

async fn refresh_bio(svc: &Services, cached: &mut CachedArtist, name: &str, lang: &str, now: u64) {
    let profiles = artist_profiles(svc, name, lang).await;
    cached.response.bio = profiles.biography();
    cached.bio_checked_at_ms = Some(now);
    let source = profiles.wiki.as_ref().filter(|w| !w.url.is_empty())
        .map(|w| ArtistLink { label: "Wikipedia".into(), url: w.url.clone() })
        .or_else(|| profiles.lastfm_link(name));
    if let Some(link) = source {
        cached.response.url = Some(link.url.clone());
        if !cached.response.links.iter().any(|old| old.url == link.url) {
            cached.response.links.insert(0, link);
        }
    }
}

/// Start each follow-up as soon as the Deezer id is known. A slow picture
/// check or related artist must not delay indexing the first album.
async fn load_catalog(
    svc: &Arc<Services>,
    id: u64,
    top: &mut Vec<Track>,
    releases: &mut Vec<ArtistRelease>,
    indexed_ids: &mut Vec<String>,
) -> bool {
    let budget = svc.config.budget();
    (*top, *releases) = futures::join!(
        fetch_deezer_top(svc, id),
        fetch_deezer_albums(svc, id, budget.album_pages()),
    );
    // One concurrent batch is enough to open a large discography. Use the
    // remaining allowance after the response, keeping small catalogs complete.
    let limit = budget.albums_per_call().min(ALBUM_CONCURRENCY);
    let complete = index_releases(svc, releases, indexed_ids, top, limit).await;
    crate::rating::apply_cached_ratings(svc, top).await;
    complete
}

async fn load_related(svc: &Arc<Services>, id: u64) -> Vec<ArtistMetaItem> {
    let mut items: Vec<_> = fetch_deezer_related(svc, id)
        .await
        .into_iter()
        .map(|(name, p)| {
            let photo = p.map(|u| glyph_protocol::images::high_quality_url(&u));
            let photo_low = photo.as_deref().map(glyph_protocol::images::low_quality_url);
            let photo_medium = photo.as_deref().map(glyph_protocol::images::medium_quality_url);
            ArtistMetaItem { name, photo, photo_low, photo_medium, verified: None }
        })
        .collect();
    hydrate_similar_meta(svc, &mut items).await;
    items
}

/// Lookup full artist metadata and catalog (without Glyph follow overlay; tests/legacy callers).
pub async fn lookup(svc: &Arc<Services>, name: &str, lang: &str) -> Result<ArtistResponse, crate::ApiErr> {
    lookup_with_follows(svc, None, name, lang).await
}

/// Lookup full artist metadata and catalog, checking `Services::cache` first,
/// performing server-side incremental new-release updates automatically, and
/// overlaying live Glyph follower counts on top of cached external audience stats.
pub async fn lookup_with_follows(
    svc: &Arc<Services>,
    accounts: Option<&Accounts>,
    name: &str,
    lang: &str,
) -> Result<ArtistResponse, crate::ApiErr> {
    let name = name.trim();
    if name.is_empty() {
        return Err(crate::ApiErr::bad_request("name is required"));
    }
    let key = artist_key(lang, name);
    let now = svc.rt.now_ms();

    if let Some(mut cached) = cache::get_json::<CachedArtist>(&*svc.cache, &key).await {
        // Repair legacy entries in the background so cached profiles open
        // immediately, even when the biography provider is slow.
        let due_bio = (cached.response.photo.is_some() || cached.response.fans.is_some()
            || !cached.response.top.is_empty() || !cached.response.releases.is_empty())
            && cached.response.bio.as_deref().is_none_or(|b| b.trim().is_empty())
            && cached.bio_checked_at_ms.is_none_or(|at| now.saturating_sub(at) >= BIO_RETRY_MS);
        let retry_bio = due_bio;
        // The stored page answers at once; checking for new releases, indexing
        // more albums and re-reading ratings run after the answer went out.
        let due_release = cached.deezer_id.is_some() && now.saturating_sub(cached.checked_at_ms) >= RELEASE_CHECK_INTERVAL_MS;
        let due_index = cached.deezer_id.is_some()
            && !due_release
            && !cached.response.catalog_complete
            && now.saturating_sub(cached.last_index_ms) >= INDEX_COOLDOWN_MS;
        let due_hydrate = now.saturating_sub(cached.hydrated_at_ms) >= HYDRATE_INTERVAL_MS;
        let mut resp = cached.response.clone();
        if due_release || due_index || due_hydrate || due_bio {
            let (svc, key) = (Arc::clone(svc), key.clone());
            let albums = if due_index { svc.config.budget().albums_per_call() } else { 0 };
            let retry = retry_bio.then(|| (name.to_owned(), lang.to_owned()));
            svc.rt.clone().defer(Box::pin(async move {
                if let Some((name, lang)) = retry {
                    refresh_bio(&svc, &mut cached, &name, &lang, now).await;
                }
                refresh_cached(&svc, &key, cached, now, due_release, albums, due_hydrate).await;
            })).await;
        }
        apply_image_variants(&mut resp, false);
        let glyph_fans = live_glyph_fans(accounts, &resp.name).await;
        apply_glyph_fans(&mut resp, glyph_fans);
        return Ok(resp);
    }

    // On a miss, each provider can continue independently of the slowest
    // biography or verification lookup. Keep the existing per-request limits.
    let mut top = Vec::new();
    let mut releases = Vec::new();
    let mut indexed_release_ids = Vec::new();
    let dz_fut = async {
        let result = lookup_deezer(svc, name).await;
        let dz = result.as_ref().ok().and_then(Option::as_ref);
        let photo = async {
            let url = dz?.photo.as_deref()?;
            if url.contains("/images/artist/") && deezer_image_hash(url).is_none() {
                return None;
            }
            (!deezer_photo_is_blank(svc, url).await).then(|| url.to_owned())
        };
        let catalog = async {
            let Some(id) = dz.and_then(|d| d.id) else { return (true, Vec::new()) };
            futures::join!(
                load_catalog(svc, id, &mut top, &mut releases, &mut indexed_release_ids),
                load_related(svc, id),
            )
        };
        let ((complete, related), portrait) = futures::join!(catalog, photo);
        (result, complete, related, portrait)
    };
    let profiles = artist_profiles(svc, name, lang);
    let itunes_fut = with_timeout(&*svc.rt, VERIFY_TIMEOUT_MS, providers::itunes::lookup_artist(svc, name));
    let ytm_fut = with_timeout(&*svc.rt, VERIFY_TIMEOUT_MS, providers::youtube::lookup_music_artist(svc, name));
    let sp_fut = async {
        let result = if svc.config.provider_enabled(glyph_protocol::ProviderId::Spotify) {
            with_timeout(&*svc.rt, VERIFY_TIMEOUT_MS, providers::spotify::lookup_artist(svc, name))
                .await
                .and_then(Result::ok)
        } else {
            None
        };
        let monthly = match result.as_ref().and_then(Option::as_ref).and_then(|s| s.url.as_deref()) {
            Some(url) => with_timeout(&*svc.rt, 2_500, providers::spotify::fetch_monthly_listeners(svc, url))
                .await
                .flatten(),
            None => None,
        };
        (result, monthly)
    };
    let (deezer, profiles, itunes_res, ytm_res, (sp_res, sp_monthly)) =
        futures::join!(dz_fut, profiles, itunes_fut, ytm_fut, sp_fut);
    let bio = profiles.biography();
    let lastfm_link = profiles.lastfm_link(name);
    let ArtistProfiles { wiki, youtube: yt_artist, audius: audius_res, soundcloud: sc_res, lastfm } = profiles;
    let lfm_listeners = lastfm.and_then(|a| a.listeners);

    let (dz_res, catalog_complete, similar_artists, non_blank_dz_photo) = deezer;
    let dz = dz_res.as_ref().ok().and_then(|o| o.as_ref());
    let itunes = itunes_res.as_ref().and_then(|r| r.as_ref().ok()).and_then(|o| o.as_ref());
    let audius = audius_res.as_ref().and_then(Option::as_ref);
    let ytm = ytm_res.as_ref().and_then(|r| r.as_ref().ok()).and_then(|o| o.as_ref());
    let sc = sc_res.as_ref().and_then(|o| o.as_ref());
    let sp = sp_res.as_ref().and_then(|o| o.as_ref());

    let known_release_ids = releases.iter().map(|r| r.id.clone()).collect();

    // Service-based verification (zero fan-count threshold).
    let signals = VerifySignals {
        audius_verified: audius_res.as_ref().map(|o| o.as_ref().is_some_and(|a| a.is_verified)),
        soundcloud_verified: sc_res.as_ref().map(|o| o.as_ref().is_some_and(|s| s.verified)),
        deezer_official: match &dz_res {
            Ok(Some(d)) => Some(d.nb_album.unwrap_or(1) > 0 || !top.is_empty() || !releases.is_empty()),
            Ok(None) => Some(false),
            Err(_) => None,
        },
        itunes_official: match &itunes_res {
            Some(Ok(Some(_))) => Some(true),
            Some(Ok(None)) => Some(false),
            _ => None,
        },
        spotify_official: sp_res.as_ref().map(|o| o.is_some()),
        wiki_musical: wiki.is_some(),
    };
    let verified_opt = evaluate_verified(&signals);
    let verified = verified_opt.unwrap_or(false);

    let canonical_name = dz
        .map(|d| d.name.as_str())
        .or_else(|| itunes.map(|a| a.name.as_str()))
        .or_else(|| audius.map(|a| a.name.as_str()))
        .or_else(|| sp.map(|s| s.name.as_str()))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(name)
        .to_string();

    // Reject artist pictures that are actually auto-substituted album covers.
    let real_dz_photo = non_blank_dz_photo.as_deref().and_then(|u| {
        let covers = top
            .iter()
            .filter_map(|t| t.cover_url.as_deref())
            .chain(releases.iter().filter_map(|r| r.cover_url.as_deref()));
        (!is_deezer_fake_cover(u, covers)).then(|| u.to_string())
    });
    let sp_photo = sp.and_then(|s| s.photo.clone());
    let ytm_photo = if sp_photo.is_none() && real_dz_photo.is_none() {
        real_youtube_photo(svc, ytm.and_then(|y| y.photo.clone())).await
    } else {
        ytm.and_then(|y| y.photo.clone())
    };
    let sc_photo = sc.and_then(|s| s.photo.clone());
    let sc_banner = sc.and_then(|s| s.banner.clone());
    let audius_photo = audius.and_then(|a| a.photo.clone());
    let audius_banner = audius.and_then(|a| a.banner.clone());
    let dz_fans = dz.and_then(|f| f.fans);
    let dz_link = dz.and_then(|f| f.link.clone());

    let (wiki_url, wiki_orig, wiki_thumb) = match wiki {
        Some(w) => (Some(w.url), w.original_img, w.thumb_img),
        None => (None, None, None),
    };
    let wiki_img = wiki_orig.clone().or_else(|| wiki_thumb.clone());

    let pre_photo = sp_photo
        .clone()
        .or_else(|| real_dz_photo.clone())
        .or_else(|| ytm_photo.clone())
        .or_else(|| sc_photo.clone())
        .or_else(|| audius_photo.clone())
        .or_else(|| wiki_img.clone());
    let pre_banner = sc_banner.clone().or_else(|| audius_banner.clone()).or_else(|| wiki_orig.clone());

    // Keep an existing portrait and banner when only the biography was missing.
    let yt_art = yt_artist.as_ref().filter(|_| pre_photo.is_none() || pre_banner.is_none());
    let yt_photo = match yt_art.and_then(|y| y.photo.clone()) {
        Some(u) if pre_photo.is_none() => real_youtube_photo(svc, Some(u)).await,
        other => other,
    };
    let yt_banner = yt_art.filter(|_| pre_banner.is_none()).and_then(|y| y.banner.clone());
    let yt_subscribers = yt_artist.as_ref().and_then(|y| y.subscribers);

    // Combine external audience across all matched services (best/strongest count so a tiny
    // Deezer count like 5 never hides thousands of Spotify / YouTube Music / SoundCloud fans).
    let fans = combine_external_fans(&[
        sp_monthly,
        sp.and_then(|s| s.followers),
        ytm.and_then(|y| y.audience),
        yt_subscribers,
        sc.and_then(|s| s.followers),
        lfm_listeners,
        dz_fans,
        audius.and_then(|a| a.followers),
    ]);

    // Priority: Spotify -> real Deezer -> YouTube Music -> YouTube channel -> SoundCloud -> Audius -> Wikipedia.
    // Only when none of those has a real portrait, fall back to the artist's non-blank
    // release/song artwork so the artist never renders as an empty silhouette.
    let mut raw_photo = sp_photo
        .or(real_dz_photo)
        .or(ytm_photo)
        .or(yt_photo)
        .or(sc_photo)
        .or(audius_photo)
        .or_else(|| wiki_img.clone());
    if raw_photo.is_none() {
        raw_photo = non_blank_dz_photo
            .or_else(|| top.iter().find_map(|t| t.cover_url.clone()))
            .or_else(|| releases.iter().find_map(|r| r.cover_url.clone()));
    }
    if raw_photo.is_none() {
        raw_photo = with_timeout(&*svc.rt, VERIFY_TIMEOUT_MS, providers::itunes::lookup_artist_cover(svc, name))
            .await
            .and_then(Result::ok)
            .flatten();
    }
    let photo = raw_photo.map(|u| glyph_protocol::images::high_quality_url(&u));
    let photo_low = photo.as_deref().map(|u| {
        if wiki_img.as_deref() == Some(u) {
            wiki_thumb.clone().unwrap_or_else(|| glyph_protocol::images::low_quality_url(u))
        } else {
            glyph_protocol::images::low_quality_url(u)
        }
    });
    let photo_medium = photo.as_deref().map(|u| {
        if wiki_img.as_deref() == Some(u) {
            wiki_thumb
                .as_deref()
                .map(glyph_protocol::images::medium_quality_url)
                .unwrap_or_else(|| glyph_protocol::images::medium_quality_url(u))
        } else {
            glyph_protocol::images::medium_quality_url(u)
        }
    });
    let banner = yt_banner
        .or(sc_banner)
        .or(audius_banner)
        .or_else(|| wiki_img.clone())
        .or_else(|| photo.clone())
        .map(|u| glyph_protocol::images::high_quality_url(&u));
    let banner_low = banner.as_deref().map(|u| {
        if wiki_img.as_deref() == Some(u) {
            wiki_thumb.clone().unwrap_or_else(|| glyph_protocol::images::low_banner_url(u))
        } else if photo.as_deref() == Some(u) {
            photo_low.clone().unwrap_or_else(|| glyph_protocol::images::low_banner_url(u))
        } else {
            glyph_protocol::images::low_banner_url(u)
        }
    });
    let banner_medium = banner.as_deref().map(|u| {
        if wiki_img.as_deref() == Some(u) {
            wiki_thumb
                .as_deref()
                .map(glyph_protocol::images::medium_banner_url)
                .unwrap_or_else(|| glyph_protocol::images::medium_banner_url(u))
        } else if photo.as_deref() == Some(u) {
            photo_medium.clone().unwrap_or_else(|| glyph_protocol::images::medium_banner_url(u))
        } else {
            glyph_protocol::images::medium_banner_url(u)
        }
    });

    let mut links = Vec::new();
    if let Some(u) = &wiki_url {
        links.push(ArtistLink { label: "Wikipedia".into(), url: u.clone() });
    }
    if let Some(link) = lastfm_link {
        links.push(link);
    }
    if let Some(u) = &dz_link {
        links.push(ArtistLink { label: "Deezer".into(), url: u.clone() });
    }
    if let Some(u) = itunes.and_then(|a| a.url.as_ref()) {
        links.push(ArtistLink { label: "Apple Music".into(), url: u.clone() });
    }
    if let Some(u) = sp.and_then(|s| s.url.as_ref()) {
        links.push(ArtistLink { label: "Spotify".into(), url: u.clone() });
    }
    if let Some(u) = audius.and_then(|a| a.url.as_ref()) {
        links.push(ArtistLink { label: "Audius".into(), url: u.clone() });
    }
    let url = links.first().map(|l| l.url.clone());

    let mut tags: Vec<String> = Vec::new();
    let mut push_tag = |g: &str| {
        let g = g.trim();
        if !g.is_empty() && !tags.iter().any(|x| x.eq_ignore_ascii_case(g)) {
            tags.push(g.to_string());
        }
    };
    if let Some(g) = itunes.and_then(|a| a.genre.as_deref()) {
        push_tag(g);
    }
    if let Some(s) = sp {
        for g in s.genres.iter().take(4) {
            push_tag(g);
        }
    }

    let similar = similar_artists.iter().map(|a| a.name.clone()).collect();

    let total_songs = (!top.is_empty()).then_some(top.len() as u32);
    let total_releases = (!releases.is_empty()).then_some(releases.len() as u32);
    let is_empty = bio.is_none() && photo.is_none() && fans.is_none() && top.is_empty() && releases.is_empty();
    let ttl = if is_empty { NOT_FOUND_TTL } else { ARTIST_TTL };

    let mut resp = ArtistResponse {
        name: canonical_name.clone(),
        bio,
        url,
        photo: photo.clone(),
        photo_low: photo_low.clone(),
        photo_medium: photo_medium.clone(),
        banner,
        banner_low,
        banner_medium,
        fans,
        glyph_fans: None,
        verified,
        tags,
        similar,
        similar_artists,
        links,
        top,
        releases,
        total_songs,
        total_releases,
        catalog_complete,
    };

    let cached = CachedArtist {
        checked_at_ms: now,
        bio_checked_at_ms: Some(now),
        last_index_ms: now,
        hydrated_at_ms: now,
        deezer_id: dz.and_then(|f| f.id),
        indexed_release_ids,
        known_release_ids,
        response: resp.clone(),
    };
    // Cache the external audience only. The live count is independent of
    // both writes and is overlaid on this response after they finish.
    let save_meta = async {
        if let Some(v) = verified_opt {
            let meta_ttl = if photo.is_some() { ARTIST_META_TTL } else { 6 * crate::cache::HOUR };
            let meta = CachedArtistMeta { name: canonical_name, photo, photo_low, photo_medium, verified: v };
            cache::put_json(&*svc.cache, &meta_key(name), &meta, meta_ttl).await;
        }
    };
    let (_, _, glyph_fans) = futures::join!(
        cache::put_json(&*svc.cache, &key, &cached, ttl),
        save_meta,
        live_glyph_fans(accounts, &resp.name),
    );
    let remaining = svc.config.budget().albums_per_call().saturating_sub(ALBUM_CONCURRENCY);
    if remaining > 0 && cached.response.releases.len() > ALBUM_CONCURRENCY {
        let svc = Arc::clone(svc);
        svc.rt.clone().defer(Box::pin(async move {
            refresh_cached(&svc, &key, cached, now, false, remaining, false).await;
        })).await;
    }
    apply_glyph_fans(&mut resp, glyph_fans);
    Ok(resp)
}

/// Brings a stored artist page up to date (new releases, more indexed albums,
/// ratings and badges) and stores it again. Runs after the answer was sent.
async fn refresh_cached(
    svc: &Arc<Services>,
    key: &str,
    mut cached: CachedArtist,
    now: u64,
    due_release: bool,
    index_limit: usize,
    due_hydrate: bool,
) {
    if let (true, Some(dz_id)) = (due_release, cached.deezer_id) {
        let latest = fetch_deezer_albums(svc, dz_id, 1).await;
        let known: HashSet<String> = cached.known_release_ids.iter().cloned().collect();
        let new_ones: Vec<ArtistRelease> = latest.into_iter().filter(|r| !known.contains(&r.id)).collect();
        if !new_ones.is_empty() {
            for r in &new_ones {
                cached.known_release_ids.push(r.id.clone());
            }
            // Merge new releases in front, sorted newest first.
            let mut merged_releases = new_ones;
            merged_releases.extend(std::mem::take(&mut cached.response.releases));
            merged_releases.sort_by(|a, b| b.released.cmp(&a.released));
            let mut seen_titles = HashSet::new();
            merged_releases.retain(|r| seen_titles.insert(r.title.to_lowercase()));
            cached.response.releases = merged_releases;
            // Refresh top hits so new singles appear at the top while keeping full catalog below.
            let mut fresh_top = fetch_deezer_top(svc, dz_id).await;
            if !fresh_top.is_empty() {
                let existing = std::mem::take(&mut cached.response.top);
                merge_artist_tracks(&mut fresh_top, existing);
                cached.response.top = fresh_top;
            }
            cached.response.catalog_complete = index_releases(
                svc,
                &mut cached.response.releases,
                &mut cached.indexed_release_ids,
                &mut cached.response.top,
                svc.config.budget().albums_per_call(),
            )
            .await;
            cached.last_index_ms = now;
        }
        cached.checked_at_ms = now;
    } else if index_limit > 0 {
        // Continue indexing remaining releases on large discographies (server-throttled).
        cached.response.catalog_complete = index_releases(
            svc,
            &mut cached.response.releases,
            &mut cached.indexed_release_ids,
            &mut cached.response.top,
            index_limit,
        )
        .await;
        cached.last_index_ms = now;
    }
    cached.response.total_songs = (!cached.response.top.is_empty()).then_some(cached.response.top.len() as u32);
    cached.response.total_releases = (!cached.response.releases.is_empty()).then_some(cached.response.releases.len() as u32);
    if due_hydrate || due_release || index_limit > 0 {
        // Cached explicit ratings & similar-artist badges (0 upstream calls).
        crate::rating::apply_cached_ratings(svc, &mut cached.response.top).await;
        if due_hydrate || due_release {
            hydrate_similar_meta(svc, &mut cached.response.similar_artists).await;
        }
        cached.hydrated_at_ms = now;
    }
    cache::put_json(&*svc.cache, key, &cached, ARTIST_TTL).await;
}

/// Lightweight service-based verification + portrait lookup for a single artist
/// (used by `POST /v1/artists/meta`). Never caches transient errors as `false`.
async fn resolve_meta_uncached(svc: &Services, name: &str) -> ArtistMetaItem {
    let dz_fut = with_timeout(&*svc.rt, VERIFY_TIMEOUT_MS, lookup_deezer(svc, name));
    let it_fut = with_timeout(&*svc.rt, VERIFY_TIMEOUT_MS, providers::itunes::lookup_artist(svc, name));
    let au_fut = with_timeout(&*svc.rt, VERIFY_TIMEOUT_MS, providers::audius::lookup_artist(svc, name));
    let ytm_fut = with_timeout(&*svc.rt, VERIFY_TIMEOUT_MS, providers::youtube::lookup_music_artist(svc, name));
    let sc_fut = async {
        if svc.config.provider_enabled(glyph_protocol::ProviderId::SoundCloud) {
            with_timeout(&*svc.rt, VERIFY_TIMEOUT_MS, providers::soundcloud::lookup_artist(svc, name))
                .await
                .and_then(Result::ok)
        } else {
            None
        }
    };
    let sp_fut = async {
        if svc.config.provider_enabled(glyph_protocol::ProviderId::Spotify) {
            with_timeout(&*svc.rt, VERIFY_TIMEOUT_MS, providers::spotify::lookup_artist(svc, name))
                .await
                .and_then(Result::ok)
        } else {
            None
        }
    };
    let (dz_res, it_res, au_res, ytm_res, sc_res, sp_res) =
        futures::join!(dz_fut, it_fut, au_fut, ytm_fut, sc_fut, sp_fut);

    let dz = dz_res.as_ref().and_then(|r| r.as_ref().ok()).and_then(|o| o.as_ref());
    let au = au_res.as_ref().and_then(|r| r.as_ref().ok()).and_then(|o| o.as_ref());
    let ytm = ytm_res.as_ref().and_then(|r| r.as_ref().ok()).and_then(|o| o.as_ref());
    let sc = sc_res.as_ref().and_then(|o| o.as_ref());
    let sp = sp_res.as_ref().and_then(|o| o.as_ref());

    let sp_photo = sp.and_then(|s| s.photo.clone());
    let ytm_photo = ytm.and_then(|y| y.photo.clone());
    let sc_photo = sc.and_then(|s| s.photo.clone());
    let au_photo = au.and_then(|a| a.photo.clone());

    let mut non_blank_dz_photo = dz
        .and_then(|d| d.photo.as_deref())
        .filter(|u| !u.contains("/images/artist/") || deezer_image_hash(u).is_some())
        .map(str::to_string);

    // Only validate Deezer's picture against its top track covers when Spotify didn't
    // already supply a portrait.
    let mut dz_top_cover: Option<String> = None;
    let real_dz_photo = if sp_photo.is_some() {
        None
    } else if let Some(u) = non_blank_dz_photo.clone() {
        let blank = deezer_photo_is_blank(svc, &u).await;
        if blank {
            non_blank_dz_photo = None;
        }
        if let Some(id) = dz.and_then(|d| d.id) {
            let top = with_timeout(&*svc.rt, VERIFY_TIMEOUT_MS, fetch_deezer_top_limit(svc, id, 10))
                .await
                .unwrap_or_default();
            dz_top_cover = top.iter().find_map(|t| t.cover_url.clone());
            let covers = top.iter().filter_map(|t| t.cover_url.as_deref());
            (!blank && !is_deezer_fake_cover(&u, covers)).then_some(u)
        } else {
            (!blank).then_some(u)
        }
    } else {
        None
    };

    let ytm_photo = if sp_photo.is_none() && real_dz_photo.is_none() {
        real_youtube_photo(svc, ytm_photo).await
    } else {
        ytm_photo
    };
    let mut photo = sp_photo.or(real_dz_photo).or(ytm_photo).or(sc_photo).or(au_photo);
    let mut wiki_musical = false;
    if photo.is_none() {
        let yt_fut = with_timeout(&*svc.rt, VERIFY_TIMEOUT_MS, providers::youtube::lookup_artist(svc, name, false));
        let wiki_fut = with_timeout(&*svc.rt, VERIFY_TIMEOUT_MS, lookup_wikipedia(svc, name, "en"));
        let (yt_res, wiki_res) = futures::join!(yt_fut, wiki_fut);
        let yt_photo = real_youtube_photo(svc, yt_res.and_then(Result::ok).flatten().and_then(|y| y.photo)).await;
        let wiki_artist = wiki_res.flatten();
        wiki_musical = wiki_artist.is_some();
        let wiki_photo = wiki_artist.and_then(|w| w.original_img.or(w.thumb_img));
        photo = yt_photo.or(wiki_photo);
    }
    // Last-resort fallback only when every real portrait source failed:
    // use non-blank Deezer picture, Deezer top track cover, or Apple Music artwork.
    if photo.is_none() {
        photo = non_blank_dz_photo.or(dz_top_cover);
    }
    if photo.is_none() {
        photo = with_timeout(&*svc.rt, VERIFY_TIMEOUT_MS, providers::itunes::lookup_artist_cover(svc, name))
            .await
            .and_then(Result::ok)
            .flatten();
    }

    let signals = VerifySignals {
        audius_verified: match &au_res {
            Some(Ok(Some(a))) => Some(a.is_verified),
            Some(Ok(None)) => Some(false),
            _ => None,
        },
        soundcloud_verified: sc_res.as_ref().map(|o| o.as_ref().is_some_and(|s| s.verified)),
        deezer_official: match &dz_res {
            Some(Ok(Some(d))) => Some(d.nb_album.unwrap_or(1) > 0),
            Some(Ok(None)) => Some(false),
            _ => None,
        },
        itunes_official: match &it_res {
            Some(Ok(Some(_))) => Some(true),
            Some(Ok(None)) => Some(false),
            _ => None,
        },
        spotify_official: sp_res.as_ref().map(|o| o.is_some()),
        wiki_musical,
    };
    let photo = photo.map(|u| glyph_protocol::images::high_quality_url(&u));
    let photo_low = photo.as_deref().map(glyph_protocol::images::low_quality_url);
    let photo_medium = photo.as_deref().map(glyph_protocol::images::medium_quality_url);
    let verified = evaluate_verified(&signals);
    if let Some(v) = verified {
        let ttl = if photo.is_some() { ARTIST_META_TTL } else { 6 * crate::cache::HOUR };
        let meta = CachedArtistMeta {
            name: name.to_string(),
            photo: photo.clone(),
            photo_low: photo_low.clone(),
            photo_medium: photo_medium.clone(),
            verified: v,
        };
        cache::put_json(&*svc.cache, &meta_key(name), &meta, ttl).await;
    }
    ArtistMetaItem { name: name.to_string(), photo, photo_low, photo_medium, verified }
}

/// `POST /v1/artists/meta`: batch service-based verification and portrait lookup.
pub async fn batch_meta(svc: &Arc<Services>, req: ArtistsMetaRequest) -> Result<ArtistsMetaResponse, crate::ApiErr> {
    let mut seen = HashSet::new();
    let names: Vec<String> = req
        .names
        .into_iter()
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty() && n.len() <= 160 && seen.insert(plain_words(n)))
        .take(MAX_META_BATCH)
        .collect();
    if names.is_empty() {
        return Ok(ArtistsMetaResponse { items: Vec::new() });
    }

    // 1. Check lightweight artist-meta cache first for all requested names.
    let cache_keys: Vec<(String, String)> = names.iter().map(|n| (n.clone(), meta_key(n))).collect();
    let cache_futs: Vec<_> = cache_keys
        .into_iter()
        .map(|(n, k)| {
            let svc = Arc::clone(svc);
            async move { (n, cache::get_json::<CachedArtistMeta>(&*svc.cache, &k).await) }
        })
        .collect();
    let checked: Vec<_> = stream::iter(cache_futs).buffer_unordered(12).collect().await;

    let mut out: Vec<Option<ArtistMetaItem>> = vec![None; checked.len()];
    let mut todo: Vec<(usize, String)> = Vec::new();
    for (i, (name, hit)) in checked.into_iter().enumerate() {
        if let Some(m) = hit {
            let photo = m.photo.map(|u| glyph_protocol::images::high_quality_url(&u));
            let photo_low = m.photo_low.or_else(|| photo.as_deref().map(glyph_protocol::images::low_quality_url));
            let photo_medium = m.photo_medium.or_else(|| photo.as_deref().map(glyph_protocol::images::medium_quality_url));
            out[i] = Some(ArtistMetaItem { name, photo, photo_low, photo_medium, verified: Some(m.verified) });
        } else if todo.len() < svc.config.budget().meta_uncached() {
            todo.push((i, name));
        } else {
            out[i] = Some(ArtistMetaItem { name, photo: None, photo_low: None, photo_medium: None, verified: None });
        }
    }

    // 2. Resolve remaining uncached names in bounded parallel batches.
    if !todo.is_empty() {
        let futs: Vec<_> = todo
            .into_iter()
            .map(|(i, name)| {
                let svc = Arc::clone(svc);
                async move { (i, resolve_meta_uncached(&svc, &name).await) }
            })
            .collect();
        let resolved: Vec<_> = stream::iter(futs).buffer_unordered(4).collect().await;
        for (i, item) in resolved {
            out[i] = Some(item);
        }
    }

    Ok(ArtistsMetaResponse {
        items: out.into_iter().flatten().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;
    use futures::executor::block_on;

    #[test]
    fn artist_lookup_merges_catalog_and_incrementally_adds_new_albums() {
        let h = harness(Default::default());
        h.http.on(
            "api.deezer.com/search/artist",
            200,
            r#"{"data":[{"id":1,"name":"Daft Punk","picture_xl":"https://dz/xl.jpg","picture_big":"https://dz/big.jpg","nb_fan":4000000,"nb_album":4,"link":"https://deezer.com/artist/1"}]}"#,
        );
        h.http.on(
            "api.deezer.com/artist/1/top",
            200,
            r#"{"data":[{"id":10,"title":"One More Time","duration":320,"artist":{"name":"Daft Punk"},
              "contributors":[{"name":"Romanthony","role":"Featured"},{"name":"Daft Punk","role":"Main"}],
              "album":{"title":"Discovery"}}]}"#,
        );
        h.http.on(
            "api.deezer.com/artist/1/related",
            200,
            r#"{"data":[{"name":"Justice","picture_big":"https://dz/justice.jpg"}]}"#,
        );
        h.http.on(
            "api.deezer.com/artist/1/albums",
            200,
            r#"{"data":[{"id":100,"title":"Discovery","cover_big":"https://dz/disc.jpg","release_date":"2001-03-12","record_type":"album"}]}"#,
        );
        h.http.on(
            "api.deezer.com/album/100/tracks",
            200,
            r#"{"data":[
              {"id":10,"title":"One More Time","duration":320,"artist":{"name":"Daft Punk"}},
              {"id":11,"title":"Aerodynamic","duration":212,"artist":{"name":"Daft Punk"}},
              {"id":12,"title":"Digital Love","duration":301,"artist":{"name":"Daft Punk"}}
            ]}"#,
        );
        h.http.on(
            "en.wikipedia.org/w/api.php",
            200,
            r#"{"query":{"search":[{"title":"Daft Punk"}]}}"#,
        );
        h.http.on(
            "en.wikipedia.org/api/rest_v1/page/summary/Daft_Punk",
            200,
            r#"{"type":"standard","description":"French electronic music duo","extract":"Daft Punk were a French electronic music duo.","content_urls":{"desktop":{"page":"https://en.wikipedia.org/wiki/Daft_Punk"}},"originalimage":{"source":"https://commons/orig.jpg","width":1920,"height":1080}}"#,
        );
        h.http.on(
            "itunes.apple.com/search",
            200,
            r#"{"results":[{"artistName":"Daft Punk","artistLinkUrl":"https://music.apple.com/us/artist/5468295","primaryGenreName":"Electronic"}]}"#,
        );
        h.http.on("audius.co/v1/users/search", 200, r#"{"data":[]}"#);

        let res = block_on(lookup(&h.svc, "Daft Punk", "en")).unwrap();
        assert_eq!(res.name, "Daft Punk");
        assert_eq!(res.bio.as_deref(), Some("Daft Punk were a French electronic music duo."));
        assert_eq!(res.photo.as_deref(), Some("https://dz/xl.jpg"));
        assert_eq!(res.banner.as_deref(), Some("https://commons/orig.jpg"));
        assert_eq!(res.fans, Some(4_000_000));
        assert!(res.verified);
        assert_eq!(res.top.len(), 3);
        assert_eq!(res.top[0].artist, "Daft Punk, Romanthony");
        assert_eq!(res.total_songs, Some(3));
        assert_eq!(res.total_releases, Some(1));
        assert!(res.catalog_complete);
        assert_eq!(res.releases[0].tracks, Some(3));
        assert_eq!(res.tags, vec!["Electronic"]);
        assert_eq!(res.similar_artists.len(), 1);
        assert_eq!(res.similar_artists[0].photo.as_deref(), Some("https://dz/justice.jpg"));

        // Warm hit makes 0 extra Deezer album calls.
        let cached = block_on(lookup(&h.svc, "Daft Punk", "en")).unwrap();
        assert_eq!(cached, res);
        assert_eq!(h.http.call_count("api.deezer.com/artist/1/albums"), 1);

        // After 12+ hours, a newly released album is detected and incrementally merged!
        h.rt.advance(RELEASE_CHECK_INTERVAL_MS + 1_000);
        h.http.rules.lock().unwrap().retain(|(n, _, _)| n != "api.deezer.com/artist/1/albums");
        h.http.on(
            "api.deezer.com/artist/1/albums",
            200,
            r#"{"data":[
              {"id":200,"title":"Random Access Memories","cover_big":"https://dz/ram.jpg","release_date":"2013-05-17","record_type":"album"},
              {"id":100,"title":"Discovery","cover_big":"https://dz/disc.jpg","release_date":"2001-03-12","record_type":"album"}
            ]}"#,
        );
        h.http.on(
            "api.deezer.com/album/200/tracks",
            200,
            r#"{"data":[{"id":20,"title":"Get Lucky","duration":369,"artist":{"name":"Daft Punk"}}]}"#,
        );
        // The stored page answers at once; the update shows from the next ask on.
        let stale = block_on(lookup(&h.svc, "Daft Punk", "en")).unwrap();
        assert_eq!(stale.total_songs, Some(3));
        let refreshed = block_on(lookup(&h.svc, "Daft Punk", "en")).unwrap();
        assert_eq!(refreshed.total_songs, Some(4));
        assert_eq!(refreshed.total_releases, Some(2));
        assert_eq!(refreshed.top.len(), 4);
        assert!(refreshed.top.iter().any(|t| t.title == "Get Lucky"));
        // Old album 100 was NOT fetched a second time!
        assert_eq!(h.http.call_count("api.deezer.com/album/100/tracks"), 1);
        assert_eq!(h.http.call_count("api.deezer.com/album/200/tracks"), 1);

        // A large catalog opens after one batch. The next reader sees the
        // remaining indexed songs without fetching the first batch again.
        let mut albums = Vec::new();
        for id in 1..=ALBUM_CONCURRENCY + 1 {
            albums.push(serde_json::json!({"id": id, "title": format!("Album {id}")}));
            let song = serde_json::json!({"data": [{"id": id, "title": format!("Song {id}"), "artist":{"name":"Daft Punk"}}]});
            h.http.on(&format!("api.deezer.com/album/{id}/tracks"), 200, &song.to_string());
        }
        h.http.rules.lock().unwrap().retain(|(n, _, _)| n != "api.deezer.com/artist/1/albums");
        h.http.on("api.deezer.com/artist/1/albums", 200, &serde_json::json!({"data":albums}).to_string());
        let first = block_on(lookup(&h.svc, "Daft Punk", "de")).unwrap();
        assert!(!first.catalog_complete);
        assert_eq!(first.releases.len(), ALBUM_CONCURRENCY + 1);
        let complete = block_on(lookup(&h.svc, "Daft Punk", "de")).unwrap();
        assert!(complete.catalog_complete);
        assert_eq!(complete.top.len(), first.top.len() + 1);
        assert_eq!(h.http.call_count("api.deezer.com/album/1/tracks"), 1);
    }

    #[test]
    fn batch_meta_verifies_and_caches_artists() {
        assert_eq!(evaluate_verified(&VerifySignals { audius_verified: Some(true), ..Default::default() }), Some(true));
        assert_eq!(evaluate_verified(&VerifySignals { deezer_official: Some(true), itunes_official: Some(false), audius_verified: Some(false), ..Default::default() }), Some(false));
        assert_eq!(evaluate_verified(&VerifySignals::default()), None);

        let h = harness(Default::default());
        h.http.on(
            "api.deezer.com/search/artist",
            200,
            r#"{"data":[{"id":5,"name":"Indie Gem","picture_big":"https://dz/indie.jpg","nb_fan":250,"nb_album":2}]}"#,
        );
        h.http.on(
            "itunes.apple.com/search",
            200,
            r#"{"results":[{"artistName":"Indie Gem","artistLinkUrl":"https://music.apple.com/us/artist/99"}]}"#,
        );
        h.http.on("audius.co/v1/users/search", 200, r#"{"data":[]}"#);

        let resp = block_on(batch_meta(&h.svc, ArtistsMetaRequest { names: vec!["Indie Gem".into()] })).unwrap();
        assert_eq!(resp.items.len(), 1);
        assert_eq!(resp.items[0].verified, Some(true));
        assert_eq!(resp.items[0].photo.as_deref(), Some("https://dz/indie.jpg"));

        let resp2 = block_on(batch_meta(&h.svc, ArtistsMetaRequest { names: vec!["Indie Gem".into()] })).unwrap();
        assert_eq!(resp2, resp);
        assert_eq!(h.http.call_count("api.deezer.com/search/artist"), 1);
    }

    #[test]
    fn rejects_deezer_album_cover_as_artist_photo_and_uses_youtube_backup() {
        let fake_hash = "0da3f34185d230f98321abd9c2ef3575";
        let artist_pic = format!("https://cdn-images.dzcdn.net/images/artist/{fake_hash}/1000x1000-000000-80-0-0.jpg");
        let album_cov = format!("https://cdn-images.dzcdn.net/images/cover/{fake_hash}/1000x1000-000000-80-0-0.jpg");
        assert!(is_deezer_fake_cover(&artist_pic, [album_cov.as_str()].into_iter()));
        assert!(is_deezer_fake_cover(
            "https://cdn-images.dzcdn.net/images/artist/d41d8cd98f00b204e9800998ecf8427e/1000x1000-000000-80-0-0.jpg",
            std::iter::empty()
        ));
        assert!(!is_deezer_fake_cover(
            "https://cdn-images.dzcdn.net/images/artist/4cb90aca66f43f7a8be53e2f40016920/1000x1000-000000-80-0-0.jpg",
            [album_cov.as_str()].into_iter()
        ));

        let h = harness(Default::default());
        h.http.on(
            "api.deezer.com/search/artist",
            200,
            &format!(r#"{{"data":[{{"id":198,"name":"NTLXSQ?","picture_xl":"{artist_pic}","nb_fan":32,"nb_album":1}}]}}"#),
        );
        h.http.on(
            "api.deezer.com/artist/198/top",
            200,
            &format!(r#"{{"data":[{{"id":1,"title":"MONTAGEM","duration":120,"artist":{{"name":"NTLXSQ?"}},"album":{{"title":"MONTAGEM","cover_xl":"{album_cov}"}}}}]}}"#),
        );
        h.http.on("api.deezer.com/artist/198/related", 200, r#"{"data":[]}"#);
        h.http.on("api.deezer.com/artist/198/albums", 200, r#"{"data":[]}"#);
        h.http.on("en.wikipedia.org/w/api.php", 200, r#"{"query":{"search":[]}}"#);
        h.http.on("itunes.apple.com/search", 200, r#"{"results":[]}"#);
        h.http.on("audius.co/v1/users/search", 200, r#"{"data":[]}"#);
        h.http.on(
            "youtubei/v1/search",
            200,
            r#"{"contents":{"twoColumnSearchResultsRenderer":{"primaryContents":{"sectionListRenderer":{"contents":[{"itemSectionRenderer":{"contents":[{"channelRenderer":{"channelId":"UCM9e","title":{"simpleText":"NTLXSQ?"},"thumbnail":{"thumbnails":[{"url":"//yt3.ggpht.com/ntlxsq=s176-c"}]}}}]}}]}}}}}"#,
        );
        h.http.on(
            "youtubei/v1/browse",
            200,
            r#"{"metadata":{"channelMetadataRenderer":{"description":"Music producer.","avatar":{"thumbnails":[{"url":"https://yt3.googleusercontent.com/ntlxsq=s900-c"}]}}},"header":{"pageHeaderRenderer":{"content":{"pageHeaderViewModel":{"banner":{"imageBannerViewModel":{"image":{"sources":[{"url":"https://yt3.googleusercontent.com/ntlxsq-ban=w2560"}]}}}}}}}}"#,
        );

        let res = block_on(lookup(&h.svc, "NTLXSQ?", "en")).unwrap();
        assert_eq!(res.photo.as_deref(), Some("https://yt3.ggpht.com/ntlxsq=s900-c"));
        assert_eq!(res.banner.as_deref(), Some("https://yt3.ggpht.com/ntlxsq-ban=w2560"));
        // A second locale already has both images. It still needs channel text.
        h.http.rules.lock().unwrap().retain(|(n, _, _)| n != "audius.co/v1/users/search");
        h.http.on("audius.co/v1/users/search", 200, r#"{"data":[{"name":"NTLXSQ?","profile_picture":{"480x480":"https://au/artist.jpg"},"cover_photo":{"2000x":"https://au/banner.jpg"}}]}"#);
        let localized = block_on(lookup(&h.svc, "NTLXSQ?", "de")).unwrap();
        assert_eq!(localized.bio.as_deref(), Some("Music producer."));
        assert_eq!(localized.banner.as_deref(), Some("https://au/banner.jpg"));
    }

    #[test]
    fn prefers_stronger_external_audience_over_tiny_deezer_count_and_adds_glyph_follows() {
        use crate::accounts::{store::MemStore, Accounts, Entropy};
        struct DummyRng;
        impl Entropy for DummyRng {
            fn fill(&self, dst: &mut [u8]) {
                dst.fill(7);
            }
        }
        let h = harness(all_secrets());
        let acc = Accounts {
            store: Arc::new(MemStore::default()),
            blobs: None,
            cache_blobs: None,
            entropy: Arc::new(DummyRng),
            origin: "https://glyph.test".into(),
            extra_origins: Vec::new(),
            rp_id: None,
            push: None,
        };
        h.http.on("accounts.spotify.com/api/token", 200, r#"{"access_token":"T","expires_in":3600}"#);
        h.http.on("secure.soundcloud.com/oauth/token", 200, r#"{"access_token":"SC","expires_in":3600}"#);
        h.http.on(
            "api.deezer.com/search/artist",
            200,
            r#"{"data":[{"id":77,"name":"Small Star","picture_xl":"https://dz/ss.jpg","nb_fan":5,"nb_album":2}]}"#,
        );
        h.http.on("api.deezer.com/artist/77/top", 200, r#"{"data":[]}"#);
        h.http.on("api.deezer.com/artist/77/related", 200, r#"{"data":[]}"#);
        h.http.on("api.deezer.com/artist/77/albums", 200, r#"{"data":[]}"#);
        h.http.on(
            "api.spotify.com/v1/search",
            200,
            r#"{"artists":{"items":[{"name":"Small Star","genres":["indie"],"images":[{"url":"https://sp/ss.jpg","width":640}],"followers":{"total":620},"external_urls":{"spotify":"https://open.spotify.com/artist/abc123"}}]}}"#,
        );
        h.http.on(
            "open.spotify.com/artist/abc123",
            200,
            r#"<meta name="description" content="Listen to Small Star on Spotify. Artist · 2.5K monthly listeners."/><div data-testid="monthly-listeners-label">2,540 monthly listeners</div>"#,
        );
        h.http.on("api.soundcloud.com/users", 200, r#"[{"username":"Small Star","followers_count":310}]"#);
        h.http.on("en.wikipedia.org/w/api.php", 200, r#"{"query":{"search":[]}}"#);
        h.http.on("itunes.apple.com/search", 200, r#"{"results":[]}"#);
        h.http.on("audius.co/v1/users/search", 200, r#"{"data":[]}"#);
        h.http.on("music.youtube.com/youtubei/v1/search", 200, r#"{"contents":{}}"#);
        h.http.on("ws.audioscrobbler.com", 200, r#"{"artist":{"name":"Small Star","stats":{"listeners":"410"}}}"#);

        // Cold lookup: Deezer has 5, Spotify has 2,540 monthly listeners -> returns 2,540.
        let r1 = block_on(lookup_with_follows(&h.svc, Some(&acc), "Small Star", "en")).unwrap();
        assert_eq!(r1.fans, Some(2_540));
        assert_eq!(r1.glyph_fans, None);
        assert_eq!(r1.bio, None);

        block_on(acc.store.create_user(&crate::testutil::test_user("u1", "alice"), None, 1)).unwrap();
        // Two distinct Glyph users follow Small Star (duplicate from user 1 stays 1).
        let f1 = block_on(set_follow(&h.svc, Some(&acc), "acc:u1", ArtistFollowRequest { name: "Small Star".into(), on: true })).unwrap();
        assert_eq!(f1.glyph_fans, 1);
        let f1_dup = block_on(set_follow(&h.svc, Some(&acc), "acc:u1", ArtistFollowRequest { name: "Small Star".into(), on: true })).unwrap();
        assert_eq!(f1_dup.glyph_fans, 1);
        let f2 = block_on(set_follow(&h.svc, Some(&acc), "id:guest2", ArtistFollowRequest { name: "small star".into(), on: true })).unwrap();
        assert_eq!(f2.glyph_fans, 2);

        // Cached lookup immediately overlays +2 Glyph fans without refetching or double-counting.
        let r2 = block_on(lookup_with_follows(&h.svc, Some(&acc), "Small Star", "en")).unwrap();
        assert_eq!(r2.fans, Some(2_542));
        assert_eq!(r2.glyph_fans, Some(2));
        let r3 = block_on(lookup_with_follows(&h.svc, Some(&acc), "Small Star", "en")).unwrap();
        assert_eq!(r3.fans, Some(2_542));
        assert_eq!(r3.glyph_fans, Some(2));
        assert_eq!(h.http.call_count("api.deezer.com/search/artist"), 1);

        // Batch sync replaces user 1's list (removing Small Star) -> count drops to 1.
        let sync = block_on(sync_follows(&h.svc, Some(&acc), "acc:u1", ArtistFollowsSyncRequest { names: vec!["Daft Punk".into()] })).unwrap();
        assert_eq!(sync.count, 1);
        let r4 = block_on(lookup_with_follows(&h.svc, Some(&acc), "Small Star", "en")).unwrap();
        assert_eq!(r4.fans, Some(2_541));
        assert_eq!(h.http.call_count("ws.audioscrobbler.com"), 1);
        // A missing biography can recover without reloading the catalog.
        h.rt.advance(BIO_RETRY_MS + 1);
        h.http.rules.lock().unwrap().retain(|(n, _, _)| n != "ws.audioscrobbler.com");
        h.http.on("ws.audioscrobbler.com", 200, r#"{"artist":{"name":"Small Star","bio":{"summary":"An indie duo."}}}"#);
        let stale = block_on(lookup(&h.svc, "Small Star", "en")).unwrap();
        assert_eq!(stale.bio, None);
        let recovered = block_on(lookup(&h.svc, "Small Star", "en")).unwrap();
        assert_eq!(recovered.bio.as_deref(), Some("An indie duo."));
        assert_eq!(recovered.fans, Some(2_540));
        assert_eq!(h.http.call_count("api.deezer.com/search/artist"), 1);
        assert_eq!(r4.glyph_fans, Some(1));
    }
}
