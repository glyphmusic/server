//! Resolver: find the best legal full-playback source for a track.
//!
//! Order: ISRC first, then "Artist - Title" text search at each full source in
//! priority order (default Audius -> Jamendo -> SoundCloud -> YouTube). Hits are
//! scored by title, artist, duration (+-3 s) and hints such as "Official Audio"
//! or YouTube "Topic" channels. Without a full source a Deezer 30 s preview is
//! returned. Mappings are cached (30 days; misses for 1 hour).
//!
//! Every request is a claim (see [`crate::trust`]). The shared cache keeps
//! only matches the server's own provider search made, without the fields
//! the requesting client filled in. A match on an id the client named itself
//! is answered to that client and never cached for others.

use crate::cache::{self, DAY, HOUR};
use crate::merge::{self, artists_match, durations_match, merge_into, normalize_title, plain_words, word_similarity};
use crate::providers::{self, deezer, Candidate};
use crate::search::{is_skipped, search_provider, search_provider_retry};
use crate::traits::{with_timeout, Services};
use crate::trust::{self, Claimed, Verified};
use glyph_protocol::{PlaybackSource, ProviderId, ResolveRequest, ResolveResponse, Track};

pub const DEFAULT_PRIORITY: [ProviderId; 4] =
    [ProviderId::Audius, ProviderId::Jamendo, ProviderId::SoundCloud, ProviderId::YouTube];

/// Minimum score for a text-search hit to count as the same song.
pub const ACCEPT_SCORE: f32 = 0.7;
/// Number of repeated attempts the server makes for a song in a running queue
/// when resolution fails before concluding the song cannot be obtained.
pub const QUEUE_CHECK_ATTEMPTS: usize = 5;

/// True when at least one provider that could satisfy a normal resolve is
/// configured and not currently circuit-broken. Prevents transient global
/// provider outages from marking tracks unavailable.
pub async fn has_healthy_provider(svc: &Services, priority: &[ProviderId]) -> bool {
    let prio = effective_priority(priority);
    for p in prio {
        if svc.config.provider_enabled(p) && !is_skipped(svc, p).await {
            return true;
        }
    }
    svc.config.provider_enabled(ProviderId::Deezer) && !is_skipped(svc, ProviderId::Deezer).await
}

/// 0.0..=1.0 similarity between the wanted track and a candidate.
pub fn score(want: &Track, cand: &Candidate) -> f32 {
    let c = &cand.track;
    if let (Some(a), Some(b)) = (&want.isrc, &c.isrc) {
        if !a.is_empty() && a.eq_ignore_ascii_case(b) {
            return 1.0;
        }
    }
    let title = {
        let (a, b) = (normalize_title(&want.title), normalize_title(&c.title));
        if a == b && !a.is_empty() {
            1.0
        } else {
            word_similarity(&a, &b)
        }
    };
    let artist = if artists_match(&want.artist, &c.artist) {
        1.0
    } else {
        word_similarity(&plain_words(&want.artist), &plain_words(&c.artist))
    };
    let duration = match (want.duration_ms, c.duration_ms) {
        (Some(a), Some(b)) => {
            if durations_match(Some(a), Some(b)) {
                1.0
            } else if a.abs_diff(b) <= 10_000 {
                0.5
            } else {
                0.0
            }
        }
        _ => 0.5,
    };
    // A wrong-length hit (live/extended/cover) must not pass on text alone.
    let s = 0.45 * title + 0.30 * artist + 0.25 * duration + cand.bonus;
    if title < 0.5 || artist < 0.5 {
        return s.min(0.5);
    }
    if duration == 0.0 {
        return s.min(0.6);
    }
    s.clamp(0.0, 1.0)
}

fn best<'a>(want: &Track, cands: &'a [Candidate]) -> Option<(&'a Candidate, f32)> {
    cands
        .iter()
        .map(|c| (c, score(want, c)))
        .filter(|(_, s)| *s >= ACCEPT_SCORE)
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
}

fn effective_priority(req: &[ProviderId]) -> Vec<ProviderId> {
    let mut out: Vec<ProviderId> = Vec::new();
    for p in req.iter().copied().filter(|p| providers::is_full_source(*p)) {
        if !out.contains(&p) {
            out.push(p);
        }
    }
    if out.is_empty() {
        DEFAULT_PRIORITY.to_vec()
    } else {
        out
    }
}

fn cache_key(want: &Track, prio: &[ProviderId]) -> String {
    let ident = match want.isrc.as_deref().filter(|s| !s.is_empty()) {
        Some(i) => format!("isrc:{}", i.to_ascii_lowercase()),
        None => format!(
            "t:{}|{}|{}",
            plain_words(&merge::normalize_artist(&want.artist)),
            normalize_title(&want.title),
            want.duration_ms.map(|d| d / 3000).unwrap_or(0)
        ),
    };
    let p: Vec<&str> = prio.iter().map(|p| p.badge()).collect();
    // v4: v3 entries could hold matches on client-named ids.
    format!("resolve:v4:{ident}:{}", p.join(""))
}

