//! Guests can open public profiles by handle, including the playlists
//! and listening activity the owner chose to show. Accounts with outgoing
//! blocks require an identified viewer. Everything goes away with the account
//! (`delete_user` and the `users/{id}/` blob prefix).
//!
//! - `GET|PATCH /v1/profile`: own settings ([`ProfileSettings`], [`ProfilePatch`]).
//! - `PUT|DELETE /v1/profile/avatar|banner`: the image as the raw body.
//! - `POST /v1/profile/discover`: signed-in profile suggestions and public fans.
//! - `PUT /v1/profile/recent`: the songs played last (`{"tracks": [...]}`),
//!   kept only while `show_recent` is on.
//! - `PUT /v1/profile/top`: public songs and private taste shares have independent visibility.
//! - `PUT /v1/profile/now`: the song playing right now (`{"track": {...}}`,
//!   `{"track": null}` when playback stops), kept a few minutes and only
//!   while `show_now` is on.
//! - `PUT /v1/profile/artists`: the top artist names (`{"names": [...]}`),
//!   kept only while `show_artists` is on.
//! - `PUT|DELETE /v1/profiles/{handle}/block`: block or unblock an account.
//! - `GET /v1/profiles/{handle}`: [`PublicProfile`].
//! - `PUT|DELETE /v1/profiles/{handle}/follow`: follow a person or stop. When the
//!   person has `follow_requests` on, `PUT` only asks (`requested`); `DELETE` also
//!   takes an open request back.
//! - `GET /v1/profile/requests`: open follow requests, `{incoming, sent}`.
//! - `PUT|DELETE /v1/profile/requests/{handle}`: accept or decline one request.
//! - `GET /v1/profiles/{handle}/playlists/{id}`: one shown playlist with its songs.
//! - `GET /v1/profiles/{handle}/images/{sha256}`: picture, banner, a shown
//!   playlist's cover or the cover of a shared playlist (see `collab`).

mod discovery;

use super::store::{Profile, ProfileHit, ProfileLink, TasteMatch, User};
use super::{hex, image, is_sha256_hex, json_body, method, store_err, to_webp, Accounts};
use crate::error::ApiErr;
use crate::server::{Request, Response};
use crate::traits::{Method, Services};
use glyph_protocol::sync_kind;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MAX_AVATAR: usize = 512 * 1024;
pub const MAX_BANNER: usize = 2 * 1024 * 1024;
/// Playlists one profile can show.
pub const MAX_SHOWN: usize = 100;
/// Songs kept for "recently played".
pub const MAX_RECENT: usize = 20;
const MAX_RECENT_BYTES: usize = 48 * 1024;
/// Mailbox scope of the song playing now (key = user id).
pub const NOW_SCOPE: &str = "profile_now";
/// The app sends the song again while it plays; after this it counts as stopped.
const NOW_TTL: u64 = 10 * 60 * 1000;
/// Sections a profile can show, in the default order.
pub const SECTIONS: [&str; 5] = ["now", "playlists", "top", "recent", "artists"];
/// Top artists kept.
const MAX_ARTISTS: usize = 10;

/// Known sections in the given order, without duplicates, then the missing ones.
pub fn clean_sections(order: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in order {
        if SECTIONS.contains(&s.as_str()) && !out.contains(s) {
            out.push(s.clone());
        }
    }
    for d in SECTIONS {
        if !out.iter().any(|s| s == d) {
            out.push(d.to_string());
        }
    }
    out
}

pub use super::badges::{badges_of, EARLY_BEFORE};

/// The owner's view (`GET|PATCH /v1/profile`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileSettings {
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub setup_done: bool,
    pub public: bool,
    pub show_recent: bool,
    /// The most played songs are shown.
    pub show_top: bool,
    /// The song playing now is shown.
    #[serde(default)]
    pub show_now: bool,
    /// The top artists are shown.
    #[serde(default)]
    pub show_artists: bool,
    pub taste_match: TasteMatch,
    /// New followers must ask first.
    #[serde(default)]
    pub follow_requests: bool,
    pub blocked: Vec<String>,
    /// Order of the sections on the profile.
    #[serde(default)]
    pub sections: Vec<String>,
    /// Ids of the playlists shown on the profile.
    pub playlists: Vec<String>,
    /// sha256 of the picture / banner, if set.
    pub avatar: Option<String>,
    pub banner: Option<String>,
    /// Links to other services, in order.
    #[serde(default)]
    pub links: Vec<ProfileLink>,
    /// Profile colour, `#rrggbb`.
    #[serde(default)]
    pub color: Option<String>,
    /// Ids of the playlists with members or an open invite link: their
    /// devices keep these readable (see `accounts::collab`).
    #[serde(default)]
    pub collab: Vec<String>,
    /// Supporter crown tier (`1..=4`), if the user donated or has the supporter badge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supporter_tier: Option<u8>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ProfilePatch {
    pub display_name: Option<String>,
    pub setup_done: Option<bool>,
    pub public: Option<bool>,
    pub show_recent: Option<bool>,
    pub show_top: Option<bool>,
    pub show_now: Option<bool>,
    pub show_artists: Option<bool>,
    pub taste_match: Option<TasteMatch>,
    /// Turning it off accepts every open request.
    pub follow_requests: Option<bool>,
    pub sections: Option<Vec<String>>,
    pub playlists: Option<Vec<String>>,
    /// Replaces all links (empty values are dropped).
    pub links: Option<Vec<ProfileLink>>,
    /// `""` removes the colour.
    pub color: Option<String>,
}

