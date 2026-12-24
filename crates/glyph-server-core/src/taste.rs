//! Server-side music taste & intent engine (default-on, with strict client-side
//! local-only opt-out):
//! - `POST /v1/taste/tags`: shared 30-day cache of canonical genres, moods, eras,
//!   and related artists (Last.fm `artist.getTopTags`/`artist.getSimilar` + Deezer
//!   genres/related + built-in cold-start fallback).
//! - `POST /v1/taste/collab`: hub-demoted cosine/PMI item-item collaborative
//!   filtering with session-transition edges, negative contrasting, multi-seed
//!   consensus, and genre-bridged related-artist blending.
//! - `POST /v1/taste/recommend`: unified server-first recommendation & Daily Mix
//!   engine for Home, Radio/Autoplay, and Discovery. Infers real-time user
//!   intention (Discovery, Comfort, DeepFocus, ArtistDive, VibeReset with
//!   skip-streak pivot, HighEnergy, LateNightWindDown), retrieves multi-channel
//!   cached candidates, ranks with multi-objective scoring + MMR diversity
//!   re-ranking, and builds deterministic Daily Mixes.
//! - `GET /v1/taste/onboarding`: genre-diverse starter artists and songs.
//! - `POST /v1/taste/theme`: songs for a searched theme ("hip hop", "chill"),
//!   cached once for everyone, plus an optional personal theme mix cached per user.

mod catalog;
mod collaborative;
mod intent;
mod misfits;
mod mixes;
mod onboarding;
mod recommendations;
mod themes;

pub use catalog::{lookup_artist_tags, tags_batch};
pub use collaborative::collab;
pub use onboarding::onboarding_catalog;
pub use recommendations::recommend;
pub use themes::theme;

use crate::merge::{normalize_artist, normalize_title, plain_words};
use glyph_protocol::taste::{genre_similarity, mood_similarity};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

const MAX_POSITIVE_SIGNALS: usize = 40;
const MAX_NEGATIVE_SIGNALS: usize = 40;
const MAX_AVOIDED_TAGS: usize = 30;

fn canonical_artist_key(name: &str) -> String {
    let n = normalize_artist(name);
    if !n.is_empty() {
        n
    } else {
        plain_words(name)
    }
}

fn canonical_song_key(title: &str, artist: &str) -> String {
    format!("{}|{}", normalize_title(title), canonical_artist_key(artist))
}

/// Words that only name a version of a song ("Slowed", "Hardstyle", "Edit").
const VERSION_WORDS: &[&str] = &[
    "slowed", "reverb", "sped", "up", "viral", "ultra", "super", "hardstyle", "nightcore", "remix",
    "edit", "version", "deep", "bass", "boosted", "phonk", "extended", "radio", "mix", "remastered",
    "instrumental", "acoustic", "live",
];

/// A song key that is the same for all versions of a song (normal, slowed,
/// "viral slowed", hardstyle, an edit), so a mix shows only one of them.
fn base_song_key(title: &str, artist: &str) -> String {
    let mut t = title;
    for sep in ['(', '[', '{'] {
        if let Some(i) = t.find(sep) {
            if i > 0 {
                t = &t[..i];
            }
        }
    }
    if let Some(i) = t.find(" - ") {
        if i > 0 {
            t = &t[..i];
        }
    }
    let mut words: Vec<&str> = Vec::new();
    let plain = plain_words(t);
    for w in plain.split_whitespace() {
        words.push(w);
    }
    while words.len() > 1 && words.last().is_some_and(|w| VERSION_WORDS.contains(w)) {
        words.pop();
    }
    let base = if words.is_empty() { normalize_title(title) } else { words.join(" ") };
    format!("{base}|{}", canonical_artist_key(&primary_artist_display(artist)))
}

fn primary_artist_display(credit: &str) -> String {
    let mut best = credit.trim();
    for sep in [" feat. ", " feat ", " ft. ", " ft ", " featuring ", " x ", " × ", ";"] {
        // ASCII only: full lowercasing changes the length of some letters ("İ").
        if let Some(i) = best.to_ascii_lowercase().find(sep) {
            best = best[..i].trim();
        }
    }
    if let Some(i) = best.find(',') {
        let rest = best[i..].to_lowercase();
        if !rest.starts_with(", the creator") {
            best = best[..i].trim();
        }
    }
    if best.is_empty() {
        credit.trim().to_string()
    } else {
        best.to_string()
    }
}

fn voter_hash(voter: &str) -> String {
    Sha256::digest(voter.as_bytes())
        .iter()
        .take(12)
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn daily_jitter(date_key: &str, salt: &str, key: &str) -> f32 {
    let h = fnv1a(&format!("{date_key}|{salt}|{key}"));
    ((h % 1000) as f32 / 1000.0) * 0.28
}

/// Soft genre + mood affinity in `-1.0..=1.0` using canonical genre-family & mood similarity,
/// normalized over all candidate tags so unrelated tracks cannot score high from one incidental mood.
fn soft_tag_vector_affinity(
    cand_genres: &[String],
    cand_moods: &[String],
    user_genres: &HashMap<String, f32>,
    user_moods: &HashMap<String, f32>,
) -> f32 {
    let mut sum = 0.0f32;
    let mut total_w = 0.0f32;
    if !user_genres.is_empty() {
        for cg in cand_genres {
            total_w += 1.0;
            let mut best_sim = 0.0f32;
            let mut best_score = 0.0f32;
            for (ug, &us) in user_genres {
                let sim = genre_similarity(cg, ug);
                if sim > best_sim {
                    best_sim = sim;
                    best_score = us;
                }
            }
            // A neighbouring genre counts less than the same one (sim², not sim):
            // otherwise wide hub genres like Electronic, which border almost
            // everything, would pull every taste towards them.
            if best_sim >= 0.55 {
                // Sharing only "Electronic" or "Pop" says little, too.
                let w = match (best_sim >= 0.999, cg.as_str()) {
                    (true, "Electronic" | "Dance" | "EDM" | "Pop" | "Rock" | "Alternative" | "Indie") => 0.7,
                    (true, _) => 1.0,
                    _ => best_sim * best_sim,
                };
                sum += best_score * w;
            }
        }
    }
    if !user_moods.is_empty() {
        for cm in cand_moods {
            total_w += 0.45;
            let mut best_sim = 0.0f32;
            let mut best_score = 0.0f32;
            for (um, &us) in user_moods {
                let sim = mood_similarity(cm, um);
                if sim > best_sim {
                    best_sim = sim;
                    best_score = us;
                }
            }
            if best_sim >= 0.55 {
                sum += best_score * best_sim * 0.45;
            }
        }
    }
    if total_w > 0.0 {
        (sum / total_w).clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests;
