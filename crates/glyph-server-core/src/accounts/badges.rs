//! Profile badges from a list the server keeps, so new badges (with their own
//! picture and an optional avatar frame) show in every app version that reads
//! `badge_info`, without an app update.
//!
//! - The list lives in the blob store (`badges/catalog.json`), pictures under
//!   `badges/{sha256}` (always our own WebP, see [`to_webp`]).
//! - The five built-in badges (`team`, `plugin`, `supporter`, `bugcatcher`,
//!   `early`) are always in the list and cannot be deleted; an admin may still
//!   give them a picture, a frame or other names.
//! - Older apps keep working: profiles still send `badges` (ids only, built-in
//!   ones in the old order); they skip ids they do not know.
//!
//! Routes:
//! - `GET /v1/badges`: the list ([`BadgeView`]s), public.
//! - `GET /v1/badges/{sha256}`: a badge picture or frame, public and immutable.
//! - Admin (see `admin`): `GET badges`, `PUT badges/{id}` ([`BadgePut`]),
//!   `POST badges/{id}/delete`, `PUT badges/{id}/icon|frame` with
//!   `{"image": "<base64>"}` (or `null` to remove it).

use super::store::{Profile, User};
use super::{image, is_sha256_hex, method, store_err, to_webp, Accounts};
use crate::error::ApiErr;
use crate::server::{Request, Response};
use crate::traits::{Method, Services};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Built-in badges, in the order older apps expect. `early` comes from the account age.
pub const BUILTIN: [&str; 5] = ["team", "plugin", "supporter", "bugcatcher", "early"];
/// Accounts made before this (2026-12-16 UTC) get the `early` badge; newer ones no longer do.
pub const EARLY_BEFORE: u64 = 1_797_379_200_000;
/// Most badges the list can hold.
pub const MAX_BADGES: usize = 64;
/// Badge picture: square, small.
pub const MAX_ICON: usize = 64 * 1024;
/// Avatar frame: drawn over the profile picture.
pub const MAX_FRAME: usize = 256 * 1024;
/// Largest upload a badge image route accepts (before it is made WebP).
pub const MAX_UPLOAD: usize = 2 * 1024 * 1024;
const CATALOG_KEY: &str = "badges/catalog.json";
const CACHE_KEY: &str = "badges:catalog:v1";
const CACHE_TTL_S: u64 = 60;

/// One badge as stored.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BadgeDef {
    /// `a-z`, `0-9` and `-`, 2 to 24 characters.
    pub id: String,
    /// Name by language (`en`, `de`, ...). Empty on built-in badges: the app
    /// uses its own translations then.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub name: BTreeMap<String, String>,
    /// Short text for the tooltip, by language.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub desc: BTreeMap<String, String>,
    /// sha256 of the badge picture (`badges/{sha}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// sha256 of the avatar frame (`badges/{sha}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<String>,
    /// Accent colour, `#rrggbb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Sort order on profiles (smaller first).
    #[serde(default)]
    pub order: i32,
}

/// One badge as apps see it: picture and frame as full URLs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BadgeView {
    pub id: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub name: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub desc: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Built in: the app may draw its own icon when `icon` is empty.
    #[serde(default)]
    pub builtin: bool,
    #[serde(default)]
    pub order: i32,
}

/// `PUT /admin/v1/badges/{id}`: add a badge or change its texts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BadgePut {
    #[serde(default)]
    pub name: BTreeMap<String, String>,
    #[serde(default)]
    pub desc: BTreeMap<String, String>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub order: Option<i32>,
}

/// Standard or URL-safe base64, with or without a `data:...;base64,` prefix.
pub fn decode_image(s: &str) -> Result<Vec<u8>, ApiErr> {
    use base64::Engine;
    let s = s.split_once("base64,").map_or(s, |(_, b)| b).trim();
    if s.len() > MAX_UPLOAD / 3 * 4 + 8 {
        return Err(ApiErr::new(413, "payload_too_large", "image too large"));
    }
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s.trim_end_matches('=')))
        .map_err(|_| ApiErr::bad_request("image is not valid base64"))
}

pub fn valid_id(id: &str) -> bool {
    (2..=24).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_color(c: &str) -> bool {
    c.len() == 7 && c.starts_with('#') && c[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

fn clean_texts(m: &BTreeMap<String, String>, max: usize) -> Result<BTreeMap<String, String>, ApiErr> {
    let mut out = BTreeMap::new();
    for (lang, text) in m {
        if !(2..=5).contains(&lang.len()) || !lang.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-') {
            return Err(ApiErr::bad_request(format!("bad language code '{lang}'")));
        }
        let t = text.trim();
        if t.chars().count() > max {
            return Err(ApiErr::bad_request(format!("text for '{lang}' is longer than {max} characters")));
        }
        if !t.is_empty() {
            out.insert(lang.to_ascii_lowercase(), t.to_string());
        }
    }
    Ok(out)
}

/// The stored list with every built-in badge present, sorted.
fn complete(mut list: Vec<BadgeDef>) -> Vec<BadgeDef> {
    list.retain(|b| valid_id(&b.id));
    for (i, id) in BUILTIN.iter().enumerate() {
        if !list.iter().any(|b| b.id == *id) {
            list.push(BadgeDef { id: id.to_string(), order: i as i32, ..Default::default() });
        }
    }
    list.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(&b.id)));
    list
}

