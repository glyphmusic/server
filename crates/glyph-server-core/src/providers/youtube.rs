//! YouTube search: YouTube's own web search endpoint first (one HTTP request,
//! a few hundred ms), the `yt-dlp` binary as the fallback (no API key, no
//! quota; a flat search, then one follow-up call for the durations).
//! Playback is only ever the official IFrame embed (`embed_id` = video id),
//! so nothing is downloaded.

use super::*;
use crate::traits::{with_timeout, CommandError};

/// Results per search, like the old `search.list?maxResults=10`.
const MAX_RESULTS: usize = 10;
/// A flat search is fast; the detail call extracts ten pages.
const FLAT_TIMEOUT_MS: u64 = 8_000;
const DETAIL_TIMEOUT_MS: u64 = 12_000;

/// One `--dump-json` line, as lenient as the tool's output gets.
#[derive(Deserialize)]
struct Entry {
    #[serde(default)]
    id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    uploader: Option<String>,
    #[serde(default)]
    thumbnail: Option<String>,
    /// Full dump lists every size; flat search usually has none.
    #[serde(default)]
    thumbnails: Option<Vec<Thumb>>,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    availability: Option<String>,
    #[serde(default)]
    live_status: Option<String>,
    /// Full dumps list every stream; the surround check reads their channels.
    #[serde(default)]
    formats: Vec<Format>,
}

/// One stream of a full dump (only what the surround check needs).
#[derive(Deserialize)]
struct Format {
    #[serde(default)]
    vcodec: Option<String>,
    #[serde(default)]
    acodec: Option<String>,
    #[serde(default)]
    mime_type: Option<String>,
    /// yt-dlp's container (`m4a` for audio-only MP4); yt-dlp has no `mime_type`.
    #[serde(default)]
    ext: Option<String>,
    #[serde(default)]
    audio_ext: Option<String>,
    #[serde(default)]
    audio_channels: Option<u32>,
    #[serde(default)]
    abr: Option<f64>,
    #[serde(default)]
    tbr: Option<f64>,
}

#[derive(Deserialize)]
struct Thumb {
    url: String,
    #[serde(default)]
    width: Option<u64>,
}

/// The biggest preview we are given, or `None`.
fn best_thumb(e: &Entry) -> Option<String> {
    if let Some(t) = e.thumbnails.as_ref().filter(|v| !v.is_empty()) {
        if let Some(big) = t.iter().max_by_key(|t| t.width.unwrap_or(0)) {
            return Some(big.url.clone());
        }
    }
    e.thumbnail.clone().filter(|u| !u.is_empty())
}

pub fn playback(video_id: &str) -> PlaybackSource {
    PlaybackSource::Embed { provider: ProviderId::YouTube, embed_id: video_id.to_string() }
}

/// `PT1H2M3S` -> milliseconds (used by the playlist importer).
pub fn parse_iso8601_duration(s: &str) -> Option<u64> {
    let rest = s.strip_prefix('P')?;
    let (date, time) = rest.split_once('T').unwrap_or((rest, ""));
    let mut total: u64 = 0;
    let mut num = String::new();
    for c in date.chars() {
        if c.is_ascii_digit() {
            num.push(c);
        } else {
            let n: u64 = num.parse().ok()?;
            num.clear();
            total += match c {
                'D' => n * 86_400,
                'W' => n * 604_800,
                _ => return None,
            };
        }
    }
    for c in time.chars() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
        } else {
            let n: f64 = num.parse().ok()?;
            num.clear();
            total += match c {
                'H' => (n * 3600.0) as u64,
                'M' => (n * 60.0) as u64,
                'S' => n as u64,
                _ => return None,
            };
        }
    }
    Some(total * 1000)
}

fn map_err(e: CommandError) -> ProviderError {
    match e {
        CommandError::Unavailable => ProviderError::NotConfigured,
        CommandError::Timeout => ProviderError::Timeout,
        CommandError::Failed => ProviderError::Network,
    }
}

/// Run yt-dlp and parse its newline-delimited JSON.
async fn run(svc: &Services, bin: &str, args: &[String], timeout_ms: u64) -> PResult<Vec<Entry>> {
    let out = with_timeout(&*svc.rt, timeout_ms, svc.cmds.run(bin, args, timeout_ms))
        .await
        .ok_or(ProviderError::Timeout)?
        .map_err(map_err)?;
    let mut entries = Vec::new();
    for line in String::from_utf8_lossy(&out).lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(e) = serde_json::from_str::<Entry>(line) {
            entries.push(e);
        }
    }
    Ok(entries)
}

fn base_args() -> Vec<String> {
    ["--ignore-config", "--no-warnings", "--no-playlist-reverse"]
        .into_iter()
        .map(String::from)
        .collect()
}

/// Title, channel and length of one video (`--dump-json --skip-download`,
/// nothing is downloaded). `Ok(None)` = the video is gone or private.
pub async fn video_info(svc: &Services, video_id: &str) -> PResult<Option<(String, String, Option<u64>)>> {
    let bin = svc.config.ytdlp_path.clone().ok_or(ProviderError::NotConfigured)?;
    let mut args = base_args();
    args.push("--dump-json".into());
    args.push("--skip-download".into());
    args.push("--".into());
    args.push(format!("https://www.youtube.com/watch?v={video_id}"));
    let entries = run(svc, &bin, &args, DETAIL_TIMEOUT_MS).await?;
    Ok(entries.into_iter().find(|e| e.id == video_id && !e.title.is_empty() && e.live_status.as_deref() != Some("is_live")).map(|e| {
        let channel = e.channel.filter(|s| !s.is_empty()).or(e.uploader).unwrap_or_default();
        let ms = e.duration.filter(|s| *s > 0.0).map(|s| (s * 1000.0) as u64);
        (e.title, channel, ms)
    }))
}

