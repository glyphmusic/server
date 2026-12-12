//! Listening intent from the active session, recent searches and time of day.

use super::canonical_artist_key;
use crate::merge::plain_words;
use glyph_protocol::taste::{
    mood_energy_valence, ArtistTags, InferredIntent, ListeningMode, SessionEventContext,
    SessionEventOutcome, TastePurpose, TasteRecommendRequest,
};
use std::collections::{HashMap, HashSet};

pub(super) fn hour_bucket_index(hour: u8) -> usize {
    match hour % 24 {
        5..=10 => 0,  // Morning
        11..=16 => 1, // Afternoon
        17..=21 => 2, // Evening
        _ => 3,       // Night
    }
}

pub(super) fn bucket_aligned_moods(hour: u8, is_weekend: bool) -> &'static [&'static str] {
    match (hour_bucket_index(hour), is_weekend) {
        (0, false) => &["Warm", "Focus", "Upbeat", "Chill"],
        (0, true) => &["Warm", "Chill", "Upbeat", "Nostalgic"],
        (1, false) => &["Focus", "Energetic", "Groovy", "Upbeat"],
        (1, true) => &["Upbeat", "Groovy", "Energetic", "Warm"],
        (2, false) => &["Chill", "Warm", "Nostalgic", "Dreamy"],
        (2, true) => &["Groovy", "Energetic", "Upbeat", "Late Night"],
        (3, false) => &["Late Night", "Atmospheric", "Dreamy", "Chill"],
        (3, true) => &["Late Night", "Groovy", "Dark", "Atmospheric"],
        _ => &["Chill", "Warm"],
    }
}

pub(super) struct SessionAnalysis {
    pub(super) intent: InferredIntent,
    pub(super) session_genres: HashMap<String, f32>,
    pub(super) session_moods: HashMap<String, f32>,
    pub(super) repelled_artists: HashSet<String>,
    pub(super) repelled_genres: HashSet<String>,
    pub(super) repelled_moods: HashSet<String>,
    pub(super) dive_artists: HashSet<String>,
}

