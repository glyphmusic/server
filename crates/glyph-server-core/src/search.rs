//! Unified search: all providers in parallel (4 s timeout each), results
//! streamed as NDJSON `SearchEvent`s as soon as they arrive.

use crate::accounts::store::SearchPickStat;
use crate::accounts::Accounts;
use crate::cache::{self, DAY, MINUTE};
use crate::merge::{plain_words, Merger};
use crate::providers::{self, Candidate, ProviderError};
use crate::traits::{boxed_fut, boxed_stream, with_timeout, BoxStream, Services};
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use glyph_protocol::{ProviderId, SearchEvent, SearchPickRequest};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;

/// Providers with errors or exhausted quota are skipped for 10 minutes.
pub const SKIP_TTL_S: u64 = 10 * MINUTE;

pub fn encode_event(ev: &SearchEvent) -> Vec<u8> {
    let mut v = serde_json::to_vec(ev).unwrap_or_else(|_| b"{\"event\":\"done\"}".to_vec());
    v.push(b'\n');
    v
}

fn skip_key(id: ProviderId) -> String {
    if id == ProviderId::YouTube { return "skip:v2:YT".into(); }
    format!("skip:{}", id.badge())
}

pub async fn is_skipped(svc: &Services, id: ProviderId) -> bool {
    svc.cache.get(&skip_key(id)).await.is_some()
}

pub async fn mark_skipped(svc: &Services, id: ProviderId) {
    svc.cache.put(&skip_key(id), vec![1], SKIP_TTL_S).await;
}

/// Cache key for a text query, tolerant to case and punctuation.
pub fn query_key(q: &str) -> String {
    plain_words(q)
}

/// Search one provider with cache, cool-off and timeout.
pub async fn search_provider(svc: &Services, id: ProviderId, q: &str) -> Result<Vec<Candidate>, ProviderError> {
    search_provider_page_opts(svc, id, q, 0, false).await
}

/// Same as [`search_provider`], but ignores cached empty results so retry
/// attempts can recover from a transient empty upstream response.
pub async fn search_provider_retry(svc: &Services, id: ProviderId, q: &str) -> Result<Vec<Candidate>, ProviderError> {
    search_provider_page_opts(svc, id, q, 0, true).await
}

/// [`search_provider`] for result page `page` (0 = first).
pub async fn search_provider_page(svc: &Services, id: ProviderId, q: &str, page: usize) -> Result<Vec<Candidate>, ProviderError> {
    search_provider_page_opts(svc, id, q, page, false).await
}

async fn search_provider_page_opts(svc: &Services, id: ProviderId, q: &str, page: usize, retry_empty: bool) -> Result<Vec<Candidate>, ProviderError> {
    if !svc.config.provider_enabled(id) {
        return Err(ProviderError::NotConfigured);
    }
    if is_skipped(svc, id).await {
        return Err(ProviderError::Skipped);
    }
    let ckey = if page == 0 { format!("search:{}:{}", id.badge(), query_key(q)) } else { format!("search:{}:{}:p{page}", id.badge(), query_key(q)) };
    if let Some(hit) = cache::get_json::<Vec<Candidate>>(&*svc.cache, &ckey).await {
        // An empty YouTube result (or any empty result on a queue retry) may be a
        // temporary extractor failure. It must not suppress another lookup.
        if (!retry_empty && id != ProviderId::YouTube) || !hit.is_empty() { return Ok(hit); }
    }
    let timeout = match id {
        ProviderId::YouTube if svc.config.ytdlp_path.is_some() => svc.config.provider_timeout_ms.max(22_000),
        ProviderId::YouTube => svc.config.provider_timeout_ms.min(4_500),
        ProviderId::Archive | ProviderId::Jamendo => svc.config.provider_timeout_ms.min(2_000),
        ProviderId::Audius => svc.config.provider_timeout_ms.min(2_500),
        _ => svc.config.provider_timeout_ms,
    };
    let res = match with_timeout(&*svc.rt, timeout, providers::search(svc, id, q, page)).await {
        Some(r) => r,
        None => Err(ProviderError::Timeout),
    };
    match &res {
        Ok(v) if id != ProviderId::YouTube || !v.is_empty() => cache::put_json(&*svc.cache, &ckey, v, providers::search_ttl(id)).await,
        Ok(_) => {},
        // One slow YouTube request must not disable every song for ten minutes.
        Err(ProviderError::Timeout | ProviderError::Network) if id == ProviderId::YouTube => {},
        Err(_) => mark_skipped(svc, id).await,
    }
    res
}