/// Badges shown on a profile, in list order. Built-in ones keep the old rules
/// (`team` also for admins, `early` from the account age); others only when an
/// admin gave them and they are still in the list.
pub fn badges_of(user: &User, p: &Profile, admin: bool, list: &[BadgeDef]) -> Vec<String> {
    let mut out = Vec::new();
    for b in list {
        let has = match b.id.as_str() {
            "early" => user.created_at > 0 && user.created_at < EARLY_BEFORE,
            "team" => admin || p.badges.iter().any(|x| x == "team"),
            id => p.badges.iter().any(|x| x == id),
        };
        if has {
            out.push(b.id.clone());
        }
    }
    out
}

impl Accounts {
    /// The badge list (cached a minute).
    pub async fn badge_list(&self, svc: &Services) -> Vec<BadgeDef> {
        if let Some(list) = svc.cache.get(CACHE_KEY).await.and_then(|b| serde_json::from_slice::<Vec<BadgeDef>>(&b).ok()) {
            return complete(list);
        }
        let stored = match &self.blobs {
            Some(blobs) => match blobs.get(CATALOG_KEY).await {
                Ok(Some((bytes, _))) => serde_json::from_slice::<Vec<BadgeDef>>(&bytes).unwrap_or_default(),
                Ok(None) => vec![],
                // Storage hiccup: built-in badges only, and do not cache that.
                Err(_) => return complete(vec![]),
            },
            None => vec![],
        };
        let list = complete(stored);
        if let Ok(bytes) = serde_json::to_vec(&list) {
            svc.cache.put(CACHE_KEY, bytes, CACHE_TTL_S).await;
        }
        list
    }

    async fn save_badges(&self, svc: &Services, list: &[BadgeDef]) -> Result<(), ApiErr> {
        let blobs = self.blobs.as_ref().ok_or_else(|| ApiErr::new(501, "not_supported", "badge storage is not enabled on this server"))?;
        let bytes = serde_json::to_vec(list).map_err(|_| ApiErr::new(500, "internal", "serialize failed"))?;
        blobs.put(CATALOG_KEY, bytes.clone(), "application/json").await.map_err(store_err)?;
        svc.cache.put(CACHE_KEY, bytes, CACHE_TTL_S).await;
        Ok(())
    }

    fn badge_url(&self, sha: &Option<String>) -> Option<String> {
        sha.as_ref().map(|s| format!("{}/v1/badges/{s}", self.origin.trim_end_matches('/')))
    }

    pub fn badge_view(&self, b: &BadgeDef) -> BadgeView {
        BadgeView {
            id: b.id.clone(),
            name: b.name.clone(),
            desc: b.desc.clone(),
            icon: self.badge_url(&b.icon),
            frame: self.badge_url(&b.frame),
            color: b.color.clone(),
            builtin: BUILTIN.contains(&b.id.as_str()),
            order: b.order,
        }
    }

    /// Views of the given badge ids, in the same order.
    pub fn badge_views(&self, ids: &[String], list: &[BadgeDef]) -> Vec<BadgeView> {
        ids.iter().filter_map(|id| list.iter().find(|b| &b.id == id)).map(|b| self.badge_view(b)).collect()
    }

    pub(super) async fn badge_route(&self, svc: &Services, req: &Request, path: &str) -> Result<Response, ApiErr> {
        if req.method != Method::Get {
            return Err(method());
        }
        match path.strip_prefix("/v1/badges").unwrap_or("") {
            "" => {
                let list = self.badge_list(svc).await;
                let views: Vec<BadgeView> = list.iter().map(|b| self.badge_view(b)).collect();
                let mut r = Response::json(200, &views);
                r.headers.push(("cache-control".into(), "public, max-age=60".into()));
                Ok(r)
            }
            rest => {
                let sha = rest.trim_start_matches('/');
                let missing = || ApiErr::not_found("no such badge image");
                if !is_sha256_hex(sha) {
                    return Err(missing());
                }
                let blobs = self.blobs.as_ref().ok_or_else(missing)?;
                let (bytes, ct) = blobs.get(&format!("badges/{sha}")).await.map_err(store_err)?.ok_or_else(missing)?;
                let mut r = image(200, bytes, &ct, "public, max-age=31536000, immutable");
                r.headers.push(("access-control-allow-origin".into(), "*".into()));
                Ok(r)
            }
        }
    }

    // ------------------------------------------------------------ admin

    pub async fn admin_badges(&self, svc: &Services) -> Vec<BadgeView> {
        self.badge_list(svc).await.iter().map(|b| self.badge_view(b)).collect()
    }

