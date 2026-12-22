//! Retrieve, score and diversify tracks for Home, Radio and Discovery.

use super::catalog::{
    cached_or_builtin_tags, cached_tags, fetch_artist_top_tracks, fetch_chart_cached, fetch_similar_tracks_cached,
    lookup_artist_tags,
};
use super::intent::{analyze_session_intent, bucket_aligned_moods};
use super::misfits::{self, genre_place, place_key};
use super::mixes::build_server_daily_mixes;
use super::{
    base_song_key, canonical_artist_key, canonical_song_key, collab, daily_jitter, primary_artist_display,
    soft_tag_vector_affinity, MAX_AVOIDED_TAGS, MAX_NEGATIVE_SIGNALS, MAX_POSITIVE_SIGNALS,
};
use crate::error::ApiErr;
use crate::traits::Services;
use glyph_protocol::taste::{
    genre_similarity, mood_energy_valence, ArtistTags, ListeningMode, RecommendedTrack,
    TasteCollabRequest, TastePurpose, TasteRecommendRequest, TasteRecommendResponse,
};
use glyph_protocol::Track;
use std::collections::{HashMap, HashSet};

const DEFAULT_REC_HOME_LIMIT: usize = 20;
const DEFAULT_REC_RADIO_LIMIT: usize = 40;
const MAX_REC_LIMIT: usize = 60;

fn isrc_country(isrc: &str) -> Option<String> {
    let c: String = isrc.trim().chars().take(2).collect();
    (c.len() == 2 && c.chars().all(|c| c.is_ascii_alphabetic())).then(|| c.to_ascii_uppercase())
}

/// Detects canonical version/style tokens from a track title and optional album
/// using strict word boundaries.
pub(super) fn detect_versions(title: &str, album: Option<&str>) -> Vec<&'static str> {
    let norm = |s: &str| -> String {
        let mut out = String::with_capacity(s.len() + 2);
        out.push(' ');
        for c in s.to_lowercase().chars() {
            if c.is_alphanumeric() {
                out.push(c);
            } else {
                out.push(' ');
            }
        }
        out.push(' ');
        out
    };
    let t = norm(title);
    let a = album.map(norm).unwrap_or_default();
    let has = |hay: &str, phrase: &str| hay.contains(&format!(" {phrase} "));
    let mut out: Vec<&'static str> = Vec::new();
    let mut push = |style: &'static str| {
        if !out.contains(&style) {
            out.push(style);
        }
    };
    if has(&t, "karaoke") || has(&t, "backing track") { push("karaoke"); }
    if has(&t, "instrumental") { push("instrumental"); }
    if has(&t, "8d") || has(&t, "8d audio") { push("8d"); }
    if has(&t, "nightcore") { push("nightcore"); }
    if has(&t, "sped up") || has(&t, "speed up") || has(&t, "spedups") { push("sped_up"); }
    if has(&t, "slowed") || has(&t, "slowed reverb") || has(&t, "slowed down") { push("slowed"); }
    if has(&t, "cover") || has(&t, "tribute") || has(&t, "remake") { push("cover"); }
    if has(&t, "remix") || has(&t, "club mix") || has(&t, "extended mix") || has(&t, "vip mix") { push("remix"); }
    if has(&t, "acoustic") || has(&t, "unplugged") { push("acoustic"); }
    if has(&t, "live") || has(&t, "live at") || has(&t, "live from") || has(&a, "live at") || has(&a, "live from") || has(&a, "unplugged") {
        push("live");
    }
    if has(&t, "lofi") || has(&t, "lo fi") { push("lofi"); }
    if has(&t, "demo") || has(&t, "demo version") { push("demo"); }
    out
}

pub(super) const DEFAULT_ODD_VERSIONS: &[&str] = &[
    "karaoke",
    "instrumental",
    "8d",
    "nightcore",
    "sped_up",
    "slowed",
    "cover",
];

pub(super) fn version_affinity(t: &Track, version_scores: &std::collections::BTreeMap<String, f32>) -> f32 {
    let styles = detect_versions(&t.title, t.album.as_deref());
    if styles.is_empty() {
        return 0.0;
    }
    let sum: f32 = styles
        .iter()
        .map(|s| {
            version_scores.get(*s).copied().unwrap_or_else(|| {
                if DEFAULT_ODD_VERSIONS.contains(s) { -0.55 } else { 0.0 }
            })
        })
        .sum();
    (sum / styles.len() as f32).clamp(-1.0, 1.0)
}