/// Stream of events: one `Results` per provider that answers (merged with what
/// was already sent), `ProviderError` for failures, then `Done`.
pub fn search_stream(svc: Arc<Services>, q: String) -> BoxStream<SearchEvent> {
    search_stream_page(svc, q, 0)
}

/// Rolling 6-hour time window for recent search demand ("hot right now").
const DEMAND_WINDOW_MS: u64 = 6 * 60 * 60 * 1000;
const DEMAND_TTL_S: u64 = 12 * 60 * 60;

/// Records a search query in the current 6-hour demand window and returns its
/// recent count (current + previous bucket weighted).
async fn bump_query_demand(svc: &Services, q: &str) -> u32 {
    let qk = query_key(q);
    if qk.len() < 2 {
        return 0;
    }
    let bucket = svc.rt.now_ms() / DEMAND_WINDOW_MS;
    let cur_key = format!("demand:q:{bucket}:{qk}");
    let prev_key = format!("demand:q:{}:{qk}", bucket.saturating_sub(1));
    let (cur_raw, prev_raw) = futures::join!(
        cache::get_json::<u32>(&*svc.cache, &cur_key),
        cache::get_json::<u32>(&*svc.cache, &prev_key),
    );
    let cur = cur_raw.unwrap_or(0).saturating_add(1);
    let prev = prev_raw.unwrap_or(0);
    let cache = svc.cache.clone();
    svc.rt.defer(Box::pin(async move {
        cache::put_json(&*cache, &cur_key, &cur, DEMAND_TTL_S).await;
    })).await;
    cur.saturating_add(prev / 2)
}

/// A query many people search right now lifts its most popular match. Only
/// that one: raising every song of the same name would close the gap between
/// the hit and its covers. `found` is everything the search has so far.
fn apply_demand_boost(tracks: &mut [glyph_protocol::Track], found: &[glyph_protocol::Track], q_norm: &str, demand: u32) {
    if demand < 3 || q_norm.is_empty() {
        return;
    }
    // Logarithmic boost: 3 searches -> +6, 10 -> +12, 30 -> +18, 100+ -> +25.
    let boost = (((demand as f32).ln() * 5.5).round() as u32).clamp(4, 25);
    let names_query = |t: &glyph_protocol::Track| {
        let title = plain_words(&t.title);
        title == q_norm || title.starts_with(q_norm) || q_norm.contains(&title) && title.len() >= 4
    };
    let Some(hit) = found.iter().filter(|t| t.popularity.is_some_and(|p| p > 0) && names_query(t)).max_by_key(|t| t.popularity) else {
        return;
    };
    if let Some(t) = tracks.iter_mut().find(|t| t.source == hit.source && t.id == hit.id) {
        t.popularity = t.popularity.map(|p| p.saturating_add(boost).min(100));
    }
}

/// Minimum distinct voters before global search-pick feedback affects ranking.
const PICK_MIN_VOTERS: u32 = 2;
/// 28-day linear decay window for search picks (matches D1 SQL).
const PICK_DECAY_MS: f64 = 2_419_200_000.0;

