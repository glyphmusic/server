//! Community charts: most liked/saved songs and most listened-to songs across
//! all Glyph listeners (both signed-in accounts and anonymous guests).
//!
//! Privacy model:
//! - Uses the same salted/hashed `voter_hash` as `artist_follows` (`acc:<uid>`,
//!   `id:<install>`, or `ip:<ip>` -> truncated SHA-256). No user id, handle,
//!   or IP address is stored.
//! - Each listener counts at most once per song in `community_likes`.
//! - Plays are bucketed by UTC day and capped per listener per day so no single
//!   listener can spam a song to the top.
//! - Deleting a Glyph account removes all rows for that account's `voter_hash`.

use crate::accounts::{store::Voter, Accounts};
use crate::artist::follow_voter_hash;
use crate::availability::song_key_for_track;
use crate::cache;
use crate::error::ApiErr;
use crate::traits::{RateDecision, Services};
use glyph_protocol::Track;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Request body for `POST /v1/community/like`.
#[derive(Debug, Clone, Deserialize)]
pub struct CommunityLikeRequest {
    pub track: Track,
    pub on: bool,
}

/// Request body for `POST /v1/community/likes` (sync the caller's liked songs).
#[derive(Debug, Clone, Deserialize)]
pub struct CommunityLikesSyncRequest {
    #[serde(default)]
    pub tracks: Vec<Track>,
}

/// Response body for `POST /v1/community/likes`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommunityLikesSyncResponse {
    pub count: usize,
}

/// Request body for `POST /v1/community/play`.
#[derive(Debug, Clone, Deserialize)]
pub struct CommunityPlayRequest {
    pub track: Track,
}

