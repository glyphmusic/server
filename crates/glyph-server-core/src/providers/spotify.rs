//! Spotify Web API (client credentials): metadata only, no playback.

use super::*;
use crate::traits::HttpRequest;

#[derive(Deserialize)]
pub(crate) struct SpTrack {
    pub id: Option<String>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub artists: Vec<Named>,
    pub album: Option<Album>,
    pub duration_ms: Option<u64>,
    pub external_ids: Option<ExtIds>,
    pub external_urls: Option<ExtUrls>,
    #[serde(default)]
    pub explicit: Option<bool>,
    #[serde(default)]
    pub popularity: Option<u32>,
}
#[derive(Deserialize)]
pub(crate) struct Named {
    #[serde(default)]
    pub name: String,
}
#[derive(Deserialize)]
pub(crate) struct Album {
    pub name: Option<String>,
    #[serde(default)]
    pub images: Vec<Image>,
}
#[derive(Deserialize)]
pub(crate) struct Image {
    pub url: String,
    #[serde(default)]
    pub width: Option<u32>,
}
#[derive(Deserialize)]
pub(crate) struct ExtIds {
    pub isrc: Option<String>,
}
#[derive(Deserialize)]
pub(crate) struct ExtUrls {
    pub spotify: Option<String>,
}

pub(crate) async fn token(svc: &Services) -> PResult<String> {
    let s = &svc.config.secrets;
    let (id, secret) = match (&s.spotify_client_id, &s.spotify_client_secret) {
        (Some(i), Some(s)) => (i, s),
        _ => return Err(ProviderError::NotConfigured),
    };
    soundcloud::cached_token(svc, "token:spotify", "https://accounts.spotify.com/api/token", id, secret).await
}

