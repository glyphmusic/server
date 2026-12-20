//! Deterministic daily mixes and shared sequencing for themed mixes.

use super::intent::{bucket_aligned_moods, hour_bucket_index, SessionAnalysis};
use super::misfits::{genre_place, Misfits};
use super::recommendations::version_affinity;
use super::{
    base_song_key, canonical_artist_key, canonical_song_key, daily_jitter, fnv1a, primary_artist_display,
    soft_tag_vector_affinity,
};
use glyph_protocol::taste::{
    builtin_artist_genres, genre_default_moods, genre_energy_target, genre_similarity, mix_genre_fit,
    mood_energy_valence, ArtistTags, DailyMix, ListeningMode, TasteCollabResponse,
    TasteRecommendRequest, MIX_GENRE_FIT_THRESHOLD,
};
use glyph_protocol::Track;
use std::collections::{HashMap, HashSet, VecDeque};

/// Orders `tracks` so one artist does not play twice in a row, with at most
/// `max_per_artist` songs each and only one version of each song.
pub(super) fn spread_mix_artists(tracks: Vec<Track>, max_per_artist: usize, limit: usize) -> Vec<Track> {
    let mut by_artist: Vec<(String, VecDeque<Track>)> = Vec::new();
    let mut versions: HashSet<String> = HashSet::new();
    for t in tracks {
        if !versions.insert(base_song_key(&t.title, &t.artist)) {
            continue;
        }
        let a = canonical_artist_key(&t.artist);
        if let Some((_, q)) = by_artist.iter_mut().find(|(k, _)| *k == a) {
            if q.len() < max_per_artist {
                q.push_back(t);
            }
        } else {
            let mut q = VecDeque::new();
            q.push_back(t);
            by_artist.push((a, q));
        }
    }
    let mut out: Vec<Track> = Vec::with_capacity(limit);
    let mut last: Option<String> = None;
    while out.len() < limit {
        let pick = by_artist
            .iter()
            .enumerate()
            .filter(|(_, (a, q))| !q.is_empty() && last.as_deref() != Some(a.as_str()))
            .max_by(|(ia, (_, qa)), (ib, (_, qb))| qa.len().cmp(&qb.len()).then_with(|| ib.cmp(ia)))
            .map(|(i, _)| i);
        let Some(i) = pick else { break };
        if let Some(t) = by_artist[i].1.pop_front() {
            last = Some(by_artist[i].0.clone());
            out.push(t);
        }
    }
    out
}

