//! Collaborative playlists and the public playlist search.
//!
//! A playlist with members (or an open invite link) stays readable on the
//! server: the owner's devices push it as a plain `playlist` item. Members
//! add, remove and reorder songs and rename the playlist through
//! `POST .../edit`, which writes the owner's item itself (device id
//! `collab`), so the owner's devices merge it like a change from another
//! device. Only the owner invites, removes members and
//! revokes the link. Members can leave.
//!
//! * `GET    /v1/collab`                                 [`CollabList`]
//! * `GET    /v1/collab/{handle}/{id}`                   [`CollabPlaylist`] (owner or member)
//! * `POST   /v1/collab/{handle}/{id}/edit`              `{ add?: Track[], remove?: string[], name?: string, order?: string[] }`
//! * `POST   /v1/collab/{handle}/{id}/invite`            owner; `{ handle? }` direct invite, else the open link
//! * `DELETE /v1/collab/{handle}/{id}/invite`            owner; revokes the open link
//! * `DELETE /v1/collab/{handle}/{id}/members/{member}`  owner removes, or a member leaves
//! * `GET|POST|DELETE /v1/collab/invites/{code}`         look at, accept, decline / revoke
//! * `GET    /i/{code}`                                  invite page (no sign-in)
//! * `GET    /v1/playlists/search?q=`                    playlists shown on public profiles
//!
//! `public_playlists` rows (what the search reads) follow `PATCH /v1/profile`
//! and `POST /v1/sync/push`.

use super::profile::MAX_SHOWN;
use super::store::{Invite, Profile, PublicPlaylist};
use super::*;
use glyph_protocol::sync_kind;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// Members one playlist can have.
pub const MAX_MEMBERS: usize = 50;
/// Direct invites one account can have waiting.
const MAX_PENDING: usize = 100;
/// Largest `edit` body.
const MAX_EDIT_BYTES: usize = 512 * 1024;
/// Songs one `edit` can add or remove.
const MAX_EDIT_TRACKS: usize = 200;
/// Playlists a search returns.
const SEARCH_MAX: u32 = 30;
/// People listed besides the owner and the members (song adders who left).
const MAX_EXTRA_PEOPLE: usize = 100;
/// Device id of the writes made for members.
const COLLAB_DEVICE: &str = "collab";

pub fn owns(path: &str) -> bool {
    path == "/v1/collab" || path.starts_with("/v1/collab/") || path == "/v1/playlists/search" || path == "/v1/playlists/saves" || path.starts_with("/i/")
}

pub fn max_body_bytes(path: &str) -> Option<usize> {
    (path.starts_with("/v1/collab/") && path.ends_with("/edit")).then_some(MAX_EDIT_BYTES)
}