async fn try_provider(svc: &Services, p: ProviderId, want: &Track, extended: bool, retry_empty: bool) -> Option<(Track, PlaybackSource, f32)> {
    if !svc.config.provider_enabled(p) || is_skipped(svc, p).await {
        return None;
    }
    // Already known at this provider (the track came from it, or carries its
    // id). Unchecked: `shared_view` keeps such a match out of the cache.
    let known = want.claimed_id(p).map(str::to_string);
    if let Some(id) = known {
        if let Ok(pb) = providers::playback_for(svc, p, &id).await {
            let mut m = want.clone();
            if want.source != p {
                m.external_ids.remove(&p);
                m.external_ids.insert(want.source, want.id.clone());
                m.source = p;
                m.id = id;
            }
            return Some((m, pb, 1.0));
        }
    }
    // Ask the companion for the song audio rather than choreography, live
    // performances and music videos with a different duration.
    let base = format!("{} {}", want.artist, want.title);
    let mut queries = Vec::new();
    if p == ProviderId::YouTube {
        if let Some(isrc) = want.isrc.as_ref().filter(|s| !s.trim().is_empty()) { queries.push(isrc.clone()); }
        queries.push(format!("{base} audio"));
    }
    queries.push(base.clone());
    if extended && p == ProviderId::YouTube {
        queries.push(format!("{base} official audio"));
        queries.push(format!("{} {}", crate::merge::normalize_artist(&want.artist), normalize_title(&want.title)));
        queries.push(format!("{} - {}", want.artist, want.title));
    }
    let mut seen = std::collections::HashSet::new();
    queries.retain(|q| seen.insert(q.clone()));
    for query in queries {
        let cands = match if retry_empty {
            search_provider_retry(svc, p, query.trim()).await
        } else {
            search_provider(svc, p, query.trim()).await
        } {
            Ok(cands) => cands,
            Err(_) => continue,
        };
        let Some((cand, s)) = best(want, &cands) else { continue; };
        let pb = match &cand.playback {
            Some(pb) => pb.clone(),
            None => providers::playback_for(svc, p, &cand.track.id).await.ok()?,
        };
        let mut m = cand.track.clone();
        merge_into(&mut m, want);
        return Some((m, pb, s));
    }
    None
}

async fn try_preview(svc: &Services, want: &Track, retry_empty: bool) -> Option<(Track, PlaybackSource, f32)> {
    if !svc.config.provider_enabled(ProviderId::Deezer) || is_skipped(svc, ProviderId::Deezer).await {
        return None;
    }
    if let Some(id) = want.claimed_id(ProviderId::Deezer) {
        if let Ok(c) = deezer::by_id(svc, id).await {
            if let Some(pb) = c.playback {
                let mut m = c.track;
                merge_into(&mut m, want);
                return Some((m, pb, 1.0));
            }
        }
    }
    if let Some(isrc) = want.isrc.as_deref() {
        if let Ok(Some(c)) = deezer::by_isrc(svc, isrc).await {
            if let Some(pb) = c.playback.clone() {
                let mut m = c.track;
                merge_into(&mut m, want);
                return Some((m, pb, 1.0));
            }
        }
    }
    let q = format!("{} {}", want.artist, want.title);
    let cands = if retry_empty {
        search_provider_retry(svc, ProviderId::Deezer, q.trim()).await.ok()?
    } else {
        search_provider(svc, ProviderId::Deezer, q.trim()).await.ok()?
    };
    let with_preview: Vec<Candidate> = cands.into_iter().filter(|c| c.playback.is_some()).collect();
    let (cand, s) = best(want, &with_preview)?;
    let mut m = cand.track.clone();
    merge_into(&mut m, want);
    let fresh = deezer::by_id(svc, &cand.track.id).await.ok()?;
    Some((m, fresh.playback?, s))
}

/// Cache lifetime of an answer: full sources 30 days, previews (signed URLs)
/// 5 minutes, misses 1 hour.
fn ttl(resp: &ResolveResponse) -> u64 {
    match &resp.source {
        Some(PlaybackSource::Preview { .. }) => 5 * cache::MINUTE,
        Some(_) => 30 * DAY,
        None => HOUR,
    }
}

/// The requesting client's own fields on top of a shared answer.
fn personalize(resp: &mut ResolveResponse, want: &Track) {
    if let Some(m) = resp.matched.as_mut() {
        merge_into(m, want);
    }
}

/// What every client may get from `resp`: nothing when the match is an id
/// the client named itself, otherwise the answer without the values the
/// client's claim filled in.
fn shared_view(resp: &ResolveResponse, want: &Track) -> Option<Verified<ResolveResponse>> {
    let mut shared = resp.clone();
    shared.youtube_hint = None;
    if let Some(m) = shared.matched.as_mut() {
        if want.names_id(m.source, &m.id) {
            return None;
        }
        m.external_ids.retain(|p, id| !want.names_id(*p, id));
        for (field, claimed) in [(&mut m.cover_url, &want.cover_url), (&mut m.permalink, &want.permalink), (&mut m.album, &want.album)] {
            if field.is_some() && field == claimed {
                *field = None;
            }
        }
    }
    // Checked: the match came from the server's own provider search, and
    // the values only the client vouched for are gone.
    Some(Verified::checked(shared))
}