/// Infers real-time listening intention (`InferredIntent`) and active session
/// attraction/repulsion vectors from recent session events, search intent,
/// long-term taste, and time-of-day.
pub(super) fn analyze_session_intent(
    req: &TasteRecommendRequest,
    tags_by_artist: &HashMap<String, ArtistTags>,
    user_genres: &HashMap<String, f32>,
    user_moods: &HashMap<String, f32>,
) -> SessionAnalysis {
    let mut sess_genres: HashMap<String, f32> = HashMap::new();
    let mut sess_moods: HashMap<String, f32> = HashMap::new();
    let mut repelled_artists: HashSet<String> = HashSet::new();
    let mut repelled_genres: HashSet<String> = HashSet::new();
    let mut repelled_moods: HashSet<String> = HashSet::new();
    let mut recent_pos_events: Vec<(String, String)> = Vec::new();
    let mut early_skips_recent = 0u32;
    let mut completions_recent = 0u32;
    let mut replays_or_likes = 0u32;
    let mut library_events = 0u32;
    let mut discovery_events = 0u32;
    let mut total_recent = 0u32;

    for (idx, ev) in req.session.recent_events.iter().take(16).enumerate() {
        let decay = 0.5f32.powf(ev.age_mins as f32 / 45.0).clamp(0.15, 1.0);
        let ak = canonical_artist_key(&ev.artist);
        let tk = plain_words(&ev.title);
        let is_lib = ev.context == SessionEventContext::Library;
        let is_disc = matches!(ev.context, SessionEventContext::Radio | SessionEventContext::Search);
        if ev.age_mins <= 90 {
            total_recent += 1;
            if is_lib {
                library_events += 1;
            }
            if is_disc {
                discovery_events += 1;
            }
        }
        let delta = match ev.outcome {
            SessionEventOutcome::Replayed => {
                replays_or_likes += 1;
                completions_recent += 1;
                if !ak.is_empty() { recent_pos_events.push((ak.clone(), tk)); }
                2.4 * decay
            }
            SessionEventOutcome::Liked => {
                replays_or_likes += 1;
                if !ak.is_empty() { recent_pos_events.push((ak.clone(), tk)); }
                2.2 * decay
            }
            SessionEventOutcome::Queued => {
                if !ak.is_empty() { recent_pos_events.push((ak.clone(), tk)); }
                1.7 * decay
            }
            SessionEventOutcome::Completed => {
                completions_recent += 1;
                if !ak.is_empty() { recent_pos_events.push((ak.clone(), tk)); }
                1.4 * decay
            }
            SessionEventOutcome::Played => {
                if !ak.is_empty() { recent_pos_events.push((ak.clone(), tk)); }
                0.85 * decay
            }
            SessionEventOutcome::SkippedMid => {
                if ev.age_mins <= 30 && !ak.is_empty() {
                    repelled_artists.insert(ak.clone());
                }
                if is_lib { -0.25 * decay } else { -0.55 * decay }
            }
            SessionEventOutcome::SkippedEarly => {
                if idx < 4 && ev.age_mins <= 20 {
                    early_skips_recent += 1;
                }
                if ev.age_mins <= 35 && !ak.is_empty() {
                    repelled_artists.insert(ak.clone());
                }
                if is_lib { -0.55 * decay } else { -1.45 * decay }
            }
            SessionEventOutcome::Unliked => -1.1 * decay,
        };

        if let Some(meta) = tags_by_artist.get(&ak) {
            for (i, g) in meta.genres.iter().enumerate() {
                let w = 1.0 / (1.0 + i as f32 * 0.35);
                *sess_genres.entry(g.clone()).or_default() += delta * w;
                if matches!(ev.outcome, SessionEventOutcome::SkippedEarly) && ev.age_mins <= 25 && i < 2 {
                    repelled_genres.insert(g.clone());
                }
            }
            for (i, m) in meta.moods.iter().enumerate() {
                let w = 1.0 / (1.0 + i as f32 * 0.35);
                *sess_moods.entry(m.clone()).or_default() += delta * w;
                if matches!(ev.outcome, SessionEventOutcome::SkippedEarly) && ev.age_mins <= 25 && i < 2 {
                    repelled_moods.insert(m.clone());
                }
            }
        }
    }

    // Explicit recent search query intent directly steers session genres & moods.
    for g in &req.session.query_genres {
        *sess_genres.entry(g.clone()).or_default() += 1.65;
        repelled_genres.remove(g);
    }
    for m in &req.session.query_moods {
        *sess_moods.entry(m.clone()).or_default() += 1.65;
        repelled_moods.remove(m);
    }

    // Remove any genre/mood from repulsion if the user actively enjoyed it more than they skipped it.
    repelled_genres.retain(|g| sess_genres.get(g).copied().unwrap_or(0.0) <= 0.1);
    repelled_moods.retain(|m| sess_moods.get(m).copied().unwrap_or(0.0) <= 0.1);

    // Detect Artist Dive: >= 3 of last 5 positive plays from an artist across >= 2 distinct tracks.
    let last5: Vec<&(String, String)> = recent_pos_events.iter().take(5).collect();
    let mut artist_counts: HashMap<&String, usize> = HashMap::new();
    let mut artist_titles: HashMap<&String, HashSet<&String>> = HashMap::new();
    for (a, tk) in &last5 {
        *artist_counts.entry(a).or_default() += 1;
        artist_titles.entry(a).or_default().insert(tk);
    }
    let mut top_dive: Vec<(&String, usize)> = artist_counts
        .into_iter()
        .filter(|(a, c)| *c >= 3 && artist_titles.get(a).is_some_and(|s| s.len() >= 2))
        .collect();
    top_dive.sort_by(|a, b| b.1.cmp(&a.1));
    let dive_artists: HashSet<String> = if last5.len() >= 3 && !top_dive.is_empty() {
        top_dive.iter().take(2).map(|(a, _)| (*a).clone()).collect()
    } else {
        HashSet::new()
    };

    // Detect Vibe Reset (consecutive rapid skips).
    let vibe_pivot = req.session.recent_skip_streak >= 2 || early_skips_recent >= 2;

    // Compute active session energy from positive moods (or time-of-day prior).
    let time_moods = bucket_aligned_moods(req.session.hour, req.session.is_weekend);
    let mut e_sum = 0.0f32;
    let mut e_w = 0.0f32;
    for (m, &v) in &sess_moods {
        if v > 0.1 {
            let (e, _) = mood_energy_valence(m);
            e_sum += e * v;
            e_w += v;
        }
    }
    let prior_e: f32 = time_moods
        .iter()
        .map(|m| mood_energy_valence(m).0)
        .sum::<f32>()
        / (time_moods.len().max(1) as f32);
    let mut energy = if e_w > 0.0 {
        (e_sum / e_w) * 0.78 + prior_e * 0.22
    } else {
        prior_e
    };

    // If vibe_pivot is triggered, deliberately shift target energy away from the skipped cluster.
    if vibe_pivot && !repelled_moods.is_empty() {
        let rep_e: f32 = repelled_moods
            .iter()
            .map(|m| mood_energy_valence(m).0)
            .sum::<f32>()
            / repelled_moods.len() as f32;
        energy = if rep_e >= 0.55 {
            (energy * 0.4 + 0.30).clamp(0.18, 0.55)
        } else {
            (energy * 0.4 + 0.68).clamp(0.50, 0.85)
        };
    }

    let focus_cues = ["Focus"];
    let focus_genres_set = ["Lo-Fi", "Ambient", "Classical", "Instrumental", "Soundtrack"];
    let has_focus_vibe = sess_moods
        .iter()
        .any(|(m, &v)| v > 0.6 && focus_cues.contains(&m.as_str()))
        || sess_genres
            .iter()
            .any(|(g, &v)| v > 0.6 && focus_genres_set.contains(&g.as_str()));

    let distinct_recent = recent_pos_events.iter().take(6).map(|(a, _)| a).collect::<HashSet<_>>().len();
    let mode = if vibe_pivot {
        ListeningMode::VibeReset
    } else if !dive_artists.is_empty() && early_skips_recent == 0 {
        ListeningMode::ArtistDive
    } else if replays_or_likes >= 2 {
        ListeningMode::Comfort
    } else if has_focus_vibe && completions_recent >= 2 && early_skips_recent == 0 {
        ListeningMode::DeepFocus
    } else if total_recent >= 3 && library_events * 10 >= total_recent * 7 && early_skips_recent == 0 {
        ListeningMode::Comfort
    } else if req.purpose == TastePurpose::Discovery
        || (total_recent >= 2 && discovery_events * 2 >= total_recent)
        || (distinct_recent >= 4 && req.variety_preference >= 0.55)
    {
        ListeningMode::Discovery
    } else if energy >= 0.72 && e_w >= 1.0 {
        ListeningMode::HighEnergy
    } else if (req.session.hour >= 22 || req.session.hour <= 4) && energy <= 0.46 {
        ListeningMode::LateNightWindDown
    } else {
        ListeningMode::Balanced
    };

    // Calibrate exploration vs comfort balance (0 = comfort, 1 = high discovery).
    let base_nov = req.variety_preference.clamp(0.15, 0.85);
    let novelty = match mode {
        ListeningMode::Discovery => (base_nov + 0.25).clamp(0.55, 0.95),
        ListeningMode::Comfort => (base_nov - 0.28).clamp(0.10, 0.45),
        ListeningMode::DeepFocus => (base_nov - 0.15).clamp(0.20, 0.55),
        ListeningMode::ArtistDive => (base_nov - 0.10).clamp(0.25, 0.60),
        ListeningMode::VibeReset => 0.62,
        ListeningMode::HighEnergy | ListeningMode::LateNightWindDown | ListeningMode::Balanced => base_nov,
    };

    // Pick top focus genres & moods (fall back to non-repelled long-term favorites if session is fresh or pivoting).
    let mut focus_g: Vec<(String, f32)> = sess_genres
        .iter()
        .filter(|(g, v)| **v > 0.2 && !repelled_genres.contains(*g))
        .map(|(g, v)| (g.clone(), *v))
        .collect();
    if focus_g.is_empty() || vibe_pivot {
        for (g, &s) in user_genres {
            if s > 0.25 && !repelled_genres.contains(g) && !focus_g.iter().any(|(x, _)| x == g) {
                focus_g.push((g.clone(), s * 0.8));
            }
        }
    }
    focus_g.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let focus_genres: Vec<String> = focus_g.into_iter().take(3).map(|(g, _)| g).collect();

    let mut focus_m: Vec<(String, f32)> = sess_moods
        .iter()
        .filter(|(m, v)| **v > 0.2 && !repelled_moods.contains(*m))
        .map(|(m, v)| (m.clone(), *v))
        .collect();
    if focus_m.is_empty() || vibe_pivot {
        for (m, &s) in user_moods {
            if s > 0.25 && !repelled_moods.contains(m) && !focus_m.iter().any(|(x, _)| x == m) {
                focus_m.push((m.clone(), s * 0.8));
            }
        }
    }
    if focus_m.is_empty() {
        for &m in time_moods.iter().take(2) {
            focus_m.push((m.to_string(), 0.5));
        }
    }
    focus_m.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let focus_moods: Vec<String> = focus_m.into_iter().take(3).map(|(m, _)| m).collect();

    let intent = InferredIntent {
        mode,
        focus_genres,
        focus_moods,
        energy: energy.clamp(0.0, 1.0),
        novelty,
        vibe_pivot,
    };

    SessionAnalysis {
        intent,
        session_genres: sess_genres,
        session_moods: sess_moods,
        repelled_artists,
        repelled_genres,
        repelled_moods,
        dive_artists,
    }
}