pub(crate) fn to_track(t: SpTrack) -> Option<Track> {
    let id = t.id?;
    if t.name.is_empty() {
        return None;
    }
    let artist = t.artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ");
    let mut out = new_track(&id, ProviderId::Spotify, &t.name, &artist);
    out.duration_ms = t.duration_ms;
    if let Some(a) = t.album {
        out.album = a.name;
        out.cover_url = a
            .images
            .into_iter()
            .max_by_key(|i| i.width.unwrap_or(0))
            .map(|i| glyph_protocol::images::high_quality_url(&i.url));
    }
    out.isrc = t.external_ids.and_then(|e| e.isrc);
    out.permalink = t.external_urls.and_then(|u| u.spotify);
    if let Some(exp) = t.explicit {
        out.set_rating(if exp {
            glyph_protocol::ExplicitRating::Explicit
        } else {
            glyph_protocol::ExplicitRating::Clean
        });
    }
    out.popularity = t.popularity.map(|p| p.min(100));
    Some(out)
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpotifyArtist {
    pub name: String,
    pub genres: Vec<String>,
    pub url: Option<String>,
    pub photo: Option<String>,
    pub followers: Option<u64>,
}

/// Looks up an exact-name artist in Spotify's official catalog (genres, URL, portrait, followers).
pub async fn lookup_artist(svc: &Services, name: &str) -> PResult<Option<SpotifyArtist>> {
    #[derive(Deserialize)]
    struct Resp {
        artists: Page,
    }
    #[derive(Deserialize)]
    struct Page {
        #[serde(default)]
        items: Vec<SpArtist>,
    }
    #[derive(Deserialize)]
    struct Followers {
        #[serde(default, deserialize_with = "de_u64_lenient")]
        total: Option<u64>,
    }
    #[derive(Deserialize)]
    struct SpArtist {
        #[serde(default)]
        name: String,
        #[serde(default)]
        genres: Vec<String>,
        #[serde(default)]
        images: Vec<Image>,
        external_urls: Option<ExtUrls>,
        #[serde(default)]
        followers: Option<Followers>,
    }
    let tok = token(svc).await?;
    let url = build_url("https://api.spotify.com/v1/search", &[("q", name), ("type", "artist"), ("limit", "5")]);
    let (k, v) = auth(&tok);
    let resp: Resp = fetch_json(svc, HttpRequest::get(url).header(k, v)).await?;
    let want = crate::merge::plain_words(name);
    let hit = resp
        .artists
        .items
        .into_iter()
        .filter(|a| !want.is_empty() && crate::merge::artist_names_match(&a.name, name))
        .max_by_key(|a| a.followers.as_ref().and_then(|f| f.total).unwrap_or(0));
    Ok(hit.map(|a| {
        let photo = a
            .images
            .into_iter()
            .filter(|i| i.url.starts_with("https://"))
            .max_by_key(|i| i.width.unwrap_or(0))
            .map(|i| i.url);
        SpotifyArtist {
            name: a.name,
            genres: a.genres,
            url: a.external_urls.and_then(|u| u.spotify),
            photo,
            followers: a.followers.and_then(|f| f.total),
        }
    }))
}

/// Extracts Spotify's monthly listeners count from a public `open.spotify.com/artist/<id>` page.
/// Prefers the exact comma-separated count in `data-testid="monthly-listeners-label"` and falls
/// back to the compact meta-tag count (e.g. `2.5K monthly listeners`, `28.3M monthly listeners`).
pub(crate) fn parse_monthly_listeners(html: &str) -> Option<u64> {
    if let Some((_, rest)) = html.split_once("monthly-listeners-label") {
        if let Some((_, after_gt)) = rest.split_once('>') {
            let text = after_gt.split('<').next().unwrap_or("");
            if let Some(n) = super::youtube::parse_audience_phrase(text) {
                return Some(n);
            }
        }
    }
    let lower = html.to_ascii_lowercase();
    let needle = " monthly listeners";
    let mut start = 0;
    while let Some(pos) = lower[start..].find(needle) {
        let abs = start + pos;
        let prefix = &html[..abs];
        let tok_start = prefix
            .rfind(|c: char| !(c.is_ascii_digit() || matches!(c, ',' | '.' | 'K' | 'M' | 'B' | 'k' | 'm' | 'b')))
            .map(|i| i + 1)
            .unwrap_or(0);
        let token = &prefix[tok_start..];
        if let Some(n) = super::youtube::parse_compact_count(token) {
            return Some(n);
        }
        start = abs + needle.len();
    }
    None
}

/// Fetches monthly listeners from a verified `https://open.spotify.com/artist/<id>` URL.
pub async fn fetch_monthly_listeners(svc: &Services, artist_url: &str) -> Option<u64> {
    let parsed = url::Url::parse(artist_url).ok()?;
    if parsed.scheme() != "https" || parsed.host_str() != Some("open.spotify.com") {
        return None;
    }
    let mut segs = parsed.path_segments()?;
    let id = match (segs.next(), segs.next(), segs.next()) {
        (Some("artist"), Some(id), None) => id,
        (Some(intl), Some("artist"), Some(id)) if intl.starts_with("intl-") => id,
        _ => return None,
    };
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let canonical = format!("https://open.spotify.com/artist/{id}");
    let body = fetch(svc, HttpRequest::get(canonical).header("accept-language", "en-US,en;q=0.9")).await.ok()?;
    let html = std::str::from_utf8(&body).ok()?;
    parse_monthly_listeners(html)
}

/// Checks whether Spotify's official artist catalog contains an exact-name match.
pub async fn artist_exists(svc: &Services, name: &str) -> PResult<Option<(String, Vec<String>, Option<String>)>> {
    Ok(lookup_artist(svc, name).await?.map(|a| (a.name, a.genres, a.url)))
}

pub(crate) fn auth(tok: &str) -> (&'static str, String) {
    ("authorization", format!("Bearer {tok}"))
}

pub async fn search(svc: &Services, q: &str) -> PResult<Vec<Candidate>> {
    #[derive(Deserialize)]
    struct Resp {
        tracks: Page,
    }
    #[derive(Deserialize)]
    struct Page {
        #[serde(default)]
        items: Vec<SpTrack>,
    }
    let tok = token(svc).await?;
    let url = build_url("https://api.spotify.com/v1/search", &[("q", q), ("type", "track"), ("limit", "10")]);
    let (k, v) = auth(&tok);
    let resp: Resp = fetch_json(svc, HttpRequest::get(url).header(k, v)).await?;
    Ok(resp.tracks.items.into_iter().filter_map(to_track).map(|t| candidate(t, None)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;
    use futures::executor::block_on;

    #[test]
    fn maps_isrc_and_cover() {
        let h = harness(all_secrets());
        h.http.on("api/token", 200, r#"{"access_token":"T","expires_in":3600}"#);
        h.http.on(
            "v1/search",
            200,
            r#"{"tracks":{"items":[{"id":"s1","name":"N","artists":[{"name":"A"},{"name":"B"}],
            "album":{"name":"Alb","images":[{"url":"http://i"}]},"duration_ms":200000,
            "external_ids":{"isrc":"USX"},"external_urls":{"spotify":"http://sp"}}]}}"#,
        );
        let r = block_on(search(&h.svc, "n")).unwrap();
        let t = &r[0].track;
        assert_eq!((t.artist.as_str(), t.isrc.as_deref(), t.album.as_deref()), ("A, B", Some("USX"), Some("Alb")));
        assert!(r[0].playback.is_none());
    }

    #[test]
    fn parses_monthly_listeners_from_html() {
        let exact = r#"<meta name="description" content="Artist · 28.3M monthly listeners."/><div data-testid="monthly-listeners-label">28,309,941 monthly listeners</div>"#;
        assert_eq!(parse_monthly_listeners(exact), Some(28_309_941));

        let meta_only = r#"<meta name="description" content="Listen to Indie Gem on Spotify. Artist · 2.5K monthly listeners."/>"#;
        assert_eq!(parse_monthly_listeners(meta_only), Some(2_500));
    }
}