struct CandidateTrack {
    track: Track,
    channel_score: f32,
    channels: u8,
    collab_boost: f32,
    because_of: Vec<String>,
    primary_reason: String,
}

fn track_metadata_quality(t: &Track) -> u8 {
    let mut q = 0u8;
    if t.cover_url.as_deref().is_some_and(|c| !c.trim().is_empty()) { q += 3; }
    if t.duration_ms.is_some_and(|d| d > 0) { q += 2; }
    if t.isrc.as_deref().is_some_and(|i| !i.trim().is_empty()) { q += 2; }
    if t.album.as_deref().is_some_and(|a| !a.trim().is_empty()) { q += 1; }
    q
}

fn upsert_candidate(
    pool: &mut HashMap<String, CandidateTrack>,
    track: Track,
    score_add: f32,
    collab_add: f32,
    reason: &str,
    because: Option<&str>,
) {
    let key = canonical_song_key(&track.title, &track.artist);
    if key == "|" {
        return;
    }
    if let Some(existing) = pool.get_mut(&key) {
        // Keep whichever copy has richer metadata (e.g. Deezer track with cover & ISRC beats bare Last.fm stub).
        if track_metadata_quality(&track) > track_metadata_quality(&existing.track) {
            existing.track = track;
        }
        existing.channel_score += score_add;
        existing.channels = existing.channels.saturating_add(1);
        existing.collab_boost = existing.collab_boost.max(collab_add);
        if let Some(b) = because {
            if !existing.because_of.iter().any(|x| x.eq_ignore_ascii_case(b)) && existing.because_of.len() < 3 {
                existing.because_of.push(b.to_string());
            }
        }
        if reason == "collab" || reason == "session_vibe" {
            existing.primary_reason = reason.to_string();
        }
    } else {
        pool.insert(
            key,
            CandidateTrack {
                track,
                channel_score: score_add,
                channels: 1,
                collab_boost: collab_add,
                because_of: because.map(|b| vec![b.to_string()]).unwrap_or_default(),
                primary_reason: reason.to_string(),
            },
        );
    }
}