    pub async fn admin_put_badge(&self, svc: &Services, id: &str, body: &BadgePut) -> Result<Vec<BadgeView>, ApiErr> {
        if !valid_id(id) {
            return Err(ApiErr::bad_request("badge id: 2 to 24 of a-z, 0-9 and -"));
        }
        if let Some(c) = body.color.as_deref().filter(|c| !c.is_empty() && !valid_color(c)) {
            return Err(ApiErr::bad_request(format!("bad colour '{c}' (use #rrggbb)")));
        }
        let name = clean_texts(&body.name, 32)?;
        let desc = clean_texts(&body.desc, 160)?;
        let mut list = self.badge_list(svc).await;
        let builtin = BUILTIN.contains(&id);
        if !builtin && !list.iter().any(|b| b.id == id) {
            if list.len() >= MAX_BADGES {
                return Err(ApiErr::bad_request(format!("at most {MAX_BADGES} badges")));
            }
            if !name.contains_key("en") {
                return Err(ApiErr::bad_request("a new badge needs an English name (name.en)"));
            }
            let order = list.iter().map(|b| b.order).max().unwrap_or(0).max(99) + 1;
            list.push(BadgeDef { id: id.to_string(), order, ..Default::default() });
        }
        let b = list.iter_mut().find(|b| b.id == id).expect("badge present");
        b.name = name;
        b.desc = desc;
        b.color = body.color.clone().filter(|c| !c.is_empty());
        if let Some(o) = body.order {
            b.order = o;
        }
        let list = complete(list);
        self.save_badges(svc, &list).await?;
        Ok(list.iter().map(|b| self.badge_view(b)).collect())
    }

    /// Removes a badge from the list. Accounts that had it simply stop showing it.
    pub async fn admin_delete_badge(&self, svc: &Services, id: &str) -> Result<Vec<BadgeView>, ApiErr> {
        if BUILTIN.contains(&id) {
            return Err(ApiErr::bad_request("built-in badges cannot be deleted"));
        }
        let mut list = self.badge_list(svc).await;
        let before = list.len();
        list.retain(|b| b.id != id);
        if list.len() == before {
            return Err(ApiErr::not_found("no such badge"));
        }
        self.save_badges(svc, &list).await?;
        Ok(list.iter().map(|b| self.badge_view(b)).collect())
    }

    /// Sets (`bytes` = Some) or removes the picture (`frame` false) or the avatar frame.
    pub async fn admin_badge_image(&self, svc: &Services, id: &str, frame: bool, bytes: Option<&[u8]>) -> Result<Vec<BadgeView>, ApiErr> {
        let blobs = self.blobs.clone().ok_or_else(|| ApiErr::new(501, "not_supported", "badge storage is not enabled on this server"))?;
        let mut list = self.badge_list(svc).await;
        let b = list.iter_mut().find(|b| b.id == id).ok_or_else(|| ApiErr::not_found("no such badge"))?;
        let sha = match bytes {
            Some(raw) => {
                if raw.len() > MAX_UPLOAD {
                    return Err(ApiErr::new(413, "payload_too_large", "image too large"));
                }
                let webp = if frame { to_webp(raw, 512, 512, MAX_FRAME)? } else { to_webp(raw, 128, 128, MAX_ICON)? };
                let sha = super::hex(&Sha256::digest(&webp));
                blobs.put(&format!("badges/{sha}"), webp, "image/webp").await.map_err(store_err)?;
                Some(sha)
            }
            None => None,
        };
        // Old pictures stay stored: apps may still have their URL cached.
        if frame { b.frame = sha } else { b.icon = sha }
        self.save_badges(svc, &list).await?;
        Ok(list.iter().map(|b| self.badge_view(b)).collect())
    }

    /// Ids an admin may give (every badge in the list but `early`).
    pub async fn grantable_badges(&self, svc: &Services) -> Vec<String> {
        self.badge_list(svc).await.into_iter().map(|b| b.id).filter(|id| id != "early").collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_badge_order_and_unknown_ids() {
        let user = User { id: "u".into(), handle: "h".into(), created_at: 1, device_limit: 0, device_limit_set: 0, rev: 0, purged_rev: 0, recovery_hash: String::new(), handle_changed_at: 0, pw_salt: None, pw_hash: None };
        let p = Profile { badges: vec!["bugcatcher".into(), "gone".into(), "plugin".into(), "dj".into()], ..Default::default() };
        let mut list = complete(vec![]);
        // Older apps rely on this order for built-in badges.
        assert_eq!(badges_of(&user, &p, true, &list), ["team", "plugin", "bugcatcher", "early"]);
        list.push(BadgeDef { id: "dj".into(), order: 100, ..Default::default() });
        let list = complete(list);
        // A badge deleted from the list (`gone`) is not shown.
        assert_eq!(badges_of(&user, &p, false, &list), ["plugin", "bugcatcher", "early", "dj"]);
    }
}