#[derive(Debug, Clone, Serialize)]
pub struct Person {
    pub id: String,
    pub handle: String,
    pub avatar: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct PendingInvite {
    pub code: String,
    pub person: Person,
}

#[derive(Debug, Serialize)]
pub struct CollabPlaylist {
    pub created_at: Option<u64>,
    pub owner: Person,
    pub id: String,
    pub name: String,
    pub description: String,
    pub cover: Option<String>,
    pub tracks: Vec<Value>,
    pub added_by: BTreeMap<String, String>,
    pub added_at: BTreeMap<String, u64>,
    pub members: Vec<Person>,
    pub people: Vec<Person>,
    pub role: &'static str,
    pub link: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<PendingInvite>,
    pub ready: bool,
}

#[derive(Debug, Serialize)]
pub struct CollabSummary {
    pub owner: Person,
    pub id: String,
    pub name: String,
    pub cover: Option<String>,
    pub songs: u32,
    pub members: u32,
    pub role: &'static str,
}

#[derive(Debug, Serialize)]
pub struct InviteInfo {
    pub code: String,
    pub owner: Person,
    pub playlist_id: String,
    pub name: String,
    pub cover: Option<String>,
    pub songs: u32,
    pub direct: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracks: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<Person>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub added_by: BTreeMap<String, String>,
}

#[derive(Debug, Serialize)]
pub struct CollabList {
    pub playlists: Vec<CollabSummary>,
    pub invites: Vec<InviteInfo>,
    pub owned: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct PlaylistHit {
    pub saves: u64,
    pub created_at: Option<u64>,
    pub owner: Person,
    pub id: String,
    pub name: String,
    pub cover: Option<String>,
    pub songs: u32,
}

#[derive(Deserialize, Default)]
struct EditReq {
    #[serde(default)]
    add: Vec<Value>,
    #[serde(default)]
    remove: Vec<String>,
    /// New name of the playlist.
    #[serde(default)]
    name: Option<String>,
    /// Every song id in the new order (a reorder; ignored unless it lists
    /// exactly the songs the playlist has after `remove` and `add`).
    #[serde(default)]
    order: Option<Vec<String>>,
}

/// A playlist name as the apps keep it: trimmed, no control characters, at
/// most 120 characters; `None` when nothing is left.
fn clean_name(n: &str) -> Option<String> {
    let n: String = n.trim().chars().filter(|c| !c.is_control()).take(120).collect();
    let n = n.trim().to_string();
    (!n.is_empty()).then_some(n)
}

#[derive(Deserialize, Default)]
struct InviteReq {
    #[serde(default)]
    handle: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

/// What the owner's synced copy of a playlist is.
enum Lookup {
    Ready { item: Item, value: Value },
    /// No readable copy yet (the owner's device has not pushed it plain).
    Pending,
    /// The owner deleted it.
    Gone,
}

fn valid_playlist_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_code(code: &str) -> bool {
    (10..=64).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn forbidden() -> ApiErr {
    ApiErr::new(403, "forbidden", "only the owner can do this")
}

/// `{source}:{id}` of a song object, as the apps write it.
fn track_id_of(t: &Value) -> Option<String> {
    let source = t.get("source")?.as_str()?;
    let id = t.get("id")?.as_str()?;
    (!source.is_empty() && !id.is_empty()).then(|| format!("{source}:{id}"))
}

fn cover_of(v: &Value) -> Option<String> {
    v["cover"].as_str().filter(|s| is_sha256_hex(s)).map(String::from)
}

fn songs_of(v: &Value) -> u32 {
    v["tracks"].as_array().map_or(0, |t| t.len() as u32)
}

/// A sub-object of `obj`, made when missing or of another type.
fn map_mut<'a>(obj: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let e = obj.entry(key.to_string()).or_insert_with(|| Value::Object(Map::new()));
    if !e.is_object() {
        *e = Value::Object(Map::new());
    }
    e.as_object_mut().expect("just made an object")
}

/// The search row of a readable shown playlist (`"public": true`).
fn public_row(owner_id: &str, playlist_id: &str, item: &Item) -> Option<PublicPlaylist> {
    if item.deleted || item.kind != sync_kind::PLAYLIST {
        return None;
    }
    let v: Value = serde_json::from_str(item.value.as_deref()?).ok()?;
    if v["public"].as_bool() != Some(true) {
        return None;
    }
    let name: String = v["name"].as_str()?.trim().chars().take(120).collect();
    if name.is_empty() {
        return None;
    }
    Some(PublicPlaylist { saves: 0, created_at: v["created_at"].as_u64().filter(|at| *at > 0), owner_id: owner_id.into(), playlist_id: playlist_id.into(), name, songs: songs_of(&v), cover: cover_of(&v), updated_at: item.updated_at })
}

impl Accounts {
    /// Where invite links point: the share origin, else this server.
    fn invite_link(&self, svc: &Services, code: &str) -> String {
        let origin = svc.config.share_origin.as_deref().unwrap_or(&self.origin);
        format!("{}/i/{code}", origin.trim_end_matches('/'))
    }

    pub(super) async fn person(&self, id: &str) -> Result<Option<Person>, ApiErr> {
        let Some(u) = self.store.user(id).await.map_err(store_err)? else { return Ok(None) };
        let avatar = self.store.profile(id).await.map_err(store_err)?.and_then(|p| p.avatar);
        Ok(Some(Person { id: u.id, handle: u.handle, avatar }))
    }

    async fn lookup(&self, owner_id: &str, pid: &str) -> Result<Lookup, ApiErr> {
        let items = self.store.items(owner_id, &[(sync_kind::PLAYLIST.to_string(), pid.to_string())]).await.map_err(store_err)?;
        let Some(item) = items.into_iter().next() else { return Ok(Lookup::Pending) };
        if item.deleted {
            return Ok(Lookup::Gone);
        }
        let value = item.value.as_deref().and_then(|v| serde_json::from_str::<Value>(v).ok()).filter(Value::is_object);
        Ok(match value {
            Some(value) => Lookup::Ready { item, value },
            None => Lookup::Pending,
        })
    }

    /// The owner of `handle`'s playlist `id` and whether `me` is that owner.
    /// 404 when `me` is neither the owner nor a member.
    async fn collab_access(&self, me: &User, handle: &str, id: &str) -> Result<(User, bool), ApiErr> {
        let gone = || ApiErr::not_found("no such playlist");
        if !valid_playlist_id(id) {
            return Err(gone());
        }
        let handle = normalize_handle(handle).map_err(|_| gone())?;
        let owner = self.store.user_by_handle(&handle).await.map_err(store_err)?.ok_or_else(gone)?;
        if owner.id == me.id {
            return Ok((owner, true));
        }
        if self.store.blocked_pair(&me.id, &owner.id).await.map_err(store_err)? {
            return Err(gone());
        }
        let members = self.store.collab_members(&owner.id, id).await.map_err(store_err)?;
        if members.iter().any(|(m, _)| m == &me.id) {
            Ok((owner, false))
        } else {
            Err(gone())
        }
    }

    /// Ids of `user_id`'s playlists with members or an open invite link.
    pub(super) async fn collab_owned(&self, user_id: &str) -> Result<Vec<String>, ApiErr> {
        let mut ids = self.store.collab_member_playlists(user_id).await.map_err(store_err)?;
        for i in self.store.invites_of_owner(user_id).await.map_err(store_err)? {
            if !ids.contains(&i.playlist_id) {
                ids.push(i.playlist_id);
            }
        }
        ids.sort();
        Ok(ids)
    }