/// Services a profile can link to.
pub const LINK_KINDS: [&str; 5] = ["discord", "website", "github", "x", "instagram"];

/// Cleans one link; `None` when empty. Usernames lose a leading `@`; a
/// website must be a plain `http(s)://` address.
fn clean_link(l: &ProfileLink) -> Result<Option<ProfileLink>, ApiErr> {
    if !LINK_KINDS.contains(&l.kind.as_str()) {
        return Err(ApiErr::bad_request(format!("unknown link kind '{}'", l.kind)));
    }
    let v = l.value.trim();
    if v.is_empty() {
        return Ok(None);
    }
    let bad = || ApiErr::bad_request(format!("invalid {} link", l.kind));
    let value = if l.kind == "website" {
        let url = if v.contains("://") { v.to_string() } else { format!("https://{v}") };
        let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")).ok_or_else(bad)?;
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if url.len() > 200 || !host.contains('.') || url.chars().any(|c| c.is_whitespace() || c.is_control() || c == '"' || c == '<' || c == '>') {
            return Err(bad());
        }
        url
    } else {
        let name = v.trim_start_matches('@');
        if name.is_empty() || name.len() > 40 || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')) {
            return Err(bad());
        }
        name.to_string()
    };
    Ok(Some(ProfileLink { kind: l.kind.clone(), value, plate: l.plate }))
}

fn valid_color(c: &str) -> bool {
    c.len() == 7 && c.starts_with('#') && c[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfilePlaylist {
    pub owner_id: String,
    pub created_at: Option<u64>,
    pub id: String,
    pub name: String,
    pub songs: u32,
    /// sha256 of the cover (`.../images/{cover}`).
    pub cover: Option<String>,
    /// First songs, for the app's cover mosaic when there is no cover.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preview: Vec<serde_json::Value>,
}

/// Positive tag shares used only on the server. Never include these in a profile response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MatchSummary {
    genres: Vec<(String, u8)>,
    moods: Vec<(String, u8)>,
    eras: Vec<(String, u8)>,
}

impl MatchSummary {
    fn valid(&self) -> bool {
        let label = |s: &str| !s.trim().is_empty() && s.len() <= 96 && !s.contains(char::is_control);
        self.genres.len() <= 10 && self.moods.len() <= 8 && self.eras.len() <= 5
            && self.genres.iter().chain(&self.moods).chain(&self.eras)
                .all(|(name, share)| label(name) && (1..=100).contains(share))
    }

    fn percent(&self, other: &Self) -> Option<u8> {
        use std::collections::BTreeMap;
        fn shares(tags: &[(String, u8)]) -> BTreeMap<String, f64> {
            let mut out = BTreeMap::new();
            let total: f64 = tags.iter().map(|(_, v)| f64::from(*v)).sum();
            for (name, value) in tags {
                *out.entry(name.trim().to_lowercase()).or_default() += f64::from(*value) / total;
            }
            out
        }
        let mut sum = 0.0;
        let mut weights = 0.0;
        for (a, b, weight) in [
            (&self.genres, &other.genres, 45.0),
            (&self.moods, &other.moods, 25.0),
            (&self.eras, &other.eras, 15.0),
        ] {
            if a.is_empty() || b.is_empty() {
                continue;
            }
            // Pair the fraction common to both listeners, independent of rounding or missing tags.
            let right = shares(b);
            let overlap: f64 = shares(a).into_iter()
                .map(|(k, v)| v.min(*right.get(&k).unwrap_or(&0.0))).sum();
            sum += weight * overlap;
            weights += weight;
        }
        (weights > 0.0).then(|| (100.0 * sum / weights).round() as u8)
    }
}

// Store the summary with the songs it describes. Older snapshots are bare arrays.
#[derive(Serialize, Deserialize)]
struct TopSnapshot {
    tracks: Vec<serde_json::Value>,
    summary: MatchSummary,
}

fn profile_top(p: &Profile) -> (Vec<serde_json::Value>, Option<MatchSummary>) {
    let Some(raw) = &p.top else { return (vec![], None) };
    if let Ok(snapshot) = serde_json::from_str::<TopSnapshot>(raw) {
        (snapshot.tracks, Some(snapshot.summary))
    } else {
        (serde_json::from_str(raw).unwrap_or_default(), None)
    }
}

/// What a viewer sees (`GET /v1/profiles/{handle}`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublicProfile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub handle: String,
    pub created_at: u64,
    pub avatar: Option<String>,
    pub banner: Option<String>,
    /// The profile is private: no playlists, no songs.
    pub private: bool,
    /// The viewer's own profile (shown even while private).
    pub own: bool,
    pub playlists: Vec<ProfilePlaylist>,
    /// Songs played last, newest first (`glyph_protocol::Track` objects).
    pub recent: Vec<serde_json::Value>,
    /// Most played songs, most first.
    pub top: Vec<serde_json::Value>,
    /// The song playing now (`{"track": {...}, "at": ms}`), if shared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now: Option<serde_json::Value>,
    /// Badge ids in list order: built-in ones (`team`, `plugin`, `supporter`,
    /// `bugcatcher`, `early`) keep this order for older apps, which skip ids
    /// they do not know.
    #[serde(default)]
    pub badges: Vec<String>,
    /// The same badges with names, picture and avatar frame from the server's
    /// list (see `accounts::badges`), for apps that draw them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub badge_info: Vec<super::badges::BadgeView>,
    #[serde(default)]
    pub followers: u64,
    #[serde(default)]
    pub following: u64,
    /// The viewer follows this person.
    #[serde(default)]
    pub follows: bool,
    /// The viewer asked to follow and waits for an answer.
    #[serde(default)]
    pub requested: bool,
    /// New followers must ask first.
    #[serde(default)]
    pub follow_requests: bool,
    /// The first few people who are friends with both the viewer and this person.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mutual_friends: Vec<ProfileHit>,
    /// How many such people there are.
    #[serde(default)]
    pub mutual_count: u64,
    pub can_match: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_percent: Option<u8>,
    /// Links to other services (shown while the profile is public).
    #[serde(default)]
    pub links: Vec<ProfileLink>,
    /// Profile colour, `#rrggbb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Top artist names (when the owner shows them).
    #[serde(default)]
    pub artists: Vec<String>,
    /// Section order the owner picked.
    #[serde(default)]
    pub sections: Vec<String>,
    /// Supporter crown tier (`1..=4`), if the user donated or has the supporter badge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supporter_tier: Option<u8>,
}