pub(super) fn mix_subtitle(tracks: &[Track], lead_tag: Option<&str>) -> String {
    let mut names: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for t in tracks {
        let disp = primary_artist_display(&t.artist);
        let k = canonical_artist_key(&disp);
        if !k.is_empty() && seen.insert(k) {
            names.push(disp);
            if names.len() >= 3 {
                break;
            }
        }
    }
    let joined = names.join(", ");
    match (lead_tag, joined.is_empty()) {
        (Some(tag), false) => format!("{tag} · {joined}"),
        (Some(tag), true) => tag.to_string(),
        (None, false) => joined,
        (None, true) => String::new(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_server_daily_mixes(
    req: &TasteRecommendRequest,
    analysis: &SessionAnalysis,
    tags_by_artist: &HashMap<String, ArtistTags>,
    artist_aff: &HashMap<String, f32>,
    avoided_tags: &HashSet<String>,
    user_genres: &HashMap<String, f32>,
    user_moods: &HashMap<String, f32>,
    collab: &TasteCollabResponse,
    fresh_pool: &[Track],
    chart_keys: &HashSet<String>,
    misfits: &Misfits,
    collab_trust: f32,
) -> Vec<DailyMix> {
    let negative_set: HashSet<String> = req
        .negative_artists
        .iter()
        .map(|a| canonical_artist_key(a))
        .collect();
    let disliked: HashSet<String> = req.disliked_track_keys.iter().cloned().collect();
    let known: HashSet<String> = req.known_track_keys.iter().cloned().collect();
    let date_key = if req.date_key.is_empty() { "today" } else { req.date_key.as_str() };

    let track_ok = |t: &Track| -> bool {
        let sk = canonical_song_key(&t.title, &t.artist);
        let ak = canonical_artist_key(&t.artist);
        !(req.hide_explicit && t.explicit) && !disliked.contains(&sk) && !negative_set.contains(&ak)
    };

    let mut familiar: Vec<Track> = Vec::new();
    let mut fam_seen: HashSet<String> = HashSet::new();
    for t in &req.familiar_tracks {
        let k = canonical_song_key(&t.title, &t.artist);
        if track_ok(t) && fam_seen.insert(k) {
            familiar.push(t.clone());
        }
    }
    let mut fresh: Vec<Track> = Vec::new();
    let mut fresh_seen: HashSet<String> = HashSet::new();
    for t in fresh_pool {
        let k = canonical_song_key(&t.title, &t.artist);
        if track_ok(t) && !fam_seen.contains(&k) && fresh_seen.insert(k) {
            fresh.push(t.clone());
        }
    }
    if familiar.is_empty() && fresh.is_empty() {
        return Vec::new();
    }
    // Chart songs stay out of every mix but the Discovery Mix.
    let not_chart = |t: &&Track| !chart_keys.contains(&canonical_song_key(&t.title, &t.artist));
    // Songs listeners said do not fit `place`.
    let fits = |place: &[String], t: &Track| -> bool {
        !misfits.is_out(place, &canonical_song_key(&t.title, &t.artist), &canonical_artist_key(&t.artist))
    };
    let intent_place = vec!["mix:intent".to_string()];
    let time_place = vec!["mix:time".to_string()];
    let discovery_place = vec!["mix:discovery".to_string()];

    let genres_of = |t: &Track| -> Vec<String> {
        let ak = canonical_artist_key(&t.artist);
        if let Some(m) = tags_by_artist.get(&ak) {
            if !m.genres.is_empty() {
                return m.genres.clone();
            }
        }
        builtin_artist_genres(&ak)
            .map(|gs| gs.iter().map(|s| (*s).to_string()).collect())
            .unwrap_or_default()
    };
    let moods_of = |t: &Track| -> Vec<String> {
        let ak = canonical_artist_key(&t.artist);
        if let Some(m) = tags_by_artist.get(&ak) {
            if !m.moods.is_empty() {
                return m.moods.clone();
            }
        }
        let mut ms = Vec::new();
        for g in genres_of(t) {
            for &m in genre_default_moods(&g) {
                if !ms.iter().any(|x| x == m) {
                    ms.push(m.to_string());
                }
            }
        }
        ms
    };
    let avoided_penalty = |gs: &[String], ms: &[String]| -> f32 {
        if avoided_tags.is_empty() {
            return 0.0;
        }
        let hits = gs
            .iter()
            .chain(ms.iter())
            .filter(|t| avoided_tags.contains(&t.to_lowercase()))
            .count();
        hits as f32 * 1.4
    };
    let energy_coherence = |ms: &[String], target_e: Option<f32>| -> f32 {
        let Some(te) = target_e else { return 0.0 };
        if ms.is_empty() {
            return 0.0;
        }
        let avg_e = ms.iter().map(|m| mood_energy_valence(m).0).sum::<f32>() / ms.len() as f32;
        if (te >= 0.75 && avg_e <= 0.34) || (te <= 0.35 && avg_e >= 0.80) {
            return -0.50;
        }
        ((0.35 - (avg_e - te).abs()) * 0.55).clamp(-0.35, 0.22)
    };

    let mut mixes: Vec<DailyMix> = Vec::new();

    // 1. Active Session / Intent Mix (when session has a distinct active mood/mode or vibe pivot).
    let show_intent_mix = analysis.intent.vibe_pivot
        || !matches!(analysis.intent.mode, ListeningMode::Balanced)
        || !analysis.session_genres.is_empty();
    if show_intent_mix {
        let mix_id = format!("daily-intent-{}", analysis.intent.mode.as_str());
        let mut candidates: Vec<(Track, f32)> = familiar
            .iter()
            .chain(fresh.iter().filter(not_chart))
            .filter(|t| fits(&intent_place, t))
            .filter(|t| {
                let ak = canonical_artist_key(&t.artist);
                !analysis.repelled_artists.contains(&ak)
            })
            .map(|t| {
                let gs = genres_of(t);
                let ms = moods_of(t);
                let sess_aff = soft_tag_vector_affinity(&gs, &ms, &analysis.session_genres, &analysis.session_moods);
                let focus_hit = gs
                    .iter()
                    .map(|g| {
                        analysis
                            .intent
                            .focus_genres
                            .iter()
                            .map(|fg| genre_similarity(g, fg))
                            .fold(0.0f32, f32::max)
                    })
                    .fold(0.0f32, f32::max);
                let e = if !ms.is_empty() {
                    ms.iter().map(|m| mood_energy_valence(m).0).sum::<f32>() / ms.len() as f32
                } else {
                    0.5
                };
                let e_fit = 1.0 - (e - analysis.intent.energy).abs() * 1.5;
                let sk = canonical_song_key(&t.title, &t.artist);
                let mut sc = sess_aff * 1.2
                    + focus_hit * 1.1
                    + e_fit * 0.55
                    + version_affinity(t, &req.version_scores) * 0.65
                    - avoided_penalty(&gs, &ms)
                    + daily_jitter(date_key, &mix_id, &sk)
                    - misfits.penalty(&intent_place, &sk);
                if analysis.intent.vibe_pivot && gs.iter().any(|g| analysis.repelled_genres.contains(g)) {
                    sc -= 1.5;
                }
                (t.clone(), sc)
            })
            .collect();
        candidates.sort_by(|a, b| b.1.total_cmp(&a.1));
        let tracks = spread_mix_artists(candidates.into_iter().map(|(t, _)| t).collect(), 2, 18);
        if tracks.len() >= 3 {
            let lead_genre = analysis.intent.focus_genres.first().cloned();
            let (title, hue) = match analysis.intent.mode {
                ListeningMode::VibeReset => ("Fresh Pivot Mix".to_string(), 168u16),
                ListeningMode::DeepFocus => ("Deep Focus Mix".to_string(), 210u16),
                ListeningMode::ArtistDive => ("In the Zone".to_string(), 292u16),
                ListeningMode::Comfort => ("Comfort Mix".to_string(), 28u16),
                ListeningMode::HighEnergy => ("Energy Boost".to_string(), 12u16),
                ListeningMode::LateNightWindDown => ("Wind Down Mix".to_string(), 248u16),
                ListeningMode::Discovery | ListeningMode::Balanced => (
                    lead_genre
                        .as_deref()
                        .map(|g| format!("{g} Session"))
                        .unwrap_or_else(|| "Right Now Mix".to_string()),
                    328u16,
                ),
            };
            let tags: Vec<String> = analysis
                .intent
                .focus_moods
                .iter()
                .take(2)
                .cloned()
                .collect();
            let subtitle = mix_subtitle(&tracks, lead_genre.as_deref());
            mixes.push(DailyMix {
                id: mix_id,
                kind: "intent".to_string(),
                title,
                subtitle,
                tags,
                accent_hue: hue,
                tracks,
            });
        }
    }

    // 2. Genre / Cluster Daily Mixes (up to 3 distinct top genres with directional
    //    genre matching, energy coherence, and core-anchor validation).
    let mut top_genres: Vec<(String, f32)> = user_genres
        .iter()
        .filter(|(_, s)| **s > 0.12)
        .map(|(g, s)| (g.clone(), *s))
        .collect();
    top_genres.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut used_globally: HashSet<String> = HashSet::new();
    let mut chosen_genres: Vec<String> = Vec::new();
    let mut cluster_idx = 0usize;

    for (genre, _) in top_genres.into_iter().take(12) {
        if cluster_idx >= 3 {
            break;
        }
        // Keep Daily Mix 1, 2, 3 genuinely distinct instead of repeating adjacent labels
        // (e.g. Hip-Hop + Rap, or House + Deep House).
        if chosen_genres.iter().any(|cg| genre_similarity(&genre, cg) >= 0.78) {
            continue;
        }
        let mix_id = format!("daily-genre-{}", cluster_idx + 1);
        let genre_place: Vec<String> = genre_place(&genre).into_iter().collect();
        let target_e = genre_energy_target(&genre);

        let score_genre_track = |t: &Track, is_familiar: bool| -> Option<(Track, f32)> {
            let sk = canonical_song_key(&t.title, &t.artist);
            if used_globally.contains(&sk) || !fits(&genre_place, t) {
                return None;
            }
            let gs = genres_of(t);
            let (gm, is_direct) = mix_genre_fit(&gs, &genre);
            if gm < MIX_GENRE_FIT_THRESHOLD {
                return None;
            }
            let ms = moods_of(t);
            let e_coh = energy_coherence(&ms, target_e);
            if !is_direct && e_coh <= -0.45 {
                return None;
            }
            let av_pen = avoided_penalty(&gs, &ms);
            if av_pen > 0.0 {
                return None;
            }
            let ak = canonical_artist_key(&t.artist);
            let a_aff = artist_aff.get(&ak).copied().unwrap_or(0.0).max(0.0);
            let ver = version_affinity(t, &req.version_scores);
            let ver_w = if is_familiar { 0.35 } else { 0.85 };
            let sc = gm * if is_familiar { 1.65 } else { 1.60 }
                + if is_direct { 0.30 } else { 0.0 }
                + a_aff * if is_familiar { 0.45 } else { 0.35 }
                + e_coh
                + ver * ver_w
                + daily_jitter(date_key, &mix_id, &sk) * 0.8
                - misfits.penalty(&genre_place, &sk);
            (sc.is_finite() && sc > 0.4).then(|| (t.clone(), sc))
        };

        let mut fam_scored: Vec<(Track, f32)> = familiar
            .iter()
            .filter_map(|t| score_genre_track(t, true))
            .collect();
        fam_scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.id.cmp(&b.0.id)));

        let mut fresh_scored: Vec<(Track, f32)> = fresh
            .iter()
            .filter(not_chart)
            .filter_map(|t| score_genre_track(t, false))
            .collect();
        fresh_scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.id.cmp(&b.0.id)));

        let mut combined: Vec<Track> = Vec::new();
        let mut fi = fam_scored.into_iter().map(|(t, _)| t);
        let mut ni = fresh_scored.into_iter().map(|(t, _)| t);
        for _ in 0..24 {
            if let Some(t) = fi.next() { combined.push(t); }
            if let Some(t) = ni.next() { combined.push(t); }
        }
        let tracks = spread_mix_artists(combined, 3, 20);
        if tracks.len() < 3 {
            continue;
        }
        // Require a real core of direct matches (exact or subgenre) so a single
        // artist or loose neighbor can never spawn a phantom genre mix.
        let mut direct_tracks = 0usize;
        let mut direct_artists: HashSet<String> = HashSet::new();
        for t in &tracks {
            if mix_genre_fit(&genres_of(t), &genre).1 {
                direct_tracks += 1;
                direct_artists.insert(canonical_artist_key(&t.artist));
            }
        }
        if direct_tracks < 2.max(tracks.len().div_ceil(3)) {
            continue;
        }
        if tracks.len() >= 6 && direct_artists.len() < 2 {
            continue;
        }
        for t in &tracks {
            used_globally.insert(canonical_song_key(&t.title, &t.artist));
        }
        chosen_genres.push(genre.clone());
        cluster_idx += 1;
        let subtitle = mix_subtitle(&tracks, Some(&genre));
        let hue = (fnv1a(&genre) % 360) as u16;
        mixes.push(DailyMix {
            id: mix_id,
            kind: "genre".to_string(),
            title: format!("Daily Mix {cluster_idx}"),
            subtitle,
            tags: vec![genre],
            accent_hue: hue,
            tracks,
        });
    }

    // 3. Time-of-Day Mix.
    {
        let bi = hour_bucket_index(req.session.hour);
        let (slug, title, hue) = match bi {
            0 => ("morning", "Morning Mix", 36u16),
            1 => ("afternoon", "Afternoon Mix", 198u16),
            2 => ("evening", "Evening Mix", 278u16),
            _ => ("night", "Late Night Mix", 242u16),
        };
        let mix_id = format!("daily-time-{slug}");
        let aligned = bucket_aligned_moods(req.session.hour, req.session.is_weekend);
        let mut scored: Vec<(Track, f32)> = familiar
            .iter()
            .chain(fresh.iter().filter(not_chart))
            .filter(|t| fits(&time_place, t))
            .map(|t| {
                let gs = genres_of(t);
                let ms = moods_of(t);
                let hits = ms.iter().filter(|m| aligned.contains(&m.as_str())).count() as f32;
                let tag_aff = soft_tag_vector_affinity(&gs, &ms, user_genres, user_moods);
                let sk = canonical_song_key(&t.title, &t.artist);
                (
                    t.clone(),
                    hits * 0.7
                        + tag_aff * 0.8
                        + version_affinity(t, &req.version_scores) * 0.65
                        - avoided_penalty(&gs, &ms)
                        + daily_jitter(date_key, &mix_id, &sk)
                        - misfits.penalty(&time_place, &sk),
                )
            })
            .collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        let tracks = spread_mix_artists(scored.into_iter().map(|(t, _)| t).collect(), 2, 18);
        if tracks.len() >= 3 {
            mixes.push(DailyMix {
                id: mix_id,
                kind: "time".to_string(),
                title: title.to_string(),
                subtitle: mix_subtitle(&tracks, None),
                tags: aligned.iter().take(2).map(|s| (*s).to_string()).collect(),
                accent_hue: hue,
                tracks,
            });
        }
    }

    // 4. Discovery Mix (strictly fresh, guided by collaborative filtering).
    {
        let mix_id = "daily-discovery".to_string();
        let collab_map: HashMap<String, f32> = collab
            .recommendations
            .iter()
            .map(|r| (canonical_artist_key(&r.artist), r.score.clamp(0.0, 2.5) * collab_trust))
            .collect();
        let mut scored: Vec<(Track, f32)> = fresh
            .iter()
            .filter(|t| !known.contains(&canonical_song_key(&t.title, &t.artist)) && fits(&discovery_place, t))
            .map(|t| {
                let ak = canonical_artist_key(&t.artist);
                let gs = genres_of(t);
                let ms = moods_of(t);
                let cb = collab_map.get(&ak).copied().unwrap_or(0.0);
                let tag_aff = soft_tag_vector_affinity(&gs, &ms, user_genres, user_moods);
                let sk = canonical_song_key(&t.title, &t.artist);
                (
                    t.clone(),
                    0.7
                        + cb * 0.9
                        + tag_aff * 0.85
                        + version_affinity(t, &req.version_scores) * 0.85
                        - avoided_penalty(&gs, &ms)
                        + daily_jitter(date_key, &mix_id, &sk)
                        - misfits.penalty(&discovery_place, &sk),
                )
            })
            .collect();
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        let tracks = spread_mix_artists(scored.into_iter().map(|(t, _)| t).collect(), 2, 18);
        if tracks.len() >= 3 {
            mixes.push(DailyMix {
                id: mix_id,
                kind: "discovery".to_string(),
                title: "Discovery Mix".to_string(),
                subtitle: mix_subtitle(&tracks, None),
                tags: vec!["Fresh".to_string()],
                accent_hue: 325,
                tracks,
            });
        }
    }

    mixes
}