/// Response body for `GET /v1/community/charts`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CommunityChartsResponse {
    #[serde(default)]
    pub most_liked: Vec<Track>,
    #[serde(default)]
    pub most_played: Vec<Track>,
    pub hot: Vec<Track>,
    pub stats: ChartStats,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChartStats {
    pub artists: Vec<ChartCount>,
    pub played: Vec<ChartCount>,
    pub hot: Vec<ChartCount>,
    pub liked: Vec<ChartCount>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChartCount {
    pub artist: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub count: u64,
}

fn ranked_tracks(rows: Vec<(String, u64)>) -> (Vec<Track>, Vec<ChartCount>) {
    rows.into_iter().filter_map(|(raw, count)| {
        let t: Track = serde_json::from_str(&raw).ok()?;
        let stat = ChartCount { artist: t.artist.clone(), title: Some(t.title.clone()), count };
        Some((t, stat))
    }).unzip()
}

const MAX_LIKES_SYNC: usize = 300;
const LIKE_TOGGLES_PER_MIN: u32 = 60;
const LIKES_SYNCS_PER_HOUR: u32 = 12;
const PLAYS_PER_HOUR: u32 = 90;
const CLEARS_PER_HOUR: u32 = 12;
const MAX_PLAYS_PER_SONG_PER_DAY: u32 = 5;
const RECENT_PLAY_WINDOW_DAYS: u64 = 30;
const MS_PER_DAY: u64 = 86_400_000;
const CHARTS_CACHE_KEY_PREFIX: &str = "community:charts:v3:";
const CHARTS_CACHE_TTL_S: u64 = 300;
const CHARTS_EMPTY_TTL_S: u64 = 60;
pub const DEFAULT_LIMIT: usize = 20;
pub const MAX_LIMIT: usize = 50;

fn sanitize_track(mut track: Track) -> Option<(String, String)> {
    track.title = track.title.trim().chars().take(200).collect();
    track.artist = track.artist.trim().chars().take(200).collect();
    track.id = track.id.trim().chars().take(200).collect();
    if track.title.is_empty() || track.artist.is_empty() || track.id.is_empty() {
        return None;
    }
    if track.id.starts_with("local:") || track.id.starts_with("file:") {
        return None;
    }
    if let Some(album) = track.album.as_mut() {
        let trimmed: String = album.trim().chars().take(200).collect();
        if trimmed.is_empty() {
            track.album = None;
        } else {
            *album = trimmed;
        }
    }
    if let Some(cover) = track.cover_url.as_ref() {
        let c = cover.trim();
        if !(c.starts_with("https://") || c.starts_with("http://")) || c.len() > 1024 {
            track.cover_url = None;
        }
    }
    if let Some(link) = track.permalink.as_ref() {
        let l = link.trim();
        if !(l.starts_with("https://") || l.starts_with("http://")) || l.len() > 1024 {
            track.permalink = None;
        }
    }
    let key = song_key_for_track(&track)?;
    let json = serde_json::to_string(&track).ok()?;
    if json.len() > 4096 {
        return None;
    }
    Some((key, json))
}

fn day_bucket(now_ms: u64) -> u64 {
    now_ms / MS_PER_DAY
}

/// Only opaque hashes of the rule and recording(s) involved, never playlist data.
#[derive(Deserialize)]
pub struct PlaylistCheckRequest {
    keys: Vec<String>,
    vote: Option<i8>,
}

#[derive(Serialize)]
pub struct CheckRank {
    rank: i8,
    mine: i8,
}

pub async fn playlist_check(
    svc: &Services,
    accounts: Option<&Accounts>,
    identity: &str,
    req: PlaylistCheckRequest,
) -> Result<BTreeMap<String, CheckRank>, ApiErr> {
    let PlaylistCheckRequest { keys, vote } = req;
    if !(1..=100).contains(&keys.len())
        || keys.iter().any(|k| k.len() != 64 || !k.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
        || vote.is_some_and(|v| keys.len() != 1 || !(-1..=1).contains(&v))
    {
        return Err(ApiErr::bad_request("invalid playlist check feedback"));
    }
    let voter = Voter::new(identity);
    if vote.is_some() && voter.account_id.is_none() {
        return Err(ApiErr::new(401, "unauthorized", "sign in to rate a playlist check"));
    }
    let unavailable = || ApiErr::unavailable("playlist check feedback unavailable");
    let acc = accounts.ok_or_else(unavailable)?;
    let limit_key = format!("playlist-check:{}:{}", vote.is_some(), voter.hash);
    if let RateDecision::Limited { retry_after_s } = svc.limiter.check(&limit_key, 60, 60).await {
        return Err(ApiErr::rate_limited(retry_after_s));
    }
    let now = svc.rt.now_ms();
    if let Some(value) = vote {
        acc.store.set_check_vote(&keys[0], &voter, value, now).await.map_err(|_| unavailable())?;
        return Ok(BTreeMap::new());
    }
    let since = now.saturating_sub(90 * MS_PER_DAY);
    let rows = acc.store.check_votes(&keys, &voter, since).await.map_err(|_| unavailable())?;
    // Require three accounts and at least two thirds agreement. Never suppress a finding.
    Ok(rows.into_iter().filter_map(|row| {
        let rank = if row.total >= 3 && row.score.unsigned_abs() * 3 >= row.total {
            row.score.signum() as i8
        } else { 0 };
        (rank != 0 || row.mine != 0).then_some((row.key, CheckRank { rank, mine: row.mine }))
    }).collect())
}

/// `POST /v1/community/like`: record or remove a Glyph like for one song.
pub async fn set_like(
    svc: &Services,
    accounts: Option<&Accounts>,
    voter_identity: &str,
    req: CommunityLikeRequest,
) -> Result<(), ApiErr> {
    let Some((song_key, track_json)) = sanitize_track(req.track) else {
        return Ok(());
    };
    let voter = Voter::new(voter_identity);
    let vh = &voter.hash;
    if let RateDecision::Limited { retry_after_s } =
        svc.limiter.check(&format!("community-like:{vh}"), LIKE_TOGGLES_PER_MIN, 60).await
    {
        return Err(ApiErr::rate_limited(retry_after_s));
    }
    if let Some(acc) = accounts {
        let _ = acc
            .store
            .set_community_like(&song_key, &track_json, &voter, req.on, svc.rt.now_ms())
            .await;
    }
    Ok(())
}

/// `POST /v1/community/likes`: replace the caller's counted liked songs.
pub async fn sync_likes(
    svc: &Services,
    accounts: Option<&Accounts>,
    voter_identity: &str,
    req: CommunityLikesSyncRequest,
) -> Result<CommunityLikesSyncResponse, ApiErr> {
    let voter = Voter::new(voter_identity);
    let vh = &voter.hash;
    if let RateDecision::Limited { retry_after_s } =
        svc.limiter.check(&format!("community-likes-sync:{vh}"), LIKES_SYNCS_PER_HOUR, 3600).await
    {
        return Err(ApiErr::rate_limited(retry_after_s));
    }
    let mut seen = BTreeSet::new();
    let mut entries: Vec<(String, String)> = Vec::new();
    for track in req.tracks {
        if entries.len() >= MAX_LIKES_SYNC {
            break;
        }
        if let Some((key, json)) = sanitize_track(track) {
            if seen.insert(key.clone()) {
                entries.push((key, json));
            }
        }
    }
    let count = entries.len();
    if let Some(acc) = accounts {
        let _ = acc.store.sync_community_likes(&voter, &entries, svc.rt.now_ms()).await;
    }
    Ok(CommunityLikesSyncResponse { count })
}

/// `POST /v1/community/play`: record one completed/meaningful listen of a song.
pub async fn record_play(
    svc: &Services,
    accounts: Option<&Accounts>,
    voter_identity: &str,
    req: CommunityPlayRequest,
) -> Result<(), ApiErr> {
    let Some((song_key, track_json)) = sanitize_track(req.track) else {
        return Ok(());
    };
    let voter = Voter::new(voter_identity);
    let vh = &voter.hash;
    if let RateDecision::Limited { retry_after_s } =
        svc.limiter.check(&format!("community-play:{vh}"), PLAYS_PER_HOUR, 3600).await
    {
        return Err(ApiErr::rate_limited(retry_after_s));
    }
    if let Some(acc) = accounts {
        let now = svc.rt.now_ms();
        let _ = acc
            .store
            .record_community_play(
                &song_key,
                &track_json,
                &voter,
                day_bucket(now),
                MAX_PLAYS_PER_SONG_PER_DAY,
                now,
            )
            .await;
    }
    Ok(())
}

/// `POST /v1/community/clear`: remove all counted likes and plays for the caller (opt-out).
pub async fn clear_voter(
    svc: &Services,
    accounts: Option<&Accounts>,
    voter_identity: &str,
) -> Result<(), ApiErr> {
    let vh = follow_voter_hash(voter_identity);
    if let RateDecision::Limited { retry_after_s } =
        svc.limiter.check(&format!("community-clear:{vh}"), CLEARS_PER_HOUR, 3600).await
    {
        return Err(ApiErr::rate_limited(retry_after_s));
    }
    if let Some(acc) = accounts {
        let _ = acc.store.delete_community_for_voter(&vh).await;
    }
    Ok(())
}

/// `GET /v1/community/charts`: most liked and most listened-to songs on Glyph.
pub async fn charts(
    svc: &std::sync::Arc<Services>,
    accounts: Option<&Accounts>,
    limit: usize,
) -> CommunityChartsResponse {
    let limit = limit.clamp(1, MAX_LIMIT);
    let cache_key = format!("{CHARTS_CACHE_KEY_PREFIX}{limit}");
    if let Some(hit) = cache::get_json::<CommunityChartsResponse>(&*svc.cache, &cache_key).await {
        return hit;
    }
    let Some(acc) = accounts else {
        return CommunityChartsResponse::default();
    };
    let now = svc.rt.now_ms();
    let since_day = day_bucket(now).saturating_sub(RECENT_PLAY_WINDOW_DAYS - 1);
    // Compare rolling reach with seven complete UTC days before the window.
    let cutoff = now.saturating_sub(MS_PER_DAY / 2);
    let (likes, plays, artists, recent) = futures::join!(
        acc.store.community_most_liked(limit),
        acc.store.community_most_played(since_day, limit),
        acc.store.community_artists(since_day, limit),
        acc.store.community_hot(cutoff, day_bucket(cutoff), limit),
    );
    let (mut most_liked, liked) = ranked_tracks(likes.unwrap_or_default());
    let (mut most_played, played) = ranked_tracks(plays.unwrap_or_default());
    let artists = artists.unwrap_or_default().into_iter().filter_map(|(raw, count)| {
        let track: Track = serde_json::from_str(&raw).ok()?;
        Some(ChartCount { artist: track.artist, title: None, count })
    }).collect();
    let (mut hot, listeners) = ranked_tracks(recent.unwrap_or_default());
    let stats = ChartStats { artists, liked, played, hot: listeners };

    futures::join!(
        crate::rating::apply_cached_ratings(svc, &mut most_liked),
        crate::rating::apply_cached_ratings(svc, &mut most_played),
        crate::rating::apply_cached_ratings(svc, &mut hot),
    );

    let resp = CommunityChartsResponse { most_liked, most_played, hot, stats };
    let ttl = if resp.most_liked.is_empty() && resp.most_played.is_empty() && resp.hot.is_empty() {
        CHARTS_EMPTY_TTL_S
    } else {
        CHARTS_CACHE_TTL_S
    };
    let cache = svc.cache.clone();
    let to_store = resp.clone();
    svc.rt.defer(Box::pin(async move {
        cache::put_json(&*cache, &cache_key, &to_store, ttl).await;
    })).await;
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{store::MemStore, Accounts, Entropy};
    use crate::config::Secrets;
    use crate::testutil::harness;
    use futures::executor::block_on;
    use glyph_protocol::ProviderId;
    use std::sync::Arc;

    struct DummyRng;
    impl Entropy for DummyRng {
        fn fill(&self, dst: &mut [u8]) {
            dst.fill(7);
        }
    }

    fn sample_track(id: &str, title: &str, artist: &str) -> Track {
        Track {
            id: id.into(),
            source: ProviderId::Deezer,
            title: title.into(),
            artist: artist.into(),
            album: Some("Album".into()),
            duration_ms: Some(180_000),
            cover_url: Some("https://cdn.example.com/c.jpg".into()),
            isrc: None,
            permalink: None,
            external_ids: Default::default(),
            explicit: false,
            explicit_rating: None,
            popularity: None,
        }
    }

    fn test_accounts() -> Accounts {
        Accounts {
            store: Arc::new(MemStore::default()),
            blobs: None,
            cache_blobs: None,
            entropy: Arc::new(DummyRng),
            origin: "https://glyph.test".into(),
            extra_origins: Vec::new(),
            rp_id: None,
            push: None,
        }
    }

    #[test]
    fn playlist_check_counts_accounts_once_and_respects_withdrawals() {
        let h = harness(Secrets::default());
        let acc = test_accounts();
        let key = "a".repeat(64);
        let check = |who: &str, vote| block_on(playlist_check(&h.svc, Some(&acc), who,
            PlaylistCheckRequest { keys: vec![key.clone()], vote }));
        assert_eq!(check("id:guest", Some(1)).err().unwrap().status, 401);
        for id in ["one", "two", "three"] {
            block_on(acc.store.create_user(&crate::testutil::test_user(id, id), None, 1)).unwrap();
        }
        check("acc:one", Some(1)).unwrap();
        check("acc:one", Some(1)).unwrap();
        check("acc:two", Some(1)).unwrap();
        assert!(check("id:guest", None).unwrap().is_empty());
        check("acc:three", Some(-1)).unwrap();
        assert_eq!(check("id:guest", None).unwrap()[&key].rank, 1);
        check("acc:two", Some(-1)).unwrap();
        let result = check("acc:one", None).unwrap();
        assert_eq!((result[&key].rank, result[&key].mine), (-1, 1));
        check("acc:one", Some(0)).unwrap();
        assert!(check("acc:one", None).unwrap().is_empty());
        block_on(clear_voter(&h.svc, Some(&acc), "acc:three")).unwrap();
        assert!(check("acc:three", None).unwrap().is_empty());
    }

    #[test]
    fn likes_count_signed_in_and_anonymous_once_each_and_support_unlike() {
        let h = harness(Secrets::default());
        let acc = test_accounts();
        let t1 = sample_track("1", "Starlight", "Muse");
        let t2 = sample_track("2", "Midnight City", "M83");

        block_on(acc.store.create_user(&crate::testutil::test_user("u1", "alice"), None, 1)).unwrap();
        // User 1 (account) + Guest 1 (anonymous install id) like t1; duplicate from User 1 stays 1.
        block_on(set_like(&h.svc, Some(&acc), "acc:u1", CommunityLikeRequest { track: t1.clone(), on: true })).unwrap();
        block_on(set_like(&h.svc, Some(&acc), "acc:u1", CommunityLikeRequest { track: t1.clone(), on: true })).unwrap();
        block_on(set_like(&h.svc, Some(&acc), "id:guest1", CommunityLikeRequest { track: t1.clone(), on: true })).unwrap();
        // Guest 2 likes t2.
        block_on(set_like(&h.svc, Some(&acc), "id:guest2", CommunityLikeRequest { track: t2.clone(), on: true })).unwrap();

        let resp = block_on(charts(&h.svc, Some(&acc), 10));
        assert_eq!(resp.most_liked.len(), 2);
        assert_eq!(resp.most_liked[0].title, "Starlight");
        assert_eq!(resp.most_liked[1].title, "Midnight City");

        // Guest 1 unlikes t1 -> now t1 has 1 like, t2 has 1 like; then Guest 3 likes t2 -> t2 wins.
        block_on(set_like(&h.svc, Some(&acc), "id:guest1", CommunityLikeRequest { track: t1.clone(), on: false })).unwrap();
        block_on(set_like(&h.svc, Some(&acc), "id:guest3", CommunityLikeRequest { track: t2.clone(), on: true })).unwrap();

        // Use a different limit key to bypass the 300s test cache entry.
        let resp2 = block_on(charts(&h.svc, Some(&acc), 12));
        assert_eq!(resp2.most_liked[0].title, "Midnight City");

        // Sync replaces the voter's likes list and skips local tracks.
        let h2 = harness(Secrets::default());
        let acc2 = test_accounts();
        let sa = sample_track("1", "Song A", "Artist A");
        let sb = sample_track("2", "Song B", "Artist B");
        let local = sample_track("local:123", "Local File", "Me");
        let r = block_on(sync_likes(&h2.svc, Some(&acc2), "id:guest1", CommunityLikesSyncRequest { tracks: vec![sa, local] })).unwrap();
        assert_eq!(r.count, 1);
        let r2 = block_on(sync_likes(&h2.svc, Some(&acc2), "id:guest1", CommunityLikesSyncRequest { tracks: vec![sb] })).unwrap();
        assert_eq!(r2.count, 1);
        let c = block_on(charts(&h2.svc, Some(&acc2), 10));
        assert_eq!(c.most_liked.len(), 1);
        assert_eq!(c.most_liked[0].title, "Song B");
    }

    #[test]
    fn plays_cap_per_day_and_exclude_unavailable_tracks() {
        let h = harness(Secrets::default());
        let acc = test_accounts();
        let t1 = sample_track("1", "Heavy Rotation", "Band");
        let t2 = sample_track("2", "Crowd Favorite", "Singer");

        // One listener spams t1 10 times today -> capped at 5.
        for _ in 0..10 {
            block_on(record_play(&h.svc, Some(&acc), "id:spammer", CommunityPlayRequest { track: t1.clone() })).unwrap();
        }
        // Six distinct listeners each play t2 once -> 6 > 5, so t2 wins!
        for i in 0..6 {
            block_on(record_play(
                &h.svc,
                Some(&acc),
                &format!("id:listener{i}"),
                CommunityPlayRequest { track: t2.clone() },
            ))
            .unwrap();
        }

        let c = block_on(charts(&h.svc, Some(&acc), 10));
        assert_eq!(c.most_played.len(), 2);
        assert_eq!(c.most_played[0].title, "Crowd Favorite");
        assert_eq!(c.most_played[1].title, "Heavy Rotation");

        assert_eq!(c.stats.artists[0].count, 6);
        assert_eq!(c.stats.played[1].count, 5);
        assert_eq!(c.hot.len(), 1);
        assert_eq!(c.hot[0].title, "Crowd Favorite");
        assert_eq!(c.stats.hot[0].count, 6);
        let another = sample_track("3", "Encore", "Band");
        for who in ["id:one", "id:two"] {
            block_on(record_play(&h.svc, Some(&acc), who, CommunityPlayRequest { track: another.clone() })).unwrap();
        }
        let top = block_on(charts(&h.svc, Some(&acc), 1));
        assert_eq!(top.stats.artists[0].count, 7);
        assert_eq!(top.stats.artists[0].artist, "Band");

        // Mark t2 unavailable -> excluded from community charts.
        let key2 = song_key_for_track(&t2).unwrap();
        block_on(acc.store.set_track_unavailable(&key2, Some("no_source"), h.svc.rt.now_ms())).unwrap();
        let c2 = block_on(charts(&h.svc, Some(&acc), 12));
        assert_eq!(c2.most_played.len(), 2);
        assert_eq!(c2.stats.artists.len(), 1);
        assert_eq!(c2.most_played[0].title, "Heavy Rotation");
    }

    #[test]
    fn clear_voter_and_store_delete_remove_likes_and_plays() {
        let h = harness(Secrets::default());
        let acc = test_accounts();
        let t1 = sample_track("1", "Fade Out", "Radiohead");
        for id in ["u42", "u99"] {
            block_on(acc.store.create_user(&crate::testutil::test_user(id, id), None, 1)).unwrap();
        }

        block_on(set_like(&h.svc, Some(&acc), "acc:u42", CommunityLikeRequest { track: t1.clone(), on: true })).unwrap();
        block_on(record_play(&h.svc, Some(&acc), "acc:u42", CommunityPlayRequest { track: t1.clone() })).unwrap();
        let vh = crate::artist::account_voter_hash("u42");
        block_on(acc.store.delete_community_for_voter(&vh)).unwrap();

        block_on(set_like(&h.svc, Some(&acc), "acc:u99", CommunityLikeRequest { track: t1.clone(), on: true })).unwrap();
        block_on(record_play(&h.svc, Some(&acc), "acc:u99", CommunityPlayRequest { track: t1.clone() })).unwrap();
        block_on(clear_voter(&h.svc, Some(&acc), "acc:u99")).unwrap();

        let c = block_on(charts(&h.svc, Some(&acc), 10));
        assert!(c.most_liked.is_empty());
        assert!(c.most_played.is_empty());
    }
}