fn can_match(p: &Profile, follows: bool, follows_back: bool) -> bool {
    p.public && match p.taste_match {
        TasteMatch::Everyone => true,
        TasteMatch::Mutual => follows && follows_back,
        TasteMatch::Nobody => false,
    }
}

fn settings_of(p: &Profile, blocked: Vec<String>, collab: Vec<String>, supporter_tier: Option<u8>) -> ProfileSettings {
    ProfileSettings {
        public: p.public,
        display_name: p.display_name.clone(),
        setup_done: p.setup_done,
        show_recent: p.show_recent,
        show_top: p.show_top,
        show_now: p.show_now,
        show_artists: p.show_artists,
        taste_match: p.taste_match,
        follow_requests: p.follow_requests,
        blocked,
        sections: clean_sections(&p.sections),
        playlists: p.playlists.clone(),
        avatar: p.avatar.clone(),
        banner: p.banner.clone(),
        links: p.links.clone(),
        color: p.color.clone(),
        collab,
        supporter_tier,
    }
}

fn valid_playlist_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn blob_key(user_id: &str, sha: &str) -> String {
    format!("users/{user_id}/profile/{sha}")
}

impl Accounts {
    async fn profile_of(&self, user_id: &str) -> Result<Profile, ApiErr> {
        Ok(self.store.profile(user_id).await.map_err(store_err)?.unwrap_or_default())
    }

    async fn match_percent(&self, viewer: Option<&User>, summary: Option<&MatchSummary>) -> Result<Option<u8>, ApiErr> {
        let (Some(viewer), Some(summary)) = (viewer, summary) else { return Ok(None) };
        let p = self.profile_of(&viewer.id).await?;
        if !p.public || p.taste_match == TasteMatch::Nobody {
            return Ok(None);
        }
        let (_, taste) = profile_top(&p);
        Ok(taste.and_then(|taste| taste.percent(summary)))
    }

    /// A shown playlist's synced value (`name`, `tracks`, `cover`), if it still exists.
    async fn shown_playlist(&self, user: &User, p: &Profile, id: &str) -> Result<Option<serde_json::Value>, ApiErr> {
        if !p.playlists.iter().any(|x| x == id) {
            return Ok(None);
        }
        let items = self.store.items(&user.id, &[(sync_kind::PLAYLIST.to_string(), id.to_string())]).await.map_err(store_err)?;
        Ok(items.into_iter().find(|i| !i.deleted).and_then(|i| i.value).and_then(|v| serde_json::from_str(&v).ok()))
    }

    /// A rejected credential must never downgrade to anonymous access.
    pub(super) async fn profile_viewer(&self, svc: &Services, req: &Request) -> Result<Option<User>, ApiErr> {
        if req.header("authorization").is_some() {
            Ok(Some(self.auth(svc, req).await?.user))
        } else {
            Ok(None)
        }
    }

