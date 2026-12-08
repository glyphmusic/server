//! `POST /v1/cover/img?size=low|medium|high` (body: the song as JSON): the
//! song's cover as a ready JPEG in one request.
//!
//! The server looks the cover up (shared [`crate::server::find_cover_meta`]
//! answer), downloads the big picture **once**, makes the three sizes itself
//! and keeps all of them in the cache. Every later ask of any size, by any
//! user, is answered from the cache without going to Deezer, iTunes, ...

use crate::error::ApiErr;
use crate::server::{Body, Request, Response};
use crate::traits::{HttpRequest, Services};
use sha2::{Digest, Sha256};

/// Longest edge of each size (same as the app's cover tiers).
const LOW_PX: u32 = 200;
const MEDIUM_PX: u32 = 512;
const HIGH_PX: u32 = 1000;
/// How long a made picture is kept.
const KEEP_S: u64 = 30 * crate::cache::DAY;
/// Biggest original picture that is downloaded.
const MAX_SOURCE_BYTES: usize = 12 * 1024 * 1024;
const FETCH_MS: u64 = 10_000;
/// Album found on the way (percent-encoded UTF-8).
pub const ALBUM_HEADER: &str = "x-glyph-album";
/// The original cover address (percent-encoded), so the app can remember it.
pub const SOURCE_HEADER: &str = "x-glyph-cover-url";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Size {
    Low,
    Medium,
    High,
}

impl Size {
    pub fn parse(s: Option<&str>) -> Size {
        match s.map(str::trim) {
            Some("low") => Size::Low,
            Some("medium" | "med") => Size::Medium,
            _ => Size::High,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Size::Low => "low",
            Size::Medium => "medium",
            Size::High => "high",
        }
    }
    fn px(self) -> u32 {
        match self {
            Size::Low => LOW_PX,
            Size::Medium => MEDIUM_PX,
            Size::High => HIGH_PX,
        }
    }
    fn quality(self) -> u8 {
        match self {
            Size::Low => 80,
            Size::Medium => 84,
            Size::High => 88,
        }
    }
    const ALL: [Size; 3] = [Size::Low, Size::Medium, Size::High];
}

fn cache_key(source: &str, size: Size) -> String {
    let digest = Sha256::digest(source.as_bytes());
    let mut hex = String::with_capacity(32);
    for b in digest.iter().take(16) {
        hex.push_str(&format!("{b:02x}"));
    }
    format!("coverimg:v1:{hex}:{}", size.name())
}

pub async fn serve(svc: &Services, req: &Request, data_saver: bool) -> Result<Response, ApiErr> {
    let size = if data_saver { Size::Low } else { Size::parse(req.query.get("size")) };
    let track: crate::trust::Claimed<glyph_protocol::Track> =
        crate::server::parse_body::<glyph_protocol::Track>(req)?.into();
    let (cover, album) = crate::server::find_cover_meta(svc, track.get()).await;
    let Some(source) = cover.filter(|u| glyph_protocol::cover_cache_allowed(u)) else {
        return Err(ApiErr::not_found("no cover for this song"));
    };
    let key = cache_key(&source, size);
    if let Some(bytes) = svc.cache.get(&key).await {
        return Ok(picture(bytes, &source, album.as_deref()));
    }
    // Only the asked size is made, from the CDN's own copy of about that size
    // when it has one: a list row needs a ~15 KB file, not the 1000 px original.
    let sized = match size {
        Size::Low => glyph_protocol::images::low_quality_url(&source),
        Size::Medium => glyph_protocol::images::medium_quality_url(&source),
        Size::High => source.clone(),
    };
    let original = match (sized != source).then_some(&sized) {
        Some(u) => match fetch(svc, u).await {
            Ok(b) => b,
            Err(_) => fetch(svc, &source).await?,
        },
        None => fetch(svc, &source).await?,
    };
    let bytes = make_size(&original, size).ok_or_else(|| ApiErr::new(502, "bad_upstream", "cover could not be read"))?;
    // Kept for every later ask; stored after the answer went out.
    let (cache, kept) = (svc.cache.clone(), bytes.clone());
    svc.rt.defer(Box::pin(async move { cache.put(&key, kept, KEEP_S).await })).await;
    Ok(picture(bytes, &source, album.as_deref()))
}

async fn fetch(svc: &Services, url: &str) -> Result<Vec<u8>, ApiErr> {
    let upstream = || ApiErr::new(502, "bad_upstream", "cover download failed");
    let resp = crate::traits::with_timeout(&*svc.rt, FETCH_MS, svc.http.send(HttpRequest::get(url)))
        .await
        .ok_or_else(upstream)?
        .map_err(|_| upstream())?;
    if !(200..300).contains(&resp.status) || resp.body.is_empty() || resp.body.len() > MAX_SOURCE_BYTES {
        return Err(upstream());
    }
    Ok(resp.body)
}

