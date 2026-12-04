//! `GET /v1/favicon?host=example.com`: the small icon of a website, for the
//! link buttons on profiles. The server fetches it, so viewers never load a
//! picture from a site the profile owner picked (that site would see who
//! looks at the profile). Signed-in only.
//!
//! Order: the page's `apple-touch-icon`, then its `icon` links (not SVG),
//! then `/favicon.ico`. The picture is decoded with bounded resources and
//! encoded again as a 64 px WebP; found and not-found answers are cached.

use super::*;

/// Kept for a week; a miss for a day.
const HIT_TTL_S: u64 = 7 * 24 * 3600;
const MISS_TTL_S: u64 = 24 * 3600;
const MAX_PAGE: usize = 512 * 1024;
const MAX_ICON: usize = 512 * 1024;
const SIZE: u32 = 64;

/// A plain public domain name (`example.com`, lowercase), or `None`.
pub fn clean_host(raw: &str) -> Option<String> {
    let h = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    let ok_label = |l: &str| !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-') && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let labels: Vec<&str> = h.split('.').collect();
    let tld = labels.last()?;
    if h.len() > 253 || labels.len() < 2 || !labels.iter().all(|l| ok_label(l)) || tld.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if ["localhost", "local", "internal", "lan", "home", "arpa"].contains(tld) {
        return None;
    }
    Some(h)
}

/// Icon addresses named in a page's `<link>` tags, best first: apple-touch-icon,
/// then other icons; SVG and data: icons are skipped. Relative paths are resolved
/// against `base`; only `https` addresses come back.
pub fn icon_links(html: &str, base: &url::Url) -> Vec<String> {
    let lower = html.to_ascii_lowercase();
    let mut touch = Vec::new();
    let mut other = Vec::new();
    let mut i = 0;
    while let Some(at) = lower[i..].find("<link") {
        let start = i + at;
        let Some(len) = lower[start..].find('>') else { break };
        let tag = &html[start..start + len];
        let tag_l = &lower[start..start + len];
        i = start + len;
        let Some(rel) = attr(tag, tag_l, "rel") else { continue };
        let rel = rel.to_ascii_lowercase();
        if !rel.split_whitespace().any(|r| r == "icon" || r == "apple-touch-icon" || r == "apple-touch-icon-precomposed") {
            continue;
        }
        let Some(href) = attr(tag, tag_l, "href") else { continue };
        if attr(tag, tag_l, "type").is_some_and(|t| t.contains("svg")) || href.to_ascii_lowercase().split('?').next().is_some_and(|p| p.ends_with(".svg")) {
            continue;
        }
        let Ok(u) = base.join(href.trim()) else { continue };
        if u.scheme() != "https" {
            continue;
        }
        if rel.contains("apple-touch-icon") { touch.push(u.to_string()) } else { other.push(u.to_string()) }
    }
    touch.extend(other);
    touch.dedup();
    touch.truncate(4);
    touch
}

/// Value of `name="…"` / `name='…'` / `name=…` in one tag (`lower` is the same tag in lowercase).
fn attr<'a>(tag: &'a str, lower: &str, name: &str) -> Option<&'a str> {
    let mut from = 0;
    while let Some(at) = lower[from..].find(name) {
        let p = from + at;
        from = p + name.len();
        let before_ok = p == 0 || lower.as_bytes()[p - 1].is_ascii_whitespace();
        let rest = lower[p + name.len()..].trim_start();
        if !before_ok || !rest.starts_with('=') {
            continue;
        }
        let vstart = tag.len() - rest.len() + 1;
        let v = tag[vstart..].trim_start();
        let off = tag.len() - v.len();
        return match v.as_bytes().first() {
            Some(q @ (b'"' | b'\'')) => {
                let end = v[1..].find(*q as char)?;
                Some(&tag[off + 1..off + 1 + end])
            }
            Some(_) => v.split(char::is_whitespace).next().map(|x| x.trim_end_matches('/')).filter(|x| !x.is_empty()),
            None => None,
        };
    }
    None
}