    pub(super) async fn profile_route(&self, svc: &Services, req: &Request, path: &str) -> Result<Response, ApiErr> {
        let m = req.method;
        if let Some(rest) = path.strip_prefix("/v1/profiles/") {
            if let Some(handle) = rest.strip_suffix("/block") {
                if !matches!(m, Method::Put | Method::Delete) {
                    return Err(method());
                }
                let a = self.auth(svc, req).await?;
                self.limit(svc, &format!("prof-block:{}", a.user.id), 60, 60).await?;
                let gone = || ApiErr::not_found("no such profile");
                let handle = super::normalize_handle(handle).map_err(|_| gone())?;
                let other = self.store.user_by_handle(&handle).await.map_err(store_err)?.ok_or_else(gone)?;
                if other.id == a.user.id {
                    return Err(ApiErr::bad_request("you cannot block yourself"));
                }
                self.store.set_user_block(&a.user.id, &other.id, m == Method::Put).await.map_err(store_err)?;
                return Ok(Response::json(200, &serde_json::json!({})));
            }
            if let Some(handle) = rest.strip_suffix("/follow") {
                if !matches!(m, Method::Put | Method::Delete) {
                    return Err(method());
                }
                let a = self.auth(svc, req).await?;
                self.limit(svc, &format!("prof-follow:{}", a.user.id), 60, 60).await?;
                return self.follow(&a.user, handle, m == Method::Put, svc.rt.now_ms()).await;
            }
            if m != Method::Get {
                return Err(method());
            }
            let viewer = self.profile_viewer(svc, req).await?;
            let limit_key = match &viewer {
                Some(u) => format!("prof-view:{}", u.id),
                None => format!("prof-guest:{}", req.limit_ip().unwrap_or_else(|| "unknown".into())),
            };
            self.limit(svc, &limit_key, 240, 60).await?;
            return self.view(svc, viewer.as_ref(), rest, svc.rt.now_ms()).await;
        }
        let a = self.auth(svc, req).await?;
        if path == "/v1/profile/activity" && m == Method::Get {
            self.limit(svc, &format!("prof-activity:{}", a.user.id), 90, 60).await?;
            let now = svc.rt.now_ms();
            let rows = self.store.follow_activity(&a.user.id).await.map_err(store_err)?;
            return Ok(Response::json(200, &serde_json::json!({ "owner": a.user.id, "now": now, "rows": rows })));
        }
        if path == "/v1/profile/requests" {
            if m != Method::Get {
                return Err(method());
            }
            self.limit(svc, &format!("prof-requests:{}", a.user.id), 90, 60).await?;
            let incoming = self.store.follow_requests(&a.user.id, true).await.map_err(store_err)?;
            let sent = self.store.follow_requests(&a.user.id, false).await.map_err(store_err)?;
            return Ok(Response::json(200, &serde_json::json!({ "incoming": incoming, "sent": sent })));
        }
        if let Some(handle) = path.strip_prefix("/v1/profile/requests/") {
            if !matches!(m, Method::Put | Method::Delete) {
                return Err(method());
            }
            self.limit(svc, &format!("prof-follow:{}", a.user.id), 60, 60).await?;
            let gone = || ApiErr::not_found("no such request");
            let handle = super::normalize_handle(handle).map_err(|_| gone())?;
            let other = self.store.user_by_handle(&handle).await.map_err(store_err)?.ok_or_else(gone)?;
            if !self.store.follow_requested(&other.id, &a.user.id).await.map_err(store_err)? {
                return Err(gone());
            }
            if m == Method::Put {
                self.store.accept_follow_requests(&a.user.id, Some(&other.id), svc.rt.now_ms()).await.map_err(store_err)?;
            } else {
                self.store.set_follow_request(&other.id, &a.user.id, false, 0).await.map_err(store_err)?;
            }
            return Ok(Response::json(200, &serde_json::json!({})));
        }
        let now = svc.rt.now_ms();
        let mut p = self.profile_of(&a.user.id).await?;
        match (path, m) {
            ("/v1/profile/discover", Method::Post) => {
                self.limit(svc, &format!("prof-discover:{}", a.user.id), 30, 60).await?;
                let targets: Vec<discovery::Target> = json_body(req, 40 * 1024)?;
                if targets.len() > 20 || targets.iter().any(|t| !t.valid()) {
                    return Err(ApiErr::bad_request("invalid chart targets"));
                }
                let rows = self.store.discovery_candidates(&a.user.id, 96).await.map_err(store_err)?;
                Ok(Response::json(200, &discovery::people(&p, rows, &targets)))
            }
            ("/v1/profile", Method::Get) => {
                let collab = self.collab_owned(&a.user.id).await?;
                let supporter_tier = self.supporter_tier(&a.user.id, &p, now).await;
                Ok(Response::json(200, &settings_of(&p, self.store.blocked_handles(&a.user.id).await.map_err(store_err)?, collab, supporter_tier)))
            }
            ("/v1/profile", Method::Patch) => {
                let r: ProfilePatch = json_body(req, 16 * 1024)?;
                if let Some(name) = r.display_name {
                    let name = name.trim();
                    if name.chars().count() > 40 || name.contains(|c: char| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')) {
                        return Err(ApiErr::bad_request("invalid display name"));
                    }
                    p.display_name = (!name.is_empty()).then(|| name.to_owned());
                }
                p.setup_done |= r.setup_done == Some(true);
                let rebuild = r.public.is_some() || r.playlists.is_some();
                if let Some(v) = r.public {
                    p.public = v;
                }
                if let Some(v) = r.show_recent {
                    p.show_recent = v;
                    if !v {
                        p.recent = None;
                    }
                }
                if let Some(v) = r.show_now {
                    p.show_now = v;
                    if !v {
                        self.store.mcp_delete(NOW_SCOPE, &a.user.id).await.map_err(store_err)?;
                    }
                }
                if let Some(v) = r.show_artists {
                    p.show_artists = v;
                    if !v {
                        p.artists = None;
                    }
                }
                if let Some(order) = r.sections {
                    if order.len() > 16 {
                        return Err(ApiErr::bad_request("too many sections"));
                    }
                    p.sections = clean_sections(&order);
                }
                if let Some(v) = r.show_top {
                    p.show_top = v;
                    if !v {
                        p.top = profile_top(&p).1.map(|summary| {
                            serde_json::json!(TopSnapshot { tracks: vec![], summary }).to_string()
                        });
                    }
                }
                if let Some(ids) = r.playlists {
                    if ids.len() > MAX_SHOWN || !ids.iter().all(|i| valid_playlist_id(i)) {
                        return Err(ApiErr::bad_request(format!("at most {MAX_SHOWN} valid playlist ids")));
                    }
                    let mut seen = std::collections::HashSet::new();
                    p.playlists = ids.into_iter().filter(|i| seen.insert(i.clone())).collect();
                }
                if let Some(links) = r.links {
                    let mut out: Vec<ProfileLink> = Vec::new();
                    for l in &links {
                        if let Some(l) = clean_link(l)? {
                            // One link per service.
                            if !out.iter().any(|o| o.kind == l.kind) {
                                out.push(l);
                            }
                        }
                    }
                    p.links = out;
                }
                if let Some(c) = r.color {
                    let c = c.trim().to_ascii_lowercase();
                    if !c.is_empty() && !valid_color(&c) {
                        return Err(ApiErr::bad_request("color must be #rrggbb"));
                    }
                    p.color = (!c.is_empty()).then_some(c);
                }
                p.updated_at = now;
                if let Some(audience) = r.taste_match {
                    p.taste_match = audience;
                }
                let accept_all = r.follow_requests == Some(false) && p.follow_requests;
                if let Some(v) = r.follow_requests {
                    p.follow_requests = v;
                }
                if !p.public || p.taste_match == TasteMatch::Nobody {
                    let (tracks, summary) = profile_top(&p);
                    if summary.is_some() {
                        p.top = Some(serde_json::Value::Array(tracks).to_string());
                    }
                }
                self.store.save_profile(&a.user.id, &p, r.taste_match).await.map_err(store_err)?;
                if accept_all {
                    self.store.accept_follow_requests(&a.user.id, None, now).await.map_err(store_err)?;
                }
                if rebuild {
                    self.public_rebuild(&a.user.id, &p).await?;
                }
                let collab = self.collab_owned(&a.user.id).await?;
                let supporter_tier = self.supporter_tier(&a.user.id, &p, now).await;
                Ok(Response::json(200, &settings_of(&p, self.store.blocked_handles(&a.user.id).await.map_err(store_err)?, collab, supporter_tier)))
            }
            ("/v1/profile/now", Method::Put) => {
                self.limit(svc, &format!("prof-now:{}", a.user.id), 60, 60).await?;
                #[derive(Deserialize)]
                struct Now {
                    track: Option<serde_json::Value>,
                }
                let r: Now = json_body(req, 8 * 1024)?;
                match r.track {
                    Some(t) if t.is_object() && p.show_now => {
                        let v = serde_json::json!({ "track": t, "at": now }).to_string();
                        self.store.mcp_put(NOW_SCOPE, &a.user.id, &v, now + NOW_TTL).await.map_err(store_err)?;
                        Ok(Response::json(200, &serde_json::json!({ "stored": true })))
                    }
                    Some(t) if !t.is_object() => Err(ApiErr::bad_request("track must be a song object or null")),
                    _ => {
                        self.store.mcp_delete(NOW_SCOPE, &a.user.id).await.map_err(store_err)?;
                        Ok(Response::json(200, &serde_json::json!({ "stored": false })))
                    }
                }
            }
            ("/v1/profile/artists", Method::Put) => {
                self.limit(svc, &format!("prof-artists:{}", a.user.id), 30, 60).await?;
                #[derive(Deserialize)]
                struct Names {
                    names: Vec<String>,
                }
                let r: Names = json_body(req, 8 * 1024)?;
                if !p.show_artists {
                    return Ok(Response::json(200, &serde_json::json!({ "stored": false })));
                }
                let names: Vec<String> = r.names.iter().map(|n| n.trim().chars().take(120).collect::<String>()).filter(|n| !n.is_empty()).take(MAX_ARTISTS).collect();
                p.artists = Some(serde_json::Value::from(names).to_string());
                p.updated_at = now;
                self.store.put_profile(&a.user.id, &p).await.map_err(store_err)?;
                Ok(Response::json(200, &serde_json::json!({ "stored": true })))
            }
            ("/v1/profile/recent" | "/v1/profile/top", Method::Put) => {
                let top = path.ends_with("top");
                self.limit(svc, &format!("prof-{}:{}", if top { "top" } else { "recent" }, a.user.id), 30, 60).await?;
                #[derive(Deserialize)]
                struct Recent {
                    tracks: Vec<serde_json::Value>,
                    match_summary: Option<MatchSummary>,
                }
                let r: Recent = json_body(req, MAX_RECENT_BYTES)?;
                if !r.tracks.iter().all(|t| t.is_object()) {
                    return Err(ApiErr::bad_request("tracks must be song objects"));
                }
                let summary = r.match_summary.filter(|_| top && p.public && p.taste_match != TasteMatch::Nobody);
                if (top && !p.show_top && summary.is_none()) || (!top && !p.show_recent) {
                    return Ok(Response::json(200, &serde_json::json!({ "stored": false })));
                }
                let mut tracks: Vec<_> = r.tracks.into_iter().take(MAX_RECENT).collect();
                if top {
                    if !p.show_top {
                        tracks.clear();
                    } else if tracks.is_empty() {
                        // A summary-only update must not erase songs sent by another device.
                        if summary.is_none() {
                            return Ok(Response::json(200, &serde_json::json!({ "stored": false })));
                        }
                        tracks = profile_top(&p).0;
                    }
                    p.top = Some(match summary {
                        Some(summary) => {
                            if !summary.valid() {
                                return Err(ApiErr::bad_request("invalid taste summary"));
                            }
                            serde_json::json!(TopSnapshot { tracks, summary }).to_string()
                        }
                        None => serde_json::Value::Array(tracks).to_string(),
                    });
                } else {
                    p.recent = Some(serde_json::Value::Array(tracks).to_string());
                }
                p.updated_at = now;
                self.store.put_profile(&a.user.id, &p).await.map_err(store_err)?;
                Ok(Response::json(200, &serde_json::json!({ "stored": true })))
            }
            ("/v1/profile/avatar" | "/v1/profile/banner", Method::Put | Method::Delete) => {
                let Some(blobs) = &self.blobs else { return Err(ApiErr::not_found("image storage disabled")) };
                let banner = path.ends_with("banner");
                self.limit(svc, &format!("prof-img:{}", a.user.id), 20, 600).await?;
                self.storage_write(&a.user.id, svc.rt.now_ms(), async {
                    let mut p = self.profile_of(&a.user.id).await?;
                    let new = if m == Method::Put {
                        let max = if banner { MAX_BANNER } else { MAX_AVATAR };
                        if req.body.len() > max {
                            return Err(ApiErr::new(413, "payload_too_large", format!("image larger than {} KB", max / 1024)));
                        }
                        let bytes = normalize_image(&req.body, banner)?;
                        // The old picture is about to go: only the growth counts toward the limit.
                        let old_len = match if banner { &p.banner } else { &p.avatar } {
                            Some(o) if p.avatar != p.banner => blobs.get(&blob_key(&a.user.id, o)).await.map_err(store_err)?.map_or(0, |(b, _)| b.len() as u64),
                            _ => 0,
                        };
                        if (bytes.len() as u64) > old_len
                            && self.used_bytes(&a.user.id).await?.saturating_sub(old_len) + bytes.len() as u64 > super::routes::account_limit(svc)
                        {
                            return Err(super::account_full());
                        }
                        let sha = hex(&Sha256::digest(&bytes));
                        blobs.put(&blob_key(&a.user.id, &sha), bytes, "image/webp").await.map_err(store_err)?;
                        Some(sha)
                    } else {
                        None
                    };
                    let slot = if banner { &mut p.banner } else { &mut p.avatar };
                    let old = std::mem::replace(slot, new.clone());
                    // Avatar and banner may be the same picture.
                    let other = if banner { p.avatar.clone() } else { p.banner.clone() };
                    if let Some(old) = old.filter(|o| Some(o) != new.as_ref() && Some(o) != other.as_ref()) {
                        blobs.delete_prefix(&blob_key(&a.user.id, &old)).await.map_err(store_err)?;
                    }
                    p.updated_at = now;
                    self.store.put_profile(&a.user.id, &p).await.map_err(store_err)?;
                    let collab = self.collab_owned(&a.user.id).await?;
                    let supporter_tier = self.supporter_tier(&a.user.id, &p, now).await;
                    Ok(Response::json(200, &settings_of(&p, self.store.blocked_handles(&a.user.id).await.map_err(store_err)?, collab, supporter_tier)))
                }).await
            }
            ("/v1/profile" | "/v1/profile/recent" | "/v1/profile/top" | "/v1/profile/now" | "/v1/profile/artists" | "/v1/profile/avatar" | "/v1/profile/banner", _) => Err(method()),
            _ => Err(ApiErr::not_found("unknown endpoint")),
        }
    }