/// Channels of the video's best multichannel AAC-LC stream, when it has one
/// (`None`: stereo only, gone, or unknown). Metadata only, nothing is
/// downloaded. The check matches what r-dlp would pick: audio-only MP4,
/// `mp4a.40.2`, more than two channels.
pub async fn surround_channels(svc: &Services, video_id: &str) -> PResult<Option<u8>> {
    let bin = svc.config.ytdlp_path.clone().ok_or(ProviderError::NotConfigured)?;
    let mut args = base_args();
    args.push("--dump-json".into());
    args.push("--skip-download".into());
    args.push("--".into());
    args.push(format!("https://www.youtube.com/watch?v={video_id}"));
    let entries = run(svc, &bin, &args, DETAIL_TIMEOUT_MS).await?;
    let Some(entry) = entries.into_iter().find(|e| e.id == video_id && e.live_status.as_deref() != Some("is_live")) else {
        return Ok(None);
    };
    Ok(entry
        .formats
        .into_iter()
        .filter(|f| {
            f.vcodec.as_deref().unwrap_or("none") == "none"
                && f.acodec.as_deref().is_some_and(|a| a.starts_with("mp4a.40.2"))
                && (f.mime_type.as_deref().is_some_and(|m| m.starts_with("audio/mp4"))
                    || f.ext.as_deref() == Some("m4a")
                    || f.audio_ext.as_deref() == Some("m4a"))
                && f.audio_channels.is_some_and(|c| (3..=16).contains(&c))
        })
        .max_by(|a, b| {
            let key = |f: &Format| (f.abr.unwrap_or(0.0), f.tbr.unwrap_or(0.0));
            key(a).partial_cmp(&key(b)).unwrap_or(std::cmp::Ordering::Equal)
        })
        .and_then(|f| f.audio_channels)
        .map(|c| c as u8))
}

const SEARCH_URL: &str = "https://www.youtube.com/youtubei/v1/search?prettyPrint=false";
const BROWSE_URL: &str = "https://www.youtube.com/youtubei/v1/browse?prettyPrint=false";
const MUSIC_SEARCH_URL: &str = "https://music.youtube.com/youtubei/v1/search?prettyPrint=false";
const WEB_CLIENT_VERSION: &str = "2.20260930.01.00";
const MUSIC_CLIENT_VERSION: &str = "1.20260930.01.00";

#[derive(Debug, Clone, PartialEq)]
pub struct YouTubeArtist {
    pub photo: Option<String>,
    pub banner: Option<String>,
    pub subscribers: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct YouTubeMusicArtist {
    pub name: String,
    pub audience: Option<u64>,
    pub photo: Option<String>,
}

/// Parses a single numeric token with optional commas or K/M/B suffix
/// (e.g. `"28,309,941"`, `"2.5K"`, `"65.9M"`, `"1.2B"`, `"7K"`, `"41"`).
pub(crate) fn parse_compact_count(raw: &str) -> Option<u64> {
    let s = raw.trim().trim_end_matches('+');
    if s.is_empty() {
        return None;
    }
    let last = s.as_bytes()[s.len() - 1];
    let (num_str, mult) = match last {
        b'K' | b'k' => (&s[..s.len() - 1], 1_000.0),
        b'M' | b'm' => (&s[..s.len() - 1], 1_000_000.0),
        b'B' | b'b' => (&s[..s.len() - 1], 1_000_000_000.0),
        _ => (s, 1.0),
    };
    let clean: String = num_str.chars().filter(|&c| c != ',' && c != ' ').collect();
    if clean.is_empty() {
        return None;
    }
    let val: f64 = clean.parse().ok()?;
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    Some((val * mult).round() as u64)
}

/// Parses an English audience/subscriber phrase like `"65.9M monthly audience"`,
/// `"7K subscribers"`, `"7 thousand subscribers"`, `"28,309,941 monthly listeners"`,
/// or `"41 subscribers"`.
pub(crate) fn parse_audience_phrase(text: &str) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    if !(lower.contains("subscriber") || lower.contains("audience") || lower.contains("listener") || lower.contains("follower")) {
        return None;
    }
    let tokens: Vec<&str> = text.split_whitespace().collect();
    for (i, tok) in tokens.iter().enumerate() {
        let stripped = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != ',');
        if stripped.is_empty() || !stripped.as_bytes()[0].is_ascii_digit() {
            continue;
        }
        let next = tokens.get(i + 1).map(|w| w.trim_matches(|c: char| !c.is_ascii_alphabetic()).to_ascii_lowercase());
        if let Some(mult) = match next.as_deref() {
            Some("thousand") => Some(1_000.0),
            Some("million") => Some(1_000_000.0),
            Some("billion") => Some(1_000_000_000.0),
            _ => None,
        } {
            let clean: String = stripped.chars().filter(|&c| c != ',').collect();
            if let Ok(v) = clean.parse::<f64>() {
                if v.is_finite() && v > 0.0 {
                    return Some((v * mult).round() as u64);
                }
            }
        }
        if let Some(n) = parse_compact_count(stripped) {
            return Some(n);
        }
    }
    None
}

fn normalize_yt_image(raw: &str, avatar_size: Option<u32>) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut url = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else {
        trimmed.to_string()
    };
    if !url.starts_with("https://") {
        return None;
    }
    // `yt3.ggpht.com` serves the exact same channel assets as `yt3.googleusercontent.com`
    // and is universally allowlisted across existing Worker deployments.
    if let Some(rest) = url.strip_prefix("https://yt3.googleusercontent.com/") {
        url = format!("https://yt3.ggpht.com/{rest}");
    }
    if let Some(sz) = avatar_size {
        for small in ["=s176-", "=s160-", "=s88-"] {
            if url.contains(small) {
                url = url.replace(small, &format!("=s{sz}-"));
                break;
            }
        }
    }
    url = glyph_protocol::images::high_quality_url(&url);
    Some(url)
}

