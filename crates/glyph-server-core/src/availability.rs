//! Shared unavailable-track registry.
//!
//! Tracks that Glyph cannot obtain (after repeated server resolution attempts or
//! unrecoverable stream failures) are stored globally so every listener sees them
//! greyed out. Listeners can still click them to try again; as soon as a song
//! resolves or plays again (or gets a confirmed YouTube hint / promoted match),
//! its unavailable mark is cleared globally.

use crate::accounts::Accounts;
use crate::cache::{self, DAY};
use crate::error::ApiErr;
use crate::merge::{normalize_artist, normalize_title, plain_words};
use crate::traits::{RateDecision, Services};
use glyph_protocol::{
    Track, TrackAvailabilityRequest, TrackAvailabilityResponse, TrackUnavailableReportRequest,
    TrackUnavailableReportResponse,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};

/// Maximum tracks per batch availability lookup.
pub const MAX_BATCH: usize = 200;
/// Rate limit for client-initiated unavailable reports per caller per hour.
const REPORTS_PER_HOUR: u32 = 120;
/// Cache fallback TTL (used when no D1/AccountStore is wired, e.g. standalone native server).
const CACHE_TTL_S: u64 = 30 * DAY;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheEntry {
    unavailable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    updated_at_ms: u64,
}

/// Canonical song key shared across all providers and users.
pub fn song_key(title: &str, artist: &str) -> Option<String> {
    let a = plain_words(&normalize_artist(artist));
    let t = plain_words(&normalize_title(title));
    (!a.is_empty() && !t.is_empty()).then(|| format!("{a}:{t}"))
}

pub fn song_key_for_track(track: &Track) -> Option<String> {
    song_key(&track.title, &track.artist)
}

fn cache_key(song_key: &str) -> String {
    format!("unavail:v1:{song_key}")
}