    async fn follow(&self, me: &User, handle: &str, on: bool, now: u64) -> Result<Response, ApiErr> {
        let gone = || ApiErr::not_found("no such profile");
        let handle = super::normalize_handle(handle).map_err(|_| gone())?;
        let user = self.store.user_by_handle(&handle).await.map_err(store_err)?.ok_or_else(gone)?;
        if user.id == me.id {
            return Err(ApiErr::bad_request("you cannot follow yourself"));
        }
        let p = self.profile_of(&user.id).await?;
        if (on && !p.public) || self.store.blocked_pair(&me.id, &user.id).await.map_err(store_err)? {
            return Err(gone());
        }
        let (_, _, already, _) = self.store.user_follow_stats(&user.id, Some(&me.id)).await.map_err(store_err)?;
        if on && p.follow_requests && !already {
            // Ask first: the follow starts once the owner accepts.
            self.store.set_follow_request(&me.id, &user.id, true, now).await.map_err(store_err)?;
        } else {
            self.store.set_user_follow(&me.id, &user.id, on, now).await.map_err(store_err)?;
            self.store.set_follow_request(&me.id, &user.id, false, now).await.map_err(store_err)?;
        }
        let requested = self.store.follow_requested(&me.id, &user.id).await.map_err(store_err)?;
        let (followers, following, follows, follows_back) = self.store.user_follow_stats(&user.id, Some(&me.id)).await.map_err(store_err)?;
        let allowed = can_match(&p, follows, follows_back);
        let percent = if allowed {
            let (_, summary) = profile_top(&p);
            self.match_percent(Some(me), summary.as_ref()).await?
        } else { None };
        Ok(Response::json(200, &serde_json::json!({ "followers": followers, "following": following,
            "follows": follows, "requested": requested, "can_match": allowed, "match_percent": percent })))
    }