fn channel_renderers<'a>(v: &'a serde_json::Value, out: &mut Vec<&'a serde_json::Value>) {
    match v {
        serde_json::Value::Object(m) => {
            if let Some(r) = m.get("channelRenderer") {
                out.push(r);
                return;
            }
            m.values().for_each(|x| channel_renderers(x, out));
        }
        serde_json::Value::Array(a) => a.iter().for_each(|x| channel_renderers(x, out)),
        _ => {}
    }
}

fn strip_channel_suffix(title: &str) -> &str {
    let t = title.trim();
    for suffix in [" official", " music", "vevo", " tv", " records"] {
        if t.len() > suffix.len() && t[t.len() - suffix.len()..].eq_ignore_ascii_case(suffix) {
            return t[..t.len() - suffix.len()].trim();
        }
    }
    t
}

fn last_thumb_url(arr: Option<&Vec<serde_json::Value>>, avatar_size: Option<u32>) -> Option<String> {
    arr?.iter()
        .rev()
        .find_map(|item| item["url"].as_str().and_then(|u| normalize_yt_image(u, avatar_size)))
}

fn channel_subscribers(r: &serde_json::Value) -> Option<u64> {
    for key in ["videoCountText", "subscriberCountText"] {
        let node = &r[key];
        if let Some(s) = text_of(node) {
            if let Some(n) = parse_audience_phrase(&s) {
                return Some(n);
            }
        }
        if let Some(label) = node["accessibility"]["accessibilityData"]["label"].as_str() {
            if let Some(n) = parse_audience_phrase(label) {
                return Some(n);
            }
        }
    }
    None
}

fn parse_channel_hit(v: &serde_json::Value, name: &str) -> Option<(String, Option<String>, Option<u64>)> {
    let want = crate::merge::plain_words(name);
    if want.is_empty() {
        return None;
    }
    let mut found = Vec::new();
    channel_renderers(v, &mut found);
    let mut best: Option<((bool, bool, bool), String, Option<String>, Option<u64>)> = None;
    for r in found {
        let Some(cid) = r["channelId"].as_str().filter(|id| !id.is_empty()) else { continue };
        let Some(title) = text_of(&r["title"]) else { continue };
        // Skip auto-generated Topic channels: their avatars are often album covers.
        if title.trim_end().ends_with(" - Topic") {
            continue;
        }
        let badges: Vec<&str> = r["ownerBadges"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| {
                b["metadataBadgeRenderer"]["icon"]["iconType"]
                    .as_str()
                    .or_else(|| b["metadataBadgeRenderer"]["style"].as_str())
            })
            .collect();
        let has_audio = badges.iter().any(|b| *b == "AUDIO_BADGE" || *b == "BADGE_STYLE_TYPE_VERIFIED_ARTIST");
        let has_verified = has_audio || badges.iter().any(|b| *b == "CHECK_CIRCLE_THICK" || *b == "BADGE_STYLE_TYPE_VERIFIED");
        let exact = crate::merge::artist_names_match(&title, name);
        let subs = channel_subscribers(r);
        let suffix_match = (has_audio || has_verified || subs.is_some_and(|n| n >= 100))
            && crate::merge::artist_names_match(strip_channel_suffix(&title), name);
        if !exact && !suffix_match {
            continue;
        }
        let photo = last_thumb_url(r["thumbnail"]["thumbnails"].as_array(), Some(800));
        let score = (has_audio, exact, has_verified);
        if best.as_ref().is_none_or(|(b, _, _, _)| score > *b) {
            best = Some((score, cid.to_string(), photo, subs));
        }
    }
    best.map(|(_, cid, photo, subs)| (cid, photo, subs))
}

fn parse_channel_browse(v: &serde_json::Value) -> (Option<String>, Option<String>) {
    let hdr = &v["header"]["pageHeaderRenderer"]["content"]["pageHeaderViewModel"];
    let photo = last_thumb_url(v["metadata"]["channelMetadataRenderer"]["avatar"]["thumbnails"].as_array(), Some(800))
        .or_else(|| last_thumb_url(hdr["image"]["decoratedAvatarViewModel"]["avatar"]["avatarViewModel"]["image"]["sources"].as_array(), Some(800)))
        .or_else(|| last_thumb_url(v["header"]["c4TabbedHeaderRenderer"]["avatar"]["thumbnails"].as_array(), Some(800)));
    let banner = last_thumb_url(hdr["banner"]["imageBannerViewModel"]["image"]["sources"].as_array(), None)
        .or_else(|| last_thumb_url(v["header"]["c4TabbedHeaderRenderer"]["banner"]["thumbnails"].as_array(), None));
    (photo, banner)
}

fn innertube_post(url: &str, body: serde_json::Value) -> crate::traits::HttpRequest {
    crate::traits::HttpRequest {
        method: crate::traits::Method::Post,
        url: url.into(),
        headers: vec![
            ("content-type".into(), "application/json".into()),
            ("x-youtube-client-name".into(), "1".into()),
            ("x-youtube-client-version".into(), WEB_CLIENT_VERSION.into()),
            ("origin".into(), "https://www.youtube.com".into()),
        ],
        body: Some(body.to_string().into_bytes()),
    }
}

