//! Shared spatial-audio facts: which songs have a real 5.1 / 7.1 version.
//!
//! The server does the search itself (r-dlp or yt-dlp, here or on the
//! companion) and
//! keeps the answer, so every listener gets the result at once instead of
//! searching YouTube again. Only ids and channel counts are stored, never
//! audio, and only a real multichannel AAC-LC stream counts. A client still
//! checks the stream before playing it, so a stale or wrong id only means it
//! falls back to stereo.
//!
//! The check is paced: one YouTube call at a time with a pause in between,
//! and a time budget per request, so a page of songs never becomes a burst.

use crate::cache::{self, DAY};
use crate::error::ApiErr;
use crate::merge::{normalize_artist, normalize_title, plain_words};
use crate::providers::youtube;
use crate::search::search_provider;
use crate::traits::{RateDecision, Services};
use glyph_protocol::{
    ProviderId, SpatialCheckItem, SpatialCheckRequest, SpatialCheckResponse, SpatialHint, Track, VideoId,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// A found version is trusted this long, "no surround" a bit shorter (new
/// uploads appear).
const FOUND_TTL_S: u64 = 60 * DAY;
const NONE_TTL_S: u64 = 21 * DAY;
/// Checks (requests, not songs) per install or IP per hour.
const REQUESTS_PER_HOUR: u32 = 180;
/// Most songs one request may ask about.
pub const MAX_ITEMS: usize = 8;
/// Real surround layouts start at 3; 16 is the most a container carries.
const MIN_CHANNELS: u8 = 3;
const MAX_CHANNELS: u8 = 16;
/// Pause after each YouTube call: a yt-dlp dump is a full page load, an
/// r-dlp check only one small player call.
const PACE_MS: u64 = 900;
const FAST_PACE_MS: u64 = 150;
/// Failed checks of one video before it counts as stereo (for a day).
const MAX_VIDEO_FAILS: u8 = 2;
/// Search results looked at, and how many matching uploads are checked.
const SEARCH_N: usize = 10;
const MAX_CANDIDATES: usize = 6;
/// Lengths may differ this much between the song and its 5.1 upload.
const MAX_LENGTH_DIFF_MS: u64 = 15_000;
/// After this long, the request answers what it has and leaves the rest for
/// the next one (a Worker request must not run into its own limit).
const BUDGET_MS: u64 = 12_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Entry {
    channels: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    video_id: Option<String>,
    #[serde(default)]
    alternative: bool,
    checked: u64,
}

/// Cache key of a song: normalised artist + title, the same for every client
/// whatever source the song came from.
pub fn song_key(t: &Track) -> Option<String> {
    let artist = plain_words(&normalize_artist(&t.artist));
    let title = plain_words(&normalize_title(&t.title));
    (!artist.is_empty() && !title.is_empty()).then(|| format!("spatial:v3:{artist}:{title}"))
}

fn fresh(e: &Entry, now: u64) -> bool {
    e.checked + if e.channels > 2 { FOUND_TTL_S } else { NONE_TTL_S } > now
}

fn hint(e: &Entry) -> Option<SpatialHint> {
    Some(SpatialHint {
        channels: e.channels,
        video_id: VideoId::parse(e.video_id.as_deref()?)?,
        alternative: e.alternative,
        checked: e.checked,
    })
}

fn voter_hash(voter: &str) -> String {
    Sha256::digest(voter.as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// Lower-case words of a text (letters and digits only).
fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect()
}

/// The core of a title: without "(feat. ...)", "[Remastered]", "- Live" etc.
fn core_title(title: &str) -> &str {
    let cut = title.find(['(', '[']).unwrap_or(title.len());
    let t = &title[..cut];
    t.split(" - ").next().unwrap_or(t).trim()
}

/// The first named artist ("A, B & C feat. D" -> "A").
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

/// Words in an upload title that mean a different recording or a stereo-only
/// effect / isolated stem.
const OTHER_VERSION: [&str; 16] = [
    "cover", "karaoke", "instrumental", "remix", "live", "nightcore", "slowed", "reverb",
    "sped", "acoustic", "piano", "8d", "binaural", "isolated", "stems", "acapella",
];

/// Phrases that mean only a subset of channels (not the full song).
const STEM_PHRASES: [&str; 2] = ["channels only", "surround only"];

/// Markers that an alternative upload is actually trying to be a surround mix
/// (skips ordinary stereo uploads that YouTube puts at the top of search).
const SURROUND_HINTS: [&str; 11] = [
    "5.1", "7.1", "surround", "atmos", "multichannel", "multi-channel",
    "dts", "quadraphonic", "spatial", "sacd", "dolby",
];

fn has_surround_hint(cand: &Track) -> bool {
    let title = cand.title.to_lowercase();
    let artist = cand.artist.to_lowercase();
    SURROUND_HINTS.iter().any(|h| title.contains(h) || artist.contains(h))
}

/// `true` when `cand` is plausibly the same recording as `t`.
fn same_song(t: &Track, cand: &Track) -> bool {
    let title = words(core_title(&t.title));
    let artist = words(main_artist(&t.artist));
    if title.is_empty() || artist.is_empty() {
        return false;
    }
    let cand_title = words(&cand.title);
    let cand_all: Vec<String> = cand_title.iter().cloned().chain(words(&cand.artist)).collect();
    if !title.iter().all(|w| cand_all.contains(w)) || !artist.iter().all(|w| cand_all.contains(w)) {
        return false;
    }
    let original = words(&t.title);
    if OTHER_VERSION.iter().any(|w| cand_title.iter().any(|c| c == w) && !original.iter().any(|o| o == w)) {
        return false;
    }
    let low_title = cand.title.to_lowercase();
    if STEM_PHRASES.iter().any(|p| low_title.contains(p)) {
        return false;
    }
    match (t.duration_ms, cand.duration_ms) {
        (Some(a), Some(b)) => a.abs_diff(b) <= MAX_LENGTH_DIFF_MS,
        _ => true,
    }
}

async fn pause(svc: &Services, fast: bool) {
    svc.rt.sleep(if fast { FAST_PACE_MS } else { PACE_MS }).await;
}

/// Outcome of one video check.
enum VideoProbe {
    Found(u8),
    Stereo,
    /// Network trouble, companion offline, no yt-dlp: try again later.
    Failed,
}

/// Cache key of one checked video (its channel count, 2 = stereo).
fn video_key(video_id: &str) -> String {
    format!("spatialvid:v3:{video_id}")
}

/// Channels of `video_id` when it has a multichannel stream. Each video's
/// answer is kept on its own, so a song whose check ran out of time goes on
/// where it stopped on the next request instead of starting over.
async fn channels_of(svc: &Services, video_id: &str) -> VideoProbe {
    let key = video_key(video_id);
    if let Some(channels) = cache::get_json::<u8>(&*svc.cache, &key).await {
        return if channels > 2 { VideoProbe::Found(channels) } else { VideoProbe::Stereo };
    }
    // r-dlp (here or on the companion) first; yt-dlp only where it is missing.
    let (answer, fast) = match svc.cmds.surround(video_id).await {
        Some(found) => (found.map(|c| (c > 2).then_some(c)).map_err(|_| ()), true),
        None => (youtube::surround_channels(svc, video_id).await.map_err(|_| ()), false),
    };
    let probe = match answer {
        Ok(Some(channels)) => VideoProbe::Found(channels.clamp(MIN_CHANNELS, MAX_CHANNELS)),
        Ok(None) => VideoProbe::Stereo,
        Err(_) => {
            // A video YouTube keeps refusing (age gate, removed, bot check)
            // would keep its song unfinished forever: after a second failure
            // it counts as stereo for a day.
            let fails_key = format!("spatialvid:fail:v3:{video_id}");
            let fails = cache::get_json::<u8>(&*svc.cache, &fails_key).await.unwrap_or(0) + 1;
            pause(svc, fast).await;
            if fails < MAX_VIDEO_FAILS {
                cache::put_json(&*svc.cache, &fails_key, &fails, DAY).await;
                return VideoProbe::Failed;
            }
            cache::put_json(&*svc.cache, &key, &2u8, DAY).await;
            return VideoProbe::Stereo;
        }
    };
    let (channels, ttl) = match probe {
        VideoProbe::Found(c) => (c, FOUND_TTL_S),
        _ => (2, NONE_TTL_S),
    };
    cache::put_json(&*svc.cache, &key, &channels, ttl).await;
    pause(svc, fast).await;
    probe
}

/// What one song's check found.
enum Probe {
    Found(SpatialHint),
    /// Checked: no surround version.
    None,
    /// Could not finish (network, companion, no yt-dlp): do not keep an answer.
    Failed,
}

/// Looks for a surround version of one song: its own video first, then
/// another upload ("Artist - Title 5.1 surround") that is really the same
/// recording. Stops at `deadline_ms` so one request cannot run too long.
async fn probe(svc: &Services, item: &SpatialCheckItem, now: u64, deadline_ms: u64) -> Probe {
    let out_of_time = || svc.rt.now_ms() >= deadline_ms;
    let mut failed = false;
    if let Some(video) = &item.video {
        if out_of_time() {
            return Probe::Failed;
        }
        let found = channels_of(svc, video.as_str()).await;
        match found {
            VideoProbe::Found(channels) => {
                return Probe::Found(SpatialHint { channels, video_id: video.clone(), alternative: false, checked: now });
            }
            VideoProbe::Stereo => {}
            VideoProbe::Failed => failed = true,
        }
    }
    let artist = main_artist(&item.track.artist);
    let title = core_title(&item.track.title);
    if artist.is_empty() || title.is_empty() || out_of_time() {
        return if failed { Probe::Failed } else { Probe::None };
    }
    let query = format!("{artist} - {title} 5.1 surround");
    let Ok(hits) = search_provider(svc, ProviderId::YouTube, &query).await else {
        return Probe::Failed;
    };
    let own = item.video.as_ref().map(|v| v.as_str());
    let picks = hits
        .into_iter()
        .take(SEARCH_N)
        .map(|c| c.track)
        .filter(|c| own != Some(c.id.as_str()) && has_surround_hint(c) && same_song(&item.track, c))
        .take(MAX_CANDIDATES);
    for cand in picks {
        if out_of_time() {
            return Probe::Failed;
        }
        let Some(id) = VideoId::parse(&cand.id) else { continue };
        let found = channels_of(svc, id.as_str()).await;
        match found {
            VideoProbe::Found(channels) => {
                return Probe::Found(SpatialHint { channels, video_id: id, alternative: true, checked: now });
            }
            VideoProbe::Stereo => {}
            VideoProbe::Failed => failed = true,
        }
    }
    if failed {
        Probe::Failed
    } else {
        Probe::None
    }
}

/// The surround facts for `items`, one per song in the same order. Cached
/// answers are free; the rest are checked now, as far as the time budget
/// allows. Both answers are kept, so the next listener does not ask again.
pub async fn check(
    svc: &Services,
    voter: &str,
    req: SpatialCheckRequest,
) -> Result<SpatialCheckResponse, ApiErr> {
    if req.items.len() > MAX_ITEMS {
        return Err(ApiErr::bad_request(format!("at most {MAX_ITEMS} items per check")));
    }
    let voter = voter_hash(voter);
    if let RateDecision::Limited { retry_after_s } =
        svc.limiter.check(&format!("spatial:{voter}"), REQUESTS_PER_HOUR, 3600).await
    {
        return Err(ApiErr::rate_limited(retry_after_s));
    }
    let started = svc.rt.now_ms();
    let deadline = started + BUDGET_MS;
    let mut facts = Vec::with_capacity(req.items.len());
    let mut pending = Vec::new();
    for (i, item) in req.items.iter().enumerate() {
        let now = svc.rt.now_ms() / 1000;
        let key = song_key(&item.track);
        if let Some(key) = &key {
            if let Some(e) = cache::get_json::<Entry>(&*svc.cache, key).await.filter(|e| fresh(e, now)) {
                facts.push(hint(&e));
                continue;
            }
        }
        if svc.rt.now_ms() >= deadline {
            pending.push(i as u32);
            facts.push(None);
            continue;
        }
        let probe = probe(svc, item, now, deadline).await;
        match &probe {
            Probe::Found(h) => {
                if let Some(key) = &key {
                    let entry = Entry {
                        channels: h.channels.clamp(MIN_CHANNELS, MAX_CHANNELS),
                        video_id: Some(h.video_id.as_str().to_string()),
                        alternative: h.alternative,
                        checked: now,
                    };
                    cache::put_json(&*svc.cache, key, &entry, FOUND_TTL_S).await;
                }
                facts.push(Some(h.clone()));
            }
            Probe::None => {
                if let Some(key) = &key {
                    let entry = Entry { channels: 2, video_id: None, alternative: false, checked: now };
                    cache::put_json(&*svc.cache, key, &entry, NONE_TTL_S).await;
                }
                facts.push(None);
            }
            // A temporary failure (companion offline, no yt-dlp) is not an
            // answer; the next request tries again.
            Probe::Failed => {
                pending.push(i as u32);
                facts.push(None);
            }
        }
    }
    Ok(SpatialCheckResponse { facts, pending })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;
    use futures::executor::block_on;
    use glyph_protocol::ProviderId;
    use std::sync::atomic::Ordering;

    fn song(title: &str, source: ProviderId) -> Track {
        track("id1", source, title, "Pink Floyd", 382)
    }

    fn instant(h: &Harness) {
        h.rt.instant_sleep.store(true, Ordering::SeqCst);
    }

    #[test]
    fn keys_and_recording_matching() {
        let a = song("Money", ProviderId::Deezer);
        let b = song("Money (2011 Remaster)", ProviderId::Spotify);
        assert_eq!(song_key(&a), song_key(&b));
        let mut empty = a.clone();
        empty.artist.clear();
        assert_eq!(song_key(&empty), None);

        let song = song("Money (2011 Remaster)", ProviderId::Deezer);
        assert!(same_song(&song, &track("x", ProviderId::YouTube, "Pink Floyd - Money 5.1 Surround", "Some Channel", 384)));
        assert!(same_song(&song, &track("x", ProviderId::YouTube, "Money [5.1]", "Pink Floyd", 382)));
        // Swapped "Title - Artist" upload split by YouTube parser.
        assert!(same_song(&song, &track("x", ProviderId::YouTube, "Pink Floyd (5.1 Surround)", "Money", 382)));
        assert!(!same_song(&song, &track("x", ProviderId::YouTube, "Money 5.1", "Other Band", 382)));
        assert!(!same_song(&song, &track("x", ProviderId::YouTube, "Money (Live) 5.1", "Pink Floyd", 382)));
        assert!(!same_song(&song, &track("x", ProviderId::YouTube, "Money (Binaural Surround)", "Pink Floyd", 382)));
        assert!(!same_song(&song, &track("x", ProviderId::YouTube, "Money (5.1 Surround Channels Only)", "Pink Floyd", 382)));
        assert!(!same_song(&song, &track("x", ProviderId::YouTube, "Money 5.1", "Pink Floyd", 500)));
        assert!(!same_song(&song, &track("x", ProviderId::YouTube, "Time 5.1", "Pink Floyd", 382)));
        assert!(has_surround_hint(&track("x", ProviderId::YouTube, "Money (5.1 Surround)", "Pink Floyd", 382)));
        assert!(!has_surround_hint(&track("x", ProviderId::YouTube, "Money (2023 Remaster)", "Pink Floyd", 382)));
        assert_eq!(core_title("Song (feat. X) - Remastered"), "Song");
        assert_eq!(main_artist("A, B & C"), "A");
        assert_eq!(main_artist("Daft Punk feat. Pharrell"), "Daft Punk");
        assert_eq!(main_artist("İİ,é"), "İİ");
    }

    #[test]
    fn cached_facts_validation_and_failed_checks() {
        let h = harness(Default::default());
        instant(&h);
        let t = song("Money", ProviderId::YouTube);
        let entry = Entry { channels: 6, video_id: Some("aaaaaaaaaaa".into()), alternative: true, checked: 1 };
        block_on(cache::put_json(&*h.svc.cache, &song_key(&t).unwrap(), &entry, FOUND_TTL_S));
        let req = SpatialCheckRequest { items: vec![SpatialCheckItem { track: t.clone(), video: None }] };
        let got = block_on(check(&h.svc, "install", req)).unwrap();
        let fact = got.facts[0].as_ref().unwrap();
        assert_eq!((fact.channels, fact.video_id.as_str(), fact.alternative), (6, "aaaaaaaaaaa", true));

        let h2 = harness(Default::default());
        instant(&h2);
        let many = SpatialCheckRequest {
            items: (0..=MAX_ITEMS).map(|_| SpatialCheckItem { track: t.clone(), video: None }).collect(),
        };
        assert_eq!(block_on(check(&h2.svc, "install", many)).unwrap_err().status, 400);
        block_on(async {
            let req = SpatialCheckRequest { items: vec![SpatialCheckItem { track: t.clone(), video: None }] };
            let got = check(&h2.svc, "install", req).await.unwrap();
            assert!(got.facts[0].is_none());
            assert_eq!(got.pending, vec![0], "an unfinished check is reported, not taken for stereo");
            assert!(cache::get_json::<Entry>(&*h2.svc.cache, &song_key(&t).unwrap()).await.is_none());
        });
    }

    #[test]
    fn keeps_multichannel_version_and_prefers_r_dlp() {
        let h = harness_with_ytdlp(Default::default());
        instant(&h);
        h.cmds.on(
            "watch?v=aaaaaaaaaaa",
            r#"{"id":"aaaaaaaaaaa","title":"Money","formats":[{"format_id":"258","vcodec":"none","acodec":"mp4a.40.2","ext":"m4a","audio_ext":"m4a","audio_channels":6,"abr":384},{"vcodec":"none","acodec":"mp4a.40.2","mime_type":"audio/mp4","audio_channels":2,"abr":128}]}"#,
        );
        let t = song("Money", ProviderId::YouTube);
        let req = SpatialCheckRequest {
            items: vec![SpatialCheckItem { track: t.clone(), video: Some(VideoId::parse("aaaaaaaaaaa").unwrap()) }],
        };
        block_on(async {
            let got = check(&h.svc, "install", req).await.unwrap();
            let fact = got.facts[0].as_ref().unwrap();
            assert_eq!((fact.channels, fact.video_id.as_str(), fact.alternative), (6, "aaaaaaaaaaa", false));
            let kept: Entry = cache::get_json(&*h.svc.cache, &song_key(&t).unwrap()).await.unwrap();
            assert_eq!((kept.channels, kept.video_id.as_deref()), (6, Some("aaaaaaaaaaa")));
            assert!(got.pending.is_empty());
            assert_eq!(cache::get_json::<u8>(&*h.svc.cache, &video_key("aaaaaaaaaaa")).await, Some(6));
        });

        let h2 = harness_with_ytdlp(Default::default());
        instant(&h2);
        h2.cmds.surround.lock().unwrap().push(("aaaaaaaaaaa".into(), 6));
        let req2 = SpatialCheckRequest {
            items: vec![SpatialCheckItem { track: t, video: Some(VideoId::parse("aaaaaaaaaaa").unwrap()) }],
        };
        block_on(async {
            let got = check(&h2.svc, "install", req2).await.unwrap();
            assert_eq!(got.facts[0].as_ref().unwrap().channels, 6);
            assert_eq!(h2.cmds.call_count("r-dlp surround aaaaaaaaaaa"), 1);
            assert_eq!(h2.cmds.call_count("--dump-json --skip-download"), 0, "no yt-dlp dump when r-dlp answers");
        });
    }
}
