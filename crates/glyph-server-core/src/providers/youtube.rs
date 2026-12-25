//! YouTube search: YouTube's own web search endpoint first (one HTTP request,
//! a few hundred ms), the `yt-dlp` binary as the fallback (no API key, no
//! quota; a flat search, then one follow-up call for the durations).
//! A Worker asks its companion first: YouTube lets most requests from
//! Cloudflare's network hang until they time out.
//! Playback is only ever the official IFrame embed (`embed_id` = video id),
//! so nothing is downloaded.

use super::*;
use crate::traits::{with_timeout, CommandError};

/// Results per search, like the old `search.list?maxResults=10`.
const MAX_RESULTS: usize = 10;
/// A flat search is fast; the detail call extracts ten pages.
const FLAT_TIMEOUT_MS: u64 = 8_000;
const DETAIL_TIMEOUT_MS: u64 = 12_000;
/// The companion's own web search; yt-dlp still fits into [`FLAT_TIMEOUT_MS`] after it.
const WEB_LINES_TIMEOUT_MS: u64 = 3_000;
/// How long a Worker waits for its companion before it also asks YouTube itself.
const COMPANION_HEAD_START_MS: u64 = 1_500;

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
    /// The public channel description, which is often the only biography for
    /// newer or independent artists without a Wikipedia article.
    pub description: Option<String>,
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
        if t.len() > suffix.len() && t.get(t.len() - suffix.len()..).is_some_and(|s| s.eq_ignore_ascii_case(suffix)) {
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

fn parse_channel_description(v: &serde_json::Value) -> Option<String> {
    let description = v["metadata"]["channelMetadataRenderer"]["description"]
        .as_str()
        .or_else(|| v["header"]["pageHeaderRenderer"]["content"]["pageHeaderViewModel"]["description"].as_str())?
        .trim();
    if description.is_empty() {
        return None;
    }
    let mut description = description.to_string();
    if description.chars().count() > 1_000 {
        description = description.chars().take(997).collect::<String>();
        description.push_str("...");
    }
    Some(description)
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
        return Ok(Some(YouTubeArtist { photo: search_photo, banner: None, subscribers, description: None }));
    }
    let browse_body = serde_json::json!({
        "context": {"client": {"clientName": "WEB", "clientVersion": WEB_CLIENT_VERSION, "hl": "en", "gl": "US"}},
        "browseId": cid,
    });
    let (browse_photo, banner, description) = match fetch_json::<serde_json::Value>(svc, innertube_post(BROWSE_URL, browse_body)).await {
        Ok(b) => {
            let (photo, banner) = parse_channel_browse(&b);
            (photo, banner, parse_channel_description(&b))
        }
        Err(_) => (None, None, None),
    };
    Ok(Some(YouTubeArtist {
        photo: browse_photo.or(search_photo),
        banner,
        subscribers,
        description,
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

/// The first page of a public playlist (no key).
pub(crate) async fn browse_playlist(svc: &Services, id: &str) -> PResult<serde_json::Value> {
    fetch_json(svc, innertube_post(BROWSE_URL, serde_json::json!({
        "context": {"client": {"clientName": "WEB", "clientVersion": WEB_CLIENT_VERSION, "hl": "en", "gl": "US"}},
        "browseId": format!("VL{id}"),
    }))).await
}

#[derive(Default)]
pub(crate) struct PlaylistPage {
    pub name: Option<String>,
    pub tracks: Vec<Track>,
    /// "182 videos" in the header.
    pub total: Option<usize>,
    pub has_more: bool,
}

/// Songs of a playlist page: new `lockupViewModel` and old `playlistVideoRenderer` rows.
pub(crate) fn parse_playlist(v: &serde_json::Value) -> PlaylistPage {
    use serde_json::Value;
    fn length(v: &Value) -> Option<u64> {
        match v {
            Value::Object(o) => o.get("text").and_then(|t| t.as_str()).filter(|t| t.contains(':')).and_then(parse_length)
                .or_else(|| o.values().find_map(length)),
            Value::Array(a) => a.iter().find_map(length),
            _ => None,
        }
    }
    fn add(out: &mut PlaylistPage, id: Option<&str>, title: Option<String>, channel: &str, duration_ms: Option<u64>) {
        let (Some(id), Some(title)) = (id.filter(|id| crate::media::valid_video_id(id)), title) else { return };
        if out.tracks.iter().any(|t| t.id == id) { return; }
        let mut track = new_track(id, ProviderId::YouTube, &title, channel.trim_end_matches(" - Topic"));
        track.duration_ms = duration_ms;
        track.permalink = Some(format!("https://www.youtube.com/watch?v={id}"));
        out.tracks.push(track);
    }
    fn walk(v: &Value, out: &mut PlaylistPage) {
        match v {
            Value::Object(o) => {
                if let Some(l) = o.get("lockupViewModel") {
                    if l["contentType"] == "LOCKUP_CONTENT_TYPE_VIDEO" {
                        let md = &l["metadata"]["lockupMetadataViewModel"];
                        let by = md["metadata"]["contentMetadataViewModel"]["metadataRows"][0]["metadataParts"][0]["text"]["content"].as_str().unwrap_or("");
                        // "Shakira and 2 more": the first name.
                        let by = by.rsplit_once(" and ").filter(|(_, rest)| rest.ends_with(" more")).map_or(by, |(first, _)| first);
                        add(out, l["contentId"].as_str(), md["title"]["content"].as_str().map(str::to_string), by, length(&l["contentImage"]));
                    }
                    return;
                }
                if let Some(r) = o.get("playlistVideoRenderer") {
                    let ms = r["lengthSeconds"].as_str().and_then(|s| s.parse::<u64>().ok()).map(|s| s * 1000);
                    add(out, r["videoId"].as_str(), text_of(&r["title"]), &text_of(&r["shortBylineText"]).unwrap_or_default(), ms);
                    return;
                }
                out.has_more |= o.contains_key("continuationCommand");
                o.values().for_each(|x| walk(x, out));
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            Value::String(s) if out.total.is_none() => {
                out.total = s.strip_suffix(" videos").or_else(|| s.strip_suffix(" video")).and_then(|n| n.replace(',', "").parse().ok());
            }
            _ => {}
        }
    }
    let mut out = PlaylistPage::default();
    walk(&v["header"], &mut out);
    out.has_more = false;
    walk(&v["contents"], &mut out);
    out.name = v["metadata"]["playlistMetadataRenderer"]["title"].as_str().or(v["header"]["pageHeaderRenderer"]["pageTitle"].as_str()).map(str::to_string);
    out
}

/// One video of a web search response.
struct WebVideo {
    id: String,
    title: String,
    channel: String,
    duration_ms: u64,
}

fn web_thumb(id: &str) -> String {
    format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")
}

/// The videos of a web search response, each once (live streams, premieres
/// and broken entries left out).
fn web_videos(v: &serde_json::Value) -> Vec<WebVideo> {
    let mut found = Vec::new();
    video_renderers(v, &mut found);
    let mut seen = std::collections::HashSet::new();
    found
        .into_iter()
        .filter_map(|r| {
            let id = r["videoId"].as_str().filter(|id| crate::media::valid_video_id(id))?;
            let title = text_of(&r["title"])?;
            let duration_ms = text_of(&r["lengthText"]).and_then(|s| parse_length(&s))?;
            let channel = text_of(&r["ownerText"]).or_else(|| text_of(&r["longBylineText"])).unwrap_or_default();
            seen.insert(id.to_string()).then(|| WebVideo { id: id.to_string(), title, channel, duration_ms })
        })
        .collect()
}

/// Candidates from a web search response.
pub(crate) fn parse_native(v: &serde_json::Value) -> Vec<Candidate> {
    let mut out = Vec::new();
    for WebVideo { id, title: raw_title, channel, duration_ms } in web_videos(v) {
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
        let mut t = new_track(&id, ProviderId::YouTube, &title, &artist);
        t.duration_ms = Some(duration_ms);
        t.cover_url = Some(web_thumb(&id));
        t.permalink = Some(format!("https://www.youtube.com/watch?v={id}"));
        out.push(Candidate { track: t, bonus, playback: Some(playback(&id)) });
        if out.len() >= MAX_RESULTS {
            break;
        }
    }
    out
}

/// One request to YouTube's web search (videos only).
async fn web_search(svc: &Services, q: &str) -> PResult<serde_json::Value> {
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
    fetch_json(svc, req).await
}

async fn native_search(svc: &Services, q: &str) -> PResult<Vec<Candidate>> {
    let v = web_search(svc, q).await?;
    let out = parse_native(&v);
    // A valid YouTube search payload with 0 results (e.g. an unindexed ISRC)
    // is a genuine miss; do not burn seconds spawning yt-dlp for it.
    if out.is_empty() && v.get("contents").is_none() {
        return Err(ProviderError::Parse);
    }
    Ok(out)
}

/// The companion's answer to a Worker's `ytsearch10:` command without
/// yt-dlp: the same JSON lines from YouTube's web search, in a fraction of
/// the time. `None` (blocked, slow, no video in a format known here): run
/// yt-dlp, whose parser is updated on its own.
pub async fn web_search_lines(svc: &Services, q: &str) -> Option<String> {
    let v = with_timeout(&*svc.rt, WEB_LINES_TIMEOUT_MS, web_search(svc, q)).await?.ok()?;
    let lines: String = web_videos(&v)
        .into_iter()
        .take(MAX_RESULTS)
        .map(|w| {
            let line = serde_json::json!({
                "id": w.id, "title": w.title, "channel": w.channel,
                "duration": w.duration_ms as f64 / 1000.0, "thumbnail": web_thumb(&w.id),
            });
            format!("{line}\n")
        })
        .collect();
    (!lines.is_empty()).then_some(lines)
}

/// `companion` first, `own` (this server's web search) once the companion
/// failed or needs longer than its head start. Any answer of the companion
/// counts; an own one without hits only once the companion failed.
async fn companion_first<T>(
    svc: &Services,
    companion: impl std::future::Future<Output = PResult<Vec<T>>>,
    own: impl std::future::Future<Output = PResult<Vec<T>>>,
) -> PResult<Vec<T>> {
    use futures::future::{select, Either};
    let mut companion = Box::pin(companion);
    let own = Box::pin(own);
    match with_timeout(&*svc.rt, COMPANION_HEAD_START_MS, companion.as_mut()).await {
        Some(Err(e)) => return own.await.map_err(|_| e),
        Some(hits) => return hits,
        None => {}
    }
    match select(companion, own).await {
        Either::Left((Err(e), own)) => own.await.map_err(|_| e),
        Either::Left((hits, _)) => hits,
        Either::Right((Ok(hits), _)) if !hits.is_empty() => Ok(hits),
        Either::Right((own, companion)) => match companion.await {
            Err(e) => own.map_err(|_| e),
            hits => hits,
        },
    }
}

pub async fn search(svc: &Services, q: &str) -> PResult<Vec<Candidate>> {
    let own = async { with_timeout(&*svc.rt, 4_000, native_search(svc, q)).await.unwrap_or(Err(ProviderError::Timeout)) };
    if svc.config.ytdlp_is_remote() {
        return companion_first(svc, command_search(svc, q), own).await;
    }
    // Seconds faster than starting yt-dlp; yt-dlp stays the fallback (also
    // when YouTube answers the web request with a bot check).
    if let Ok(hits) = own.await {
        return Ok(hits);
    }
    command_search(svc, q).await
}

/// Search through the yt-dlp command (on a Worker: the companion).
async fn command_search(svc: &Services, q: &str) -> PResult<Vec<Candidate>> {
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
    web_videos(v)
        .into_iter()
        .take(MAX_RESULTS)
        .map(|w| glyph_protocol::VideoCandidate {
            kind: classify_video(&w.title, &w.channel),
            thumbnail: Some(web_thumb(&w.id)),
            duration_ms: Some(w.duration_ms),
            id: w.id,
            title: w.title,
            channel: w.channel,
        })
        .collect()
}

/// Search YouTube for watchable music videos, preferring real music videos over
/// static auto-generated Topic uploads.
pub async fn search_videos(
    svc: &Services,
    query: &str,
    artist: &str,
    title: &str,
) -> PResult<Vec<glyph_protocol::VideoCandidate>> {
    let own = async {
        let v = with_timeout(&*svc.rt, 5_000, web_search(svc, query)).await.unwrap_or(Err(ProviderError::Timeout))?;
        Ok(parse_native_videos(&v))
    };
    let mut results = if svc.config.ytdlp_is_remote() {
        companion_first(svc, command_search_videos(svc, query), own).await.unwrap_or_default()
    } else {
        match own.await {
            Ok(hits) if !hits.is_empty() => hits,
            _ => command_search_videos(svc, query).await.unwrap_or_default(),
        }
    };
    results.sort_by(|a, b| video_rank(b, artist, title).cmp(&video_rank(a, artist, title)));
    Ok(results)
}

/// Music videos through the yt-dlp command (on a Worker: the companion).
async fn command_search_videos(svc: &Services, query: &str) -> PResult<Vec<glyph_protocol::VideoCandidate>> {
    let bin = svc.config.ytdlp_path.clone().ok_or(ProviderError::NotConfigured)?;
    let mut args = base_args();
    args.push("--dump-json".into());
    args.push("--flat-playlist".into());
    args.push(format!("ytsearch{MAX_RESULTS}:{query}"));
    let mut seen = std::collections::HashSet::new();
    let mut results = Vec::new();
    for e in run(svc, &bin, &args, FLAT_TIMEOUT_MS).await? {
        if !crate::media::valid_video_id(&e.id) || e.title.is_empty() || !seen.insert(e.id.clone()) {
            continue;
        }
        if e.live_status.as_deref().is_some_and(|s| s != "not_live") || e.availability.as_deref() == Some("private") {
            continue;
        }
        let channel = e.channel.filter(|s| !s.is_empty()).or(e.uploader).unwrap_or_default();
        let kind = classify_video(&e.title, &channel);
        results.push(glyph_protocol::VideoCandidate {
            thumbnail: Some(web_thumb(&e.id)),
            duration_ms: e.duration.filter(|d| *d > 0.0).map(|d| (d * 1000.0) as u64),
            id: e.id,
            title: e.title,
            channel,
            kind,
        });
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;
    use futures::executor::block_on;
    use std::sync::Arc;

    #[test]
    fn parses_native_and_nullable_channel_searches() {
        let v = serde_json::json!({"contents": [{"itemSectionRenderer": {"contents": [
            {"videoRenderer": {"videoId": "dQw4w9WgXcQ", "title": {"runs": [{"text": "Rick Astley - Never Gonna Give You Up"}]},
                "ownerText": {"runs": [{"text": "Rick Astley"}]}, "lengthText": {"simpleText": "3:33"}}},
            {"videoRenderer": {"videoId": "aaaaaaaaaaa", "title": {"runs": [{"text": "Live radio"}]}, "ownerText": {"runs": [{"text": "X"}]}}}
        ]}}]});
        let c = parse_native(&v);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].track.title, "Never Gonna Give You Up");
        assert_eq!(c[0].track.duration_ms, Some(213_000));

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
        assert_eq!(h.http.call_count("googleapis.com"), 0);
        assert_eq!(h.cmds.call_count("ytsearch10:get lucky"), 1);
    }

    #[test]
    fn failing_detail_survives_and_missing_binary_reports_not_configured() {
        let h = harness_with_ytdlp(all_secrets());
        h.cmds.on("ytsearch10:", r#"{"id":"a1","title":"Song","channel":"Artist","duration":200.0}"#);
        *h.cmds.missing.lock().unwrap() = Some("--skip-download".into());
        let r = block_on(search(&h.svc, "song")).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].track.duration_ms, Some(200_000));
        assert_eq!(h.cmds.call_count("--skip-download"), 0);

        let h2 = harness_with_ytdlp(all_secrets());
        *h2.cmds.missing.lock().unwrap() = Some("ytsearch".into());
        assert_eq!(block_on(search(&h2.svc, "x")).unwrap_err(), ProviderError::NotConfigured);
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
    fn worker_asks_its_companion_first_and_youtube_as_backup() {
        const WEB: &str = r#"{"contents":[{"videoRenderer":{"videoId":"dQw4w9WgXcQ","title":{"simpleText":"Rick Astley - Never Gonna Give You Up"},"ownerText":{"runs":[{"text":"Rick Astley"}]},"lengthText":{"simpleText":"3:33"}}}]}"#;
        let worker = || {
            let mut h = harness_with_ytdlp(all_secrets());
            Arc::get_mut(&mut h.svc).unwrap().config.ytdlp_path = Some(crate::config::REMOTE_YTDLP.into());
            h
        };
        // The companion's lines read like the web search itself.
        let h = harness_with_ytdlp(all_secrets());
        h.http.on("youtubei/v1/search", 200, WEB);
        let lines = block_on(web_search_lines(&h.svc, "rick")).unwrap();
        let web = block_on(search(&h.svc, "rick")).unwrap();
        assert_eq!(h.cmds.call_count("ytsearch10:"), 0);

        let h = worker();
        h.cmds.on("ytsearch10:rick", &lines);
        assert_eq!(block_on(search(&h.svc, "rick")).unwrap(), web);
        assert_eq!(h.http.call_count("youtubei"), 0, "no request that YouTube lets hang");

        // Companion out: YouTube is asked from here.
        let h = worker();
        *h.cmds.failed.lock().unwrap() = Some("ytsearch10:".into());
        h.http.on("youtubei/v1/search", 200, WEB);
        assert_eq!(block_on(search(&h.svc, "rick")).unwrap(), web);

        // Both out: the companion's error, a network one, never pauses YouTube.
        let h = worker();
        *h.cmds.failed.lock().unwrap() = Some("ytsearch10:".into());
        assert_eq!(block_on(search(&h.svc, "rick")).unwrap_err(), ProviderError::Network);

        // Slow companion: own hits win, an own miss waits for it and stays a miss if it fails.
        h.rt.instant_sleep.store(true, std::sync::atomic::Ordering::SeqCst);
        let slow = |answer: PResult<Vec<u8>>| {
            let (mut polls, mut answer) = (0, Some(answer));
            std::future::poll_fn(move |cx| {
                polls += 1;
                cx.waker().wake_by_ref();
                if polls < 4 { std::task::Poll::Pending } else { std::task::Poll::Ready(answer.take().unwrap()) }
            })
        };
        let first = |companion, own| block_on(companion_first(&h.svc, slow(companion), std::future::ready(own)));
        assert_eq!(first(Ok(vec![1]), Ok(vec![2])), Ok(vec![2]));
        assert_eq!(first(Ok(vec![1]), Ok(vec![])), Ok(vec![1]));
        assert_eq!(first(Err(ProviderError::Network), Ok(vec![])), Ok(vec![]));
        assert_eq!(first(Err(ProviderError::Network), Err(ProviderError::Parse)), Err(ProviderError::Network));

        // A page without a video known here is left to yt-dlp.
        let h = harness_with_ytdlp(all_secrets());
        h.http.on("youtubei/v1/search", 200, r#"{"contents":[{"lockupViewModel":{}}]}"#);
        assert!(block_on(web_search_lines(&h.svc, "rick")).is_none());
    }

    #[test]
    fn lookup_artist_and_music_audience() {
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

        let h2 = harness(Default::default());
        h2.http.on(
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
        let ma = block_on(lookup_music_artist(&h2.svc, "Indie Gem")).unwrap().unwrap();
        assert_eq!(ma.name, "Indie Gem");
        assert_eq!(ma.audience, Some(2_500));
    }
}
