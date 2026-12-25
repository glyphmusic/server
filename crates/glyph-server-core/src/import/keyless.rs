//! Public lists read without any key: the Spotify embed page, YouTube's own
//! web endpoint and Apple Music pages. Only the first 100 songs; `next_offset`
//! says that there are more, and the app then reads the whole list itself.

use super::{map_err, own_cover, PageResponse, IMPORT_PAGE_SIZE};
use crate::error::ApiErr;
use crate::providers::{fetch, fetch_json, new_track, youtube};
use crate::traits::{HttpRequest, Services};
use glyph_protocol::{ImportResponse, ProviderId, Track};
use serde_json::Value;

/// Pages after the first are the app's job.
pub(super) fn first_page_only() -> ApiErr {
    ApiErr::new(409, "import_client_update_required", "update Glyph to import more than 100 songs")
}

fn page(name: String, source: ProviderId, mut tracks: Vec<Track>, more: bool, total: Option<usize>, cover: Option<String>) -> PageResponse {
    let more = more || tracks.len() > IMPORT_PAGE_SIZE;
    tracks.truncate(IMPORT_PAGE_SIZE);
    PageResponse { list: ImportResponse { name, source, tracks }, next_offset: more.then_some(IMPORT_PAGE_SIZE), total, cover }
}

/// The JSON in `<script id="...">`.
fn script_json(html: &str, id: &str) -> Option<Value> {
    let rest = &html[html.find(&format!("id=\"{id}\""))?..];
    let body = &rest[rest.find('>')? + 1..];
    serde_json::from_str(&body[..body.find("</script>")?]).ok()
}

async fn html(svc: &Services, url: String) -> Result<String, ApiErr> {
    let request = HttpRequest::get(url).header("accept-language", "en");
    Ok(String::from_utf8_lossy(&fetch(svc, request).await.map_err(map_err)?).into_owned())
}

pub(super) async fn spotify(svc: &Services, id: &str) -> Result<PageResponse, ApiErr> {
    let mut state = Value::Null;
    // Now and then Spotify answers with a page that has no list in it.
    for _ in 0..2 {
        let body = html(svc, format!("https://open.spotify.com/embed/playlist/{id}")).await?;
        state = script_json(&body, "__NEXT_DATA__").map(|v| v["props"]["pageProps"]["state"].clone()).unwrap_or_default();
        if state["data"]["entity"]["trackList"].is_array() {
            break;
        }
    }
    let entity = &state["data"]["entity"];
    let rows = entity["trackList"].as_array().ok_or_else(|| ApiErr::not_found("playlist not found or not public"))?;
    let tracks = rows.iter().filter(|t| t["entityType"].as_str().is_none_or(|kind| kind == "track")).filter_map(|t| {
        let id = t["uri"].as_str()?.strip_prefix("spotify:track:")?;
        let artist = t["subtitle"].as_str().unwrap_or("").replace(",\u{a0}", ", ");
        let mut track = new_track(id, ProviderId::Spotify, t["title"].as_str()?, &artist);
        track.duration_ms = t["duration"].as_u64().filter(|ms| *ms > 0);
        track.permalink = Some(format!("https://open.spotify.com/track/{id}"));
        track.explicit = t["isExplicit"].as_bool() == Some(true);
        Some(track)
    }).collect();
    // The page stops at 100 rows without saying so: ask how long the list is.
    let total = if rows.len() < IMPORT_PAGE_SIZE { Some(rows.len()) } else {
        match state["settings"]["session"]["accessToken"].as_str() {
            Some(token) => {
                let request = HttpRequest::get(format!("https://spclient.wg.spotify.com/playlist/v2/playlist/{id}?format=json&from=0&length=1"))
                    .header("accept", "application/json").header("authorization", format!("Bearer {token}"));
                fetch_json::<Value>(svc, request).await.ok().and_then(|v| v["length"].as_u64()).map(|n| n as usize)
            }
            None => None,
        }
    };
    let name = entity["name"].as_str().unwrap_or("Spotify playlist").to_string();
    let cover = own_cover(entity["coverArt"]["sources"][0]["url"].as_str());
    // Unknown length: rather let the app read it than save half a list.
    Ok(page(name, ProviderId::Spotify, tracks, total.is_none_or(|n| n > IMPORT_PAGE_SIZE), total, cover))
}