/// Looks up an artist's non-Topic YouTube channel for a real avatar, subscriber count,
/// and (when `need_banner` is true) wide channel banner.
pub async fn lookup_artist(svc: &Services, name: &str, need_banner: bool) -> PResult<Option<YouTubeArtist>> {
    let body = serde_json::json!({
        "context": {"client": {"clientName": "WEB", "clientVersion": WEB_CLIENT_VERSION, "hl": "en", "gl": "US"}},
        "query": name.trim(),
        "params": "EgIQAg==",
    });
    let v: serde_json::Value = fetch_json(svc, innertube_post(SEARCH_URL, body)).await?;
    let Some((cid, search_photo, subscribers)) = parse_channel_hit(&v, name) else {
        return Ok(None);
    };
    if !need_banner {
        return Ok(Some(YouTubeArtist { photo: search_photo, banner: None, subscribers }));
    }
    let browse_body = serde_json::json!({
        "context": {"client": {"clientName": "WEB", "clientVersion": WEB_CLIENT_VERSION, "hl": "en", "gl": "US"}},
        "browseId": cid,
    });
    let (browse_photo, banner) = match fetch_json::<serde_json::Value>(svc, innertube_post(BROWSE_URL, browse_body)).await {
        Ok(b) => parse_channel_browse(&b),
        Err(_) => (None, None),
    };
    Ok(Some(YouTubeArtist {
        photo: browse_photo.or(search_photo),
        banner,
        subscribers,
    }))
}

fn music_list_items<'a>(v: &'a serde_json::Value, out: &mut Vec<&'a serde_json::Value>) {
    match v {
        serde_json::Value::Object(m) => {
            if let Some(r) = m.get("musicResponsiveListItemRenderer") {
                out.push(r);
                return;
            }
            m.values().for_each(|x| music_list_items(x, out));
        }
        serde_json::Value::Array(a) => a.iter().for_each(|x| music_list_items(x, out)),
        _ => {}
    }
}

fn parse_music_artist_hit(v: &serde_json::Value, name: &str) -> Option<YouTubeMusicArtist> {
    let want = crate::merge::plain_words(name);
    if want.is_empty() {
        return None;
    }
    let mut items = Vec::new();
    music_list_items(v, &mut items);
    let mut best: Option<((bool, u64), YouTubeMusicArtist)> = None;
    for item in items {
        let Some(cols) = item["flexColumns"].as_array() else { continue };
        let Some(title) = cols.first().and_then(|c| text_of(&c["musicResponsiveListItemFlexColumnRenderer"]["text"])) else {
            continue;
        };
        if !crate::merge::artist_names_match(&title, name) {
            continue;
        }
        let subtitle_node = cols.get(1).map(|c| &c["musicResponsiveListItemFlexColumnRenderer"]["text"]);
        let subtitle = subtitle_node.and_then(text_of).unwrap_or_default();
        let subtitle_lower = subtitle.to_ascii_lowercase();
        if !subtitle_lower.is_empty() && !subtitle_lower.contains("artist") {
            continue;
        }
        let audience = parse_audience_phrase(&subtitle).or_else(|| {
            subtitle_node
                .and_then(|n| n["accessibility"]["accessibilityData"]["label"].as_str())
                .and_then(parse_audience_phrase)
        });
        let photo = last_thumb_url(
            item["thumbnail"]["musicThumbnailRenderer"]["thumbnail"]["thumbnails"].as_array(),
            Some(800),
        );
        let score = (photo.is_some(), audience.unwrap_or(0));
        if best.as_ref().is_none_or(|(b, _)| score > *b) {
            best = Some((score, YouTubeMusicArtist { name: title, audience, photo }));
        }
    }
    best.map(|(_, a)| a)
}

/// Keyless YouTube Music Artists search (`WEB_REMIX` InnerTube) returning monthly
/// audience (or subscribers for smaller artists) in a single HTTP request.
pub async fn lookup_music_artist(svc: &Services, name: &str) -> PResult<Option<YouTubeMusicArtist>> {
    let body = serde_json::json!({
        "context": {"client": {"clientName": "WEB_REMIX", "clientVersion": MUSIC_CLIENT_VERSION, "hl": "en", "gl": "US"}},
        "query": name.trim(),
        "params": "EgWKAQIgAWoKEAkQBRAKEAMQBA==",
    });
    let req = crate::traits::HttpRequest {
        method: crate::traits::Method::Post,
        url: MUSIC_SEARCH_URL.into(),
        headers: vec![
            ("content-type".into(), "application/json".into()),
            ("x-youtube-client-name".into(), "67".into()),
            ("x-youtube-client-version".into(), MUSIC_CLIENT_VERSION.into()),
            ("origin".into(), "https://music.youtube.com".into()),
        ],
        body: Some(body.to_string().into_bytes()),
    };
    let v: serde_json::Value = fetch_json(svc, req).await?;
    Ok(parse_music_artist_hit(&v, name))
}

fn text_of(v: &serde_json::Value) -> Option<String> {
    if let Some(s) = v["simpleText"].as_str() {
        return Some(s.to_string());
    }
    let s: String = v["runs"].as_array()?.iter().filter_map(|r| r["text"].as_str()).collect();
    (!s.is_empty()).then_some(s)
}

fn video_renderers<'a>(v: &'a serde_json::Value, out: &mut Vec<&'a serde_json::Value>) {
    match v {
        serde_json::Value::Object(m) => {
            if let Some(r) = m.get("videoRenderer") {
                out.push(r);
                return;
            }
            m.values().for_each(|x| video_renderers(x, out));
        }
        serde_json::Value::Array(a) => a.iter().for_each(|x| video_renderers(x, out)),
        _ => {}
    }
}