/// `POST /v1/taste/recommend`: unified server-first music taste & recommendation engine.
pub async fn recommend(
    svc: &Services,
    voter: Option<&str>,
    req: TasteRecommendRequest,
) -> Result<TasteRecommendResponse, ApiErr> {
    let limit = req
        .limit
        .unwrap_or(match req.purpose {
            TastePurpose::Radio => DEFAULT_REC_RADIO_LIMIT,
            TastePurpose::Home | TastePurpose::Discovery => DEFAULT_REC_HOME_LIMIT,
        })
        .clamp(1, MAX_REC_LIMIT);

    // 1. Build signed artist/genre/mood/era maps from request.
    let mut artist_aff: HashMap<String, f32> = HashMap::new();
    let mut artist_display: HashMap<String, String> = HashMap::new();
    for sig in req.positive_artists.iter().take(MAX_POSITIVE_SIGNALS) {
        let k = canonical_artist_key(&sig.artist);
        if k.is_empty() || !sig.weight.is_finite() {
            continue;
        }
        let base = sig.weight.clamp(0.0, 1.0);
        let rec = sig.recent_weight.filter(|r| r.is_finite()).map(|r| r.clamp(0.0, 1.0)).unwrap_or(0.0);
        let combined = (base * 0.72 + rec * 0.28).max(base * 0.85).clamp(0.0, 1.0);
        artist_aff.insert(k.clone(), combined);
        artist_display.insert(k, sig.artist.trim().to_string());
    }
    let mut negative_set: HashSet<String> = HashSet::new();
    for neg in req.negative_artists.iter().take(MAX_NEGATIVE_SIGNALS) {
        let k = canonical_artist_key(neg);
        if !k.is_empty() {
            negative_set.insert(k.clone());
            artist_aff.insert(k, -1.0);
        }
    }
    let user_genres: HashMap<String, f32> = req
        .genre_scores
        .iter()
        .filter(|s| s.score.is_finite())
        .map(|s| (s.tag.clone(), s.score.clamp(-1.0, 1.0)))
        .collect();
    let user_moods: HashMap<String, f32> = req
        .mood_scores
        .iter()
        .filter(|s| s.score.is_finite())
        .map(|s| (s.tag.clone(), s.score.clamp(-1.0, 1.0)))
        .collect();
    let user_eras: HashMap<String, f32> = req
        .era_scores
        .iter()
        .filter(|s| s.score.is_finite())
        .map(|s| (s.tag.clone(), s.score.clamp(-1.0, 1.0)))
        .collect();
    let avoided_tags: HashSet<String> = req
        .avoided_tags
        .iter()
        .take(MAX_AVOIDED_TAGS)
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let known_keys: HashSet<String> = req.known_track_keys.iter().cloned().collect();
    let disliked_keys: HashSet<String> = req.disliked_track_keys.iter().cloned().collect();
    let user_region = req.region.as_deref().map(str::to_ascii_uppercase);

    // 2. Bounded artist tag enrichment for top positive + session + seed artists.
    // Cache hits cost 0 external requests; live upstream lookups per request
    // follow `svc.config.budget()` so the Cloudflare Free subrequest limit holds.
    let mut tag_targets: Vec<String> = Vec::new();
    let mut seen_targets: HashSet<String> = HashSet::new();
    // Radio depends on its seeds' related artists: look those up first.
    let seed_artists = req.seed_tracks.iter().take(6).map(|s| s.artist.as_str());
    let session_artists = req.session.recent_events.iter().take(8).map(|ev| ev.artist.as_str());
    let first_artists: Vec<&str> = if req.purpose == TastePurpose::Radio {
        seed_artists.chain(session_artists).collect()
    } else {
        session_artists.chain(seed_artists).collect()
    };
    for a in first_artists {
        let k = canonical_artist_key(a);
        if !k.is_empty() && seen_targets.insert(k) {
            tag_targets.push(primary_artist_display(a));
        }
    }
    for a in req.positive_artists.iter().take(12) {
        let k = canonical_artist_key(&a.artist);
        if !k.is_empty() && seen_targets.insert(k) {
            tag_targets.push(a.artist.trim().to_string());
        }
    }
    tag_targets.truncate(16);

    let cached_checks = futures::future::join_all(tag_targets.iter().map(|a| {
        let key = canonical_artist_key(a);
        async move { cached_tags(svc, &key).await }
    }))
    .await;

    let mut tags_by_artist: HashMap<String, ArtistTags> = HashMap::new();
    let mut to_fetch_live: Vec<String> = Vec::new();
    for (artist, cached) in tag_targets.into_iter().zip(cached_checks) {
        let k = canonical_artist_key(&artist);
        if let Some((mut hit, stale)) = cached {
            hit.artist = artist.clone();
            tags_by_artist.insert(k, hit);
            if stale && to_fetch_live.len() < svc.config.budget().live_tag_lookups() {
                to_fetch_live.push(artist);
            }
        } else if to_fetch_live.len() < svc.config.budget().live_tag_lookups() {
            to_fetch_live.push(artist);
        } else if let Some(builtin) = cached_or_builtin_tags(svc, &artist).await {
            tags_by_artist.insert(k, builtin);
        }
    }

    // Run live tag lookups + collaborative filtering in parallel!
    let collab_req = TasteCollabRequest {
        positive: req.positive_artists.clone(),
        negative: req.negative_artists.clone(),
        avoided_tags: req.avoided_tags.clone(),
        genre_scores: req.genre_scores.clone(),
        mood_scores: req.mood_scores.clone(),
        session_pairs: req.session_pairs.clone(),
        limit: Some(15),
        contribute: req.contribute,
    };
    let (live_tags, collab_res, ()) = futures::join!(
        futures::future::join_all(to_fetch_live.iter().map(|a| lookup_artist_tags(svc, a))),
        collab(svc, voter, collab_req),
        misfits::record(svc, voter, req.contribute, &req.misfits),
    );
    for item in live_tags {
        let k = canonical_artist_key(&item.artist);
        if !k.is_empty() {
            tags_by_artist.insert(k, item);
        }
    }
    let collab_resp = collab_res.unwrap_or_default();
    // With only a few listeners, one person's taste fills the shared graph
    // ("everyone ends up on what one friend plays"): trust it less until more
    // people have added to it.
    let collab_trust = ((collab_resp.contributors as f32) / 25.0).sqrt().clamp(0.35, 1.0);

    // Places this answer fills, and what listeners said does not fit there.
    let rec_places: Vec<String> = match req.purpose {
        TastePurpose::Radio => radio_places(&req, &tags_by_artist),
        TastePurpose::Home => vec!["mix:recs".to_string()],
        TastePurpose::Discovery => vec!["mix:discovery".to_string()],
    };
    let mut all_places = rec_places.clone();
    if req.purpose == TastePurpose::Home {
        for p in ["mix:discovery", "mix:time", "mix:intent"] {
            all_places.push(p.to_string());
        }
        let mut gs: Vec<&glyph_protocol::taste::TasteTagSignal> = req.genre_scores.iter().filter(|g| g.score > 0.12).collect();
        gs.sort_by(|a, b| b.score.total_cmp(&a.score));
        all_places.extend(gs.into_iter().take(6).filter_map(|g| genre_place(&g.tag)));
    }
    let misfit_book = misfits::for_places(svc, &all_places, &req.misfits).await;

    // 3. Analyze real-time user intention from session + tags + profile.
    let analysis = analyze_session_intent(&req, &tags_by_artist, &user_genres, &user_moods);

    // 4. Multi-channel bounded candidate retrieval (in parallel!).
    // Channel A: Seed similar tracks (prioritizing session / radio seeds; skip repelled seeds on vibe_pivot).
    let mut seed_list: Vec<&glyph_protocol::taste::TasteSeedTrack> = req
        .seed_tracks
        .iter()
        .filter(|s| {
            !s.title.trim().is_empty()
                && !s.artist.trim().is_empty()
                && !(analysis.intent.vibe_pivot
                    && analysis.repelled_artists.contains(&canonical_artist_key(&s.artist)))
        })
        .collect();
    seed_list.sort_by(|a, b| {
        b.is_session
            .cmp(&a.is_session)
            .then_with(|| b.weight.total_cmp(&a.weight))
    });
    let max_sim_seeds = if req.purpose == TastePurpose::Radio { 4 } else { 3 };
    seed_list.truncate(max_sim_seeds);

    // Channel B: Top collaborative & bridge artists -> top cover-rich tracks.
    // These come from the listener's whole taste, so a radio only takes the ones
    // related to its seeds. Genres cannot tell them apart: phonk and Russian pop
    // can both be tagged "Electronic".
    let radio_related: Option<HashSet<String>> = (req.purpose == TastePurpose::Radio).then(|| {
        seed_list
            .iter()
            .filter_map(|s| tags_by_artist.get(&canonical_artist_key(&s.artist)))
            .flat_map(|m| m.similar.iter().map(|a| canonical_artist_key(a)))
            .collect()
    });
    let mut collab_targets: Vec<(String, f32, Vec<String>)> = collab_resp
        .recommendations
        .iter()
        .filter(|r| {
            let k = canonical_artist_key(&r.artist);
            !analysis.repelled_artists.contains(&k) && radio_related.as_ref().is_none_or(|rel| rel.contains(&k))
        })
        .take(5)
        .map(|r| (r.artist.clone(), r.score.clamp(0.0, 2.5) * collab_trust, r.because_of.clone()))
        .collect();

    // For Radio, also pull related artists of the radio seed artists so Radio works
    // seamlessly even when Last.fm API key is missing!
    if req.purpose == TastePurpose::Radio && collab_targets.len() < 4 {
        let per_seed = if seed_list.len() == 1 { 5 } else { 3 };
        for s in &seed_list {
            if collab_targets.len() >= 5 {
                break;
            }
            let sk = canonical_artist_key(&s.artist);
            if let Some(meta) = tags_by_artist.get(&sk) {
                for sim in meta.similar.iter().take(per_seed) {
                    let sim_k = canonical_artist_key(sim);
                    if !negative_set.contains(&sim_k)
                        && !collab_targets.iter().any(|(x, _, _)| canonical_artist_key(x) == sim_k)
                    {
                        collab_targets.push((sim.clone(), 0.75, vec![s.artist.clone()]));
                        if collab_targets.len() >= 5 {
                            break;
                        }
                    }
                }
            }
        }
    }

    // Channel C: Anchor / Contrast artists for Home mixes or VibeReset pivot.
    // Prefer distinct primary genres so fresh_pool spans multiple user Daily Mixes.
    let mut anchor_artists: Vec<String> = Vec::new();
    let mut anchor_genres: HashSet<String> = HashSet::new();
    let mut anchor_fallback: Vec<String> = Vec::new();
    if req.purpose != TastePurpose::Radio {
        for sig in req.positive_artists.iter().take(14) {
            let k = canonical_artist_key(&sig.artist);
            if k.is_empty() || analysis.repelled_artists.contains(&k) {
                continue;
            }
            if analysis.intent.vibe_pivot {
                // On vibe pivot, deliberately pick an artist whose genres are NOT repelled!
                let is_repelled_genre = tags_by_artist.get(&k).is_some_and(|m| {
                    m.genres.iter().any(|g| analysis.repelled_genres.contains(g))
                });
                if is_repelled_genre {
                    continue;
                }
            }
            if collab_targets.iter().any(|(x, _, _)| canonical_artist_key(x) == k) {
                continue;
            }
            let primary_g = tags_by_artist.get(&k).and_then(|m| m.genres.first()).cloned();
            if let Some(pg) = primary_g {
                if anchor_genres.insert(pg) {
                    anchor_artists.push(sig.artist.clone());
                    if anchor_artists.len() >= 3 {
                        break;
                    }
                    continue;
                }
            }
            anchor_fallback.push(sig.artist.clone());
        }
        for a in anchor_fallback {
            if anchor_artists.len() >= 3 {
                break;
            }
            anchor_artists.push(a);
        }
    }

    let (sim_results, collab_tracks, anchor_tracks, chart_tracks) = futures::join!(
        futures::future::join_all(
            seed_list
                .iter()
                .map(|s| fetch_similar_tracks_cached(svc, &s.artist, &s.title))
        ),
        futures::future::join_all(
            collab_targets
                .iter()
                .map(|(a, _, _)| fetch_artist_top_tracks(svc, a, 6))
        ),
        futures::future::join_all(
            anchor_artists
                .iter()
                .map(|a| fetch_artist_top_tracks(svc, a, 5))
        ),
        async {
            if req.purpose == TastePurpose::Radio {
                Vec::new()
            } else {
                fetch_chart_cached(svc).await
            }
        },
    );

    let mut pool: HashMap<String, CandidateTrack> = HashMap::new();
    // Chart songs only go to the Discovery Mix, never into genre, time or
    // session mixes (they are mostly the general chart, e.g. Christmas songs).
    let chart_keys: HashSet<String> = chart_tracks.iter().map(|t| canonical_song_key(&t.title, &t.artist)).collect();

    for (idx, list) in sim_results.into_iter().enumerate() {
        let seed = seed_list[idx];
        let reason = if seed.is_session { "session_vibe" } else { "because_of" };
        for (rank, tr) in list.into_iter().take(25).enumerate() {
            let w = (1.05 - rank as f32 * 0.032).max(0.25) * seed.weight.clamp(0.4, 1.3);
            upsert_candidate(&mut pool, tr, w, 0.0, reason, Some(&seed.artist));
        }
    }

    for ((artist, cscore, because), tracks) in collab_targets.into_iter().zip(collab_tracks) {
        let reason_ref = because.first().map(String::as_str).unwrap_or(artist.as_str());
        for (rank, tr) in tracks.into_iter().enumerate() {
            let w = (0.95 - rank as f32 * 0.10).max(0.35);
            upsert_candidate(&mut pool, tr, w, cscore, "collab", Some(reason_ref));
        }
    }

    for (artist, tracks) in anchor_artists.into_iter().zip(anchor_tracks) {
        let reason = if analysis.intent.vibe_pivot { "vibe_reset" } else { "comfort" };
        for (rank, tr) in tracks.into_iter().enumerate() {
            let w = (0.78 - rank as f32 * 0.09).max(0.30);
            upsert_candidate(&mut pool, tr, w, 0.0, reason, Some(&artist));
        }
    }

    // Add chart tracks as a light cold-start/discovery stream (low base weight so taste decides!).
    for (rank, tr) in chart_tracks.into_iter().enumerate() {
        let w = (0.35 - rank as f32 * 0.008).max(0.10);
        upsert_candidate(&mut pool, tr, w, 0.0, "discovery", None);
    }

    // Look up cached/builtin tags for candidate AND familiar track artists (zero external calls).
    let cand_artist_keys: Vec<(String, String)> = pool
        .values()
        .map(|c| &c.track)
        .chain(req.familiar_tracks.iter())
        .map(|t| (canonical_artist_key(&t.artist), primary_artist_display(&t.artist)))
        .filter(|(k, _)| !k.is_empty() && !tags_by_artist.contains_key(k))
        .collect::<HashMap<_, _>>()
        .into_iter()
        .collect();
    let extra_cached = futures::future::join_all(
        cand_artist_keys
            .iter()
            .map(|(_, disp)| cached_or_builtin_tags(svc, disp)),
    )
    .await;
    for ((k, _), maybe_tags) in cand_artist_keys.into_iter().zip(extra_cached) {
        if let Some(t) = maybe_tags {
            tags_by_artist.insert(k, t);
        }
    }

    // 5. Multi-objective intent-aware scoring.
    let time_moods = bucket_aligned_moods(req.session.hour, req.session.is_weekend);
    let mut scored: Vec<(CandidateTrack, f32, Vec<String>)> = Vec::with_capacity(pool.len());

    for (song_k, mut cand) in pool {
        if req.hide_explicit && cand.track.explicit {
            continue;
        }
        if disliked_keys.contains(&song_k) {
            continue;
        }
        let ak = canonical_artist_key(&cand.track.artist);
        if ak.is_empty() || negative_set.contains(&ak) {
            continue;
        }
        if misfit_book.is_out(&rec_places, &song_k, &ak) {
            continue;
        }
        let is_known = known_keys.contains(&song_k);
        // Home recs & Radio exclude already-played/liked tracks; Daily Mixes use familiar_tracks separately.
        if is_known {
            continue;
        }

        let a_aff = artist_aff.get(&ak).copied().unwrap_or(0.0);
        let meta = tags_by_artist.get(&ak);
        let cand_genres: Vec<String> = meta.map(|m| m.genres.clone()).unwrap_or_default();
        let cand_moods: Vec<String> = meta.map(|m| m.moods.clone()).unwrap_or_default();
        let cand_eras: Vec<String> = meta.map(|m| m.eras.clone()).unwrap_or_default();

        // Avoided tag suppression.
        let avoided_hits = cand_genres
            .iter()
            .chain(&cand_moods)
            .filter(|t| avoided_tags.contains(&t.to_lowercase()))
            .count();

        let long_tag_aff = soft_tag_vector_affinity(&cand_genres, &cand_moods, &user_genres, &user_moods);
        let sess_tag_aff = soft_tag_vector_affinity(
            &cand_genres,
            &cand_moods,
            &analysis.session_genres,
            &analysis.session_moods,
        );

        // Era alignment.
        let era_aff = if !cand_eras.is_empty() && !user_eras.is_empty() {
            let mut sum = 0.0f32;
            let mut cnt = 0.0f32;
            for e in &cand_eras {
                if let Some(&s) = user_eras.get(e) {
                    sum += s;
                    cnt += 1.0;
                }
            }
            if cnt > 0.0 { (sum / cnt).clamp(-1.0, 1.0) } else { 0.0 }
        } else {
            0.0
        };

        // Energy proximity to inferred user intent energy.
        let track_energy = if !cand_moods.is_empty() {
            cand_moods.iter().map(|m| mood_energy_valence(m).0).sum::<f32>() / cand_moods.len() as f32
        } else {
            0.5
        };
        let energy_fit = 1.0 - (track_energy - analysis.intent.energy).abs() * 1.6;

        // Time-of-day mood alignment.
        let time_hits = cand_moods.iter().filter(|m| time_moods.contains(&m.as_str())).count();
        let time_fit = (time_hits as f32 * 0.35).min(0.75);

        // Version/style preference.
        let ver_aff = version_affinity(&cand.track, &req.version_scores);

        let mut sc = cand.channel_score;
        // Multi-channel consensus bonus (e.g., both similar-tracks AND collab recommended this!).
        if cand.channels >= 2 {
            sc += 0.45 * (cand.channels.saturating_sub(1).min(3) as f32);
        }
        sc += cand.collab_boost * (0.45 + 0.35 * analysis.intent.novelty);

        // Artist affinity (boosts familiar artists more in Comfort/ArtistDive, dampens over-dominance in Discovery).
        let artist_weight_scale = match analysis.intent.mode {
            ListeningMode::Comfort => 1.20,
            ListeningMode::ArtistDive => 1.15,
            ListeningMode::Discovery => 0.65,
            _ => 0.90,
        };
        // A radio follows its seeds; the listener's overall taste only nudges it.
        let taste_scale = if req.purpose == TastePurpose::Radio { 0.35 } else { 1.0 };
        sc += if a_aff >= 0.0 {
            a_aff * artist_weight_scale * taste_scale
        } else {
            a_aff * 2.8
        };
        // In ArtistDive mode, lift the focus artist(s) and their directly bridged scene neighbors.
        if !analysis.dive_artists.is_empty() {
            if analysis.dive_artists.contains(&ak) {
                sc += 0.45;
            } else if cand
                .because_of
                .iter()
                .any(|b| analysis.dive_artists.contains(&canonical_artist_key(b)))
            {
                sc += 0.35;
            }
        }

        // Long-term + short-term session intent alignment.
        let sess_weight = match req.purpose {
            TastePurpose::Radio => 1.15,
            TastePurpose::Home => match analysis.intent.mode {
                ListeningMode::DeepFocus | ListeningMode::ArtistDive | ListeningMode::VibeReset => 1.10,
                _ => 0.80,
            },
            TastePurpose::Discovery => 0.65,
        };
        sc += long_tag_aff * 0.95 * taste_scale;
        sc += sess_tag_aff * sess_weight;
        sc += era_aff * 0.28;
        sc += energy_fit * 0.40;
        sc += time_fit * 0.32;
        sc += ver_aff * 1.15;

        sc -= misfit_book.penalty(&rec_places, &song_k);

        // Avoided tags penalty.
        if avoided_hits > 0 {
            sc -= avoided_hits as f32 * 1.65;
        }

        // Session repulsion (skip-streak pivot / recently skipped artists & genres).
        if analysis.repelled_artists.contains(&ak) {
            sc -= 2.4;
        }
        if analysis.intent.vibe_pivot {
            let rep_g = cand_genres.iter().any(|g| analysis.repelled_genres.contains(g));
            let rep_m = cand_moods.iter().any(|m| analysis.repelled_moods.contains(m));
            if rep_g { sc -= 1.25; }
            if rep_m { sc -= 0.70; }
            if !rep_g && !rep_m && long_tag_aff > 0.2 {
                sc += 0.55;
                cand.primary_reason = "vibe_reset".to_string();
            }
        }

        // Novelty lift for unknown-artist discovery when novelty preference is high.
        if a_aff == 0.0 && (long_tag_aff > 0.15 || cand.collab_boost > 0.1) {
            sc += 0.55 * analysis.intent.novelty;
        }

        // Metadata completeness + gentle regional lift (never a filter).
        if cand.track.cover_url.as_deref().is_none_or(|c| c.trim().is_empty()) {
            sc -= 0.28;
        }
        if let (Some(want_r), Some(isrc)) = (user_region.as_deref(), cand.track.isrc.as_deref()) {
            if isrc_country(isrc).as_deref() == Some(want_r) {
                sc += 0.18;
            }
        }

        // Small deterministic daily tie-break jitter for Home freshness.
        if !req.date_key.is_empty() && req.purpose != TastePurpose::Radio {
            sc += daily_jitter(&req.date_key, "recs", &song_k) * 0.6;
        }

        // Refine human-meaningful reason key.
        if cand.primary_reason == "discovery" && sess_tag_aff > 0.35 {
            cand.primary_reason = "session_vibe".to_string();
        } else if cand.primary_reason == "because_of" && long_tag_aff > 0.45 && a_aff == 0.0 {
            cand.primary_reason = "genre_bridge".to_string();
        }

        if sc.is_finite() && sc > -0.6 {
            scored.push((cand, sc, cand_genres));
        }
    }

    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.track.id.cmp(&b.0.track.id)));
    // Only the best version of each song (not normal + slowed + viral slowed).
    let mut versions: HashSet<String> = HashSet::new();
    scored.retain(|(c, _, _)| versions.insert(base_song_key(&c.track.title, &c.track.artist)));

    // 6. MMR Diversity Re-Ranking (Maximal Marginal Relevance).
    let max_per_artist = if req.purpose == TastePurpose::Radio { 3 } else { 2 };
    let lambda = match analysis.intent.mode {
        ListeningMode::ArtistDive => 0.84,
        ListeningMode::Discovery | ListeningMode::VibeReset => 0.66,
        _ => 0.74,
    };
    let recommendations = mmr_select(&scored, limit, max_per_artist, lambda);

    // 7. Build Server-Side Daily Mixes for Home (combining familiar + fresh candidates).
    let mixes = if req.purpose == TastePurpose::Home {
        let fresh_for_mixes: Vec<Track> = scored.iter().map(|(c, _, _)| c.track.clone()).collect();
        build_server_daily_mixes(
            &req,
            &analysis,
            &tags_by_artist,
            &artist_aff,
            &avoided_tags,
            &user_genres,
            &user_moods,
            &collab_resp,
            &fresh_for_mixes,
            &chart_keys,
            &misfit_book,
            collab_trust,
        )
    } else {
        Vec::new()
    };

    let artist_tags: Vec<ArtistTags> = tags_by_artist
        .into_values()
        .filter(|t| !t.genres.is_empty() || !t.moods.is_empty() || !t.similar.is_empty())
        .take(24)
        .collect();

    Ok(TasteRecommendResponse {
        recommendations,
        mixes,
        collab: collab_resp,
        artist_tags,
        intent: analysis.intent,
        engine: "server".to_string(),
    })
}