/// One size as JPEG. A source smaller than the size is not made bigger.
pub fn make_size(bytes: &[u8], size: Size) -> Option<Vec<u8>> {
    let base = decode(bytes)?;
    let px = size.px();
    let base = if base.width().max(base.height()) > px { base.thumbnail(px, px) } else { base };
    to_jpeg(&base, size)
}

fn to_jpeg(img: &::image::DynamicImage, size: Size) -> Option<Vec<u8>> {
    let rgb = img.to_rgb8();
    let mut jpeg = Vec::new();
    ::image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, size.quality())
        .encode(&rgb, rgb.width(), rgb.height(), ::image::ExtendedColorType::Rgb8)
        .ok()?;
    Some(jpeg)
}

fn decode(bytes: &[u8]) -> Option<::image::DynamicImage> {
    let mut reader = ::image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?;
    if !matches!(
        reader.format(),
        Some(::image::ImageFormat::Png | ::image::ImageFormat::Jpeg | ::image::ImageFormat::WebP | ::image::ImageFormat::Gif)
    ) {
        return None;
    }
    let mut limits = ::image::Limits::default();
    limits.max_alloc = Some(64 * 1024 * 1024);
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    reader.limits(limits);
    reader.decode().ok()
}

/// The three sizes as JPEG. A source smaller than a size is not made bigger.
pub fn make_sizes(bytes: &[u8]) -> Option<Vec<(Size, Vec<u8>)>> {
    // Biggest first, each smaller one from the one before (less work).
    let mut out = Vec::with_capacity(3);
    let mut base = decode(bytes)?;
    for size in Size::ALL.iter().rev().copied() {
        let px = size.px();
        if base.width().max(base.height()) > px {
            base = base.thumbnail(px, px);
        }
        out.push((size, to_jpeg(&base, size)?));
    }
    Some(out)
}

fn picture(bytes: Vec<u8>, source: &str, album: Option<&str>) -> Response {
    let mut headers = vec![
        ("content-type".into(), "image/jpeg".into()),
        ("cache-control".into(), "public, max-age=604800".into()),
        ("x-content-type-options".into(), "nosniff".into()),
        ("x-glyph-protocol".into(), glyph_protocol::PROTOCOL_VERSION.to_string()),
        (SOURCE_HEADER.into(), encode(source)),
    ];
    if let Some(a) = album.map(str::trim).filter(|a| !a.is_empty()) {
        headers.push((ALBUM_HEADER.into(), encode(a)));
    }
    Response { status: 200, headers, body: Body::Bytes(bytes) }
}

fn encode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg(w: u32, h: u32) -> Vec<u8> {
        let img = ::image::RgbImage::from_fn(w, h, |x, y| ::image::Rgb([(x % 255) as u8, (y % 255) as u8, 90]));
        let mut out = Vec::new();
        ::image::codecs::jpeg::JpegEncoder::new(&mut out).encode_image(&img).unwrap();
        out
    }

    #[test]
    fn makes_three_sizes_from_one_picture() {
        let made = make_sizes(&jpeg(1400, 1400)).unwrap();
        let dims: Vec<(Size, u32)> = made
            .iter()
            .map(|(s, b)| (*s, ::image::load_from_memory(b).unwrap().width()))
            .collect();
        assert_eq!(dims, vec![(Size::High, 1000), (Size::Medium, 512), (Size::Low, 200)]);
    }

    #[test]
    fn small_source_is_not_made_bigger() {
        let made = make_sizes(&jpeg(300, 300)).unwrap();
        let high = made.iter().find(|(s, _)| *s == Size::High).unwrap();
        assert_eq!(::image::load_from_memory(&high.1).unwrap().width(), 300);
    }

    #[test]
    fn makes_one_size() {
        let low = make_size(&jpeg(1400, 900), Size::Low).unwrap();
        let img = ::image::load_from_memory(&low).unwrap();
        assert_eq!((img.width(), img.height()), (200, 129));
        let small = make_size(&jpeg(120, 120), Size::Medium).unwrap();
        assert_eq!(::image::load_from_memory(&small).unwrap().width(), 120);
    }

    #[test]
    fn rejects_non_pictures() {
        assert!(make_sizes(b"<html>nope</html>").is_none());
    }

    #[test]
    fn size_names() {
        assert_eq!(Size::parse(Some("low")), Size::Low);
        assert_eq!(Size::parse(Some("medium")), Size::Medium);
        assert_eq!(Size::parse(None), Size::High);
        assert_ne!(cache_key("a", Size::Low), cache_key("a", Size::High));
    }
}
