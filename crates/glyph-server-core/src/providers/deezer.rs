//! Deezer public API: metadata + official 30 s previews. No key required.

use super::*;
use crate::traits::HttpRequest;

#[derive(Deserialize)]
pub(crate) struct DzTrack {
    pub id: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub duration: Option<u64>,
    pub preview: Option<String>,
    pub link: Option<String>,
    pub isrc: Option<String>,
    pub artist: Option<DzArtist>,
    #[serde(default)]
    contributors: Option<Vec<DzArtist>>,
    pub album: Option<DzAlbum>,
    #[serde(default)]
    pub explicit_lyrics: Option<bool>,
    /// Deezer content rating code: 0 = naturally clean, 1 = explicit,
    /// 2 = unknown, 3 = edited/clean, 4/7 = partially explicit, 6 = no advice.
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub explicit_content_lyrics: Option<u64>,
    #[serde(default, deserialize_with = "de_u64_lenient")]
    pub rank: Option<u64>,
}
#[derive(Deserialize)]
pub(crate) struct DzArtist {
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    pub name: String,
}
#[derive(Deserialize)]
pub(crate) struct DzAlbum {
    pub title: Option<String>,
    pub cover_xl: Option<String>,
    pub cover_big: Option<String>,
    pub cover_medium: Option<String>,
}

impl DzTrack {
    // The top list and track details include contributors. Search and album
    // rows often have only the lead artist, even for the same recording.
    fn artist_line(&self) -> String {
        let mut names = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for artist in self.artist.iter().chain(self.contributors.iter().flatten()) {
            if let Some(role) = &artist.role {
                if !matches!(role.trim().to_ascii_lowercase().as_str(), "" | "main" | "featured" | "remixer" | "performer") {
                    continue;
                }
            }
            let name = artist.name.trim();
            if !name.is_empty() && seen.insert(name.to_lowercase()) {
                names.push(name);
            }
        }
        names.join(", ")
    }
}

/// `false` for blank/empty-MD5 Deezer placeholder covers.
pub(crate) fn is_valid_deezer_cover(url: &str) -> bool {
    const EMPTY_HASH: &str = "d41d8cd98f00b204e9800998ecf8427e";
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Some((_, rest)) = trimmed.split_once("/images/cover/") {
        let Some(hash) = rest.split('/').next() else {
            return false;
        };
        return !hash.is_empty() && !hash.eq_ignore_ascii_case(EMPTY_HASH);
    }
    true
}

pub(crate) fn to_candidate(t: DzTrack) -> Candidate {
    let mut out = new_track(
        t.id.to_string(),
        ProviderId::Deezer,
        &t.title,
        &t.artist_line(),
    );
    out.duration_ms = t.duration.map(|s| s * 1000);
    out.permalink = t.link;
    out.isrc = t.isrc.filter(|s| !s.is_empty());
    out.popularity = t.rank.filter(|&r| r > 0).map(|r| ((r.min(1_000_000) as f64) / 10_000.0).round() as u32);
    match (t.explicit_lyrics, t.explicit_content_lyrics) {
        (Some(true), _) | (_, Some(1 | 4 | 7)) => out.set_rating(glyph_protocol::ExplicitRating::Explicit),
        (_, Some(2 | 6)) => out.set_rating(glyph_protocol::ExplicitRating::Unknown),
        (_, Some(0 | 3)) | (Some(false), None) => out.set_rating(glyph_protocol::ExplicitRating::Clean),
        _ => {}
    }
    if let Some(a) = t.album {
        out.album = a.title;
        out.cover_url = [a.cover_xl, a.cover_big, a.cover_medium]
            .into_iter()
            .flatten()
            .find(|u| is_valid_deezer_cover(u))
            .map(|u| glyph_protocol::images::high_quality_url(&u));
    }
    let pb = t
        .preview
        .filter(|p| !p.is_empty())
        .map(|url| PlaybackSource::Preview { provider: ProviderId::Deezer, url });
    candidate(out, pb)
}

/// Fetch signed previews at playback time, never from the search cache.
pub async fn by_id(svc: &Services, id: &str) -> PResult<Candidate> {
    if id.is_empty() || !id.bytes().all(|c| c.is_ascii_digit()) {
        return Err(ProviderError::Parse);
    }
    let t: DzTrack = fetch_json(svc, HttpRequest::get(format!("https://api.deezer.com/track/{id}"))).await?;
    if t.id.to_string() != id {
        return Err(ProviderError::Parse);
    }
    Ok(to_candidate(t))
}