    async fn view(&self, svc: &Services, viewer: Option<&User>, rest: &str, now_ms: u64) -> Result<Response, ApiErr> {
        let mut parts = rest.splitn(3, '/');
        let raw = parts.next().unwrap_or_default();
        let gone = || ApiErr::not_found("no such profile");
        let handle = super::normalize_handle(raw).map_err(|_| gone())?;
        let user = self.store.user_by_handle(&handle).await.map_err(store_err)?.ok_or_else(gone)?;
        let own = viewer.is_some_and(|v| user.id == v.id);
        if !own {
            let denied = match viewer {
                Some(v) => self.store.blocked_pair(&v.id, &user.id).await.map_err(store_err)?,
                // Guests cannot be distinguished from blocked viewers.
                None => self.store.has_blocks(&user.id).await.map_err(store_err)?,
            };
            if denied {
                return Err(gone());
            }
        }
        let p = self.profile_of(&user.id).await?;
        // Preserve existing image links by hash, including private avatars.
        if viewer.is_none() && !p.public && !is_profile_image_path(rest) {
            return Err(gone());
        }
        let open = p.public || own;
        match (parts.next(), parts.next()) {
            (None, _) => {
                let mut playlists = Vec::new();
                if open {
                    let keys: Vec<(String, String)> = p.playlists.iter().map(|id| (sync_kind::PLAYLIST.to_string(), id.clone())).collect();
                    let items = self.store.items(&user.id, &keys).await.map_err(store_err)?;
                    // In the order the owner picked.
                    for id in &p.playlists {
                        let Some(v) = items.iter().find(|i| &i.key == id && !i.deleted).and_then(|i| i.value.as_deref()).and_then(|v| serde_json::from_str::<serde_json::Value>(v).ok()) else { continue };
                        playlists.push(ProfilePlaylist {
                            owner_id: user.id.clone(),
                            created_at: v["created_at"].as_u64().filter(|at| *at > 0),
                            id: id.clone(),
                            name: v["name"].as_str().unwrap_or_default().to_string(),
                            songs: v["tracks"].as_array().map_or(0, |t| t.len() as u32),
                            cover: v["cover"].as_str().filter(|s| is_sha256_hex(s)).map(String::from),
                            preview: v["tracks"].as_array().map(|t| t.iter().take(12).cloned().collect()).unwrap_or_default(),
                        });
                    }
                }
                let recent = match (&p.recent, open && p.show_recent) {
                    (Some(r), true) => serde_json::from_str(r).unwrap_or_default(),
                    _ => vec![],
                };
                let (top, summary) = if open { profile_top(&p) } else { (vec![], None) };
                let top = if p.show_top { top } else { vec![] };
                let now = match open && p.show_now {
                    true => self.store.mcp_get(NOW_SCOPE, &user.id, now_ms).await.map_err(store_err)?.and_then(|v| serde_json::from_str(&v).ok()),
                    false => None,
                };
                let admin = self.store.admins().await.map_err(store_err)?.contains(&user.id);
                let badge_list = self.badge_list(svc).await;
                let badges = badges_of(&user, &p, admin, &badge_list);
                let badge_info = self.badge_views(&badges, &badge_list);
                let supporter_tier = self.supporter_tier(&user.id, &p, now_ms).await;
                let (followers, following, follows, follows_back) = self.store.user_follow_stats(&user.id, viewer.map(|v| v.id.as_str())).await.map_err(store_err)?;
                let allowed = viewer.is_some() && !own && can_match(&p, follows, follows_back);
                let (requested, mut mutual_friends) = match viewer.filter(|_| !own) {
                    Some(v) => (
                        self.store.follow_requested(&v.id, &user.id).await.map_err(store_err)?,
                        if open { self.store.mutual_friends(&v.id, &user.id).await.map_err(store_err)? } else { vec![] },
                    ),
                    None => (false, vec![]),
                };
                let mutual_count = mutual_friends.len() as u64;
                mutual_friends.truncate(3);
                Ok(Response::json(
                    200,
                    &PublicProfile {
                        can_match: allowed,
                        match_percent: if allowed { self.match_percent(viewer, summary.as_ref()).await? } else { None },
                        handle: user.handle,
                        display_name: if open { p.display_name.clone() } else { None },
                        created_at: user.created_at,
                        avatar: p.avatar,
                        banner: p.banner,
                        private: !p.public,
                        own,
                        playlists,
                        recent,
                        top,
                        now,
                        badges,
                        badge_info,
                        followers,
                        following,
                        follows,
                        requested,
                        follow_requests: p.follow_requests,
                        mutual_friends,
                        mutual_count,
                        links: if open { p.links.clone() } else { vec![] },
                        color: p.color.clone(),
                        artists: match (&p.artists, open && p.show_artists) {
                            (Some(a), true) => serde_json::from_str(a).unwrap_or_default(),
                            _ => vec![],
                        },
                        sections: clean_sections(&p.sections),
                        supporter_tier,
                    },
                ))
            }
            (Some("playlists"), Some(id)) => {
                let v = if open { self.shown_playlist(&user, &p, id).await? } else { None };
                let v = v.ok_or_else(|| ApiErr::not_found("no such playlist"))?;
                // Made together: who edits it besides the owner.
                let mut members = Vec::new();
                let mut handles: std::collections::HashMap<String, String> = std::collections::HashMap::new();
                handles.insert(user.id.clone(), user.handle.clone());
                // Sharing the songs does not make other contributors' identities public.
                let collaborators = if viewer.is_some() {
                    self.store.collab_members(&user.id, id).await.map_err(store_err)?
                } else {
                    Vec::new()
                };
                for (mid, _) in collaborators {
                    if let Some(m) = self.person(&mid).await? {
                        handles.insert(m.id.clone(), m.handle.clone());
                        members.push(serde_json::json!({ "handle": m.handle, "avatar": m.avatar }));
                    }
                }
                // Who added which song (`{source}:{id}` -> handle), when it was not the owner.
                let present: std::collections::HashSet<String> = v["tracks"]
                    .as_array()
                    .map(|t| t.iter().filter_map(|t| Some(format!("{}:{}", t["source"].as_str()?, t["id"].as_str()?))).collect())
                    .unwrap_or_default();
                let mut added_by = serde_json::Map::new();
                if let Some(by) = v["track_added_by"].as_object().filter(|_| viewer.is_some()) {
                    for (tid, uid) in by {
                        let Some(uid) = uid.as_str() else { continue };
                        if !present.contains(tid) || uid == user.id {
                            continue;
                        }
                        if !handles.contains_key(uid) && handles.len() < 100 {
                            if let Some(p) = self.person(uid).await? {
                                handles.insert(p.id, p.handle);
                            }
                        }
                        if let Some(h) = handles.get(uid) {
                            added_by.insert(tid.clone(), serde_json::Value::from(h.clone()));
                        }
                    }
                }
                Ok(Response::json(
                    200,
                    &serde_json::json!({
                        "id": id,
                        "name": v["name"].as_str().unwrap_or_default(),
                        "tracks": v["tracks"].as_array().cloned().unwrap_or_default(),
                        "cover": v["cover"].as_str().filter(|s| is_sha256_hex(s)),
                        "handle": user.handle,
                        "avatar": p.avatar,
                        "members": members,
                        "added_by": added_by,
                    }),
                ))
            }
            (Some("images"), Some(sha)) => {
                let Some(blobs) = &self.blobs else { return Err(ApiErr::not_found("image storage disabled")) };
                let missing = || ApiErr::not_found("no such image");
                if !is_sha256_hex(sha) {
                    return Err(missing());
                }
                let key = if p.avatar.as_deref() == Some(sha) || p.banner.as_deref() == Some(sha) {
                    blob_key(&user.id, sha)
                } else if open && self.shown_cover(&user, &p, sha).await? {
                    format!("users/{}/covers/{sha}", user.id)
                } else if self.collab_cover_access(&user, viewer, sha).await? {
                    format!("users/{}/covers/{sha}", user.id)
                } else {
                    return Err(missing());
                };
                let (bytes, ct) = blobs.get(&key).await.map_err(store_err)?.ok_or_else(missing)?;
                Ok(image(200, bytes, &ct, "private, no-store"))
            }
            _ => Err(ApiErr::not_found("unknown endpoint")),
        }
    }