/// Use separate provider lists (and cache keys) so a promoted or cached
/// YouTube match cannot displace an enabled full source.
pub async fn resolve_guest(svc: &Services, mut req: ResolveRequest, direct: bool) -> ResolveResponse {
    let mut priority = effective_priority(&req.priority);
    if req.priority.is_empty() { priority.push(ProviderId::Archive); }
    let youtube = req.youtube_only || priority.contains(&ProviderId::YouTube);
    priority.retain(|p| *p != ProviderId::YouTube);
    let queue_check = req.queue_check;
    let full = (!priority.is_empty()).then(|| {
        let mut full = req.clone();
        full.youtube_only = false;
        full.priority = priority;
        // Don't exhaust the queue retry budget before trying the iframe.
        if youtube { full.queue_check = false; }
        full
    });
    req.youtube_only = true;
    req.priority = vec![ProviderId::YouTube];
    let is_full = |r: &ResolveResponse| r.source.as_ref().is_some_and(|s|
        s.provider() != ProviderId::YouTube && !matches!(s, PlaybackSource::Preview { .. }));
    let mut response = match full {
        None => resolve_inner(svc, req.into(), false, false).await,
        Some(full) if !youtube => resolve_inner(svc, full.into(), false, false).await,
        // Nobody waits for a queue check: one lookup after the other.
        Some(full) if queue_check => {
            let found = resolve_inner(svc, full.into(), false, true).await;
            if is_full(&found) { found } else { resolve_inner(svc, req.into(), false, false).await }
        }
        Some(full) => {
            let again = full.clone();
            let other = std::pin::pin!(resolve_inner(svc, full.into(), false, true));
            let video = std::pin::pin!(resolve_inner(svc, req.into(), false, false));
            match futures::future::select(other, video).await {
                futures::future::Either::Left((found, video)) => if is_full(&found) { found } else { video.await },
                futures::future::Either::Right((video, other)) if video.source.is_none() => {
                    let found = other.await;
                    if is_full(&found) { found } else { video }
                }
                // The video is ready: the other sources get a moment more.
                futures::future::Either::Right((video, other)) => match with_timeout(&*svc.rt, GUEST_GRACE_MS, other).await {
                    Some(found) if is_full(&found) => found,
                    Some(_) => video,
                    None => {
                        // Finished after the answer went out, so the next play
                        // finds the full source, or that there is none, stored.
                        let owned = svc.clone();
                        svc.rt.defer(Box::pin(async move { resolve_inner(&owned, again.into(), false, true).await; })).await;
                        video
                    }
                },
            }
        }
    };
    let proxy = is_full(&response) || !youtube;
    guest_source(&mut response, proxy && svc.config.proxy_audio && !direct);
    response
}

/// How long the other sources may take once a guest's YouTube video is found.
const GUEST_GRACE_MS: u64 = 700;

fn guest_source(response: &mut ResolveResponse, proxy: bool) {
    if response.source.as_ref().is_some_and(|s| s.provider() == ProviderId::YouTube) {
        let id = match &response.source {
            Some(PlaybackSource::Embed { embed_id, .. }) => Some(embed_id),
            _ => response.matched.as_ref().and_then(|track| {
                if track.source == ProviderId::YouTube { Some(&track.id) }
                else { track.external_ids.get(&ProviderId::YouTube) }
            }),
        };
        response.source = id.filter(|id| crate::media::valid_video_id(id)).map(|id| PlaybackSource::Embed {
            provider: ProviderId::YouTube, embed_id: id.clone(),
        });
    } else if proxy {
        crate::media::proxy_playback(response);
    }
}

pub async fn resolve(svc: &Services, req: impl Into<Claimed<ResolveRequest>>) -> ResolveResponse {
    resolve_inner(svc, req.into(), true, false).await
}