/// Places of a radio queue: each seed artist's radio and its main genre.
fn radio_places(req: &TasteRecommendRequest, tags_by_artist: &HashMap<String, ArtistTags>) -> Vec<String> {
    let mut out = Vec::new();
    for s in req.seed_tracks.iter().take(4) {
        let a = primary_artist_display(&s.artist);
        if let Some(p) = place_key(&format!("radio:{a}")) {
            out.push(p);
        }
        if let Some(g) = tags_by_artist.get(&canonical_artist_key(&a)).and_then(|t| t.genres.first()) {
            if let Some(p) = genre_place(g) {
                out.push(p);
            }
        }
    }
    out.dedup();
    out
}

/// Maximal Marginal Relevance (MMR) greedy re-ranker: balances raw taste score
/// with diversity across artists and genres, preventing consecutive artist repeats.
fn mmr_select(
    scored: &[(CandidateTrack, f32, Vec<String>)],
    limit: usize,
    max_per_artist: usize,
    lambda: f32,
) -> Vec<RecommendedTrack> {
    if scored.is_empty() || limit == 0 {
        return Vec::new();
    }
    let pool_len = scored.len().min(limit * 4).max(limit.min(scored.len()));
    let slice = &scored[..pool_len];
    let max_s = slice.first().map(|x| x.1).unwrap_or(1.0);
    let min_s = slice.last().map(|x| x.1).unwrap_or(0.0);
    let span = (max_s - min_s).max(0.001);

    let mut used = vec![false; pool_len];
    let mut per_artist: HashMap<String, usize> = HashMap::new();
    let mut picked_artists: Vec<String> = Vec::with_capacity(limit);
    let mut picked_genres: Vec<Vec<String>> = Vec::with_capacity(limit);
    let mut out: Vec<RecommendedTrack> = Vec::with_capacity(limit);

    while out.len() < limit {
        let last_artist = picked_artists.last().map(String::as_str);
        let mut best_idx: Option<usize> = None;
        let mut best_mmr = f32::NEG_INFINITY;

        for (i, (cand, raw_sc, genres)) in slice.iter().enumerate() {
            if used[i] {
                continue;
            }
            let ak = canonical_artist_key(&cand.track.artist);
            let cnt = per_artist.get(&ak).copied().unwrap_or(0);
            if cnt >= max_per_artist {
                continue;
            }
            // Never place the same artist back-to-back if any alternative exists.
            let back_to_back = last_artist == Some(ak.as_str());
            let rel = ((*raw_sc - min_s) / span).clamp(0.0, 1.0);

            let mut max_red: f32 = if back_to_back { 1.0 } else { 0.0 };
            if cnt > 0 {
                max_red = max_red.max(0.72);
            }
            // Check genre redundancy against the last 3 picked tracks for smooth variety.
            for prev_g in picked_genres.iter().rev().take(3) {
                for g1 in genres {
                    for g2 in prev_g {
                        let sim = genre_similarity(g1, g2);
                        if sim > 0.6 {
                            max_red = max_red.max(sim * 0.42);
                        }
                    }
                }
            }

            let mmr = lambda * rel - (1.0 - lambda) * max_red - if back_to_back { 2.0 } else { 0.0 };
            if mmr > best_mmr {
                best_mmr = mmr;
                best_idx = Some(i);
            }
        }

        let Some(idx) = best_idx else { break };
        used[idx] = true;
        let (ref cand, raw_sc, ref genres) = slice[idx];
        let ak = canonical_artist_key(&cand.track.artist);
        *per_artist.entry(ak.clone()).or_default() += 1;
        picked_artists.push(ak);
        picked_genres.push(genres.clone());
        out.push(RecommendedTrack {
            track: cand.track.clone(),
            score: raw_sc,
            reason: cand.primary_reason.clone(),
            because_of: cand.because_of.clone(),
        });
    }
    out
}