    async fn shown_cover(&self, user: &User, p: &Profile, sha: &str) -> Result<bool, ApiErr> {
        let keys: Vec<(String, String)> = p.playlists.iter().map(|id| (sync_kind::PLAYLIST.to_string(), id.clone())).collect();
        let items = self.store.items(&user.id, &keys).await.map_err(store_err)?;
        Ok(items.iter().filter(|i| !i.deleted).filter_map(|i| i.value.as_deref()).any(|v| {
            serde_json::from_str::<serde_json::Value>(v).ok().is_some_and(|v| v["cover"].as_str() == Some(sha))
        }))
    }
}

fn is_profile_image_path(rest: &str) -> bool {
    let mut parts = rest.splitn(3, '/');
    let (_handle, sub, arg) = (parts.next(), parts.next(), parts.next());
    sub == Some("images") && arg.is_some_and(|s| !s.is_empty())
}

/// Untrusted uploads go through [`to_webp`]: a plain lossy WebP that fits is
/// kept, anything else is decoded with bounded resources and encoded again
/// (metadata and animation dropped). Never trust MIME or a magic-byte check.
fn normalize_image(bytes: &[u8], banner: bool) -> Result<Vec<u8>, ApiErr> {
    if banner { to_webp(bytes, 1500, 500, MAX_AVATAR) } else { to_webp(bytes, 512, 512, MAX_AVATAR) }
}

#[cfg(test)]
mod image_tests {
    use super::*;
    #[test]
    fn rejects_spoofed_images_and_reencodes_valid_uploads() {
        assert!(normalize_image(b"RIFF0000WEBPfake", false).is_err());
        assert!(normalize_image(b"\x89PNG\r\n\x1a\nfake", false).is_err());
        let source = ::image::DynamicImage::ImageRgba8(::image::RgbaImage::from_pixel(800, 600, ::image::Rgba([40,80,120,128])));
        let mut png = std::io::Cursor::new(Vec::new());
        source.write_to(&mut png, ::image::ImageFormat::Png).unwrap();
        let output = normalize_image(png.get_ref(), false).unwrap();
        assert_eq!(&output[8..12], b"WEBP");
        let decoded = ::image::load_from_memory(&output).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (512,384));
        assert_eq!(decoded.get_pixel(0,0).0[3],128);
        assert!(output.len() <= MAX_AVATAR);
    }
}
