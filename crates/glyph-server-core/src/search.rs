//! Unified search: all providers in parallel (4 s timeout each), results
//! streamed as NDJSON `SearchEvent`s as soon as they arrive.

use crate::cache::{self, MINUTE};
use crate::merge::{plain_words, Merger};
use crate::providers::{self, Candidate, ProviderError};
use crate::traits::{boxed_fut, boxed_stream, with_timeout, BoxStream, Services};
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use glyph_protocol::{ProviderId, SearchEvent};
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
    let cur = cache::get_json::<u32>(&*svc.cache, &cur_key).await.unwrap_or(0).saturating_add(1);
    cache::put_json(&*svc.cache, &cur_key, &cur, DEMAND_TTL_S).await;
    let prev = cache::get_json::<u32>(&*svc.cache, &prev_key).await.unwrap_or(0);
    cur.saturating_add(prev / 2)
}

/// Boosts popularity of tracks that match a query currently experiencing high
/// search demand in the rolling time window.
fn apply_demand_boost(tracks: &mut [glyph_protocol::Track], q_norm: &str, demand: u32) {
    if demand < 3 || q_norm.is_empty() {
        return;
    }
    // Logarithmic boost: 3 searches -> +6, 10 -> +12, 30 -> +18, 100+ -> +25.
    let boost = (((demand as f32).ln() * 5.5).round() as u32).clamp(4, 25);
    for t in tracks.iter_mut() {
        let title = plain_words(&t.title);
        if title == q_norm || title.starts_with(q_norm) || q_norm.contains(&title) && title.len() >= 4 {
            let base = t.popularity.unwrap_or(50);
            t.popularity = Some(base.saturating_add(boost).min(100));
        }
    }
}

/// [`search_stream`] for result page `page`; later pages ask only the
/// providers that can page.
pub fn search_stream_page(svc: Arc<Services>, q: String, page: usize) -> BoxStream<SearchEvent> {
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
    let state = (futs, Merger::default(), false, false, None::<u32>);
    let s = futures::stream::unfold(state, move |(mut futs, mut merger, rated, done, mut demand)| {
        let svc = svc.clone();
        let q = q.clone();
        let q_norm = q_norm.clone();
        async move {
            if done {
                return None;
            }
            if page == 0 && demand.is_none() {
                demand = Some(bump_query_demand(&svc, &q).await);
            }
            let d = demand.unwrap_or(0);
            loop {
                match futs.next().await {
                    // Before the end: fast rating pass (cached ratings for all,
                    // bounded 1 s lookup only for unrated tracks).
                    None if !rated => {
                        let tracks = crate::rating::rate_unknown_for_search(&svc, &merger.seen).await;
                        if tracks.is_empty() {
                            return Some((SearchEvent::Done, (futs, merger, true, true, demand)));
                        }
                        return Some((SearchEvent::Results { provider: ProviderId::Deezer, tracks }, (futs, merger, true, false, demand)));
                    }
                    None => return Some((SearchEvent::Done, (futs, merger, true, true, demand))),
                    Some((provider, Ok(cands))) => {
                        let mut tracks = merger.absorb(cands.into_iter().map(|c| c.track).collect());
                        if tracks.is_empty() {
                            continue;
                        }
                        if page == 0 && d >= 3 {
                            apply_demand_boost(&mut tracks, &q_norm, d);
                        }
                        return Some((SearchEvent::Results { provider, tracks }, (futs, merger, rated, false, demand)));
                    }
                    Some((provider, Err(e))) => {
                        return Some((
                            SearchEvent::ProviderError { provider, message: e.to_string() },
                            (futs, merger, rated, false, demand),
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
    fn ndjson_line_format() {
        let b = encode_event(&SearchEvent::Done);
        assert_eq!(b, b"{\"event\":\"done\"}\n");
        let line = encode_event(&SearchEvent::ProviderError { provider: ProviderId::YouTube, message: "x".into() });
        assert_eq!(line.iter().filter(|c| **c == b'\n').count(), 1);
        let back: SearchEvent = serde_json::from_slice(&line).unwrap();
        assert!(matches!(back, SearchEvent::ProviderError { provider: ProviderId::YouTube, .. }));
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
    fn failing_provider_is_skipped_for_ten_minutes() {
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
    }

    #[test]
    fn provider_timeout_is_reported() {
        let h = setup();
        *h.http.hang_on.lock().unwrap() = Some("audius.co".into());
        h.rt.instant_sleep.store(true, Ordering::SeqCst);
        let r = block_on(search_provider(&h.svc, ProviderId::Audius, "song"));
        assert_eq!(r.unwrap_err(), ProviderError::Timeout);
    }

    #[test]
    fn results_are_cached() {
        let h = setup();
        let _ = block_on(search_provider(&h.svc, ProviderId::Audius, "Song"));
        let _ = block_on(search_provider(&h.svc, ProviderId::Audius, "song!"));
        assert_eq!(h.http.call_count("audius.co"), 1);
    }

    #[test]
    fn ampersand_normalizes_to_and_and_demand_boosts_popularity() {
        assert_eq!(query_key("Black & Yellow"), query_key("Black and Yellow"));
        let mut t = track("1", ProviderId::Deezer, "Believer", "Imagine Dragons", 204);
        t.popularity = Some(60);
        let mut tracks = vec![t];
        apply_demand_boost(&mut tracks, "believer", 25);
        assert!(tracks[0].popularity.unwrap() > 60);
    }
}