/// Decodes PNG, JPEG, WebP, GIF or ICO (bounded) and returns a WebP of at most 64 px.
pub fn icon_webp(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut reader = ::image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?;
    if !matches!(reader.format(), Some(::image::ImageFormat::Png | ::image::ImageFormat::Jpeg | ::image::ImageFormat::WebP | ::image::ImageFormat::Gif | ::image::ImageFormat::Ico)) {
        return None;
    }
    let mut limits = ::image::Limits::default();
    limits.max_alloc = Some(16 * 1024 * 1024);
    limits.max_image_width = Some(1024);
    limits.max_image_height = Some(1024);
    reader.limits(limits);
    let pic = reader.decode().ok()?;
    if pic.width() < 8 || pic.height() < 8 {
        return None;
    }
    let rgba = pic.thumbnail(SIZE, SIZE).to_rgba8();
    let mut out = Vec::new();
    ::image::codecs::webp::WebPEncoder::new_lossless(&mut out).encode(&rgba, rgba.width(), rgba.height(), ::image::ExtendedColorType::Rgba8).ok()?;
    Some(out)
}

impl Accounts {
    pub(super) async fn favicon(&self, svc: &Arc<Services>, req: &Request) -> Result<Response, ApiErr> {
        if req.method != Method::Get {
            return Err(method());
        }
        let a = self.auth(svc, req).await?;
        let host = clean_host(req.query.required("host")?).ok_or_else(|| ApiErr::bad_request("invalid host"))?;
        const CACHE: &str = "private, max-age=604800";
        let key = format!("favicon:{host}");
        if let Some(v) = svc.cache.get(&key).await {
            return if v.is_empty() { Err(ApiErr::not_found("no icon")) } else { Ok(image(200, v, "image/webp", CACHE)) };
        }
        // Only a miss fetches: limit those per account.
        self.limit(svc, &format!("favicon:{}", a.user.id), 60, 3600).await?;
        let found = self.fetch_icon(svc, &host).await;
        svc.cache.put(&key, found.clone().unwrap_or_default(), if found.is_some() { HIT_TTL_S } else { MISS_TTL_S }).await;
        match found {
            Some(v) => Ok(image(200, v, "image/webp", CACHE)),
            None => Err(ApiErr::not_found("no icon")),
        }
    }

    async fn fetch_icon(&self, svc: &Arc<Services>, host: &str) -> Option<Vec<u8>> {
        let get = |url: String| async move {
            let r = crate::traits::with_timeout(&*svc.rt, 6000, svc.http.send(crate::HttpRequest::get(url).header("user-agent", "Glyph favicon fetcher"))).await;
            match r {
                Some(Ok(resp)) if resp.status == 200 => Some(resp.body),
                _ => None,
            }
        };
        let base = url::Url::parse(&format!("https://{host}/")).ok()?;
        let mut tries: Vec<String> = Vec::new();
        if let Some(page) = get(base.to_string()).await.filter(|b| b.len() <= MAX_PAGE) {
            tries = icon_links(&String::from_utf8_lossy(&page), &base);
        }
        tries.push(format!("https://{host}/favicon.ico"));
        for url in tries {
            if let Some(icon) = get(url).await.filter(|b| b.len() <= MAX_ICON).and_then(|b| icon_webp(&b)) {
                return Some(icon);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_must_be_plain_public_names() {
        assert_eq!(clean_host("Example.COM."), Some("example.com".into()));
        assert_eq!(clean_host("glyph.my"), Some("glyph.my".into()));
        for bad in ["localhost", "router.local", "10.0.0.1", "a..b", "-x.com", "x", "foo.internal", "a b.com", "x.com/evil", "user@x.com"] {
            assert_eq!(clean_host(bad), None, "{bad}");
        }
    }

    #[test]
    fn finds_icons_best_first_and_skips_svg() {
        let base = url::Url::parse("https://example.com/").unwrap();
        let html = r#"<head><link rel="icon" type="image/svg+xml" href="/a.svg"><LINK REL='shortcut icon' href=/fav.png>
            <link href="https://cdn.example.com/t.png" rel="apple-touch-icon"><link rel="stylesheet" href="/x.css">
            <link rel="icon" href="http://insecure.example.com/i.png"></head>"#;
        assert_eq!(icon_links(html, &base), vec!["https://cdn.example.com/t.png".to_string(), "https://example.com/fav.png".to_string()]);
    }

    #[test]
    fn icons_are_reencoded_small() {
        let pic = ::image::DynamicImage::ImageRgba8(::image::RgbaImage::from_pixel(180, 180, ::image::Rgba([200, 30, 90, 255])));
        let mut png = std::io::Cursor::new(Vec::new());
        pic.write_to(&mut png, ::image::ImageFormat::Png).unwrap();
        let out = icon_webp(png.get_ref()).unwrap();
        assert_eq!(&out[8..12], b"WEBP");
        assert_eq!(::image::load_from_memory(&out).unwrap().width(), 64);
        assert!(icon_webp(b"<svg></svg>").is_none());
    }
}
