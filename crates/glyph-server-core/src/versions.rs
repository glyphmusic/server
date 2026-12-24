//! Server-side resolution and shared caching of official slowed / super slowed /
//! ultra slowed / sped up versions of a song, plus listener pick consensus.
//!
//! Results are cached under a normalized artist+title key (`versions:v1:...`)
//! in `Services::cache` so every listener gets cached versions immediately
//! without re-querying providers. When a listener picks a version, that choice
//! is recorded (deduplicated per voter) so community-preferred versions rank
//! first and persist in the server cache.

use crate::cache::{self, DAY};
use crate::error::ApiErr;
use crate::merge::{normalize_artist, normalize_title, plain_words};
use crate::search::search_provider;
use crate::traits::{RateDecision, Services};
use glyph_protocol::{ProviderId, Track};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const FOUND_TTL_S: u64 = 30 * DAY;
const NONE_TTL_S: u64 = 7 * DAY;
const VOTER_TTL_S: u64 = 30 * DAY;
const RESOLVE_PER_HOUR: u32 = 180;
const PICK_PER_HOUR: u32 = 120;
const MAX_VERSIONS: usize = 8;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VersionEntry {
    pub label: String,
    /// `"slowed"` or `"sped_up"`.
    pub kind: String,
    pub track: Track,
    #[serde(default)]
    pub picks: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedVersions {
    versions: Vec<VersionEntry>,
    checked: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ResolveRequest {
    pub track: Track,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResolveResponse {
    pub versions: Vec<VersionEntry>,
    pub cached: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PickRequest {
    pub base: Track,
    pub version: Track,
    pub label: String,
    pub kind: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PickResponse {
    pub ok: bool,
    pub versions: Vec<VersionEntry>,
}

/// Strips trailing `(Slowed)`, `- Super Slowed`, `(Sped Up)`, etc.
pub fn strip_variant_suffix(title: &str) -> String {
    let mut s = title.trim().to_string();
    let suffixes = [
        "ultra slowed",
        "super slowed",
        "slowed + reverb",
        "slowed & reverb",
        "slowed",
        "sped up",
        "speed up",
        "nightcore",
    ];
    loop {
        let lower = s.to_ascii_lowercase();
        let mut trimmed = None;
        for suf in suffixes {
            for (open, close) in [("(", ")"), ("[", "]")] {
                let pat = format!("{open}{suf}{close}");
                if lower.ends_with(&pat) {
                    trimmed = Some(s[..s.len() - pat.len()].trim_end().trim_end_matches('-').trim().to_string());
                    break;
                }
            }
            if trimmed.is_some() {
                break;
            }
            let dash_pat = format!("- {suf}");
            if lower.ends_with(&dash_pat) {
                trimmed = Some(s[..s.len() - dash_pat.len()].trim().to_string());
                break;
            }
        }
        if let Some(next) = trimmed {
            if !next.is_empty() && next.len() < s.len() {
                s = next;
                continue;
            }
        }
        break;
    }
    s
}

fn main_artist(artist: &str) -> &str {
    // ASCII only: full lowercasing changes the length of some letters ("İ").
    let lower = artist.to_ascii_lowercase();
    let mut end = artist.len();
    for sep in [",", " & ", " and ", " feat", " ft.", " x ", " / "] {
        if let Some(i) = lower.find(sep) {
            end = end.min(i);
        }
    }
    artist[..end].trim()
}

pub fn song_key(t: &Track) -> Option<String> {
    let artist = plain_words(&normalize_artist(main_artist(&t.artist)));
    let base_title = strip_variant_suffix(&t.title);
    let title = plain_words(&normalize_title(&base_title));
    (!artist.is_empty() && !title.is_empty()).then(|| format!("versions:v1:{artist}:{title}"))
}

fn voter_hash(voter: &str) -> String {
    Sha256::digest(voter.as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect()
}

fn classify_variant(title: &str) -> Option<(&'static str, &'static str, u8)> {
    let low = title.to_lowercase();
    if low.contains("ultra slowed") {
        return Some(("slowed", "Ultra Slowed", 3));
    }
    if low.contains("super slowed") {
        return Some(("slowed", "Super Slowed", 2));
    }
    if low.contains("slowed") {
        return Some(("slowed", "Slowed", 1));
    }
    if low.contains("sped up") || low.contains("speed up") {
        return Some(("sped_up", "Sped Up", 4));
    }
    if low.contains("nightcore") {
        return Some(("sped_up", "Nightcore", 5));
    }
    None
}

fn label_rank(label: &str) -> u8 {
    match label.to_lowercase().as_str() {
        "slowed" => 1,
        "super slowed" => 2,
        "ultra slowed" => 3,
        "sped up" => 4,
        "nightcore" => 5,
        _ => 9,
    }
}

fn sort_versions(versions: &mut [VersionEntry]) {
    versions.sort_by(|a, b| {
        b.picks
            .cmp(&a.picks)
            .then_with(|| label_rank(&a.label).cmp(&label_rank(&b.label)))
    });
}

fn matches_base(base_title: &str, base_artist: &str, cand: &Track) -> bool {
    let want_t = plain_words(&normalize_title(base_title));
    let want_a = plain_words(&normalize_artist(base_artist));
    if want_t.is_empty() || want_a.is_empty() {
        return false;
    }
    let cand_t = plain_words(&normalize_title(&strip_variant_suffix(&cand.title)));
    let cand_a = plain_words(&normalize_artist(&cand.artist));
    let title_ok = cand_t == want_t || cand_t.contains(&want_t) || want_t.contains(&cand_t);
    let artist_ok = cand_a.contains(&want_a) || want_a.contains(&cand_a);
    title_ok && artist_ok
}

fn fresh(entry: &CachedVersions, now: u64) -> bool {
    let ttl = if entry.versions.is_empty() { NONE_TTL_S } else { FOUND_TTL_S };
    entry.checked + ttl > now
}

/// Resolves official slowed / sped up versions for a song, serving from
/// server cache when available and populating the cache on miss.
pub async fn resolve(svc: &Services, voter: &str, req: ResolveRequest) -> Result<ResolveResponse, ApiErr> {
    let Some(key) = song_key(&req.track) else {
        return Ok(ResolveResponse { versions: Vec::new(), cached: false });
    };
    let now = svc.rt.now_ms() / 1000;
    if let Some(mut entry) = cache::get_json::<CachedVersions>(svc.cache.as_ref(), &key).await {
        if fresh(&entry, now) {
            sort_versions(&mut entry.versions);
            return Ok(ResolveResponse { versions: entry.versions, cached: true });
        }
    }

    let rate_key = format!("versions:resolve:{}", voter_hash(voter));
    if let RateDecision::Limited { retry_after_s } = svc.limiter.check(&rate_key, RESOLVE_PER_HOUR, 3600).await {
        return Err(ApiErr::rate_limited(retry_after_s));
    }

    let base_title = strip_variant_suffix(&req.track.title);
    let artist = main_artist(&req.track.artist);
    let mut found: Vec<VersionEntry> = Vec::new();
    let mut seen_labels = std::collections::HashSet::<String>::new();

    for suffix in ["slowed", "sped up"] {
        let query = format!("{base_title} {artist} {suffix}");
        // Try Deezer first (clean official releases), then YouTube as fallback.
        for provider in [ProviderId::Deezer, ProviderId::YouTube] {
            let Ok(hits) = search_provider(svc, provider, &query).await else { continue };
            for hit in hits.into_iter().take(12) {
                let tr = hit.track;
                if tr.id == req.track.id && tr.source == req.track.source {
                    continue;
                }
                let Some((kind, label, _)) = classify_variant(&tr.title) else { continue };
                if !matches_base(&base_title, artist, &tr) {
                    continue;
                }
                if seen_labels.insert(label.to_string()) {
                    found.push(VersionEntry {
                        label: label.to_string(),
                        kind: kind.to_string(),
                        track: tr,
                        picks: 0,
                    });
                }
                if found.len() >= MAX_VERSIONS {
                    break;
                }
            }
            if found.iter().any(|v| v.kind == if suffix == "slowed" { "slowed" } else { "sped_up" }) {
                break;
            }
        }
    }

    sort_versions(&mut found);
    let ttl = if found.is_empty() { NONE_TTL_S } else { FOUND_TTL_S };
    let entry = CachedVersions { versions: found.clone(), checked: now };
    cache::put_json(svc.cache.as_ref(), &key, &entry, ttl).await;

    Ok(ResolveResponse { versions: found, cached: false })
}

/// Records a listener's choice of an official version for a song in the server
/// cache so it is shared with other listeners and ranked higher.
pub async fn pick(svc: &Services, voter: &str, req: PickRequest) -> Result<PickResponse, ApiErr> {
    let Some(key) = song_key(&req.base) else {
        return Err(ApiErr::bad_request("invalid base track"));
    };
    let kind = match req.kind.as_str() {
        "slowed" | "sped_up" => req.kind.clone(),
        _ => return Err(ApiErr::bad_request("invalid version kind")),
    };
    let label = req.label.trim().chars().take(32).collect::<String>();
    if label.is_empty() || req.version.id.trim().is_empty() {
        return Err(ApiErr::bad_request("invalid version"));
    }

    let vh = voter_hash(voter);
    let rate_key = format!("versions:pick:{vh}");
    if let RateDecision::Limited { retry_after_s } = svc.limiter.check(&rate_key, PICK_PER_HOUR, 3600).await {
        return Err(ApiErr::rate_limited(retry_after_s));
    }

    let now = svc.rt.now_ms() / 1000;
    let mut entry = cache::get_json::<CachedVersions>(svc.cache.as_ref(), &key)
        .await
        .unwrap_or(CachedVersions { versions: Vec::new(), checked: now });

    // Deduplicate votes per voter + song + version id.
    let vote_key = format!("versions:vote:{vh}:{key}:{:?}:{}", req.version.source, req.version.id);
    let already_voted = cache::get_json::<bool>(svc.cache.as_ref(), &vote_key).await.unwrap_or(false);

    if let Some(existing) = entry
        .versions
        .iter_mut()
        .find(|v| v.track.id == req.version.id && v.track.source == req.version.source)
    {
        if !already_voted {
            existing.picks = existing.picks.saturating_add(1);
        }
    } else if entry.versions.len() < MAX_VERSIONS {
        entry.versions.push(VersionEntry {
            label,
            kind,
            track: req.version,
            picks: 1,
        });
    }

    if !already_voted {
        cache::put_json(svc.cache.as_ref(), &vote_key, &true, VOTER_TTL_S).await;
    }

    entry.checked = now;
    sort_versions(&mut entry.versions);
    cache::put_json(svc.cache.as_ref(), &key, &entry, FOUND_TTL_S).await;

    Ok(PickResponse { ok: true, versions: entry.versions })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_suffix_and_classify_variants() {
        assert_eq!(strip_variant_suffix("pyro - slowed"), "pyro");
        assert_eq!(strip_variant_suffix("pyro - super slowed"), "pyro");
        assert_eq!(strip_variant_suffix("ФРУКТОВЫЙ 2.0 (Ultra Slowed)"), "ФРУКТОВЫЙ 2.0");
        assert_eq!(strip_variant_suffix("Song (Sped Up)"), "Song");
        assert_eq!(strip_variant_suffix("Normal Song"), "Normal Song");
        assert_eq!(classify_variant("pyro - slowed").map(|x| (x.0, x.1)), Some(("slowed", "Slowed")));
        assert_eq!(classify_variant("pyro - super slowed").map(|x| (x.0, x.1)), Some(("slowed", "Super Slowed")));
        assert_eq!(classify_variant("pyro (Ultra Slowed)").map(|x| (x.0, x.1)), Some(("slowed", "Ultra Slowed")));
        assert_eq!(classify_variant("pyro (Sped Up)").map(|x| (x.0, x.1)), Some(("sped_up", "Sped Up")));
    }
}
