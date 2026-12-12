//! Taste, radio and chart responses, including per-request image quality.

use super::covers::{apply_track_image_quality, is_data_saver};
use super::{parse_body, Request, Response, Server};
use crate::cache::{self, DAY, HOUR};
use crate::error::ApiErr;
use crate::merge::plain_words;
use crate::providers::{self, lastfm};
use crate::traits::Services;
use glyph_protocol::{SimilarResponse, INSTALL_ID_HEADER};
use std::sync::Arc;

/// How long an empty radio answer is remembered after a provider problem.
const SIMILAR_TROUBLE_TTL: u64 = 600;

async fn taste_voter(server: &Server, svc: &Services, req: &Request) -> Option<String> {
    if let Some(acc) = &server.accounts {
        if req.header("authorization").is_some_and(|h| h.starts_with("Bearer ")) {
            if let Some((uid, _)) = acc.abuse_identity(svc, req).await {
                return Some(format!("acc:{uid}"));
            }
        }
    }
    req.limit_ip()
        .map(|ip| format!("ip:{ip}"))
        .or_else(|| {
            req.header(INSTALL_ID_HEADER)
                .filter(|id| {
                    !id.is_empty()
                        && id.len() <= 64
                        && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
                })
                .map(|id| format!("id:{id}"))
        })
}

pub(super) async fn tags(svc: &Services, req: &Request) -> Result<Response, ApiErr> {
    let r: glyph_protocol::TasteTagsRequest = parse_body(req)?;
    Ok(Response::json(200, &crate::taste::tags_batch(svc, r).await?))
}

pub(super) async fn collab(server: &Server, svc: &Services, req: &Request) -> Result<Response, ApiErr> {
    let r: glyph_protocol::TasteCollabRequest = parse_body(req)?;
    let voter = taste_voter(server, svc, req).await;
    Ok(Response::json(200, &crate::taste::collab(svc, voter.as_deref(), r).await?))
}

pub(super) async fn recommend(server: &Server, svc: &Services, req: &Request) -> Result<Response, ApiErr> {
    let r: glyph_protocol::TasteRecommendRequest = parse_body(req)?;
    let data_saver = is_data_saver(req);
    let voter = taste_voter(server, svc, req).await;
    let mut resp = crate::taste::recommend(svc, voter.as_deref(), r).await?;
    for rec in &mut resp.recommendations {
        apply_track_image_quality(std::slice::from_mut(&mut rec.track), data_saver);
    }
    for mix in &mut resp.mixes {
        apply_track_image_quality(&mut mix.tracks, data_saver);
    }
    Ok(Response::json(200, &resp))
}

pub(super) async fn theme(server: &Server, svc: &Services, req: &Request) -> Result<Response, ApiErr> {
    let r: glyph_protocol::TasteThemeRequest = parse_body(req)?;
    let data_saver = is_data_saver(req);
    let voter = taste_voter(server, svc, req).await;
    let mut resp = crate::taste::theme(svc, voter.as_deref(), r).await?;
    apply_track_image_quality(&mut resp.tracks, data_saver);
    if let Some(mix) = &mut resp.mix {
        apply_track_image_quality(&mut mix.tracks, data_saver);
    }
    Ok(Response::json(200, &resp))
}

pub(super) async fn onboarding(svc: &Services, req: &Request) -> Result<Response, ApiErr> {
    let data_saver = is_data_saver(req);
    let mut resp = crate::taste::onboarding_catalog(svc).await?;
    apply_track_image_quality(&mut resp.tracks, data_saver);
    for a in &mut resp.artists {
        if let Some(u) = a.photo.as_deref() {
            let high = glyph_protocol::images::high_quality_url(u);
            a.photo = Some(if data_saver {
                glyph_protocol::images::low_quality_url(&high)
            } else {
                high
            });
        }
        if let Some(t) = &mut a.sample_track {
            apply_track_image_quality(std::slice::from_mut(t), data_saver);
        }
    }
    Ok(Response::json(200, &resp))
}

pub(super) async fn similar(svc: &Arc<Services>, req: &Request) -> Result<Response, ApiErr> {
    let data_saver = is_data_saver(req);
    let artist = req.query.required("artist")?;
    let title = req.query.required("title")?;
    let key = format!("similar:{}:{}", plain_words(artist), plain_words(title));
    if let Some(mut hit) = cache::get_json::<SimilarResponse>(&*svc.cache, &key).await {
        crate::rating::apply_cached_ratings(svc, &mut hit.tracks).await;
        apply_track_image_quality(&mut hit.tracks, data_saver);
        return Ok(Response::json(200, &hit));
    }
    // Radio is a bonus feature: a missing Last.fm key or a short
    // upstream outage answers with an empty list instead of a 5xx,
    // and the client keeps its own fallbacks.
    let (mut tracks, ttl) = match lastfm::similar(svc, artist, title).await {
        Ok(t) => (t, DAY),
        Err(_) => (Vec::new(), SIMILAR_TROUBLE_TTL),
    };
    crate::rating::apply_cached_ratings(svc, &mut tracks).await;
    let mut resp = SimilarResponse { tracks };
    cache::put_json(&*svc.cache, &key, &resp, ttl).await;
    apply_track_image_quality(&mut resp.tracks, data_saver);
    Ok(Response::json(200, &resp))
}

pub(super) async fn chart(svc: &Arc<Services>, req: &Request) -> Result<Response, ApiErr> {
    // Songs popular right now (Deezer's public chart): the web
    // player's home page. Cached for an hour; a provider problem
    // answers with an empty list, like radio.
    let data_saver = is_data_saver(req);
    let key = "chart:v1:deezer";
    if let Some(mut hit) = cache::get_json::<SimilarResponse>(&*svc.cache, key).await {
        crate::rating::apply_cached_ratings(svc, &mut hit.tracks).await;
        apply_track_image_quality(&mut hit.tracks, data_saver);
        return Ok(Response::json(200, &hit));
    }
    let (mut tracks, ttl) = match providers::deezer::chart(svc).await {
        Ok(t) => (t.into_iter().map(|c| c.track).collect(), HOUR),
        Err(_) => (Vec::new(), SIMILAR_TROUBLE_TTL),
    };
    crate::rating::apply_cached_ratings(svc, &mut tracks).await;
    let mut resp = SimilarResponse { tracks };
    cache::put_json(&*svc.cache, key, &resp, ttl).await;
    apply_track_image_quality(&mut resp.tracks, data_saver);
    Ok(Response::json(200, &resp))
}
