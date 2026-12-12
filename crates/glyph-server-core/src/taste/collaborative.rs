//! Shared artist co-occurrence graph and collaborative recommendations.

use super::catalog::{cached_or_builtin_tags, lookup_artist_tags};
use super::{
    canonical_artist_key, soft_tag_vector_affinity, voter_hash, MAX_AVOIDED_TAGS,
    MAX_NEGATIVE_SIGNALS, MAX_POSITIVE_SIGNALS,
};
use crate::cache::{self, DAY, HOUR};
use crate::error::ApiErr;
use crate::traits::{RateDecision, Services};
use glyph_protocol::taste::{CollabArtistRec, TasteCollabRequest, TasteCollabResponse};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

const COOCCUR_TTL_S: u64 = 90 * DAY;
const CONTRIB_COOLDOWN_S: u64 = HOUR;
const MAX_CONTRIB_ARTISTS: usize = 10;
const MAX_SESSION_PAIRS: usize = 16;
const MAX_SUPPORTERS: usize = 250;
const MAX_NEIGHBORS: usize = 48;
const DEFAULT_COLLAB_LIMIT: usize = 15;
const MAX_COLLAB_LIMIT: usize = 30;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct NeighborEntry {
    display: String,
    weight: f32,
    pub(super) co_voters: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    voters: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct CoOccurNode {
    display: String,
    /// Distinct hashed voters who contributed to this artist (anti-sybil dedupe).
    #[serde(default)]
    supporters: Vec<String>,
    /// Total distinct voters observed (may exceed `supporters.len()` once capped).
    #[serde(default)]
    pub(super) total_voters: u32,
    /// Co-occurring normalized artist key -> accumulated co-occurrence weight.
    #[serde(default)]
    pub(super) neighbors: BTreeMap<String, NeighborEntry>,
    #[serde(default)]
    updated_at_ms: u64,
}

impl CoOccurNode {
    fn trim_neighbors(&mut self) {
        if self.neighbors.len() <= MAX_NEIGHBORS {
            return;
        }
        let mut entries: Vec<(String, NeighborEntry)> =
            std::mem::take(&mut self.neighbors).into_iter().collect();
        entries.sort_by(|a, b| {
            b.1.weight
                .total_cmp(&a.1.weight)
                .then_with(|| b.1.co_voters.cmp(&a.1.co_voters))
                .then_with(|| a.0.cmp(&b.0))
        });
        entries.truncate(MAX_NEIGHBORS);
        self.neighbors = entries.into_iter().collect();
    }
}

pub(super) fn cooccur_key(norm_artist: &str) -> String {
    format!("cf:v1:artist:{norm_artist}")
}

/// `POST /v1/taste/collab`: hub-demoted item-item collaborative filtering.
///
/// Optionally ingests the caller's top anonymized artist pairs AND sequential
/// session transition pairs into the shared co-occurrence graph (deduplicated
/// per hashed voter + rate limited), then scores candidates using:
/// - Hub-demoted Cosine/PMI lift (`weight / (sqrt(V_seed) * V_cand^0.55)`)
/// - Multi-seed consensus boost (candidates bridged by multiple seeds rank higher)
/// - Negative contrasting (penalizes candidates that strongly co-occur with hated artists)
/// - Soft genre/mood similarity & avoided-tag suppression
/// - Genre-bridged related-artist cold-start blending
pub async fn collab(
    svc: &Services,
    voter: Option<&str>,
    req: TasteCollabRequest,
) -> Result<TasteCollabResponse, ApiErr> {
    // Sanitize & deduplicate positive signals (blending long-term + recent phase).
    let mut pos_map: HashMap<String, (String, f32)> = HashMap::new();
    for sig in req.positive.into_iter().take(MAX_POSITIVE_SIGNALS) {
        // Names are shown to other users: no control characters.
        let cleaned: String = sig.artist.chars().filter(|c| !c.is_control()).collect();
        let name = cleaned.trim();
        if name.is_empty() || name.len() > 120 || !sig.weight.is_finite() {
            continue;
        }
        let base_w = sig.weight.clamp(0.0, 1.0);
        let rec_w = sig
            .recent_weight
            .filter(|r| r.is_finite())
            .map(|r| r.clamp(0.0, 1.0))
            .unwrap_or(0.0);
        let w = (base_w * 0.78 + rec_w * 0.30).clamp(0.0, 1.0);
        if w <= 0.01 {
            continue;
        }
        let norm = canonical_artist_key(name);
        if norm.is_empty() {
            continue;
        }
        pos_map
            .entry(norm)
            .and_modify(|e| {
                if w > e.1 {
                    e.1 = w;
                    e.0 = name.to_string();
                }
            })
            .or_insert_with(|| (name.to_string(), w));
    }

    if pos_map.is_empty() {
        return Ok(TasteCollabResponse::default());
    }

    let mut positive: Vec<(String, String, f32)> = pos_map
        .into_iter()
        .map(|(norm, (display, w))| (norm, display, w))
        .collect();
    positive.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.0.cmp(&b.0)));

    let mut excluded: HashSet<String> = positive.iter().map(|(k, _, _)| k.clone()).collect();
    let mut negative_keys: Vec<String> = Vec::new();
    for neg in req.negative.into_iter().take(MAX_NEGATIVE_SIGNALS) {
        let k = canonical_artist_key(&neg);
        if !k.is_empty() {
            if excluded.insert(k.clone()) {
                negative_keys.push(k);
            }
        }
    }

    let avoided_tags: HashSet<String> = req
        .avoided_tags
        .into_iter()
        .take(MAX_AVOIDED_TAGS)
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let genre_pref: HashMap<String, f32> = req
        .genre_scores
        .into_iter()
        .filter(|s| s.score.is_finite())
        .map(|s| (s.tag, s.score.clamp(-1.0, 1.0)))
        .collect();
    let mood_pref: HashMap<String, f32> = req
        .mood_scores
        .into_iter()
        .filter(|s| s.score.is_finite())
        .map(|s| (s.tag, s.score.clamp(-1.0, 1.0)))
        .collect();

    // Sanitize anonymized session transition pairs.
    let mut session_edge_pairs: HashMap<(String, String), (String, String)> = HashMap::new();
    for (a_raw, b_raw) in req.session_pairs.into_iter().take(MAX_SESSION_PAIRS) {
        let ka = canonical_artist_key(&a_raw);
        let kb = canonical_artist_key(&b_raw);
        if !ka.is_empty() && !kb.is_empty() && ka != kb {
            session_edge_pairs.entry((ka.clone(), kb.clone())).or_insert((a_raw.trim().to_string(), b_raw.trim().to_string()));
            session_edge_pairs.entry((kb, ka)).or_insert((b_raw.trim().to_string(), a_raw.trim().to_string()));
        }
    }

    let limit = req.limit.unwrap_or(DEFAULT_COLLAB_LIMIT).clamp(1, MAX_COLLAB_LIMIT);

    // 1. Optional contribution into item-item co-occurrence graph (static + session transitions).
    if req.contribute {
        if let Some(voter_raw) = voter.filter(|v| !v.is_empty()) {
            let strong: Vec<&(String, String, f32)> = positive
                .iter()
                .filter(|(_, _, w)| *w >= 0.30)
                .take(MAX_CONTRIB_ARTISTS)
                .collect();
            if strong.len() >= 2 {
                let vh = voter_hash(voter_raw);
                let allowed = svc
                    .limiter
                    .check_often(&format!("cf-contrib:{vh}"), 1, CONTRIB_COOLDOWN_S)
                    .await
                    == RateDecision::Allowed;
                if allowed {
                    let now_ms = svc.rt.now_ms();
                    let nodes = futures::future::join_all(strong.iter().map(|(k, _, _)| {
                        let key = cooccur_key(k);
                        async move { cache::get_json::<CoOccurNode>(&*svc.cache, &key).await }
                    }))
                    .await;
                    let mut writes = Vec::new();
                    for (idx, (k_a, disp_a, w_a)) in strong.iter().enumerate() {
                        let mut node = nodes[idx].clone().unwrap_or_else(|| CoOccurNode {
                            display: disp_a.clone(),
                            ..Default::default()
                        });
                        if node.display.is_empty() {
                            node.display = disp_a.clone();
                        }
                        let mut node_changed = false;
                        if !node.supporters.iter().any(|s| s == &vh) {
                            if node.supporters.len() >= MAX_SUPPORTERS {
                                node.supporters.remove(0);
                            }
                            node.supporters.push(vh.clone());
                            node.total_voters = node.total_voters.saturating_add(1);
                            node_changed = true;
                        }
                        for (k_b, disp_b, w_b) in &strong {
                            if k_a == k_b {
                                continue;
                            }
                            // Sequential same-session pairs represent tighter vibe coherence (1.35x).
                            let session_mult = if session_edge_pairs.contains_key(&(k_a.clone(), k_b.clone())) {
                                1.35
                            } else {
                                1.0
                            };
                            let pair_w = (w_a.min(*w_b) * session_mult).min(1.4);
                            let entry = node.neighbors.entry(k_b.clone()).or_insert_with(|| NeighborEntry {
                                display: disp_b.clone(),
                                weight: 0.0,
                                co_voters: 0,
                                voters: Vec::new(),
                            });
                            if entry.display.is_empty() {
                                entry.display = disp_b.clone();
                            }
                            if entry.voters.iter().any(|s| s == &vh) {
                                continue;
                            }
                            if entry.voters.len() >= MAX_SUPPORTERS {
                                entry.voters.remove(0);
                            }
                            entry.voters.push(vh.clone());
                            entry.weight += pair_w;
                            entry.co_voters = entry.co_voters.saturating_add(1);
                            node_changed = true;
                        }
                        if node_changed {
                            node.updated_at_ms = now_ms;
                            node.trim_neighbors();
                            writes.push((cooccur_key(k_a), node));
                        }
                    }
                    futures::future::join_all(writes.into_iter().map(|(k, n)| async move {
                        cache::put_json(&*svc.cache, &k, &n, COOCCUR_TTL_S).await
                    }))
                    .await;
                }
            }
        }
    }

    // 2. Query item-item co-occurrence nodes for top positive seeds & top negative contrast seeds.
    let query_seeds: Vec<&(String, String, f32)> = positive.iter().take(15).collect();
    let neg_contrast_seeds: Vec<&String> = negative_keys.iter().take(4).collect();
    let (seed_nodes, neg_nodes) = futures::join!(
        futures::future::join_all(query_seeds.iter().map(|(k, _, _)| {
            let key = cooccur_key(k);
            async move { cache::get_json::<CoOccurNode>(&*svc.cache, &key).await }
        })),
        futures::future::join_all(neg_contrast_seeds.iter().map(|k| {
            let key = cooccur_key(k);
            async move { cache::get_json::<CoOccurNode>(&*svc.cache, &key).await }
        })),
    );

    // Collect negative-contrast neighborhoods (candidates strongly associated with disliked artists).
    let mut neg_assoc: HashMap<String, f32> = HashMap::new();
    for node in neg_nodes.into_iter().flatten() {
        let deg = (node.total_voters.max(1) as f32).sqrt();
        for (cand_k, edge) in &node.neighbors {
            if edge.weight > 0.0 {
                *neg_assoc.entry(cand_k.clone()).or_default() += (edge.weight / deg).min(1.5);
            }
        }
    }

    struct RawEdge {
        display: String,
        raw_score: f32,
        matched_seeds: u32,
        because: Vec<(String, f32)>,
        collaborative: bool,
    }

    let mut cands: HashMap<String, RawEdge> = HashMap::new();
    let mut voter_set: HashSet<String> = HashSet::new();
    let mut max_total_voters: u32 = 0;
    let mut collab_hits = 0usize;

    for (idx, (_, seed_display, seed_w)) in query_seeds.iter().enumerate() {
        let Some(node) = &seed_nodes[idx] else { continue };
        max_total_voters = max_total_voters.max(node.total_voters);
        for v in &node.supporters {
            voter_set.insert(v.clone());
        }
        let deg_norm = (node.total_voters.max(1) as f32).sqrt();
        for (cand_k, edge) in &node.neighbors {
            if excluded.contains(cand_k) || edge.weight <= 0.0 {
                continue;
            }
            let co_bonus = (1.0 + edge.co_voters as f32).ln();
            let contrib = seed_w * (edge.weight / deg_norm) * (0.60 + 0.40 * co_bonus);
            collab_hits += 1;
            let acc = cands.entry(cand_k.clone()).or_insert_with(|| RawEdge {
                display: edge.display.clone(),
                raw_score: 0.0,
                matched_seeds: 0,
                because: Vec::new(),
                collaborative: true,
            });
            acc.raw_score += contrib;
            acc.matched_seeds += 1;
            acc.collaborative = true;
            acc.because.push((seed_display.clone(), contrib));
        }
    }

    // 2b. Hub-demoted Cosine/PMI popularity normalization on top CF candidates:
    // prevents mega-popular mainstream artists from swamping genuine niche matches.
    let mut top_cf_keys: Vec<(String, f32)> = cands
        .iter()
        .map(|(k, v)| (k.clone(), v.raw_score))
        .collect();
    top_cf_keys.sort_by(|a, b| b.1.total_cmp(&a.1));
    top_cf_keys.truncate(40);
    let cand_nodes = futures::future::join_all(top_cf_keys.iter().map(|(k, _)| {
        let key = cooccur_key(k);
        async move { cache::get_json::<CoOccurNode>(&*svc.cache, &key).await }
    }))
    .await;
    for ((cand_k, _), cand_node) in top_cf_keys.into_iter().zip(cand_nodes) {
        if let Some(acc) = cands.get_mut(&cand_k) {
            let cand_voters = cand_node.as_ref().map_or(1, |n| n.total_voters.max(1));
            // Popularity damping exponent 0.50 (true cosine denominator on candidate degree).
            let pop_damp = (cand_voters as f32).powf(0.50).max(1.0);
            // Multi-seed consensus multiplier: bridging 2..4 of the user's seeds is strong signal!
            let consensus = 1.0 + 0.28 * (acc.matched_seeds.saturating_sub(1).min(4) as f32);
            acc.raw_score = (acc.raw_score / pop_damp) * consensus;
        }
    }

    // 3. Cold-start / sparse-graph & related-artist bridge blending (cached tags first).
    if cands.len() < limit {
        let seed_tags = futures::future::join_all(
            query_seeds.iter().take(6).map(|(_, disp, _)| lookup_artist_tags(svc, disp)),
        )
        .await;
        for (idx, info) in seed_tags.into_iter().enumerate() {
            let (_, seed_display, seed_w) = query_seeds[idx];
            for (rank, sim_name) in info.similar.into_iter().take(10).enumerate() {
                let cand_k = canonical_artist_key(&sim_name);
                if cand_k.is_empty() || excluded.contains(&cand_k) {
                    continue;
                }
                let contrib = seed_w * (0.36 - rank as f32 * 0.025).max(0.08);
                let acc = cands.entry(cand_k).or_insert_with(|| RawEdge {
                    display: sim_name,
                    raw_score: 0.0,
                    matched_seeds: 0,
                    because: Vec::new(),
                    collaborative: false,
                });
                acc.raw_score += contrib;
                acc.matched_seeds += 1;
                acc.because.push((seed_display.clone(), contrib));
            }
        }
    }

    // 4. Rank, enrich top candidates with cached/builtin tags, apply negative contrasting,
    // soft genre/mood affinity lift, and avoided-tag suppression.
    let mut ranked: Vec<(String, RawEdge)> = cands.into_iter().collect();
    ranked.sort_by(|a, b| b.1.raw_score.total_cmp(&a.1.raw_score).then_with(|| a.0.cmp(&b.0)));
    ranked.truncate((limit * 2).min(44));

    let cand_tags = futures::future::join_all(
        ranked.iter().map(|(_, acc)| cached_or_builtin_tags(svc, &acc.display)),
    )
    .await;

    let mut recs: Vec<CollabArtistRec> = Vec::with_capacity(limit);
    for ((cand_k, mut acc), cached_tags) in ranked.into_iter().zip(cand_tags) {
        let mut score = acc.raw_score;
        // Multi-seed consensus boost for metadata-blended candidates as well.
        if !acc.collaborative && acc.matched_seeds > 1 {
            score *= 1.0 + 0.25 * (acc.matched_seeds.saturating_sub(1).min(3) as f32);
        }
        // Negative contrasting: dampen candidates tightly coupled to disliked artists.
        if let Some(&neg_w) = neg_assoc.get(&cand_k) {
            let damp = (1.0 / (1.0 + neg_w * 0.85)).clamp(0.30, 1.0);
            score *= damp;
        }
        let genres = cached_tags.as_ref().map(|t| t.genres.clone()).unwrap_or_default();
        if let Some(ref ct) = cached_tags {
            if !avoided_tags.is_empty() {
                let bad_hits = ct
                    .genres
                    .iter()
                    .chain(&ct.moods)
                    .filter(|t| avoided_tags.contains(&t.to_lowercase()))
                    .count();
                if bad_hits > 0 {
                    score *= 0.25f32.powi(bad_hits as i32);
                }
            }
            // Soft genre/mood bridge alignment boost.
            if !genre_pref.is_empty() || !mood_pref.is_empty() {
                let tag_aff = soft_tag_vector_affinity(&ct.genres, &ct.moods, &genre_pref, &mood_pref);
                score *= (1.0 + tag_aff * 0.45).clamp(0.30, 1.60);
            }
        }
        if score <= 0.02 {
            continue;
        }
        acc.because.sort_by(|a, b| b.1.total_cmp(&a.1));
        let mut because_of = Vec::new();
        for (name, _) in acc.because {
            if !because_of.iter().any(|x: &String| x.eq_ignore_ascii_case(&name)) {
                because_of.push(name);
                if because_of.len() >= 3 {
                    break;
                }
            }
        }
        recs.push(CollabArtistRec {
            artist: acc.display,
            score,
            because_of,
            genres,
            collaborative: acc.collaborative,
        });
    }

    recs.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.artist.cmp(&b.artist)));
    recs.truncate(limit);

    let contributors = (voter_set.len() as u32).max(max_total_voters);
    Ok(TasteCollabResponse {
        recommendations: recs,
        contributors,
        model_ready: collab_hits > 0,
    })
}