fn voter_hash(voter: &str) -> String {
    Sha256::digest(voter.as_bytes())
        .iter()
        .take(10)
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn clean_reason(reason: Option<&str>) -> Option<String> {
    let r = reason?.trim();
    if r.is_empty() {
        return None;
    }
    Some(r.chars().take(64).collect())
}

/// Marks a song as unavailable globally.
pub async fn mark(
    accounts: Option<&Accounts>,
    svc: &Services,
    track: &Track,
    reason: Option<&str>,
) {
    let Some(key) = song_key_for_track(track) else { return };
    let now = svc.rt.now_ms();
    let reason = clean_reason(reason);
    if let Some(acc) = accounts {
        if acc.store.set_track_unavailable(&key, reason.as_deref(), now).await.is_ok() {
            return;
        }
    }
    let entry = CacheEntry { unavailable: true, reason, updated_at_ms: now };
    cache::put_json(&*svc.cache, &cache_key(&key), &entry, CACHE_TTL_S).await;
}

/// Clears the global unavailable mark for a song (once found / playable again).
pub async fn clear(accounts: Option<&Accounts>, svc: &Services, track: &Track) {
    let Some(key) = song_key_for_track(track) else { return };
    let now = svc.rt.now_ms();
    if let Some(acc) = accounts {
        if acc.store.clear_track_unavailable(&key).await.is_ok() {
            return;
        }
    }
    // Overwrite cache fallback with `unavailable: false` (Cache trait has no delete).
    if cache::get_json::<CacheEntry>(&*svc.cache, &cache_key(&key))
        .await
        .is_some_and(|e| e.unavailable)
    {
        let entry = CacheEntry { unavailable: false, reason: None, updated_at_ms: now };
        cache::put_json(&*svc.cache, &cache_key(&key), &entry, CACHE_TTL_S).await;
    }
}

/// Returns `true` if `track` is currently marked unavailable globally.
pub async fn is_unavailable(accounts: Option<&Accounts>, svc: &Services, track: &Track) -> bool {
    let Some(key) = song_key_for_track(track) else { return false };
    if let Some(acc) = accounts {
        if let Ok(found) = acc.store.unavailable_tracks_lookup(std::slice::from_ref(&key)).await {
            return !found.is_empty();
        }
    }
    cache::get_json::<CacheEntry>(&*svc.cache, &cache_key(&key))
        .await
        .is_some_and(|e| e.unavailable)
}

/// Batch lookup (`POST /v1/tracks/availability`).
pub async fn check_batch(
    accounts: Option<&Accounts>,
    svc: &Services,
    req: TrackAvailabilityRequest,
) -> TrackAvailabilityResponse {
    if req.tracks.is_empty() {
        return TrackAvailabilityResponse { unavailable: Vec::new() };
    }
    let mut by_song: HashMap<String, Vec<String>> = HashMap::new();
    for item in req.tracks.into_iter().take(MAX_BATCH) {
        if item.key.trim().is_empty() {
            continue;
        }
        if let Some(sk) = song_key(&item.title, &item.artist) {
            by_song.entry(sk).or_default().push(item.key);
        }
    }
    if by_song.is_empty() {
        return TrackAvailabilityResponse { unavailable: Vec::new() };
    }
    let song_keys: Vec<String> = by_song.keys().cloned().collect();
    let hit_songs: BTreeSet<String> = if let Some(acc) = accounts {
        match acc.store.unavailable_tracks_lookup(&song_keys).await {
            Ok(found) => found.into_iter().collect(),
            Err(_) => lookup_cache(svc, &song_keys).await,
        }
    } else {
        lookup_cache(svc, &song_keys).await
    };

    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for sk in hit_songs {
        if let Some(caller_keys) = by_song.get(&sk) {
            for k in caller_keys {
                if seen.insert(k.clone()) {
                    out.push(k.clone());
                }
            }
        }
    }
    TrackAvailabilityResponse { unavailable: out }
}

async fn lookup_cache(svc: &Services, song_keys: &[String]) -> BTreeSet<String> {
    let mut hits = BTreeSet::new();
    for sk in song_keys {
        if cache::get_json::<CacheEntry>(&*svc.cache, &cache_key(sk))
            .await
            .is_some_and(|e| e.unavailable)
        {
            hits.insert(sk.clone());
        }
    }
    hits
}

/// Client report (`POST /v1/tracks/unavailable`).
pub async fn report(
    accounts: Option<&Accounts>,
    svc: &Services,
    voter: &str,
    req: TrackUnavailableReportRequest,
) -> Result<TrackUnavailableReportResponse, ApiErr> {
    if req.track.title.trim().is_empty() || req.track.artist.trim().is_empty() {
        return Err(ApiErr::bad_request("track.title and track.artist are required"));
    }
    let rl_key = format!("unavail:{}", voter_hash(voter));
    if let RateDecision::Limited { retry_after_s } =
        svc.limiter.check_often(&rl_key, REPORTS_PER_HOUR, 3600).await
    {
        return Err(ApiErr::rate_limited(retry_after_s));
    }
    if req.unavailable {
        mark(accounts, svc, &req.track, req.reason.as_deref()).await;
        Ok(TrackUnavailableReportResponse { unavailable: true })
    } else {
        clear(accounts, svc, &req.track).await;
        Ok(TrackUnavailableReportResponse { unavailable: false })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::store::MemStore;
    use crate::accounts::{Accounts, Entropy};
    use crate::testutil::harness;
    use futures::executor::block_on;
    use glyph_protocol::{ProviderId, TrackAvailabilityQuery};
    use std::sync::Arc;

    struct DummyEntropy;
    impl Entropy for DummyEntropy {
        fn fill(&self, dst: &mut [u8]) {
            for (i, b) in dst.iter_mut().enumerate() {
                *b = i as u8;
            }
        }
    }

    fn test_accounts() -> Accounts {
        Accounts {
            store: Arc::new(MemStore::default()),
            blobs: None,
            cache_blobs: None,
            entropy: Arc::new(DummyEntropy),
            origin: "https://glyph.test".into(),
            extra_origins: vec![],
            rp_id: None,
            push: None,
        }
    }

    fn track(title: &str, artist: &str) -> Track {
        Track {
            id: "1".into(),
            source: ProviderId::Deezer,
            title: title.into(),
            artist: artist.into(),
            album: None,
            duration_ms: Some(180_000),
            cover_url: None,
            isrc: None,
            permalink: None,
            external_ids: Default::default(),
            explicit: false,
            explicit_rating: None,
            popularity: None,
        }
    }

    #[test]
    fn mark_lookup_and_clear_with_store() {
        let h = harness(Default::default());
        let acc = test_accounts();
        let t = track("Unfindable Song (Remastered 2024)", "Some Artist feat. Guest");
        block_on(async {
            assert!(!is_unavailable(Some(&acc), &h.svc, &t).await);
            mark(Some(&acc), &h.svc, &t, Some("no_source")).await;
            assert!(is_unavailable(Some(&acc), &h.svc, &t).await);

            let batch = check_batch(
                Some(&acc),
                &h.svc,
                TrackAvailabilityRequest {
                    tracks: vec![
                        TrackAvailabilityQuery {
                            key: "k1".into(),
                            title: "Unfindable Song".into(),
                            artist: "Some Artist".into(),
                        },
                        TrackAvailabilityQuery {
                            key: "k2".into(),
                            title: "Other Song".into(),
                            artist: "Other Artist".into(),
                        },
                    ],
                },
            )
            .await;
            assert_eq!(batch.unavailable, vec!["k1".to_string()]);

            clear(Some(&acc), &h.svc, &track("Unfindable Song", "Some Artist")).await;
            assert!(!is_unavailable(Some(&acc), &h.svc, &t).await);
        });
    }

    #[test]
    fn mark_lookup_and_clear_cache_fallback() {
        let h = harness(Default::default());
        let t = track("Ghost Track", "Ghost Band");
        block_on(async {
            assert!(!is_unavailable(None, &h.svc, &t).await);
            mark(None, &h.svc, &t, Some("no_source")).await;
            assert!(is_unavailable(None, &h.svc, &t).await);
            clear(None, &h.svc, &t).await;
            assert!(!is_unavailable(None, &h.svc, &t).await);
        });
    }
}