pub(super) async fn youtube(svc: &Services, id: &str) -> Result<PageResponse, ApiErr> {
    let v = youtube::browse_playlist(svc, id).await.map_err(map_err)?;
    let list = youtube::parse_playlist(&v);
    if list.tracks.is_empty() {
        return Err(ApiErr::not_found("playlist not found or not public"));
    }
    let more = match list.total {
        Some(n) => n > IMPORT_PAGE_SIZE,
        None => list.has_more,
    };
    let pictures = &v["microformat"]["microformatDataRenderer"]["thumbnail"]["thumbnails"];
    let cover = own_cover(pictures.as_array().and_then(|a| a.last()).and_then(|p| p["url"].as_str()));
    Ok(page(list.name.unwrap_or_else(|| "YouTube playlist".into()), ProviderId::YouTube, list.tracks, more, None, cover))
}

/// `path` is `<country>/<playlist|album>/<id>`, checked by `parse_url`.
pub(super) async fn apple(svc: &Services, path: &str) -> Result<PageResponse, ApiErr> {
    fn songs(v: &Value, out: &mut Vec<Track>) {
        match v {
            Value::Object(o) => {
                let song = &v["contentDescriptor"];
                if let (Some("song"), Some(title)) = (song["kind"].as_str(), v["title"].as_str()) {
                    let artist = v["subtitleLinks"].as_array().map(|l| l.iter().filter_map(|x| x["title"].as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default();
                    let id = format!("apple:{}", song["identifiers"]["storeAdamID"].as_str().unwrap_or(""));
                    if out.iter().any(|t| t.id == id) { return; }
                    let mut track = new_track(id, ProviderId::MusicBrainz, title, &artist);
                    track.album = v["tertiaryLinks"][0]["title"].as_str().map(str::to_string);
                    track.duration_ms = v["duration"].as_u64();
                    track.cover_url = v["artwork"]["dictionary"]["url"].as_str().map(|u| u.replace("{w}x{h}bb.{f}", "600x600bb.jpg"));
                    track.permalink = song["url"].as_str().map(str::to_string);
                    out.push(track);
                    return;
                }
                o.values().for_each(|x| songs(x, out));
            }
            Value::Array(a) => a.iter().for_each(|x| songs(x, out)),
            _ => {}
        }
    }
    let body = html(svc, format!("https://music.apple.com/{path}")).await?;
    let mut tracks = Vec::new();
    songs(&script_json(&body, "serialized-server-data").unwrap_or_default(), &mut tracks);
    if tracks.is_empty() {
        return Err(ApiErr::not_found("playlist not found or not public"));
    }
    // The schema.org block of the page carries the name and the real length.
    let mut meta = Value::Null;
    let mut rest = body.as_str();
    while let Some(i) = rest.find("application/ld+json") {
        rest = &rest[i..];
        let (Some(open), Some(close)) = (rest.find('>'), rest.find("</script>")) else { break };
        if let Some(v) = rest.get(open + 1..close).and_then(|s| serde_json::from_str::<Value>(s.trim()).ok()) {
            if matches!(v["@type"].as_str(), Some("MusicPlaylist" | "MusicAlbum")) { meta = v; break; }
        }
        rest = &rest[close..];
    }
    // Album rows name an artist only when it differs from the album's.
    let by = match &meta["byArtist"] {
        Value::Array(a) => a.iter().filter_map(|x| x["name"].as_str()).collect::<Vec<_>>().join(", "),
        one => one["name"].as_str().unwrap_or("").to_string(),
    };
    tracks.iter_mut().filter(|t| t.artist.is_empty()).for_each(|t| t.artist = by.clone());
    let total = meta["numTracks"].as_u64().map(|n| n as usize);
    let more = total.is_some_and(|n| n > IMPORT_PAGE_SIZE);
    // The page only names a wide card picture: ask for it as a square.
    let cover = body.split_once("property=\"og:image\" content=\"").and_then(|(_, r)| r.split('"').next())
        .filter(|u| u.contains(".mzstatic.com/image/thumb/"))
        .and_then(|u| u.rsplit_once('/'))
        .map(|(base, _)| format!("{base}/600x600cc.jpg"));
    Ok(page(meta["name"].as_str().unwrap_or("Apple Music").to_string(), ProviderId::MusicBrainz, tracks, more, total, own_cover(cover.as_deref())))
}