fn parse_length(s: &str) -> Option<u64> {
    let mut total = 0u64;
    for part in s.trim().split(':') {
        total = total * 60 + part.trim().parse::<u64>().ok()?;
    }
    (total > 0).then_some(total * 1000)
}

/// Candidates from a web search response (live streams, premieres and
/// broken entries left out).
pub(crate) fn parse_native(v: &serde_json::Value) -> Vec<Candidate> {
    let mut found = Vec::new();
    video_renderers(v, &mut found);
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for r in found {
        let Some(id) = r["videoId"].as_str().filter(|id| crate::media::valid_video_id(id)) else { continue };
        let Some(raw_title) = text_of(&r["title"]) else { continue };
        let Some(ms) = text_of(&r["lengthText"]).and_then(|s| parse_length(&s)) else { continue };
        if !seen.insert(id.to_string()) {
            continue;
        }
        let channel = text_of(&r["ownerText"]).or_else(|| text_of(&r["longBylineText"])).unwrap_or_default();
        let is_topic = channel.ends_with(" - Topic");
        let mut artist = channel.trim_end_matches(" - Topic").trim_end_matches("VEVO").trim().to_string();
        let mut title = raw_title.clone();
        if let Some((a, rest)) = raw_title.split_once(" - ") {
            if !a.trim().is_empty() && !rest.trim().is_empty() && (!is_topic || crate::merge::artists_match(a, &artist)) {
                artist = a.trim().to_string();
                title = rest.trim().to_string();
            }
        }
        if artist.is_empty() {
            continue;
        }
        let low = raw_title.to_lowercase();
        let mut bonus = 0.0;
        if is_topic {
            bonus += 0.15;
        }
        if low.contains("official audio") {
            bonus += 0.10;
        }
        let mut t = new_track(id, ProviderId::YouTube, &title, &artist);
        t.duration_ms = Some(ms);
        t.cover_url = Some(format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"));
        t.permalink = Some(format!("https://www.youtube.com/watch?v={id}"));
        out.push(Candidate { track: t, bonus, playback: Some(playback(id)) });
        if out.len() >= MAX_RESULTS {
            break;
        }
    }
    out
}

/// One request to YouTube's web search (videos only).
async fn native_search(svc: &Services, q: &str) -> PResult<Vec<Candidate>> {
    let body = serde_json::json!({
        "context": {"client": {"clientName": "WEB", "clientVersion": WEB_CLIENT_VERSION, "hl": "en", "gl": "US"}},
        "query": q,
        "params": "EgIQAQ==",
    });
    let req = crate::traits::HttpRequest {
        method: crate::traits::Method::Post,
        url: SEARCH_URL.into(),
        headers: vec![
            ("content-type".into(), "application/json".into()),
            ("x-youtube-client-name".into(), "1".into()),
            ("x-youtube-client-version".into(), WEB_CLIENT_VERSION.into()),
            ("origin".into(), "https://www.youtube.com".into()),
        ],
        body: Some(body.to_string().into_bytes()),
    };
    let v: serde_json::Value = fetch_json(svc, req).await?;
    let out = parse_native(&v);
    if out.is_empty() {
        // A valid YouTube search payload with 0 results (e.g. an unindexed ISRC)
        // is a genuine miss; do not burn seconds spawning yt-dlp for it.
        if v.get("contents").is_some() {
            return Ok(out);
        }
        return Err(ProviderError::Parse);
    }
    Ok(out)
}

pub async fn search(svc: &Services, q: &str) -> PResult<Vec<Candidate>> {
    // Seconds faster than starting yt-dlp; yt-dlp stays the fallback (also
    // when YouTube answers the web request with a bot check).
    if let Some(Ok(hits)) = with_timeout(&*svc.rt, 4_000, native_search(svc, q)).await {
        return Ok(hits);
    }
    let bin = svc.config.ytdlp_path.clone().ok_or(ProviderError::NotConfigured)?;

    let mut args = base_args();
    args.push("--dump-json".into());
    args.push("--flat-playlist".into());
    args.push(format!("ytsearch{MAX_RESULTS}:{q}"));
    let flat = run(svc, &bin, &args, FLAT_TIMEOUT_MS).await?;

    let mut ids: Vec<String> = Vec::new();
    for e in &flat {
        if !e.id.is_empty() && !e.id.contains("://") && !ids.contains(&e.id) {
            ids.push(e.id.clone());
        }
    }

    // Durations are missing in flat mode only on older yt-dlp or non-video entries;
    // never fetch full 200 KB video dumps inside the CPU-capped Worker runtime.
    let mut detail: Vec<Entry> = Vec::new();
    let missing: Vec<_> = flat
        .iter()
        .filter(|e| {
            !e.title.is_empty()
                && (e.channel.as_ref().is_some_and(|s| !s.is_empty()) || e.uploader.as_ref().is_some_and(|s| !s.is_empty()))
                && !e.live_status.as_deref().is_some_and(|s| s != "not_live")
                && e.availability.as_deref() != Some("private")
                && e.duration.filter(|d| *d > 0.0).is_none()
        })
        .map(|e| &e.id)
        .filter(|id| ids.contains(id))
        .collect();
    if !cfg!(target_arch = "wasm32") && !missing.is_empty() {
        let mut args = base_args();
        args.push("--dump-json".into());
        args.push("--skip-download".into());
        args.push("--".into());
        args.extend(missing.iter().map(|id| format!("https://www.youtube.com/watch?v={id}")));
        // Metadata is a nice-to-have: keep the hits when it fails.
        detail = run(svc, &bin, &args, DETAIL_TIMEOUT_MS).await.unwrap_or_default();
    }

    let mut out = Vec::new();
    for e in &flat {
        if e.id.is_empty() || e.title.is_empty() || !ids.contains(&e.id) {
            continue;
        }
        let live = e.live_status.as_deref().is_some_and(|s| s != "not_live");
        if live || e.availability.as_deref() == Some("private") {
            continue;
        }
        // Prefer the full metadata; fall back to the flat entry.
        let full = detail.iter().find(|d| d.id == e.id);
        let channel = full
            .and_then(|d| d.channel.as_deref().filter(|s| !s.is_empty()))
            .or_else(|| e.channel.as_deref().filter(|s| !s.is_empty()))
            .or_else(|| full.and_then(|d| d.uploader.as_deref().filter(|s| !s.is_empty())))
            .or_else(|| e.uploader.as_deref().filter(|s| !s.is_empty()))
            .unwrap_or_default();
        let is_topic = channel.ends_with(" - Topic");
        let mut artist = channel.trim_end_matches(" - Topic").trim_end_matches("VEVO").trim().to_string();
        let raw_title = full.map(|d| d.title.as_str()).filter(|t| !t.is_empty()).unwrap_or(&e.title);
        let mut title = raw_title.to_string();
        // Match the desktop parser: an upload channel need not be the artist.
        if let Some((a, rest)) = raw_title.split_once(" - ") {
            if !a.trim().is_empty() && !rest.trim().is_empty()
                && (!is_topic || crate::merge::artists_match(a, &artist)) {
                artist = a.trim().to_string();
                title = rest.trim().to_string();
            }
        }
        if artist.is_empty() { continue; }
        let low = raw_title.to_lowercase();
        let mut bonus = 0.0;
        if is_topic {
            bonus += 0.15;
        }
        if low.contains("official audio") {
            bonus += 0.10;
        }
        let mut t = new_track(&e.id, ProviderId::YouTube, &title, &artist);
        t.duration_ms = full
            .and_then(|d| d.duration)
            .or(e.duration)
            .filter(|s| *s > 0.0)
            .map(|s| (s * 1000.0) as u64);
        t.cover_url = full.and_then(best_thumb).or_else(|| best_thumb(e));
        t.permalink = Some(format!("https://www.youtube.com/watch?v={}", e.id));
        out.push(Candidate { track: t, bonus, playback: Some(playback(&e.id)) });
    }
    Ok(out)
}

/// Classify a YouTube video entry for the music-video picker.
pub fn classify_video(title: &str, channel: &str) -> glyph_protocol::VideoKind {
    use glyph_protocol::VideoKind;
    let low = title.to_lowercase();
    let ch = channel.to_lowercase();
    if ch.ends_with(" - topic") || low.contains("provided to youtube") {
        return VideoKind::Topic;
    }
    if low.contains("lyric") || low.contains("lyrics") || low.contains("letra") {
        return VideoKind::Lyric;
    }
    if low.contains("live") || low.contains("concert") || low.contains("tiny desk")
        || low.contains("colors show") || low.contains("acoustic") || low.contains("session")
        || low.contains("festival") || low.contains("unplugged")
    {
        return VideoKind::Live;
    }
    if low.contains("official music video") || low.contains("official video")
        || low.contains("music video") || low.contains("official mv")
        || low.contains("(mv)") || low.contains("[mv]") || ch.ends_with("vevo")
    {
        return VideoKind::Official;
    }
    VideoKind::Video
}

fn video_rank(item: &glyph_protocol::VideoCandidate, artist: &str, title: &str) -> i32 {
    use glyph_protocol::VideoKind;
    let mut score = match item.kind {
        VideoKind::Official => 40,
        VideoKind::Video => 18,
        VideoKind::Live => 14,
        VideoKind::Lyric => 10,
        VideoKind::Topic => -30,
    };
    let low_title = item.title.to_lowercase();
    let low_ch = item.channel.to_lowercase();
    if low_title.contains("official audio") || low_title.contains("(audio)") {
        score -= 22;
    }
    if !title.trim().is_empty() && low_title.contains(&title.trim().to_lowercase()) {
        score += 18;
    }
    if !artist.trim().is_empty() {
        let a = artist.trim().to_lowercase();
        if low_title.contains(&a) || low_ch.contains(&a) {
            score += 14;
        }
    }
    score
}

fn parse_native_videos(v: &serde_json::Value) -> Vec<glyph_protocol::VideoCandidate> {
    let mut found = Vec::new();
    video_renderers(v, &mut found);
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for r in found {
        let Some(id) = r["videoId"].as_str().filter(|id| crate::media::valid_video_id(id)) else { continue };
        let Some(raw_title) = text_of(&r["title"]) else { continue };
        let Some(ms) = text_of(&r["lengthText"]).and_then(|s| parse_length(&s)) else { continue };
        if !seen.insert(id.to_string()) {
            continue;
        }
        let channel = text_of(&r["ownerText"]).or_else(|| text_of(&r["longBylineText"])).unwrap_or_default();
        let kind = classify_video(&raw_title, &channel);
        out.push(glyph_protocol::VideoCandidate {
            id: id.to_string(),
            title: raw_title,
            channel,
            duration_ms: Some(ms),
            thumbnail: Some(format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")),
            kind,
        });
        if out.len() >= MAX_RESULTS {
            break;
        }
    }
    out
}

/// Search YouTube for watchable music videos, preferring real music videos over
/// static auto-generated Topic uploads.
pub async fn search_videos(
    svc: &Services,
    query: &str,
    artist: &str,
    title: &str,
) -> PResult<Vec<glyph_protocol::VideoCandidate>> {
    let body = serde_json::json!({
        "context": {"client": {"clientName": "WEB", "clientVersion": WEB_CLIENT_VERSION, "hl": "en", "gl": "US"}},
        "query": query,
        "params": "EgIQAQ==",
    });
    let req = crate::traits::HttpRequest {
        method: crate::traits::Method::Post,
        url: SEARCH_URL.into(),
        headers: vec![
            ("content-type".into(), "application/json".into()),
            ("x-youtube-client-name".into(), "1".into()),
            ("x-youtube-client-version".into(), WEB_CLIENT_VERSION.into()),
            ("origin".into(), "https://www.youtube.com".into()),
        ],
        body: Some(body.to_string().into_bytes()),
    };
    let mut results = match with_timeout(&*svc.rt, 5_000, fetch_json::<serde_json::Value>(svc, req)).await {
        Some(Ok(v)) => parse_native_videos(&v),
        _ => Vec::new(),
    };
    if results.is_empty() {
        if let Some(bin) = svc.config.ytdlp_path.clone() {
            let mut args = base_args();
            args.push("--dump-json".into());
            args.push("--flat-playlist".into());
            args.push(format!("ytsearch{MAX_RESULTS}:{query}"));
            if let Ok(flat) = run(svc, &bin, &args, FLAT_TIMEOUT_MS).await {
                let mut seen = std::collections::HashSet::new();
                for e in flat {
                    if !crate::media::valid_video_id(&e.id) || e.title.is_empty() || !seen.insert(e.id.clone()) {
                        continue;
                    }
                    if e.live_status.as_deref().is_some_and(|s| s != "not_live") || e.availability.as_deref() == Some("private") {
                        continue;
                    }
                    let channel = e.channel.filter(|s| !s.is_empty()).or(e.uploader).unwrap_or_default();
                    let kind = classify_video(&e.title, &channel);
                    results.push(glyph_protocol::VideoCandidate {
                        thumbnail: Some(format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", e.id)),
                        duration_ms: e.duration.filter(|d| *d > 0.0).map(|d| (d * 1000.0) as u64),
                        id: e.id,
                        title: e.title,
                        channel,
                        kind,
                    });
                }
            }
        }
    }
    results.sort_by(|a, b| video_rank(b, artist, title).cmp(&video_rank(a, artist, title)));
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_native_search() {
        let v = serde_json::json!({"contents": [{"itemSectionRenderer": {"contents": [
            {"videoRenderer": {"videoId": "dQw4w9WgXcQ", "title": {"runs": [{"text": "Rick Astley - Never Gonna Give You Up"}]},
                "ownerText": {"runs": [{"text": "Rick Astley"}]}, "lengthText": {"simpleText": "3:33"}}},
            {"videoRenderer": {"videoId": "aaaaaaaaaaa", "title": {"runs": [{"text": "Live radio"}]}, "ownerText": {"runs": [{"text": "X"}]}}}
        ]}}]});
        let c = parse_native(&v);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].track.title, "Never Gonna Give You Up");
        assert_eq!(c[0].track.duration_ms, Some(213_000));
    }
    use crate::testutil::*;
    use futures::executor::block_on;

    #[test]
    fn search_reads_artist_from_title_and_accepts_nullable_channels() {
        let h = harness_with_ytdlp(all_secrets());
        h.cmds.on("ytsearch10:", concat!(
            r#"{"id":"album","title":"Daft Punk - Get Lucky (Album Version / Audio)","channel":"TheStruckFernVEVO","duration":372}"#,
            "\n",
            r#"{"id":"nullable","title":"Daft Punk - Get Lucky","channel":null,"uploader":null,"duration":369}"#,
        ));
        let hits = block_on(search(&h.svc, "Daft Punk Get Lucky audio")).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].track.artist, "Daft Punk");
        assert_eq!(hits[1].track.artist, "Daft Punk");
        let want = track("sp1", ProviderId::Spotify, "Get Lucky", "Daft Punk", 369);
        assert!(crate::resolver::score(&want, &hits[0]) >= crate::resolver::ACCEPT_SCORE);
    }

    #[test]
    fn durations() {
        assert_eq!(parse_iso8601_duration("PT3M45S"), Some(225_000));
        assert_eq!(parse_iso8601_duration("PT1H2M3S"), Some(3_723_000));
        assert_eq!(parse_iso8601_duration("PT45S"), Some(45_000));
        assert_eq!(parse_iso8601_duration("P1DT1S"), Some(86_401_000));
        assert_eq!(parse_iso8601_duration("garbage"), None);
    }

    #[test]
    fn search_uses_ytdlp_and_drops_livestreams() {
        let h = harness_with_ytdlp(all_secrets());
        h.cmds.on(
            "ytsearch10:",
            concat!(
                r#"{"id":"a1","title":"Daft Punk - Get Lucky (Official Audio)","channel":"Daft Punk - Topic"}"#,
                "\n",
                r#"{"id":"b2","title":"Live Set","channel":"Some Band","live_status":"is_live"}"#,
                "\n",
                r#"{"id":"c3","title":"Blocked","channel":"X","availability":"private"}"#,
                "\n",
                r#"{"id":"d4","title":"No Artist","channel":""}"#,
            ),
        );
        h.cmds.on(
            "a1",
            r#"{"id":"a1","title":"Daft Punk - Get Lucky (Official Audio)","channel":"Daft Punk - Topic","duration":369.0,"thumbnails":[{"url":"https://i.ytimg.com/small.jpg","width":120},{"url":"https://i.ytimg.com/big.jpg","width":480}]}"#,
        );
        let r = block_on(search(&h.svc, "get lucky")).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].track.id, "a1");
        assert_eq!(r[0].track.artist, "Daft Punk");
        assert_eq!(r[0].track.title, "Get Lucky (Official Audio)");
        assert_eq!(r[0].track.duration_ms, Some(369_000));
        assert_eq!(r[0].track.cover_url.as_deref(), Some("https://i.ytimg.com/big.jpg"));
        assert!(r[0].bonus > 0.2);
        assert_eq!(r[0].playback, Some(playback("a1")));
        // No API key was used, and the durations came from yt-dlp.
        assert_eq!(h.http.call_count("googleapis.com"), 0);
        assert_eq!(h.cmds.call_count("ytsearch10:get lucky"), 1);
    }

    #[test]
    fn results_survive_a_failing_detail_call() {
        let h = harness_with_ytdlp(all_secrets());
        h.cmds.on("ytsearch10:", r#"{"id":"a1","title":"Song","channel":"Artist","duration":200.0}"#);
        *h.cmds.missing.lock().unwrap() = Some("--skip-download".into());
        let r = block_on(search(&h.svc, "song")).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].track.duration_ms, Some(200_000));
        assert_eq!(h.cmds.call_count("--skip-download"), 0);
    }

    #[test]
    fn a_missing_binary_is_reported_as_not_configured() {
        let h = harness_with_ytdlp(all_secrets());
        *h.cmds.missing.lock().unwrap() = Some("ytsearch".into());
        assert_eq!(block_on(search(&h.svc, "x")).unwrap_err(), ProviderError::NotConfigured);
    }

    #[test]
    fn native_search_empty_contents_does_not_fall_back_to_ytdlp() {
        let h = harness_with_ytdlp(all_secrets());
        h.http.on("youtubei/v1/search", 200, r#"{"contents":{"twoColumnSearchResultsRenderer":{"primaryContents":{"sectionListRenderer":{"contents":[]}}}}}"#);
        let hits = block_on(search(&h.svc, "RUA1D2622252")).unwrap();
        assert!(hits.is_empty());
        assert_eq!(h.cmds.call_count("ytsearch10:"), 0);
    }

    #[test]
    fn lookup_artist_skips_topic_and_extracts_avatar_and_banner() {
        let h = harness(Default::default());
        h.http.on(
            "youtubei/v1/search",
            200,
            r#"{"contents":{"twoColumnSearchResultsRenderer":{"primaryContents":{"sectionListRenderer":{"contents":[{"itemSectionRenderer":{"contents":[
                {"channelRenderer":{"channelId":"UC_TOPIC","title":{"simpleText":"NTLXSQ? - Topic"},"thumbnail":{"thumbnails":[{"url":"//yt3.ggpht.com/topic=s176-c"}]}}},
                {"channelRenderer":{"channelId":"UC_REAL","title":{"simpleText":"NTLXSQ?"},"ownerBadges":[{"metadataBadgeRenderer":{"icon":{"iconType":"AUDIO_BADGE"}}}],"thumbnail":{"thumbnails":[{"url":"//yt3.ggpht.com/real=s176-c"}]}}}
            ]}}]}}}}}"#,
        );
        h.http.on(
            "youtubei/v1/browse",
            200,
            r#"{"metadata":{"channelMetadataRenderer":{"avatar":{"thumbnails":[{"url":"https://yt3.googleusercontent.com/real=s900-c"}]}}},"header":{"pageHeaderRenderer":{"content":{"pageHeaderViewModel":{"banner":{"imageBannerViewModel":{"image":{"sources":[{"url":"https://yt3.googleusercontent.com/banner=w2560"}]}}}}}}}}"#,
        );
        let a = block_on(lookup_artist(&h.svc, "NTLXSQ?", true)).unwrap().unwrap();
        assert_eq!(a.photo.as_deref(), Some("https://yt3.ggpht.com/real=s900-c"));
        assert_eq!(a.banner.as_deref(), Some("https://yt3.ggpht.com/banner=w2560"));
    }

    #[test]
    fn parses_compact_counts_and_audience_phrases() {
        assert_eq!(parse_compact_count("2.5K"), Some(2_500));
        assert_eq!(parse_compact_count("65.9M"), Some(65_900_000));
        assert_eq!(parse_compact_count("1.2B"), Some(1_200_000_000));
        assert_eq!(parse_compact_count("28,309,941"), Some(28_309_941));
        assert_eq!(parse_audience_phrase("Artist • 65.9M monthly audience"), Some(65_900_000));
        assert_eq!(parse_audience_phrase("Artist • 7K subscribers"), Some(7_000));
        assert_eq!(parse_audience_phrase("7 thousand subscribers"), Some(7_000));
        assert_eq!(parse_audience_phrase("41 subscribers"), Some(41));
        assert_eq!(parse_audience_phrase("28,309,941 monthly listeners"), Some(28_309_941));
        assert_eq!(parse_audience_phrase("Artist • 3 albums"), None);
    }

    #[test]
    fn lookup_music_artist_extracts_audience() {
        let h = harness(Default::default());
        h.http.on(
            "music.youtube.com/youtubei/v1/search",
            200,
            r#"{"contents":{"tabbedSearchResultsRenderer":{"tabs":[{"tabRenderer":{"content":{"sectionListRenderer":{"contents":[
                {"musicShelfRenderer":{"contents":[
                    {"musicResponsiveListItemRenderer":{"flexColumns":[
                        {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Indie Gem"}]}}},
                        {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Artist"},{"text":" • "},{"text":"2.5K monthly audience"}]}}}
                    ]}}
                ]}}
            ]}}}}]}}}"#,
        );
        let a = block_on(lookup_music_artist(&h.svc, "Indie Gem")).unwrap().unwrap();
        assert_eq!(a.name, "Indie Gem");
        assert_eq!(a.audience, Some(2_500));
    }
}