/// Resolve only visible rows missing credits. Cache names, never preview URLs.
pub(crate) async fn artist_lines(svc: &Services, ids: Vec<u64>) -> std::collections::BTreeMap<u64, String> {
    use crate::cache::{get_json, put_json, DAY};
    use futures::{stream, StreamExt};

    let ids = ids.into_iter().collect::<std::collections::BTreeSet<_>>();
    stream::iter(ids)
        .map(|id| async move {
            let key = format!("deezer-credits:v1:{id}");
            if let Some(line) = get_json::<String>(&*svc.cache, &key).await {
                return Some((id, line));
            }
            let line = by_id(svc, &id.to_string()).await.ok()?.track.artist;
            if line.is_empty() {
                return None;
            }
            put_json(&*svc.cache, &key, &line, 7 * DAY).await;
            Some((id, line))
        })
        .buffer_unordered(3)
        .filter_map(futures::future::ready)
        .collect()
        .await
}

pub async fn search(svc: &Services, q: &str) -> PResult<Vec<Candidate>> {
    search_page(svc, q, 0).await
}

/// One page of 15 results (`page` 0 = first).
pub async fn search_page(svc: &Services, q: &str, page: usize) -> PResult<Vec<Candidate>> {
    #[derive(Deserialize)]
    struct Resp {
        #[serde(default)]
        data: Vec<DzTrack>,
    }
    let index = (page * 15).to_string();
    let url = build_url("https://api.deezer.com/search", &[("q", q), ("limit", "15"), ("index", &index)]);
    let resp: Resp = fetch_json(svc, HttpRequest::get(url)).await?;
    Ok(resp.data.into_iter().map(to_candidate).collect())
}

/// Songs popular right now: Deezer's public chart (no key), 30 songs.
pub async fn chart(svc: &Services) -> PResult<Vec<Candidate>> {
    #[derive(Deserialize)]
    struct Resp {
        #[serde(default)]
        data: Vec<DzTrack>,
    }
    let url = build_url("https://api.deezer.com/chart/0/tracks", &[("limit", "30")]);
    let resp: Resp = fetch_json(svc, HttpRequest::get(url)).await?;
    Ok(resp.data.into_iter().map(to_candidate).collect())
}

/// Exact lookup by ISRC (used by the resolver before text search).
pub async fn by_isrc(svc: &Services, isrc: &str) -> PResult<Option<Candidate>> {
    if !isrc.chars().all(|c| c.is_ascii_alphanumeric()) || isrc.len() > 20 {
        return Ok(None);
    }
    match fetch_json::<DzTrack>(svc, HttpRequest::get(format!("https://api.deezer.com/track/isrc:{isrc}"))).await {
        Ok(t) if t.id != 0 => Ok(Some(to_candidate(t))),
        Ok(_) | Err(ProviderError::Parse) | Err(ProviderError::Http(404)) => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;
    use futures::executor::block_on;

    #[test]
    fn search_isrc_and_english_accept_language() {
        let h = harness(Default::default());
        h.http.on(
            "api.deezer.com/search",
            200,
            r#"{"data":[{"id":3135556,"title":"One More Time","duration":320,"preview":"https://cdn/p.mp3",
              "link":"https://deezer/t","artist":{"name":"Daft Punk"},"album":{"title":"Discovery","cover_medium":"http://c"}}]}"#,
        );
        let r = block_on(search(&h.svc, "omt")).unwrap();
        assert_eq!(r[0].track.duration_ms, Some(320_000));
        assert!(matches!(r[0].playback, Some(PlaybackSource::Preview { .. })));
        let headers = h.http.last_headers.lock().unwrap();
        assert!(
            headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("accept-language") && v.starts_with("en")),
            "expected English Accept-Language header on Deezer request, got: {headers:?}"
        );

        let h2 = harness(Default::default());
        h2.http.on("track/isrc:NOPE", 200, r#"{"error":{"type":"DataException","code":800}}"#);
        assert!(block_on(by_isrc(&h2.svc, "NOPE")).unwrap().is_none());
    }
}