/// `accept_miss`: a stored miss or preview is an answer too (guests, who have
/// YouTube beside it) instead of a reason to search again.
async fn resolve_inner(svc: &Services, claim: Claimed<ResolveRequest>, prefetch_audio: bool, accept_miss: bool) -> ResolveResponse {
    let req = claim.get();
    let want = &req.track;
    let prio = if req.youtube_only { vec![ProviderId::YouTube] } else { effective_priority(&req.priority) };

    let key = if req.youtube_only { format!("{}:youtube-only", cache_key(want, &prio)) } else { cache_key(want, &prio) };
    // Run promoted-replacement lookup and resolve cache lookup in parallel.
    let (promoted, cached_hit) = futures::join!(
        crate::match_feedback::lookup_promoted(svc, want),
        cache::get_json::<ResolveResponse>(&*svc.cache, &key),
    );
    // A consensus-promoted replacement from wrong-song feedback supersedes
    // any stale cached auto-match (when its provider is enabled and allowed).
    if let Some(promoted) = promoted {
        if (!req.youtube_only || promoted.source == ProviderId::YouTube)
            && prio.contains(&promoted.source)
            && svc.config.provider_enabled(promoted.source)
        {
            if let Ok(pb) = providers::playback_for(svc, promoted.source, &promoted.id).await {
                let mut m = promoted;
                merge_into(&mut m, want);
                return ResolveResponse {
                    matched: Some(m),
                    source: Some(pb),
                    confidence: 1.0,
                    youtube_hint: None,
                    unavailable: false,
                };
            }
        }
    }

    // Only full sources are final mappings. A preview or an old miss must
    // retry the higher-priority providers, including on the companion.
    if let Some(mut hit) = cached_hit {
        if accept_miss || hit.source.as_ref().is_some_and(|source| !matches!(source, PlaybackSource::Preview { .. })) {
            hit.unavailable = false;
            personalize(&mut hit, want);
            return hit;
        }
    }

    // Fast path: YouTube comes first and the video ID is already known, so
    // nothing has to be searched and the companion is not needed.
    if prio.first() == Some(&ProviderId::YouTube) && svc.config.provider_enabled(ProviderId::YouTube) {
        if let Some(id) = want.claimed_id(ProviderId::YouTube).filter(|id| crate::media::valid_video_id(id)) {
            if let Ok(pb) = providers::playback_for(svc, ProviderId::YouTube, id).await {
                let mut m = want.clone();
                m.source = ProviderId::YouTube;
                m.id = id.to_string();
                let resp = ResolveResponse {
                    matched: Some(m),
                    source: Some(pb),
                    confidence: 1.0,
                    youtube_hint: None,
                    unavailable: false,
                };
                return resp;
            }
        }
    }

    // One deadline includes companion, provider lookups and preview fallback.
    // A companion timeout must not start another full resolver budget.
    let budget = if req.youtube_only || req.queue_check { 50_000 } else { 23_000 };
    let attempts = if req.queue_check { QUEUE_CHECK_ATTEMPTS } else { 1 };
    let work = async {
        if let Some(mut remote) = svc.cmds.resolve(req, prefetch_audio).await {
            if req.youtube_only && !matches!(remote.source.as_ref(), Some(PlaybackSource::Stream { provider: ProviderId::YouTube, .. } | PlaybackSource::Embed { provider: ProviderId::YouTube, .. })) {
                remote = ResolveResponse { matched: None, source: None, confidence: 0.0, youtube_hint: None, unavailable: false };
            }
            return remote;
        }
        // Poll providers together, but consume in priority order. Lower-priority
        // answers cannot displace a matching preferred provider. Each preferred
        // provider has a bounded wait; known IDs still bypass text search.
        // For songs in an active queue (`queue_check`), retry up to 5 times on
        // failure before concluding the song cannot be obtained.
        use futures::{stream::FuturesOrdered, StreamExt};
        for attempt in 0..attempts {
            if attempt > 0 {
                svc.rt.sleep(400 * attempt as u64).await;
            }
            let retry_empty = attempt > 0;
            let extended = req.youtube_only || attempt > 0;
            let mut pending = FuturesOrdered::new();
            for p in &prio {
                // Leave room for preview fallback inside the shared deadline.
                let timeout = if *p == ProviderId::YouTube {
                    if req.youtube_only {
                        45_000
                    } else if req.queue_check {
                        9_000
                    } else {
                        18_000
                    }
                } else {
                    svc.config.provider_timeout_ms.min(4_000)
                };
                pending.push_back(with_timeout(&*svc.rt, timeout, try_provider(svc, *p, want, extended, retry_empty)));
            }
            let mut found = None;
            while let Some(answer) = pending.next().await {
                if let Some(answer) = answer.flatten() {
                    found = Some(answer);
                    break;
                }
            }
            drop(pending);
            if found.is_none() && !req.youtube_only {
                found = with_timeout(&*svc.rt, svc.config.provider_timeout_ms.min(3_000), try_preview(svc, want, retry_empty)).await.flatten();
            }
            if let Some((matched, source, confidence)) = found {
                return ResolveResponse {
                    matched: Some(matched),
                    source: Some(source),
                    confidence,
                    youtube_hint: None,
                    unavailable: false,
                };
            }
        }
        ResolveResponse { matched: None, source: None, confidence: 0.0, youtube_hint: None, unavailable: false }
    };
    let resp = with_timeout(&*svc.rt, budget, work).await.unwrap_or(ResolveResponse {
        matched: None, source: None, confidence: 0.0, youtube_hint: None, unavailable: false,
    });
    if let Some(shared) = shared_view(&resp, want) {
        let cache = svc.cache.clone();
        svc.rt.defer(Box::pin(async move {
            trust::put_shared(&*cache, &key, &shared, ttl(shared.get())).await;
        })).await;
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;
    use futures::executor::block_on;
    use ProviderId::*;

    fn want() -> Track {
        let mut t = track("sp1", Spotify, "Get Lucky", "Daft Punk", 369);
        t.isrc = Some("GBDUW1300001".into());
        t
    }

    fn cand(id: &str, title: &str, artist: &str, secs: u64) -> Candidate {
        Candidate { track: track(id, YouTube, title, artist, secs), bonus: 0.0, playback: None }
    }

    /// Companion that answers every resolve with one fixed match.
    struct Companion(std::sync::Mutex<usize>);
    #[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
    #[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
    impl crate::traits::CommandRunner for Companion {
        async fn run(&self, _: &str, _: &[String], _: u64) -> Result<Vec<u8>, crate::traits::CommandError> {
            Err(crate::traits::CommandError::Unavailable)
        }
        async fn resolve(&self, req: &ResolveRequest, _: bool) -> Option<ResolveResponse> {
            *self.0.lock().unwrap() += 1;
            let m = track("yt1", YouTube, &req.track.title, &req.track.artist, 369);
            Some(ResolveResponse { matched: Some(m), source: Some(providers::youtube::playback("yt1")), confidence: 0.9, youtube_hint: None, unavailable: false })
        }
    }

    fn req_default(track: Track, priority: Vec<ProviderId>, youtube_only: bool) -> ResolveRequest {
        ResolveRequest { track, priority, youtube_only, queue_check: false }
    }

    #[test]
    fn companion_resolves_misses_and_upgrades_previews() {
        {
            let h = harness(all_secrets());
            let companion = std::sync::Arc::new(Companion(Default::default()));
            let svc = Services { http: h.svc.http.clone(), cache: h.svc.cache.clone(), limiter: h.svc.limiter.clone(), rt: h.svc.rt.clone(), cmds: companion.clone(), config: h.svc.config.clone() };
            let req = || req_default(want(), vec![], false);
            let first = block_on(resolve(&svc, req()));
            assert_eq!(first.matched.unwrap().id, "yt1");
            assert_eq!(h.http.call_count("http"), 0);
            block_on(resolve(&svc, req()));
            assert_eq!(*companion.0.lock().unwrap(), 1);
        }
        {
            let h = harness(all_secrets());
            let companion = std::sync::Arc::new(Companion(Default::default()));
            let svc = Services { http: h.svc.http.clone(), cache: h.svc.cache.clone(), limiter: h.svc.limiter.clone(), rt: h.svc.rt.clone(), cmds: companion.clone(), config: h.svc.config.clone() };
            let preview = ResolveResponse { matched: Some(want()), source: Some(PlaybackSource::Preview {
                provider: Deezer, url: "https://cdn/expired.mp3".into(),
            }), confidence: 1.0, youtube_hint: None, unavailable: false };
            block_on(cache::put_json(&*svc.cache, &cache_key(&want(), &[YouTube]), &preview, 30 * DAY));
            let result = block_on(resolve(&svc, req_default(want(), vec![YouTube], false)));
            assert!(matches!(result.source, Some(PlaybackSource::Embed { provider: YouTube, .. })));
            assert_eq!(*companion.0.lock().unwrap(), 1);
        }
    }

    #[test]
    fn youtube_only_scopes_sources_and_tries_variants() {
        let h = setup();
        h.http.on("audius.co", 200, r#"{"data":[{"id":"a","title":"Get Lucky","duration":369,"user":{"name":"Daft Punk"}}]}"#);
        h.http.on("api.deezer.com", 200, r#"{"id":1,"title":"Get Lucky","preview":"https://cdn/preview.mp3"}"#);
        let result = block_on(resolve(&h.svc, req_default(want(), vec![Audius], true)));
        assert!(result.source.is_none());
        assert_eq!(h.http.call_count("http"), h.http.call_count("www.youtube.com/youtubei"));

        let h2 = setup();
        h2.cmds.on("official audio", r#"{"id":"abcdefghijk","title":"Get Lucky","channel":"Daft Punk - Topic","duration":369}"#);
        let result = block_on(resolve(&h2.svc, req_default(want(), vec![Audius], true)));
        assert!(matches!(result.source, Some(PlaybackSource::Embed { provider: YouTube, .. })));
        assert_eq!(h2.cmds.call_count("official audio"), 1);
        assert_eq!(h2.http.call_count("http"), h2.http.call_count("www.youtube.com/youtubei"));
    }

    #[test]
    fn scoring_and_priority_normalisation() {
        let w = want();
        let good = score(&w, &cand("a", "Get Lucky", "Daft Punk", 370));
        let live = score(&w, &cand("b", "Get Lucky", "Daft Punk", 480));
        let other = score(&w, &cand("c", "Get Down", "Someone", 369));
        assert!(good > 0.95, "{good}");
        assert!(live < ACCEPT_SCORE, "{live}");
        assert!(other < ACCEPT_SCORE, "{other}");
        let mut c = cand("d", "Totally different", "X", 1);
        c.track.isrc = Some("gbduw1300001".into());
        assert_eq!(score(&w, &c), 1.0);
        let mut off = cand("e", "Get Lucky", "Daft Punk", 369);
        off.bonus = 0.15;
        assert!(score(&w, &off) <= 1.0);

        assert_eq!(effective_priority(&[]), DEFAULT_PRIORITY.to_vec());
        assert_eq!(effective_priority(&[Spotify, Deezer]), DEFAULT_PRIORITY.to_vec());
        assert_eq!(effective_priority(&[YouTube, Audius, YouTube]), vec![YouTube, Audius]);
    }

    #[test]
    fn providers_overlap_while_a_slower_preferred_match_still_wins() {
        use crate::traits::{HttpClient, HttpRequest, HttpResponse, HttpError};
        struct Gated {
            inner: std::sync::Arc<MockHttp>,
            gate: std::sync::Mutex<Option<futures::channel::oneshot::Receiver<()>>>,
        }
        #[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
        #[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
        impl HttpClient for Gated {
            async fn send(&self, req: HttpRequest) -> Result<HttpResponse, HttpError> {
                let gate = if req.url.contains("audius.co") { self.gate.lock().unwrap().take() } else { None };
                if let Some(gate) = gate { let _ = gate.await; }
                self.inner.send(req).await
            }
        }
        let h = setup();
        h.http.on("audius.co",200,r#"{"data":[{"id":"preferred","title":"Get Lucky","duration":369,"user":{"name":"Daft Punk"}}]}"#);
        h.http.on("jamendo.com",200,r#"{"results":[{"id":"fallback","name":"Get Lucky","duration":369,"artist_name":"Daft Punk","audio":"https://cdn.jamendo.com/audio"}]}"#);
        let (tx,rx) = futures::channel::oneshot::channel();
        let mut svc = Services { http:h.svc.http.clone(),cache:h.svc.cache.clone(),limiter:h.svc.limiter.clone(),rt:h.svc.rt.clone(),cmds:h.svc.cmds.clone(),config:h.svc.config.clone() };
        svc.http = std::sync::Arc::new(Gated { inner:h.http.clone(), gate:std::sync::Mutex::new(Some(rx)) });
        block_on(async {
            let request = resolve(&svc, req_default(want(), vec![Audius, Jamendo], false));
            futures::pin_mut!(request);
            assert!(futures::poll!(&mut request).is_pending());
            assert_eq!(h.http.call_count("jamendo.com"),1,"fallback should run while preferred lookup is waiting");
            tx.send(()).unwrap();
            assert_eq!(request.await.matched.unwrap().id,"preferred");
        });
    }

    #[test]
    fn total_deadline_includes_a_stalled_companion() {
        struct Deadline;
        #[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
        #[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
        impl crate::Runtime for Deadline {
            fn now_ms(&self) -> u64 { 0 }
            async fn sleep(&self, ms: u64) {
                if ms != 23_000 { futures::future::pending::<()>().await; }
            }
        }
        struct Stalled;
        #[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
        #[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
        impl crate::CommandRunner for Stalled {
            async fn run(&self, _: &str, _: &[String], _: u64) -> Result<Vec<u8>, crate::CommandError> { unreachable!() }
            async fn resolve(&self, _: &ResolveRequest, _: bool) -> Option<ResolveResponse> { futures::future::pending().await }
        }
        let h = setup();
        let svc = Services { http:h.svc.http.clone(),cache:h.svc.cache.clone(),limiter:h.svc.limiter.clone(),
            rt:std::sync::Arc::new(Deadline),cmds:std::sync::Arc::new(Stalled),config:h.svc.config.clone() };
        let response = block_on(resolve(&svc, req_default(want(), vec![], false)));
        assert!(response.source.is_none());
        assert_eq!(h.http.call_count("http"),0,"deadline must not start another provider pass");
    }

    fn setup() -> Harness {
        let h = harness_with_ytdlp(all_secrets());
        h.http.on("api/token", 200, r#"{"access_token":"T","expires_in":3600}"#);
        h
    }

    #[test]
    fn audius_wins_and_respects_custom_priority() {
        let h = setup();
        h.http.on(
            "audius.co/v1/tracks/search",
            200,
            r#"{"data":[{"id":"au1","title":"Get Lucky","duration":369,"user":{"name":"Daft Punk"}}]}"#,
        );
        h.cmds.on("ytsearch", "{}");
        let r = block_on(resolve(&h.svc, req_default(want(), vec![], false)));
        let m = r.matched.unwrap();
        assert_eq!((m.source, m.id.as_str()), (Audius, "au1"));
        assert_eq!(m.external_ids.get(&Spotify).unwrap(), "sp1");
        assert_eq!(m.isrc.as_deref(), Some("GBDUW1300001"));
        assert!(matches!(r.source, Some(PlaybackSource::Stream { provider: Audius, .. })));
        assert!(r.confidence > 0.9);
        assert_eq!(h.cmds.call_count("ytsearch"), 0);

        let h2 = setup();
        h2.http.on("audius.co/v1/tracks/search", 200, r#"{"data":[{"id":"au1","title":"Get Lucky","duration":369,"user":{"name":"Daft Punk"}}]}"#);
        h2.cmds.on("ytsearch", r#"{"id":"yt1","title":"Get Lucky","channel":"Daft Punk","duration":369.0}"#);
        let r2 = block_on(resolve(&h2.svc, req_default(want(), vec![YouTube, Audius], false)));
        assert_eq!(r2.matched.unwrap().source, YouTube);
    }

    #[test]
    fn falls_through_priority_to_youtube_and_caches() {
        let h = setup();
        h.http.on("audius.co/v1/tracks/search", 200, r#"{"data":[]}"#);
        h.http.on("jamendo.com", 200, r#"{"results":[]}"#);
        h.http.on("api.soundcloud.com/tracks", 200, "[]");
        h.http.on("oauth/token", 200, r#"{"access_token":"T","expires_in":3600}"#);
        h.cmds.on(
            "ytsearch",
            concat!(
                r#"{"id":"live","title":"Daft Punk - Get Lucky (Live at Home)","channel":"Daft Punk","duration":9.0}"#,
                "\n",
                r#"{"id":"topic","title":"Get Lucky","channel":"Daft Punk - Topic","duration":370.0}"#,
            ),
        );
        let r = block_on(resolve(&h.svc, req_default(want(), vec![], false)));
        match r.source {
            Some(PlaybackSource::Embed { provider: YouTube, ref embed_id }) => assert_eq!(embed_id, "topic"),
            ref o => panic!("{o:?}"),
        }
        let calls = h.cmds.call_count("ytsearch");
        let r2 = block_on(resolve(&h.svc, req_default(want(), vec![], false)));
        assert_eq!(r2, r);
        assert_eq!(h.cmds.call_count("ytsearch"), calls, "second resolve must hit the cache");
    }

    #[test]
    fn client_ids_are_isolated_and_sanitized() {
        {
            let h = setup();
            let mut w = want();
            w.external_ids.insert(Audius, "known".into());
            let r = block_on(resolve(&h.svc, req_default(w, vec![], false)));
            let m = r.matched.unwrap();
            assert_eq!((m.source, m.id.as_str(), r.confidence), (Audius, "known", 1.0));
            assert!(h.http.calls.lock().unwrap().is_empty());
        }
        {
            let h = setup();
            h.http.on("audius.co/v1/tracks/search", 200, r#"{"data":[{"id":"au1","title":"Get Lucky","duration":369,"user":{"name":"Daft Punk"}}]}"#);
            let mut evil = want();
            evil.external_ids.insert(Audius, "attacker".into());
            evil.cover_url = Some("https://i.ytimg.com/vi/attacker/hqdefault.jpg".into());
            evil.permalink = Some("https://audius.co/attacker/track".into());
            let own = block_on(resolve(&h.svc, req_default(evil, vec![], false)));
            assert_eq!(own.matched.unwrap().id, "attacker", "the claiming client still gets its own id");
            let r = block_on(resolve(&h.svc, req_default(want(), vec![], false)));
            let m = r.matched.unwrap();
            assert_eq!((m.source, m.id.as_str(), m.cover_url, m.permalink), (Audius, "au1", None, None));
            assert!(!m.external_ids.values().any(|id| id == "attacker"));
        }
        {
            let h = setup();
            h.http.on("audius.co/v1/tracks/search", 200, r#"{"data":[{"id":"au1","title":"Get Lucky","duration":369,"user":{"name":"Daft Punk"}}]}"#);
            let mut first = want();
            first.album = Some("Fake Album".into());
            first.cover_url = Some("https://i.ytimg.com/vi/first/hqdefault.jpg".into());
            first.external_ids.insert(YouTube, "firstclient".into());
            let m1 = block_on(resolve(&h.svc, req_default(first, vec![], false))).matched.unwrap();
            assert_eq!((m1.album.as_deref(), m1.external_ids.get(&YouTube).map(String::as_str)), (Some("Fake Album"), Some("firstclient")));
            let calls = h.http.call_count("audius.co");
            let m2 = block_on(resolve(&h.svc, req_default(want(), vec![], false))).matched.unwrap();
            assert_eq!(h.http.call_count("audius.co"), calls, "second resolve must hit the cache");
            assert_eq!((m2.id.as_str(), m2.album, m2.cover_url, m2.external_ids.get(&YouTube)), ("au1", None, None, None));
            assert_eq!(m2.external_ids.get(&Spotify).map(String::as_str), Some("sp1"));
        }
        {
            let h = setup();
            h.http.on("audius.co/v1/tracks/search", 200, r#"{"data":[{"id":"au1","title":"Get Lucky","duration":369,"user":{"name":"Daft Punk"}}]}"#);
            let mut w = want();
            w.external_ids.insert(Audius, "../users/1".into());
            assert_eq!(block_on(resolve(&h.svc, req_default(w, vec![], false))).matched.unwrap().id, "au1");
        }
    }

    #[test]
    fn cached_miss_or_preview_recovers_youtube() {
        let h = setup();
        let miss = ResolveResponse { matched: None, source: None, confidence: 0.0, youtube_hint: None, unavailable: false };
        block_on(cache::put_json(&*h.svc.cache, &cache_key(&want(), &[YouTube]), &miss, HOUR));
        h.cmds.on("ytsearch", r#"{"id":"yt1","title":"Get Lucky","channel":"Daft Punk - Topic","duration":369}"#);
        let r1 = block_on(resolve(&h.svc, req_default(want(), vec![YouTube], false)));
        assert!(matches!(r1.source, Some(PlaybackSource::Embed { provider: YouTube, .. })));

        let h2 = setup();
        let preview = ResolveResponse { matched: Some(want()),
            source: Some(PlaybackSource::Preview { provider: Deezer, url: "https://cdn/preview.mp3".into() }),
            confidence: 1.0, youtube_hint: None, unavailable: false };
        block_on(cache::put_json(&*h2.svc.cache, &cache_key(&want(), &[YouTube]), &preview, 30 * DAY));
        h2.cmds.on("ytsearch", r#"{"id":"yt1","title":"Get Lucky","channel":"Daft Punk - Topic","duration":369.0}"#);
        let r2 = block_on(resolve(&h2.svc, req_default(want(), vec![YouTube], false)));
        assert!(matches!(r2.source, Some(PlaybackSource::Embed { provider: YouTube, .. })));
        assert_eq!(h2.cmds.call_count("ytsearch10:GBDUW1300001"), 1);
    }

    #[test]
    fn youtube_retries_fallback_queries() {
        let h = setup();
        h.cmds.on("Get Lucky audio", "{}");
        h.cmds.on("ytsearch10:Daft Punk Get Lucky", r#"{"id":"yt1","title":"Get Lucky","channel":"Daft Punk - Topic","duration":369}"#);
        let mut track = want();
        track.isrc = None;
        assert!(matches!(block_on(resolve(&h.svc, req_default(track, vec![YouTube], false))).source, Some(PlaybackSource::Embed { provider: YouTube, .. })));

        let h2 = setup();
        *h2.cmds.failed.lock().unwrap() = Some("ytsearch10:GBDUW1300001".into());
        h2.cmds.on("ytsearch10:Daft Punk Get Lucky audio", r#"{"id":"yt1","title":"Get Lucky","channel":"Daft Punk - Topic","duration":369}"#);
        assert!(matches!(block_on(resolve(&h2.svc, req_default(want(), vec![YouTube], false))).source, Some(PlaybackSource::Embed { provider: YouTube, .. })));
        assert_eq!(h2.cmds.call_count("ytsearch10:Daft Punk Get Lucky audio"), 1);
    }

    #[test]
    fn preview_fallback_refreshes_and_returns_none() {
        {
            let h = setup();
            let mut track = want();
            track.source = Deezer;
            track.id = "1".into();
            let stale = ResolveResponse {
                matched: Some(track.clone()),
                source: Some(PlaybackSource::Preview { provider: Deezer, url: "https://cdn/expired.mp3".into() }),
                confidence: 1.0,
                youtube_hint: None,
                unavailable: false,
            };
            block_on(cache::put_json(&*h.svc.cache, &cache_key(&track, &DEFAULT_PRIORITY), &stale, 30 * DAY));
            h.http.on("api.deezer.com/track/1", 200, r#"{"id":1,"title":"Get Lucky","preview":"https://cdn/fresh.mp3"}"#);
            let first = block_on(resolve(&h.svc, req_default(track.clone(), vec![], false)));
            assert!(matches!(first.source, Some(PlaybackSource::Preview { url, .. }) if url == "https://cdn/fresh.mp3"));
            h.http.rules.lock().unwrap().iter_mut().find(|r| r.0 == "api.deezer.com/track/1").unwrap().2 =
                r#"{"id":1,"title":"Get Lucky","preview":"https://cdn/newer.mp3"}"#.into();
            let second = block_on(resolve(&h.svc, req_default(track, vec![], false)));
            assert!(matches!(second.source, Some(PlaybackSource::Preview { url, .. }) if url == "https://cdn/newer.mp3"));
            assert_eq!(h.http.calls.lock().unwrap().iter().filter(|url| url.contains("api.deezer.com/track/1")).count(), 2);
        }
        {
            let h = setup();
            h.http.on("audius.co", 200, r#"{"data":[]}"#);
            h.http.on("jamendo.com", 200, r#"{"results":[]}"#);
            h.http.on("api.soundcloud.com/tracks", 200, "[]");
            h.cmds.on("ytsearch", "{}");
            h.http.on("track/isrc:GBDUW1300001", 200, r#"{"id":1,"title":"Get Lucky","duration":369,"preview":"https://cdn/prev.mp3","artist":{"name":"Daft Punk"}}"#);
            let r = block_on(resolve(&h.svc, req_default(want(), vec![], false)));
            assert!(matches!(r.source, Some(PlaybackSource::Preview { provider: Deezer, .. })));

            let h2 = setup();
            h2.http.on("audius.co", 200, r#"{"data":[]}"#);
            let r2 = block_on(resolve(&h2.svc, req_default(want(), vec![], false)));
            assert!(r2.matched.is_none() && r2.source.is_none() && r2.confidence == 0.0);
        }
    }

    #[test]
    fn queue_check_retries_five_times_on_failure_and_recovers() {
        use crate::traits::{HttpClient, HttpError, HttpRequest, HttpResponse};
        struct FlakyAudius {
            attempts: std::sync::atomic::AtomicUsize,
            succeed_on: usize,
        }
        #[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
        #[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
        impl HttpClient for FlakyAudius {
            async fn send(&self, req: HttpRequest) -> Result<HttpResponse, HttpError> {
                if req.url.contains("audius.co/v1/tracks/search") {
                    let n = self.attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    let body = if n >= self.succeed_on {
                        r#"{"data":[{"id":"au1","title":"Get Lucky","duration":369,"user":{"name":"Daft Punk"}}]}"#
                    } else {
                        r#"{"data":[]}"#
                    };
                    return Ok(HttpResponse { status: 200, body: body.as_bytes().to_vec() });
                }
                Ok(HttpResponse { status: 200, body: b"{}".to_vec() })
            }
        }
        struct FastRt;
        #[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
        #[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
        impl crate::Runtime for FastRt {
            fn now_ms(&self) -> u64 { 0 }
            async fn sleep(&self, ms: u64) {
                // Let retry backoffs (at most 1.6 s) complete immediately while
                // keeping timeouts pending. The shortest one is Audius search
                // with 2.5 s.
                if ms >= 2_000 { futures::future::pending::<()>().await; }
            }
        }
        // Succeeds on attempt 4 of 5.
        let h = harness(Default::default());
        let flaky = std::sync::Arc::new(FlakyAudius { attempts: Default::default(), succeed_on: 4 });
        let svc = Services {
            http: flaky.clone(),
            cache: h.svc.cache.clone(),
            limiter: h.svc.limiter.clone(),
            rt: std::sync::Arc::new(FastRt),
            cmds: h.svc.cmds.clone(),
            config: h.svc.config.clone(),
        };
        let r = block_on(resolve(&svc, ResolveRequest {
            track: want(),
            priority: vec![Audius],
            youtube_only: false,
            queue_check: true,
        }));
        assert_eq!(r.matched.unwrap().id, "au1");
        assert_eq!(flaky.attempts.load(std::sync::atomic::Ordering::SeqCst), 4);

        // Exhausts all 5 attempts when every attempt returns empty.
        let h2 = harness(Default::default());
        let always_empty = std::sync::Arc::new(FlakyAudius { attempts: Default::default(), succeed_on: 99 });
        let svc2 = Services {
            http: always_empty.clone(),
            cache: h2.svc.cache.clone(),
            limiter: h2.svc.limiter.clone(),
            rt: std::sync::Arc::new(FastRt),
            cmds: h2.svc.cmds.clone(),
            config: h2.svc.config.clone(),
        };
        let r2 = block_on(resolve(&svc2, ResolveRequest {
            track: want(),
            priority: vec![Audius],
            youtube_only: false,
            queue_check: true,
        }));
        assert!(r2.source.is_none());
        assert_eq!(always_empty.attempts.load(std::sync::atomic::Ordering::SeqCst), QUEUE_CHECK_ATTEMPTS);
    }
}