    async fn collab_playlist(&self, svc: &Services, owner: &User, pid: &str, is_owner: bool) -> Result<CollabPlaylist, ApiErr> {
        let (value, ready) = match self.lookup(&owner.id, pid).await? {
            Lookup::Gone => return Err(ApiErr::not_found("no such playlist")),
            Lookup::Ready { value, .. } => (value, true),
            Lookup::Pending => (Value::Null, false),
        };
        let invites = if is_owner || !ready { self.store.invites_of_owner(&owner.id).await.map_err(store_err)? } else { Vec::new() };
        let mine = || invites.iter().filter(|i| i.playlist_id == pid);
        let link = if is_owner { mine().find(|i| i.invitee_id.is_none()).map(|i| self.invite_link(svc, &i.code)) } else { None };
        let name = match value["name"].as_str() {
            Some(n) => n.to_string(),
            None => mine().last().map(|i| i.name.clone()).unwrap_or_default(),
        };
        let tracks: Vec<Value> = value["tracks"].as_array().cloned().unwrap_or_default();
        let present: std::collections::HashSet<String> = tracks.iter().filter_map(track_id_of).collect();
        let added_by: BTreeMap<String, String> = value["track_added_by"]
            .as_object()
            .map(|m| m.iter().filter(|(k, _)| present.contains(*k)).filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string()))).collect())
            .unwrap_or_default();
        let added_at: BTreeMap<String, u64> = value["track_added_at"]
            .as_object()
            .map(|m| m.iter().filter(|(k, _)| present.contains(*k)).filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n))).collect())
            .unwrap_or_default();

        let owner_person = self.person(&owner.id).await?.ok_or_else(|| ApiErr::not_found("no such playlist"))?;
        let mut members = Vec::new();
        for (id, _) in self.store.collab_members(&owner.id, pid).await.map_err(store_err)? {
            if let Some(p) = self.person(&id).await? {
                members.push(p);
            }
        }
        let mut people = vec![owner_person.clone()];
        people.extend(members.iter().cloned());
        let mut extra = 0;
        for id in added_by.values() {
            if extra >= MAX_EXTRA_PEOPLE {
                break;
            }
            if people.iter().any(|p| &p.id == id) {
                continue;
            }
            extra += 1;
            if let Some(p) = self.person(id).await? {
                people.push(p);
            }
        }
        let mut pending = Vec::new();
        if is_owner {
            for inv in mine() {
                if let Some(uid) = inv.invitee_id.as_deref() {
                    if let Some(person) = self.person(uid).await? {
                        pending.push(PendingInvite { code: inv.code.clone(), person });
                    }
                }
            }
        }
        Ok(CollabPlaylist {
            created_at: value["created_at"].as_u64().filter(|at| *at > 0),
            owner: owner_person,
            id: pid.to_string(),
            name,
            description: value["description"].as_str().unwrap_or_default().to_string(),
            cover: cover_of(&value),
            tracks,
            added_by,
            added_at,
            members,
            people,
            role: if is_owner { "owner" } else { "member" },
            link,
            pending,
            ready,
        })
    }

    async fn collab_summary(&self, owner: &User, pid: &str, role: &'static str) -> Result<Option<CollabSummary>, ApiErr> {
        let Some(owner_person) = self.person(&owner.id).await? else { return Ok(None) };
        let (name, cover, songs) = match self.lookup(&owner.id, pid).await? {
            Lookup::Gone => return Ok(None),
            Lookup::Ready { value, .. } => (value["name"].as_str().unwrap_or_default().to_string(), cover_of(&value), songs_of(&value)),
            Lookup::Pending => {
                let name = self.store.invites_of_owner(&owner.id).await.map_err(store_err)?.into_iter().filter(|i| i.playlist_id == pid).last().map(|i| i.name).unwrap_or_default();
                (name, None, 0)
            }
        };
        let members = self.store.collab_members(&owner.id, pid).await.map_err(store_err)?.len() as u32;
        Ok(Some(CollabSummary { owner: owner_person, id: pid.to_string(), name, cover, songs, members, role }))
    }

    async fn invite_info(&self, inv: &Invite, full: bool) -> Result<Option<InviteInfo>, ApiErr> {
        let Some(owner) = self.person(&inv.owner_id).await? else { return Ok(None) };
        let (name, cover, songs, value) = match self.lookup(&inv.owner_id, &inv.playlist_id).await? {
            Lookup::Gone => return Ok(None),
            Lookup::Ready { value, .. } => {
                let name = value["name"].as_str().map(String::from).unwrap_or_else(|| inv.name.clone());
                let cover = cover_of(&value);
                let songs = songs_of(&value);
                (name, cover, songs, if full { Some(value) } else { None })
            }
            Lookup::Pending => (inv.name.clone(), None, 0, None),
        };
        let mut tracks = Vec::new();
        let mut members = Vec::new();
        let mut added_by = BTreeMap::new();
        if let Some(value) = value {
            tracks = value["tracks"].as_array().cloned().unwrap_or_default();
            for (id, _) in self.store.collab_members(&inv.owner_id, &inv.playlist_id).await.map_err(store_err)? {
                if let Some(p) = self.person(&id).await? {
                    members.push(p);
                }
            }
            let present: std::collections::HashSet<String> = tracks.iter().filter_map(track_id_of).collect();
            let mut handles: BTreeMap<String, String> = BTreeMap::new();
            handles.insert(owner.id.clone(), owner.handle.clone());
            for m in &members {
                handles.insert(m.id.clone(), m.handle.clone());
            }
            if let Some(map) = value["track_added_by"].as_object() {
                let mut extra = 0;
                for (k, v) in map {
                    if !present.contains(k) {
                        continue;
                    }
                    let Some(uid) = v.as_str() else { continue };
                    let handle = if let Some(h) = handles.get(uid) {
                        h.clone()
                    } else if extra < MAX_EXTRA_PEOPLE {
                        extra += 1;
                        if let Some(p) = self.person(uid).await? {
                            handles.insert(uid.to_string(), p.handle.clone());
                            p.handle
                        } else {
                            continue;
                        }
                    } else {
                        continue;
                    };
                    added_by.insert(k.clone(), handle);
                }
            }
        }
        Ok(Some(InviteInfo {
            code: inv.code.clone(),
            owner,
            playlist_id: inv.playlist_id.clone(),
            name,
            cover,
            songs,
            direct: inv.invitee_id.is_some(),
            tracks,
            members,
            added_by,
        }))
    }

    /// The invite behind `code` as `me` may see it: direct invites only for
    /// the invitee, open links for everyone signed in.
    async fn invite_for(&self, me: &User, code: &str) -> Result<Invite, ApiErr> {
        let gone = || ApiErr::not_found("no such invite");
        if !valid_code(code) {
            return Err(gone());
        }
        let inv = self.store.invite(code).await.map_err(store_err)?.ok_or_else(gone)?;
        if inv.invitee_id.as_deref().is_some_and(|to| to != me.id) || self.store.blocked_pair(&me.id, &inv.owner_id).await.map_err(store_err)? {
            return Err(gone());
        }
        Ok(inv)
    }

    pub(super) async fn collab_route(&self, svc: &Arc<Services>, req: &Request, path: &str) -> Result<Response, ApiErr> {
        let m = req.method;
        if m == Method::Options {
            return Ok(Response { status: 204, headers: vec![("allow".into(), "GET, POST, DELETE, OPTIONS".into())], body: Body::Bytes(vec![]) });
        }
        if let Some(code) = path.strip_prefix("/i/") {
            if m != Method::Get {
                return Err(method());
            }
            return self.invite_page(svc, req, code).await;
        }
        if path == "/v1/playlists/saves" {
            if m != Method::Post {
                return Err(method());
            }
            return self.playlist_saves(svc, req).await;
        }
        if path == "/v1/playlists/search" {
            if m != Method::Get {
                return Err(method());
            }
            return self.playlist_search(svc, req).await;
        }
        let a = self.auth(svc, req).await?;
        let now = svc.rt.now_ms();
        let rest = path.strip_prefix("/v1/collab").unwrap_or_default().trim_start_matches('/');
        if rest.is_empty() {
            if m != Method::Get {
                return Err(method());
            }
            return self.collab_list(&a.user).await;
        }
        let parts: Vec<&str> = rest.split('/').collect();
        match parts.as_slice() {
            ["invites", code] => self.invite_route(svc, &a.user, code, m, now).await,
            [handle, id] => {
                if m != Method::Get {
                    return Err(method());
                }
                let (owner, is_owner) = self.collab_access(&a.user, handle, id).await?;
                Ok(Response::json(200, &self.collab_playlist(svc, &owner, id, is_owner).await?))
            }
            [handle, id, "edit"] => {
                if m != Method::Post {
                    return Err(method());
                }
                self.limit(svc, &format!("collab-edit:{}", a.user.id), 600, 3600).await?;
                let (owner, is_owner) = self.collab_access(&a.user, handle, id).await?;
                let r: EditReq = json_body(req, MAX_EDIT_BYTES)?;
                self.collab_edit(svc, &a.user, &owner, id, is_owner, r).await
            }
            [handle, id, "invite"] => {
                if !matches!(m, Method::Post | Method::Delete) {
                    return Err(method());
                }
                let (owner, is_owner) = self.collab_access(&a.user, handle, id).await?;
                if !is_owner {
                    return Err(forbidden());
                }
                if m == Method::Delete {
                    for i in self.store.invites_of_owner(&owner.id).await.map_err(store_err)? {
                        if i.playlist_id == *id && i.invitee_id.is_none() {
                            self.store.delete_invite(&i.code).await.map_err(store_err)?;
                        }
                    }
                    return Ok(Response::json(200, &serde_json::json!({})));
                }
                self.limit(svc, &format!("collab-invite:{}", a.user.id), 60, 3600).await?;
                let r: InviteReq = if req.body.is_empty() { InviteReq::default() } else { json_body(req, 4096)? };
                self.collab_invite(svc, &owner, id, r, now).await
            }
            [handle, id, "members", member] => {
                if m != Method::Delete {
                    return Err(method());
                }
                let (owner, is_owner) = self.collab_access(&a.user, handle, id).await?;
                let gone = || ApiErr::not_found("no such member");
                let target = normalize_handle(member).map_err(|_| gone())?;
                let target = self.store.user_by_handle(&target).await.map_err(store_err)?.ok_or_else(gone)?;
                if !is_owner && target.id != a.user.id {
                    return Err(forbidden());
                }
                if !self.store.collab_remove_member(&owner.id, id, &target.id).await.map_err(store_err)? {
                    return Err(gone());
                }
                Ok(Response::json(200, &serde_json::json!({})))
            }
            _ => Err(ApiErr::not_found("unknown endpoint")),
        }
    }

    async fn collab_list(&self, me: &User) -> Result<Response, ApiErr> {
        let mut playlists = Vec::new();
        for (owner_id, pid) in self.store.collab_memberships(&me.id).await.map_err(store_err)? {
            let Some(owner) = self.store.user(&owner_id).await.map_err(store_err)? else { continue };
            if let Some(s) = self.collab_summary(&owner, &pid, "member").await? {
                playlists.push(s);
            }
        }
        let mut invites = Vec::new();
        for inv in self.store.invites_for_invitee(&me.id).await.map_err(store_err)? {
            if let Some(i) = self.invite_info(&inv, false).await? {
                invites.push(i);
            }
        }
        let owned = self.collab_owned(&me.id).await?;
        Ok(Response::json(200, &CollabList { playlists, invites, owned }))
    }

    async fn collab_invite(&self, svc: &Services, owner: &User, pid: &str, r: InviteReq, now: u64) -> Result<Response, ApiErr> {
        let members = self.store.collab_members(&owner.id, pid).await.map_err(store_err)?;
        if members.len() >= MAX_MEMBERS {
            return Err(ApiErr::new(409, "collab_full", "this playlist has the most members it can have"));
        }
        let mine = self.store.invites_of_owner(&owner.id).await.map_err(store_err)?;
        let name = match self.lookup(&owner.id, pid).await? {
            Lookup::Gone => return Err(ApiErr::not_found("no such playlist")),
            Lookup::Ready { value, .. } => value["name"].as_str().unwrap_or_default().to_string(),
            Lookup::Pending => r.name.as_deref().map(|n| n.trim().chars().filter(|c| !c.is_control()).take(120).collect()).unwrap_or_default(),
        };
        if let Some(h) = r.handle.as_deref().filter(|h| !h.trim().is_empty()) {
            let gone = || ApiErr::not_found("no such user");
            let h = normalize_handle(h).map_err(|_| gone())?;
            let target = self.store.user_by_handle(&h).await.map_err(store_err)?.ok_or_else(gone)?;
            if self.store.blocked_pair(&owner.id, &target.id).await.map_err(store_err)? {
                return Err(gone());
            }
            if target.id == owner.id {
                return Err(ApiErr::bad_request("you cannot invite yourself"));
            }
            if members.iter().any(|(id, _)| id == &target.id) {
                return Err(ApiErr::new(400, "already_member", "this person is already a member"));
            }
            if mine.iter().any(|i| i.playlist_id == pid && i.invitee_id.as_deref() == Some(target.id.as_str())) {
                return Ok(Response::json(200, &serde_json::json!({})));
            }
            if mine.iter().filter(|i| i.invitee_id.is_some()).count() >= MAX_PENDING {
                return Err(ApiErr::new(400, "too_many_invites", "too many invites are waiting"));
            }
            let invite = Invite { code: b64(&self.random(12)), owner_id: owner.id.clone(), playlist_id: pid.to_string(), invitee_id: Some(target.id), name, created_at: now };
            self.store.put_invite(&invite).await.map_err(store_err)?;
            return Ok(Response::json(200, &serde_json::json!({})));
        }
        let code = match mine.iter().find(|i| i.playlist_id == pid && i.invitee_id.is_none()) {
            Some(i) => i.code.clone(),
            None => {
                let invite = Invite { code: b64(&self.random(12)), owner_id: owner.id.clone(), playlist_id: pid.to_string(), invitee_id: None, name, created_at: now };
                self.store.put_invite(&invite).await.map_err(store_err)?;
                invite.code
            }
        };
        Ok(Response::json(200, &serde_json::json!({ "url": self.invite_link(svc, &code), "code": code })))
    }

    async fn invite_route(&self, svc: &Services, me: &User, code: &str, m: Method, now: u64) -> Result<Response, ApiErr> {
        match m {
            Method::Get => {
                let inv = self.invite_for(me, code).await?;
                let info = self.invite_info(&inv, true).await?.ok_or_else(|| ApiErr::not_found("no such invite"))?;
                Ok(Response::json(200, &info))
            }
            Method::Post => {
                self.limit(svc, &format!("collab-join:{}", me.id), 60, 3600).await?;
                let inv = self.invite_for(me, code).await?;
                if inv.owner_id == me.id {
                    return Err(ApiErr::bad_request("this is your own playlist"));
                }
                let owner = self.store.user(&inv.owner_id).await.map_err(store_err)?.ok_or_else(|| ApiErr::not_found("no such invite"))?;
                if matches!(self.lookup(&owner.id, &inv.playlist_id).await?, Lookup::Gone) {
                    return Err(ApiErr::not_found("no such invite"));
                }
                let members = self.store.collab_members(&owner.id, &inv.playlist_id).await.map_err(store_err)?;
                if !members.iter().any(|(id, _)| id == &me.id) {
                    if members.len() >= MAX_MEMBERS {
                        return Err(ApiErr::new(409, "collab_full", "this playlist has the most members it can have"));
                    }
                    self.store.collab_add_member(&owner.id, &inv.playlist_id, &me.id, now).await.map_err(store_err)?;
                }
                // Before the invite goes: it may hold the name of a playlist that is not readable yet.
                let summary = self.collab_summary(&owner, &inv.playlist_id, "member").await?.ok_or_else(|| ApiErr::not_found("no such invite"))?;
                if inv.invitee_id.is_some() {
                    self.store.delete_invite(&inv.code).await.map_err(store_err)?;
                }
                Ok(Response::json(200, &summary))
            }
            Method::Delete => {
                if !valid_code(code) {
                    return Err(ApiErr::not_found("no such invite"));
                }
                let inv = self.store.invite(code).await.map_err(store_err)?.ok_or_else(|| ApiErr::not_found("no such invite"))?;
                // The invitee declines; the owner revokes.
                let allowed = inv.owner_id == me.id || inv.invitee_id.as_deref() == Some(me.id.as_str());
                if !allowed {
                    return Err(ApiErr::not_found("no such invite"));
                }
                self.store.delete_invite(code).await.map_err(store_err)?;
                Ok(Response::json(200, &serde_json::json!({})))
            }
            _ => Err(method()),
        }
    }

    async fn collab_edit(&self, svc: &Services, me: &User, owner: &User, pid: &str, is_owner: bool, r: EditReq) -> Result<Response, ApiErr> {
        if r.add.len() > MAX_EDIT_TRACKS || r.remove.len() > MAX_EDIT_TRACKS || r.order.as_ref().is_some_and(|o| o.len() > svc.config.playlist_max_tracks) {
            return Err(ApiErr::bad_request(format!("at most {MAX_EDIT_TRACKS} songs per change")));
        }
        let mut add: Vec<(String, Value)> = Vec::new();
        for t in r.add {
            if serde_json::from_value::<glyph_protocol::Track>(t.clone()).is_err() {
                return Err(ApiErr::bad_request("add must be a list of songs"));
            }
            let tid = track_id_of(&t).ok_or_else(|| ApiErr::bad_request("add must be a list of songs"))?;
            add.push((tid, t));
        }
        let now = svc.rt.now_ms();
        let device = format!("u:{}", me.id);
        for _ in 0..3 {
            let (item, mut value) = match self.lookup(&owner.id, pid).await? {
                Lookup::Ready { item, value } => (item, value),
                Lookup::Pending => return Err(ApiErr::new(409, "not_ready", "the owner's device has not shared this playlist yet")),
                Lookup::Gone => return Err(ApiErr::not_found("no such playlist")),
            };
            let obj = value.as_object_mut().expect("lookup gives an object");
            let mut tracks: Vec<Value> = obj.get("tracks").and_then(Value::as_array).cloned().unwrap_or_default();
            let before: Vec<String> = tracks.iter().filter_map(track_id_of).collect();
            let mut changed = false;

            let mut removed: Vec<&String> = Vec::new();
            for tid in &r.remove {
                if before.contains(tid) && !removed.contains(&tid) {
                    removed.push(tid);
                }
            }
            if !removed.is_empty() {
                tracks.retain(|t| track_id_of(t).is_none_or(|id| !removed.contains(&&id)));
                changed = true;
                for tid in &removed {
                    map_mut(obj, "membership").insert((*tid).clone(), serde_json::json!({ "at": now, "device": device, "present": false }));
                    map_mut(obj, "track_added_at").remove(*tid);
                    map_mut(obj, "track_added_by").remove(*tid);
                }
            }
            for (tid, t) in &add {
                if tracks.iter().any(|x| track_id_of(x).as_deref() == Some(tid.as_str())) {
                    continue;
                }
                if tracks.len() >= svc.config.playlist_max_tracks {
                    return Err(ApiErr::new(400, "playlist_full", format!("playlists may contain at most {} songs", svc.config.playlist_max_tracks)));
                }
                tracks.push(t.clone());
                changed = true;
                map_mut(obj, "membership").insert(tid.clone(), serde_json::json!({ "at": now, "device": device, "present": true }));
                map_mut(obj, "track_added_at").insert(tid.clone(), Value::from(now));
                map_mut(obj, "track_added_by").insert(tid.clone(), Value::from(me.id.clone()));
            }
            if let Some(order) = &r.order {
                let mut now_ids: Vec<String> = tracks.iter().filter_map(track_id_of).collect();
                let mut want = order.clone();
                now_ids.sort();
                want.sort();
                want.dedup();
                if now_ids == want && want.len() == tracks.len() {
                    let cur: Vec<String> = tracks.iter().filter_map(track_id_of).collect();
                    if &cur != order {
                        let mut by_id: std::collections::HashMap<String, Value> =
                            tracks.drain(..).filter_map(|t| track_id_of(&t).map(|id| (id, t))).collect();
                        tracks = order.iter().filter_map(|id| by_id.remove(id)).collect();
                        changed = true;
                    }
                }
            }
            if let Some(name) = r.name.as_deref().and_then(clean_name) {
                if obj.get("name").and_then(Value::as_str) != Some(name.as_str()) {
                    obj.insert("name".into(), Value::from(name));
                    changed = true;
                }
            }
            if !changed {
                return Ok(Response::json(200, &self.collab_playlist(svc, owner, pid, is_owner).await?));
            }
            obj.insert("tracks".into(), Value::Array(tracks));
            obj.insert("base".into(), Value::from(before));
            let text = value.to_string();
            if text.len() > MAX_ITEM_BYTES {
                return Err(ApiErr::new(413, "payload_too_large", "sync item too large"));
            }
            let old_len = item.value.as_ref().map_or(0, |v| v.len() as u64);
            let new_len = text.len() as u64;
            if new_len > old_len {
                let used = self.used_bytes(&owner.id).await?;
                if used.saturating_sub(old_len) + new_len > super::routes::account_limit(svc) {
                    return Err(account_full());
                }
            }
            let next = Item {
                kind: sync_kind::PLAYLIST.to_string(),
                key: pid.to_string(),
                value: Some(text),
                updated_at: now.max(item.updated_at + 1),
                device_id: COLLAB_DEVICE.to_string(),
                deleted: false,
                rev: item.rev,
            };
            let (accepted, _) = self.store.push_items(&owner.id, std::slice::from_ref(&next)).await.map_err(store_err)?;
            if accepted.first().copied().unwrap_or(false) {
                let _ = self.public_after_push(&owner.id, std::slice::from_ref(&next), &[true]).await;
                return Ok(Response::json(200, &self.collab_playlist(svc, owner, pid, is_owner).await?));
            }
        }
        Err(ApiErr::new(409, "conflict", "the playlist changed at the same time; try again"))
    }

    async fn invite_page(&self, svc: &Arc<Services>, req: &Request, code: &str) -> Result<Response, ApiErr> {
        let lang = crate::share::lang(req.header("accept-language"));
        let ip = req.limit_ip().unwrap_or_else(|| "unknown".into());
        self.limit(svc, &format!("invite-page:{ip}"), 300, 3600).await?;
        let found = async {
            if !valid_code(code) {
                return Ok::<_, ApiErr>(None);
            }
            let Some(inv) = self.store.invite(code).await.map_err(store_err)? else { return Ok(None) };
            let Some(owner) = self.store.user(&inv.owner_id).await.map_err(store_err)? else { return Ok(None) };
            let name = match self.lookup(&owner.id, &inv.playlist_id).await? {
                Lookup::Gone => return Ok(None),
                Lookup::Ready { value, .. } => value["name"].as_str().map(String::from).unwrap_or(inv.name),
                Lookup::Pending => inv.name,
            };
            Ok(Some((name, owner.handle)))
        }
        .await?;
        Ok(crate::share::invite_page(code, found.as_ref().map(|(n, h)| (n.as_str(), h.as_str())), lang))
    }

    async fn playlist_saves(&self, svc: &Services, req: &Request) -> Result<Response, ApiErr> {
        #[derive(Deserialize)]
        struct Saves { keys: Vec<String>, on: Option<bool> }
        let Saves { keys, on } = json_body(req, 8192)?;
        let valid = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        if keys.is_empty() || keys.len() > 50 || (on.is_some() && keys.len() != 1) || keys.iter().any(|k| {
            k.len() > 160 || !match k.split_once(':') {
                Some(("deezer", id)) => id.parse::<u64>().is_ok_and(|n| n > 0 && n.to_string() == id),
                Some(("share", id)) => crate::share::valid_id(id),
                Some(("spotify", id)) => id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric()) && !id.starts_with("37i9dQZF1E"),
                Some(("youtube", id)) => id.starts_with("PL") && valid(id),
                Some(("apple", id)) => id.strip_prefix("pl.").is_some_and(valid),
                Some(("soundcloud", id)) => id.split_once('/').is_some_and(|(owner, slug)| valid(owner) && valid(slug)),
                Some(("glyph", tail)) => tail.split_once(':').is_some_and(|(owner, id)| valid(owner) && valid(id)),
                _ => false,
            }
        }) {
            return Err(ApiErr::bad_request("invalid playlist keys"));
        }
        let user = if on.is_some() || keys.iter().any(|k| !k.starts_with("deezer:")) {
            self.auth(svc, req).await?.user.id
        } else {
            req.client_ip.clone().unwrap_or_default()
        };
        self.limit(svc, &format!("playlist-saves:{}:{user}", on.is_some()), 120, 60).await?;
        let resolved: Vec<_> = keys.iter().map(|k| match k.strip_prefix("glyph:me:") {
            Some(id) => format!("glyph:{user}:{id}"),
            None => k.clone(),
        }).collect();
        let counts = self.store.playlist_saves(&resolved, on.map(|on| (user.as_str(), on))).await.map_err(store_err)?;
        let result: BTreeMap<_, _> = keys.iter().zip(&resolved).map(|(k, source)| (k, counts.get(source).copied().unwrap_or(0))).collect();
        Ok(Response::json(200, &result))
    }

    async fn playlist_search(&self, svc: &Arc<Services>, req: &Request) -> Result<Response, ApiErr> {
        let viewer = self.profile_viewer(svc, req).await?;
        let limit_key = match &viewer {
            Some(u) => format!("pl-search:{}", u.id),
            None => format!("pl-search-guest:{}", req.limit_ip().unwrap_or_else(|| "unknown".into())),
        };
        self.limit(svc, &limit_key, 60, 60).await?;
        let q = req.query.get("q").unwrap_or_default();
        if q.is_empty() || q.chars().count() > 100 {
            return Err(ApiErr::bad_request("q must be 1 to 100 characters"));
        }
        let query = q.trim().to_lowercase();
        if query.is_empty() {
            return Err(ApiErr::bad_request("empty query"));
        }
        let handle = query.strip_prefix('@').unwrap_or(&query);
        let profiles = if (3..=22).contains(&handle.len()) && handle.bytes().any(|b| b.is_ascii_alphanumeric())
            && handle.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            self.store.search_public_profiles(viewer.as_ref().map(|u| u.id.as_str()), handle, 10).await.map_err(store_err)?
        } else {
            Vec::new()
        };
        let rows = match viewer {
            Some(u) => self.store.search_public_playlists(&u.id, &query, SEARCH_MAX).await.map_err(store_err)?,
            None => Vec::new(),
        };
        let mut owners: BTreeMap<String, Option<Person>> = BTreeMap::new();
        let mut playlists = Vec::new();
        for r in rows {
            if !owners.contains_key(&r.owner_id) {
                let p = self.person(&r.owner_id).await?;
                owners.insert(r.owner_id.clone(), p);
            }
            let Some(Some(owner)) = owners.get(&r.owner_id) else { continue };
            playlists.push(PlaylistHit { saves: r.saves, created_at: r.created_at, owner: owner.clone(), id: r.playlist_id, name: r.name, cover: r.cover, songs: r.songs });
        }
        Ok(Response::json(200, &serde_json::json!({ "playlists": playlists, "profiles": profiles })))
    }

    /// Search rows after a push: readable shown playlists of a public profile
    /// are added or updated, others of the shown ones are dropped.
    pub(super) async fn public_after_push(&self, user_id: &str, items: &[Item], accepted: &[bool]) -> Result<(), ApiErr> {
        let changed: Vec<&Item> = items.iter().zip(accepted).filter(|(i, ok)| **ok && i.kind == sync_kind::PLAYLIST).map(|(i, _)| i).collect();
        if changed.is_empty() {
            return Ok(());
        }
        let Some(p) = self.store.profile(user_id).await.map_err(store_err)? else { return Ok(()) };
        if !p.public {
            return Ok(());
        }
        for i in changed.into_iter().filter(|i| p.playlists.contains(&i.key)) {
            match public_row(user_id, &i.key, i) {
                Some(row) => self.store.put_public_playlist(&row).await.map_err(store_err)?,
                None => self.store.delete_public_playlist(user_id, &i.key).await.map_err(store_err)?,
            }
        }
        Ok(())
    }

    /// Search rows of `user_id` made again from the shown playlists (after
    /// `PATCH /v1/profile`); none while the profile is private.
    pub(super) async fn public_rebuild(&self, user_id: &str, p: &Profile) -> Result<(), ApiErr> {
        let mut rows = Vec::new();
        if p.public {
            let keys: Vec<(String, String)> = p.playlists.iter().take(MAX_SHOWN).map(|id| (sync_kind::PLAYLIST.to_string(), id.clone())).collect();
            for it in self.store.items(user_id, &keys).await.map_err(store_err)? {
                if let Some(row) = public_row(user_id, &it.key, &it) {
                    rows.push(row);
                }
            }
        }
        self.store.replace_public_playlists(user_id, &rows).await.map_err(store_err)
    }

    /// `sha` is the cover of a playlist `viewer` shares with `owner` (member,
    /// direct invite) or that has an open invite link: its picture may be
    /// served although the playlist is not shown on a profile.
    pub(super) async fn collab_cover_access(&self, owner: &User, viewer: Option<&User>, sha: &str) -> Result<bool, ApiErr> {
        let mut ids: Vec<String> = Vec::new();
        if let Some(v) = viewer {
            for (o, p) in self.store.collab_memberships(&v.id).await.map_err(store_err)? {
                if o == owner.id {
                    ids.push(p);
                }
            }
        }
        for i in self.store.invites_of_owner(&owner.id).await.map_err(store_err)? {
            if i.invitee_id.is_none() || viewer.is_some_and(|v| i.invitee_id.as_deref() == Some(v.id.as_str())) {
                ids.push(i.playlist_id);
            }
        }
        ids.sort();
        ids.dedup();
        ids.truncate(50);
        if ids.is_empty() {
            return Ok(false);
        }
        let keys: Vec<(String, String)> = ids.into_iter().map(|id| (sync_kind::PLAYLIST.to_string(), id)).collect();
        let items = self.store.items(&owner.id, &keys).await.map_err(store_err)?;
        Ok(items
            .iter()
            .filter(|i| !i.deleted)
            .filter_map(|i| i.value.as_deref())
            .any(|v| serde_json::from_str::<Value>(v).ok().is_some_and(|v| v["cover"].as_str() == Some(sha))))
    }
}
