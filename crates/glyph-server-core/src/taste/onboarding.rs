//! Starter artists and songs for new listeners.

use super::canonical_artist_key;
use crate::cache::{self, HOUR};
use crate::error::ApiErr;
use crate::providers::{deezer, fetch_json};
use crate::traits::{with_timeout, HttpRequest, Services};
use glyph_protocol::taste::{OnboardingArtist, OnboardingCatalogResponse};
use glyph_protocol::Track;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

const ONBOARDING_TTL_S: u64 = 6 * HOUR;

/// Curated diverse starter artists across major genres so onboarding works
/// immediately even when charts skew heavily toward one genre or when offline.
pub(super) const STARTER_ARTISTS: &[(&str, &str)] = &[
    ("Tame Impala", "Indie"),
    ("Arctic Monkeys", "Indie Rock"),
    ("Men I Trust", "Dream Pop"),
    ("Daft Punk", "Electronic"),
    ("Fred again..", "Electronic"),
    ("Kaytranada", "House"),
    ("Kendrick Lamar", "Hip-Hop"),
    ("Tyler, The Creator", "Hip-Hop"),
    ("Travis Scott", "Trap"),
    ("Frank Ocean", "R&B"),
    ("SZA", "R&B"),
    ("The Weeknd", "Pop"),
    ("Billie Eilish", "Pop"),
    ("Dua Lipa", "Pop"),
    ("Radiohead", "Alternative"),
    ("Linkin Park", "Rock"),
    ("Metallica", "Metal"),
    ("Deftones", "Metal"),
    ("Miles Davis", "Jazz"),
    ("Nujabes", "Lo-Fi"),
    ("Lana Del Rey", "Dream Pop"),
    ("Bon Iver", "Folk & Acoustic"),
    ("Bad Bunny", "Latin"),
    ("Burna Boy", "Afrobeats"),
    ("Hans Zimmer", "Soundtrack"),
    ("Ludovico Einaudi", "Classical"),
    ("Gorillaz", "Alternative"),
    ("Flume", "Electronic"),
];

#[derive(Deserialize)]
struct DzChartTracks {
    #[serde(default)]
    data: Vec<deezer::DzTrack>,
}

#[derive(Deserialize)]
struct DzChartArtists {
    #[serde(default)]
    data: Vec<DzChartArtist>,
}

#[derive(Deserialize)]
struct DzChartArtist {
    #[serde(default)]
    name: String,
    picture_medium: Option<String>,
    picture_big: Option<String>,
}

/// `GET /v1/taste/onboarding`: genre-diverse starter artists and songs.
pub async fn onboarding_catalog(svc: &Services) -> Result<OnboardingCatalogResponse, ApiErr> {
    const KEY: &str = "taste:onboarding:v1";
    if let Some(hit) = cache::get_json::<OnboardingCatalogResponse>(&*svc.cache, KEY).await {
        return Ok(hit);
    }

    let timeout = svc.config.provider_timeout_ms.min(4_000);
    let (tracks_res, artists_res) = futures::join!(
        with_timeout(
            &*svc.rt,
            timeout,
            fetch_json::<DzChartTracks>(svc, HttpRequest::get("https://api.deezer.com/chart/0/tracks?limit=30"))
        ),
        with_timeout(
            &*svc.rt,
            timeout,
            fetch_json::<DzChartArtists>(svc, HttpRequest::get("https://api.deezer.com/chart/0/artists?limit=24"))
        ),
    );

    let tracks: Vec<Track> = tracks_res
        .and_then(Result::ok)
        .map(|r| r.data.into_iter().map(|t| deezer::to_candidate(t).track).collect())
        .unwrap_or_default();

    let mut artists: Vec<OnboardingArtist> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut chart_photos: HashMap<String, String> = HashMap::new();
    let mut chart_extra: Vec<(String, Option<String>)> = Vec::new();

    if let Some(Ok(chart_a)) = artists_res {
        for a in chart_a.data {
            let name = a.name.trim().to_string();
            let k = canonical_artist_key(&name);
            if k.is_empty() {
                continue;
            }
            let photo = a.picture_big.or(a.picture_medium);
            if let Some(ref p) = photo {
                chart_photos.insert(k.clone(), p.clone());
            }
            chart_extra.push((name, photo));
        }
    }

    for &(name, genre) in STARTER_ARTISTS {
        let k = canonical_artist_key(name);
        if seen.insert(k.clone()) {
            let sample_track = tracks
                .iter()
                .find(|t| canonical_artist_key(&t.artist) == k)
                .cloned();
            let photo = chart_photos
                .get(&k)
                .cloned()
                .or_else(|| sample_track.as_ref().and_then(|t| t.cover_url.clone()));
            artists.push(OnboardingArtist {
                name: name.to_string(),
                genre: genre.to_string(),
                photo,
                sample_track,
            });
        }
    }

    for (name, photo) in chart_extra.into_iter().take(18) {
        let k = canonical_artist_key(&name);
        if !k.is_empty() && seen.insert(k.clone()) {
            let sample_track = tracks
                .iter()
                .find(|t| canonical_artist_key(&t.artist) == k)
                .cloned();
            artists.push(OnboardingArtist {
                name,
                genre: "Trending".to_string(),
                photo: photo.or_else(|| sample_track.as_ref().and_then(|t| t.cover_url.clone())),
                sample_track,
            });
            if artists.len() >= 40 {
                break;
            }
        }
    }

    let mut genres: Vec<String> = Vec::new();
    for a in &artists {
        if !genres.contains(&a.genre) {
            genres.push(a.genre.clone());
        }
    }

    let resp = OnboardingCatalogResponse {
        genres,
        artists,
        tracks: tracks.into_iter().take(24).collect(),
    };
    let ttl = if resp.tracks.is_empty() { 300 } else { ONBOARDING_TTL_S };
    cache::put_json(&*svc.cache, KEY, &resp, ttl).await;
    Ok(resp)
}