fn pick_voter_hash(voter: &str) -> String {
    Sha256::digest(voter.as_bytes())
        .iter()
        .take(10)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Records anonymous search-click listen feedback ("satisfied click" vs. early skip).
/// Returns `true` if a new vote was recorded, `false` if ignored or already voted today.
pub async fn record_pick(
    accounts: Option<&Accounts>,
    svc: &Services,
    voter: &str,
    req: SearchPickRequest,
) -> bool {
    let qk = query_key(&req.query);
    if qk.len() < 2 || qk.len() > 120 {
        return false;
    }
    let Some(sk) = crate::availability::song_key_for_track(&req.track) else {
        return false;
    };
    let satisfied = !req.skipped
        && (req.listened_ms >= 25_000
            || req.duration_ms.is_some_and(|d| d >= 10_000 && req.listened_ms.saturating_mul(100) >= d.saturating_mul(30)));
    let early_skip = req.skipped && req.listened_ms < 12_000;
    if !satisfied && !early_skip {
        return false;
    }
    let now = svc.rt.now_ms();
    let day = now / 86_400_000;
    let vh = pick_voter_hash(voter);
    let dedupe_key = format!("pick:v:{day}:{vh}:{qk}:{sk}");
    if svc.cache.get(&dedupe_key).await.is_some() {
        return false;
    }
    svc.cache.put(&dedupe_key, vec![1], DAY).await;

    let (sat_d, skip_d) = if satisfied { (1.0, 0.0) } else { (0.0, 1.0) };
    if let Some(acc) = accounts {
        let _ = acc.store.record_search_pick(&qk, &sk, sat_d, skip_d, now).await;
    } else {
        // Cache-only fallback when no D1 store is configured.
        let ckey = format!("picks:raw:{qk}");
        let mut stats: Vec<SearchPickStat> = cache::get_json(&*svc.cache, &ckey).await.unwrap_or_default();
        if let Some(st) = stats.iter_mut().find(|s| s.song_key == sk) {
            let decay = (1.0 - now.saturating_sub(st.updated_at) as f64 / PICK_DECAY_MS).max(0.15);
            st.satisfied = st.satisfied * decay + sat_d;
            st.skipped = st.skipped * decay + skip_d;
            st.voters = st.voters.saturating_add(1);
            st.updated_at = now;
        } else {
            stats.push(SearchPickStat {
                song_key: sk,
                satisfied: sat_d,
                skipped: skip_d,
                voters: 1,
                updated_at: now,
            });
        }
        stats.sort_by(|a, b| b.satisfied.partial_cmp(&a.satisfied).unwrap_or(std::cmp::Ordering::Equal));
        stats.truncate(20);
        cache::put_json(&*svc.cache, &ckey, &stats, 14 * DAY).await;
    }
    // Refresh cached deltas on next search.
    let _ = &qk;
    true
}

/// Computes per-song popularity deltas (`-15..=+30`) from global satisfied search clicks.
pub async fn load_query_picks(
    accounts: Option<&Accounts>,
    svc: &Services,
    qk: &str,
) -> HashMap<String, i32> {
    if qk.len() < 2 {
        return HashMap::new();
    }
    let cache_key = format!("picks:q:{qk}");
    if let Some(hit) = cache::get_json::<HashMap<String, i32>>(&*svc.cache, &cache_key).await {
        return hit;
    }
    let stats: Vec<SearchPickStat> = if let Some(acc) = accounts {
        acc.store.search_picks_for_query(qk, 12).await.unwrap_or_default()
    } else {
        cache::get_json(&*svc.cache, &format!("picks:raw:{qk}")).await.unwrap_or_default()
    };
    let now = svc.rt.now_ms();
    let mut out = HashMap::new();
    for st in stats {
        if st.voters < PICK_MIN_VOTERS {
            continue;
        }
        let decay = (1.0 - now.saturating_sub(st.updated_at) as f64 / PICK_DECAY_MS).max(0.15);
        let sat = st.satisfied * decay;
        let skip = st.skipped * decay;
        let net = sat - 0.5 * skip;
        if net >= 1.5 {
            let boost = ((net.ln_1p() * 11.0).round() as i32).clamp(6, 30);
            out.insert(st.song_key, boost);
        } else if st.voters >= 3 && skip > sat * 2.0 {
            let pen = -((skip.ln_1p() * 6.0).round() as i32).clamp(5, 15);
            out.insert(st.song_key, pen);
        }
    }
    cache::put_json(&*svc.cache, &cache_key, &out, 5 * MINUTE).await;
    out
}

/// Applies global satisfied-click deltas onto matching tracks' `popularity`
/// and sends the songs people picked first: apps also rank by the order.
fn apply_pick_deltas(tracks: &mut [glyph_protocol::Track], picks: &HashMap<String, i32>) {
    if picks.is_empty() {
        return;
    }
    let delta = |t: &glyph_protocol::Track| crate::availability::song_key_for_track(t).and_then(|sk| picks.get(&sk).copied()).unwrap_or(0);
    for t in tracks.iter_mut() {
        let d = delta(t);
        // Songs of unknown popularity start in the middle when people pick
        // them; a skipped one must not gain a popularity it never had.
        let Some(base) = t.popularity.or((d > 0).then_some(50)) else { continue };
        if d != 0 {
            t.popularity = Some((base as i32 + d).clamp(1, 100) as u32);
        }
    }
    tracks.sort_by_key(|t| std::cmp::Reverse(delta(t)));
}

/// Demand and click feedback for tracks about to be sent. Every copy that
/// goes out needs it: apps replace the earlier copy of a track.
fn apply_feedback(tracks: &mut [glyph_protocol::Track], found: &[glyph_protocol::Track], q_norm: &str, meta: &Option<(u32, HashMap<String, i32>)>) {
    if let Some((demand, picks)) = meta {
        apply_demand_boost(tracks, found, q_norm, *demand);
        apply_pick_deltas(tracks, picks);
    }
}

/// [`search_stream`] for result page `page`; later pages ask only the
/// providers that can page.
pub fn search_stream_page(svc: Arc<Services>, q: String, page: usize) -> BoxStream<SearchEvent> {
    search_stream_page_with_picks(svc, None, q, page)
}

/// [`search_stream_page`] with global satisfied-click relevance feedback from D1.
pub fn search_stream_page_with_picks(
    svc: Arc<Services>,
    accounts: Option<Arc<Accounts>>,
    q: String,
    page: usize,
) -> BoxStream<SearchEvent> {
    let futs = FuturesUnordered::new();
    let q_norm = query_key(&q);
    let alt = (page == 0)
        .then(|| glyph_protocol::taste::split_artist_query(&q).map(|s| s.alt_query))
        .flatten()
        .filter(|a| !a.eq_ignore_ascii_case(&q));
    for id in svc.config.search_providers().into_iter().filter(|id| page == 0 || providers::pages(*id)) {
        let svc_main = svc.clone();
        let q_main = q.clone();
        futs.push(boxed_fut(async move {
            let r = search_provider_page(&svc_main, id, &q_main, page).await;
            (id, r)
        }));
        if let Some(alt_q) = &alt {
            let svc_alt = svc.clone();
            let q_alt = alt_q.clone();
            futs.push(boxed_fut(async move {
                let r = search_provider_page(&svc_alt, id, &q_alt, 0).await;
                (id, r)
            }));
        }
    }
    let state = (futs, Merger::default(), false, false, None::<(u32, HashMap<String, i32>)>);
    let s = futures::stream::unfold(state, move |(mut futs, mut merger, rated, done, mut meta)| {
        let svc = svc.clone();
        let accounts = accounts.clone();
        let q = q.clone();
        let q_norm = q_norm.clone();
        async move {
            if done {
                return None;
            }
            loop {
                // Start providers while the ranking data is being read. Even the
                // first batch still gets both demand and feedback adjustments.
                let next = if page == 0 && meta.is_none() {
                    let (result, demand, picks) = futures::join!(
                        futs.next(),
                        bump_query_demand(&svc, &q),
                        load_query_picks(accounts.as_deref(), &svc, &q_norm),
                    );
                    meta = Some((demand, picks));
                    result
                } else {
                    futs.next().await
                };
                match next {
                    // Before the end: fast rating pass (cached ratings for all,
                    // bounded 1 s lookup only for unrated tracks).
                    None if !rated => {
                        let mut tracks = crate::rating::rate_unknown_for_search(&svc, &merger.seen).await;
                        if tracks.is_empty() {
                            return Some((SearchEvent::Done, (futs, merger, true, true, meta)));
                        }
                        apply_feedback(&mut tracks, &merger.seen, &q_norm, &meta);
                        return Some((SearchEvent::Results { provider: ProviderId::Deezer, tracks }, (futs, merger, true, false, meta)));
                    }
                    None => return Some((SearchEvent::Done, (futs, merger, true, true, meta))),
                    Some((provider, Ok(cands))) => {
                        let mut tracks = merger.absorb(cands.into_iter().map(|c| c.track).collect());
                        if tracks.is_empty() {
                            continue;
                        }
                        apply_feedback(&mut tracks, &merger.seen, &q_norm, &meta);
                        return Some((SearchEvent::Results { provider, tracks }, (futs, merger, rated, false, meta)));
                    }
                    Some((provider, Err(e))) => {
                        return Some((
                            SearchEvent::ProviderError { provider, message: e.to_string() },
                            (futs, merger, rated, false, meta),
                        ));
                    }
                }
            }
        }
    });
    boxed_stream(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;
    use futures::executor::block_on;
    use std::sync::atomic::Ordering;

    #[test]
    fn empty_youtube_search_is_retried_after_extractor_recovers() {
        let h = harness_with_ytdlp(all_secrets());
        let key = format!("search:YT:{}", query_key("Song"));
        block_on(cache::put_json(&*h.svc.cache, &key, &Vec::<Candidate>::new(), 900));
        assert!(block_on(search_provider(&h.svc, ProviderId::YouTube, "Song")).unwrap().is_empty());
        h.cmds.on("ytsearch10:", r#"{"id":"yt1","title":"Song","channel":"Artist - Topic","duration":200}"#);
        let hits = block_on(search_provider(&h.svc, ProviderId::YouTube, "Song")).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(h.cmds.call_count("ytsearch10:Song"), 2);
    }

    fn setup() -> Harness {
        let mut s = all_secrets();
        s.soundcloud_client_id = None; // not configured -> not queried
        let h = harness_with_ytdlp(s);
        h.http.on(
            "audius.co/v1/tracks/search",
            200,
            r#"{"data":[{"id":"a1","title":"Song","duration":200,"user":{"name":"Artist"}}]}"#,
        );
        h.http.on(
            "api.deezer.com/search",
            200,
            r#"{"data":[{"id":9,"title":"Song","duration":201,"preview":"https://p","artist":{"name":"Artist"}}]}"#,
        );
        h.http.on("jamendo.com", 500, "boom");
        h.http.on("advancedsearch.php", 200, r#"{"response":{"docs":[]}}"#);
        // yt-dlp is configured but the binary is gone.
        *h.cmds.missing.lock().unwrap() = Some("ytsearch".into());
        h.http.on("api/token", 200, r#"{"access_token":"T","expires_in":3600}"#);
        h.http.on("v1/search", 200, r#"{"tracks":{"items":[]}}"#);
        h
    }

    #[test]
    fn stream_merges_reports_errors_and_ends_with_done() {
        let h = setup();
        let events: Vec<SearchEvent> = block_on(search_stream(h.svc.clone(), "song".into()).collect());
        assert!(matches!(events.last(), Some(SearchEvent::Done)));
        let errors: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                SearchEvent::ProviderError { provider, message } => Some((*provider, message.clone())),
                _ => None,
            })
            .collect();
        assert!(errors.iter().any(|(p, _)| *p == ProviderId::Jamendo));
        assert!(errors.iter().any(|(p, m)| *p == ProviderId::YouTube && m.contains("not configured")));
        // Audius and Deezer return the same song: one merged track, ids joined.
        let all: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                SearchEvent::Results { tracks, .. } => Some(tracks.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        let last = all.iter().rev().find(|t| t.title == "Song").unwrap();
        // First-seen copy keeps its identity; the other provider is folded into external_ids.
        let mut srcs = last.sources();
        srcs.sort();
        assert_eq!(srcs, vec![ProviderId::Audius, ProviderId::Deezer]);
        // No key material in any event.
        let dump = serde_json::to_string(&events).unwrap();
        for secret in ["YT_SECRET_KEY", "JAM_SECRET", "SP_SECRET", "LF_SECRET"] {
            assert!(!dump.contains(secret));
        }
    }

    #[test]
    fn failing_provider_is_skipped_and_timeouts_report() {
        let h = setup();
        let _ = block_on(search_stream(h.svc.clone(), "song".into()).collect::<Vec<_>>());
        assert_eq!(h.http.call_count("jamendo.com"), 1);
        // New query (cache miss) within 10 min: Jamendo is not called again.
        let ev: Vec<_> = block_on(search_stream(h.svc.clone(), "other".into()).collect());
        assert_eq!(h.http.call_count("jamendo.com"), 1);
        assert!(ev.iter().any(|e| matches!(e, SearchEvent::ProviderError { provider: ProviderId::Jamendo, message } if message.contains("skipped"))));
        h.rt.advance(11 * 60_000);
        let _ = block_on(search_stream(h.svc.clone(), "third".into()).collect::<Vec<_>>());
        assert_eq!(h.http.call_count("jamendo.com"), 2);

        // Caching normalizes punctuation and provider timeouts are reported.
        let h2 = setup();
        let _ = block_on(search_provider(&h2.svc, ProviderId::Audius, "Song"));
        let _ = block_on(search_provider(&h2.svc, ProviderId::Audius, "song!"));
        assert_eq!(h2.http.call_count("audius.co"), 1);

        let h3 = setup();
        *h3.http.hang_on.lock().unwrap() = Some("audius.co".into());
        h3.rt.instant_sleep.store(true, Ordering::SeqCst);
        assert_eq!(block_on(search_provider(&h3.svc, ProviderId::Audius, "song")).unwrap_err(), ProviderError::Timeout);
    }

    #[test]
    fn satisfied_search_picks_boost_after_two_voters_and_dedupe_daily() {
        let h = setup();
        let tr = track("1", ProviderId::Deezer, "Believer", "Imagine Dragons", 204);
        let req = |listened_ms, skipped| SearchPickRequest {
            query: "believer".into(),
            track: tr.clone(),
            listened_ms,
            duration_ms: Some(204_000),
            skipped,
        };
        // Short non-skipped pause (10s) is ignored.
        assert!(!block_on(record_pick(None, &h.svc, "id:u1", req(10_000, false))));
        // Satisfied listen (>= 25s) by u1 is recorded, duplicate same day is ignored.
        assert!(block_on(record_pick(None, &h.svc, "id:u1", req(35_000, false))));
        assert!(!block_on(record_pick(None, &h.svc, "id:u1", req(40_000, false))));
        // Only 1 voter so far -> no global boost yet.
        let picks1 = block_on(load_query_picks(None, &h.svc, "believer"));
        assert!(picks1.is_empty());
        // Second distinct voter u2 -> now triggers boost on next cache window.
        assert!(block_on(record_pick(None, &h.svc, "id:u2", req(30_000, false))));
        // Bypass 5m picks:q cache by advancing time.
        h.rt.advance(6 * 60_000);
        let picks2 = block_on(load_query_picks(None, &h.svc, "believer"));
        let sk = crate::availability::song_key_for_track(&tr).unwrap();
        assert!(picks2.get(&sk).copied().unwrap_or(0) >= 6);

        // The picked song goes out first; a skipped upload without a known
        // popularity gains none; demand lifts the hit and not its covers.
        let mut cover = track("2", ProviderId::Deezer, "Believer", "Cover Band", 204);
        cover.popularity = Some(40);
        let upload = track("3", ProviderId::Audius, "Believer", "Someone", 204);
        let mut hit = tr.clone();
        hit.popularity = Some(80);
        let found = vec![cover, upload.clone(), hit];
        let mut sent = found.clone();
        let skipped = crate::availability::song_key_for_track(&upload).unwrap();
        let picks = HashMap::from([(sk, 10), (skipped, -10)]);
        apply_feedback(&mut sent, &found, "believer", &Some((30, picks)));
        assert_eq!(sent.iter().map(|t| (t.id.as_str(), t.popularity)).collect::<Vec<_>>(), [("1", Some(100)), ("2", Some(40)), ("3", None)]);
    }
}
