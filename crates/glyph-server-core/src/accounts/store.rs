//! Storage seam for accounts. The Worker implements it with D1 (and R2 for
//! blobs); tests use [`MemStore`]. Rules that must hold atomically (handle
//! uniqueness, last-writer-wins, revision order) are part of the contract, so
//! every implementation enforces them itself.

use super::STORAGE_LEASE_MS;
use crate::traits::MaybeSendSync;
use std::collections::BTreeMap;
use std::sync::Mutex;

#[derive(Debug, Clone)]
pub struct StoreError(pub String);

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProfileHit {
    pub handle: String,
    pub avatar: Option<String>,
}

/// Incoming follow and the time both people first followed each other.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct FollowActivity {
    pub id: String,
    pub handle: String,
    pub avatar: Option<String>,
    pub at: u64,
    pub mutual_at: Option<u64>,
}

/// A follow request: who asked (incoming) or whom the user asked (sent).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FollowRequest {
    pub handle: String,
    pub avatar: Option<String>,
    pub at: u64,
}

/// Internal projection only. Never serialize top snapshots or match summaries to clients.
#[derive(serde::Deserialize)]
pub struct DiscoveryCandidate {
    pub handle: String,
    pub avatar: Option<String>,
    pub show_top: u8,
    pub top: Option<String>,
    pub artists: Option<String>,
    pub taste_match: TasteMatch,
    pub follows: u8,
    pub follows_back: u8,
}

/// Preserve recency within each tier and limit only after matching.
pub fn rank_public<T>(rows: Vec<T>, query: &str, limit: u32, name: impl Fn(&T) -> &str) -> Vec<T> {
    rank_matches(rows, query, limit, name, |_| false)
}

pub fn rank_profiles(rows: Vec<ProfileHit>, query: &str, limit: u32) -> Vec<ProfileHit> {
    let needle = query.replace('_', "");
    rank_matches(rows, query, limit, |p| &p.handle, |handle| {
        if needle.len() < 3 { return false; }
        let compact = handle.replace('_', "");
        if compact.contains(&needle) { return true; }
        // Check nearby prefix lengths so typing can continue after a missing or extra letter.
        let edits = if needle.len() >= 7 { 2 } else { 1 };
        (needle.len() - edits..=compact.len().min(needle.len() + edits)).any(|end| {
            compact.get(..end).is_some_and(|prefix| glyph_protocol::taste::fuzzy_word_eq(&needle, prefix, false))
        })
    })
}

fn rank_matches<T>(
    rows: Vec<T>, query: &str, limit: u32, name: impl Fn(&T) -> &str, fallback: impl Fn(&str) -> bool,
) -> Vec<T> {
    let separator = |c: char| !c.is_alphanumeric();
    let terms: Vec<_> = query.split(separator).filter(|w| !w.is_empty()).collect();
    let mut ranked = Vec::new();
    for row in rows {
        let text = name(&row).to_lowercase();
        let rank = if text == query {
            0
        } else if text.starts_with(query) {
            1
        } else if text.contains(query) {
            2
        } else if !terms.is_empty() && terms.iter().all(|term| {
            text.contains(term) || text.split(separator).any(|word| glyph_protocol::taste::fuzzy_word_eq(term, word, false))
        }) {
            3
        } else if fallback(&text) {
            4
        } else {
            continue;
        };
        ranked.push((rank, row));
    }
    ranked.sort_by_key(|r| r.0);
    ranked.into_iter().take(limit as usize).map(|(_, row)| row).collect()
}

pub type StoreResult<T> = Result<T, StoreError>;

/// Persist only the hash. Check the account in the same statement as a
/// follow, like or play so a delayed request cannot undo account deletion.
pub struct Voter {
    pub hash: String,
    pub account_id: Option<String>,
}

impl Voter {
    pub fn new(identity: &str) -> Self {
        Self {
            hash: crate::artist::follow_voter_hash(identity),
            account_id: identity.strip_prefix("acc:").map(str::to_owned),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct User {
    pub id: String,
    pub handle: String,
    pub created_at: u64,
    /// Effective limit: `device_limit_set`, or the server default when that is 0.
    /// Stores fill it on read; writes ignore it.
    pub device_limit: u8,
    /// Limit an admin set for this account; 0 = server default.
    pub device_limit_set: u8,
    /// Newest item revision.
    pub rev: u64,
    /// Tombstones up to this revision were purged.
    pub purged_rev: u64,
    pub recovery_hash: String,
    pub handle_changed_at: u64,
    /// base64url salt the client uses for its Argon2id password key.
    pub pw_salt: Option<String>,
    /// SHA-256 (hex) of that key.
    pub pw_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Passkey {
    /// base64url credential id.
    pub cred_id: String,
    pub user_id: String,
    /// COSE algorithm (-7 ES256, -257 RS256).
    pub alg: i64,
    /// base64url COSE key as sent by the authenticator.
    pub public_key: String,
    pub sign_count: u32,
    pub created_at: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    pub approximate_location: Option<String>,
    pub id: String,
    pub user_id: String,
    pub name: String,
    pub platform: String,
    pub created_at: u64,
    pub last_seen: u64,
    pub access_hash: String,
    pub access_exp: u64,
    pub refresh_hash: String,
    pub refresh_exp: u64,
    /// [`crate::bans::ip_hash`] of the address last used, so banning the
    /// account can ban it too. Never the address itself.
    pub ip_hash: Option<String>,
    /// [`crate::bans::hardware_hash`] of the app's hardware id.
    pub hw_hash: Option<String>,
    /// Last reported app version (e.g. `0.12.13`).
    pub app_version: Option<String>,
    /// Which service signed in: `music`, `browser` or `id` (see
    /// [`super::device_service`]). Set once at sign-in, so a rename keeps it.
    pub service: String,
}

/// Counts for `glyph remote stats`.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AccountStats {
    pub accounts: u64,
    pub devices: u64,
    /// Accounts with a device seen in the last day / 7 / 30 days.
    pub active_1d: u64,
    pub active_7d: u64,
    pub active_30d: u64,
}

/// One row for `GET /admin/v1/accounts` (`glyph remote accounts list`).
#[derive(Debug, Clone, PartialEq)]
pub struct UserSummary {
    pub id: String,
    pub handle: String,
    pub created_at: u64,
    pub device_limit: u8,
    pub device_limit_set: u8,
    pub devices: u64,
    pub last_seen: Option<u64>,
    pub sync_bytes: u64,
    pub avatar: Option<String>,
    pub banner: Option<String>,
}

/// A sign-in in progress (10 minutes).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Login {
    pub id: String,
    pub poll_hash: String,
    pub user_code: String,
    pub device_name: String,
    pub platform: String,
    /// Current WebAuthn challenge (base64url) and what it is for.
    pub challenge: Option<String>,
    /// Handle and user id picked while registering.
    pub pending_handle: Option<String>,
    pub pending_user_id: Option<String>,
    /// Adds a passkey to `pending_user_id` instead of signing in.
    pub link: bool,
    /// Set once a passkey, recovery code or another device approved the login.
    pub user_id: Option<String>,
    /// Lets the login page manage devices after it signed in.
    pub page_hash: Option<String>,
    pub expires: u64,
}

/// A short playlist link (`/p/<id>`), owned by the account that made it and
/// deleted with it.
#[derive(Debug, Clone, PartialEq)]
pub struct Share {
    pub id: String,
    pub owner_id: String,
    /// `glyph:playlist:` code.
    pub code: String,
    pub name: String,
    pub songs: u32,
    /// "playlist", or "album" for an artist's single / album (no author shown).
    pub kind: String,
    pub created_at: u64,
    /// SHA-256 of the playlist's own picture (in the owner's synced covers),
    /// shown on link cards instead of the first song's cover.
    pub cover: Option<String>,
    /// `#rrggbb` accent of the theme the owner uses (card colour).
    pub color: Option<String>,
}

/// An invite to a collaborative playlist. `invitee_id` `None` is the open
/// link (anyone signed in can use it); else it is for that one account.
#[derive(Debug, Clone, PartialEq)]
pub struct Invite {
    pub code: String,
    pub owner_id: String,
    pub playlist_id: String,
    pub invitee_id: Option<String>,
    /// Playlist name when the invite was made (shown while there is no readable copy).
    pub name: String,
    pub created_at: u64,
}

/// A playlist shown on a public profile (what the playlist search reads).
#[derive(Debug, Clone, PartialEq)]
pub struct PublicPlaylist {
    pub saves: u64,
    pub created_at: Option<u64>,
    pub owner_id: String,
    pub playlist_id: String,
    pub name: String,
    pub songs: u32,
    /// sha256 of the cover.
    pub cover: Option<String>,
    pub updated_at: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub kind: String,
    pub key: String,
    /// JSON text; `None` for tombstones.
    pub value: Option<String>,
    pub updated_at: u64,
    pub device_id: String,
    pub deleted: bool,
    pub rev: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TasteMatch {
    Everyone,
    #[default]
    Mutual,
    Nobody,
}

/// Profile settings of an account (see `accounts::profile`). Absent = default:
/// private, no songs, nothing shown.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Profile {
    pub display_name: Option<String>,
    pub setup_done: bool,
    pub public: bool,
    pub show_recent: bool,
    /// Ids of the playlists shown, in order.
    pub playlists: Vec<String>,
    /// sha256 of the picture / banner (blob `users/{id}/profile/{sha}`).
    pub avatar: Option<String>,
    pub banner: Option<String>,
    /// JSON array of the songs played last.
    pub recent: Option<String>,
    /// Most played songs are shown.
    pub show_top: bool,
    /// JSON array of the most played songs.
    pub top: Option<String>,
    /// Badges an admin gave this account (`supporter`, `plugin`, `team`).
    pub badges: Vec<String>,
    /// Links to other services, in the owner's order.
    pub links: Vec<ProfileLink>,
    /// Profile colour, `#rrggbb`.
    pub color: Option<String>,
    /// The song playing now is shown.
    pub show_now: bool,
    /// The top artists are shown.
    pub show_artists: bool,
    pub taste_match: TasteMatch,
    /// New followers must ask first and wait until the owner accepts.
    pub follow_requests: bool,
    /// JSON array of the top artist names.
    pub artists: Option<String>,
    /// Section order the owner picked (`now`, `playlists`, `top`, `recent`, `artists`).
    pub sections: Vec<String>,
    pub updated_at: u64,
}

/// A link on a profile: `kind` is `discord`, `website`, `github`, `x` or
/// `instagram`; `value` a username, or a full `https://` address for `website`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProfileLink {
    pub kind: String,
    pub value: String,
    /// The owner wants a light plate behind the site's icon (for dark logos).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plate: bool,
}

/// Kinds whose pushes must name the revision they replace (playlists, plain
/// or end-to-end encrypted), so concurrent edits are merged, not lost.
pub fn checks_rev(kind: &str) -> bool {
    kind == glyph_protocol::sync_kind::PLAYLIST || kind == glyph_protocol::sync_kind::E2E_PLAYLIST
}

/// Last writer wins: newer timestamp, ties broken by the larger device id.
pub fn wins(new: &Item, old: &Item) -> bool {
    (new.updated_at, new.device_id.as_str()) > (old.updated_at, old.device_id.as_str())
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
pub trait AccountStore: MaybeSendSync {
    async fn user(&self, id: &str) -> StoreResult<Option<User>>;
    async fn user_by_handle(&self, handle: &str) -> StoreResult<Option<User>>;
    /// Not used by an account and not held after a rename/deletion.
    async fn handle_free(&self, handle: &str, now: u64) -> StoreResult<bool>;
    /// Insert the user (with its first passkey, if any). `false`: handle taken or held.
    async fn create_user(&self, user: &User, passkey: Option<&Passkey>, now: u64) -> StoreResult<bool>;
    async fn set_password(&self, user_id: &str, salt: &str, hash: &str) -> StoreResult<()>;
    /// Rename; the old handle is held until `hold_until`. `false`: taken or held.
    async fn change_handle(&self, user_id: &str, new: &str, now: u64, hold_until: u64) -> StoreResult<bool>;
    /// Admin only: per-account limit, 0 = server default.
    async fn set_device_limit(&self, user_id: &str, limit: u8) -> StoreResult<()>;
    /// Server-wide default for accounts without their own limit.
    async fn default_device_limit(&self) -> StoreResult<u8>;
    async fn set_default_device_limit(&self, limit: u8) -> StoreResult<()>;
    /// Ids of the accounts that may use the admin dashboard (granted only by
    /// the server owner with the admin password).
    async fn admins(&self) -> StoreResult<Vec<String>> {
        Ok(Vec::new())
    }
    async fn set_admins(&self, _ids: &[String]) -> StoreResult<()> {
        Err(StoreError("admin roles are not supported by this store".into()))
    }
    async fn set_recovery(&self, user_id: &str, hash: &str) -> StoreResult<()>;
    /// Atomically remove the user, relationships, credentials and hashed
    /// artist and community votes. Hold the handle until `hold_until`.
    async fn delete_user(&self, user_id: &str, hold_until: u64) -> StoreResult<()>;

    async fn passkey(&self, cred_id: &str) -> StoreResult<Option<Passkey>>;
    async fn add_passkey(&self, passkey: &Passkey) -> StoreResult<()>;
    async fn set_sign_count(&self, cred_id: &str, count: u32) -> StoreResult<()>;

    async fn put_login(&self, login: &Login) -> StoreResult<()>;
    async fn login(&self, id: &str) -> StoreResult<Option<Login>>;
    async fn login_by_code(&self, user_code: &str) -> StoreResult<Option<Login>>;
    async fn claim_login(&self, login: &Login) -> StoreResult<bool>;
    /// Atomically create both mailbox rows only if neither key exists.
    async fn insert_supporter_claim(&self, tx: (&str, &str, &str, u64), code: (&str, &str, &str, u64)) -> StoreResult<bool>;
    async fn consume_entry(&self, scope: &str, key: &str, expected: &str) -> StoreResult<bool>;
    /// Held for at most [`STORAGE_LEASE_MS`]; `consume_entry` gives it back.
    async fn reserve_storage(&self, user: &str, owner: &str, now: u64) -> StoreResult<bool>;
    async fn delete_login(&self, id: &str) -> StoreResult<()>;

    async fn devices(&self, user_id: &str) -> StoreResult<Vec<Device>>;
    async fn device_by_access(&self, hash: &str) -> StoreResult<Option<Device>>;
    async fn device_by_refresh(&self, hash: &str) -> StoreResult<Option<Device>>;
    /// Update an existing session without resurrecting a revoked one.
    async fn put_device(&self, device: &Device) -> StoreResult<()>;
    /// Insert a new device only while the user has fewer than `limit` devices
    /// across all services (atomic, so parallel sign-ins cannot pass the
    /// limit). `None`: no limit. `false`: full.
    async fn add_device(&self, device: &Device, limit: Option<u8>) -> StoreResult<bool>;
    async fn touch_device(&self, id: &str, last_seen: u64, approximate_location: Option<&str>) -> StoreResult<()>;
    /// `false` when no such device belongs to the user.
    async fn delete_device(&self, user_id: &str, id: &str) -> StoreResult<bool>;
    /// Remove all devices belonging to `user_id`.
    async fn delete_user_devices(&self, user_id: &str) -> StoreResult<()>;
    /// Remember the hashes bans match on and the device's app version (only called when changed).
    async fn mark_device(&self, id: &str, ip_hash: Option<&str>, hw_hash: Option<&str>, app_version: Option<&str>) -> StoreResult<()>;
    /// Totals for the operator; `None` when the store cannot count.
    async fn account_stats(&self, _now: u64) -> StoreResult<Option<AccountStats>> {
        Ok(None)
    }
    /// Total accounts currently stored (for enforcing `max_accounts`).
    async fn user_count(&self) -> StoreResult<u64>;
    /// Page of accounts ordered newest first, plus total matching count.
    async fn list_users(&self, limit: u32, offset: u32, query: Option<&str>) -> StoreResult<(Vec<UserSummary>, u64)>;

    /// Apply items with [`wins`] against the stored copies, give every accepted
    /// item the next revision of the user (in order, atomically with respect to
    /// other pushes) and return which were accepted plus the user's newest rev.
    async fn push_items(&self, user_id: &str, items: &[Item]) -> StoreResult<(Vec<bool>, u64)>;
    async fn items(&self, user_id: &str, keys: &[(String, String)]) -> StoreResult<Vec<Item>>;
    /// Bytes the user's live (not deleted) sync values take; counts toward the account size limit.
    async fn item_bytes(&self, user_id: &str) -> StoreResult<u64>;
    /// Items with `rev > since`, ordered by rev.
    async fn items_since(&self, user_id: &str, since: u64, limit: u32) -> StoreResult<Vec<Item>>;
    /// Drop tombstones older than `before` (ms) and raise `purged_rev`.
    async fn purge_tombstones(&self, user_id: &str, before: u64) -> StoreResult<()>;

    /// Insert or replace a short playlist link (by id).
    async fn put_share(&self, share: &Share) -> StoreResult<()>;
    async fn share(&self, id: &str) -> StoreResult<Option<Share>>;
    /// `false` when `user_id` has no link `id`.
    async fn delete_share(&self, user_id: &str, id: &str) -> StoreResult<bool>;
    async fn profile(&self, user_id: &str) -> StoreResult<Option<Profile>>;
    /// Insert or replace (`delete_user` removes it).
    async fn put_profile(&self, user_id: &str, profile: &Profile) -> StoreResult<()> {
        self.save_profile(user_id, profile, None).await
    }
    /// Background uploads must never overwrite a newer audience choice.
    async fn save_profile(&self, user_id: &str, profile: &Profile, audience: Option<TasteMatch>) -> StoreResult<()>;
    async fn set_user_block(&self, me: &str, other: &str, on: bool) -> StoreResult<()>;
    async fn blocked_handles(&self, me: &str) -> StoreResult<Vec<String>>;
    async fn has_blocks(&self, me: &str) -> StoreResult<bool>;
    async fn blocked_pair(&self, me: &str, other: &str) -> StoreResult<bool>;

    // ---- Collaborative playlists (see `accounts::collab`).

    /// Members of one playlist (without the owner) as `(member id, added_at)`, oldest first.
    async fn collab_members(&self, _owner_id: &str, _playlist_id: &str) -> StoreResult<Vec<(String, u64)>> {
        Ok(Vec::new())
    }
    async fn collab_add_member(&self, _owner_id: &str, _playlist_id: &str, _member_id: &str, _now: u64) -> StoreResult<()> {
        Err(StoreError("collaborative playlists are not supported by this store".into()))
    }
    /// `false` when there was no such member.
    async fn collab_remove_member(&self, _owner_id: &str, _playlist_id: &str, _member_id: &str) -> StoreResult<bool> {
        Ok(false)
    }
    /// Playlists `member_id` is a member of, as `(owner id, playlist id)`.
    async fn collab_memberships(&self, _member_id: &str) -> StoreResult<Vec<(String, String)>> {
        Ok(Vec::new())
    }
    /// Ids of `owner_id`'s playlists that have at least one member.
    async fn collab_member_playlists(&self, _owner_id: &str) -> StoreResult<Vec<String>> {
        Ok(Vec::new())
    }
    /// Insert or replace an invite (by code).
    async fn put_invite(&self, _invite: &Invite) -> StoreResult<()> {
        Err(StoreError("collaborative playlists are not supported by this store".into()))
    }
    async fn invite(&self, _code: &str) -> StoreResult<Option<Invite>> {
        Ok(None)
    }
    /// `false` when there was no such invite.
    async fn delete_invite(&self, _code: &str) -> StoreResult<bool> {
        Ok(false)
    }
    /// Every invite (links and direct ones) `owner_id` made, oldest first.
    async fn invites_of_owner(&self, _owner_id: &str) -> StoreResult<Vec<Invite>> {
        Ok(Vec::new())
    }
    /// Direct invites for `invitee_id`, newest first.
    async fn invites_for_invitee(&self, _invitee_id: &str) -> StoreResult<Vec<Invite>> {
        Ok(Vec::new())
    }

    async fn playlist_saves(&self, keys: &[String], change: Option<(&str, bool)>) -> StoreResult<BTreeMap<String, u64>>;

    // ---- Public playlist search (rows exist for playlists shown on a public profile).

    /// Replaces all rows of `owner_id` with `rows`.
    async fn replace_public_playlists(&self, _owner_id: &str, _rows: &[PublicPlaylist]) -> StoreResult<()> {
        Ok(())
    }
    async fn put_public_playlist(&self, _row: &PublicPlaylist) -> StoreResult<()> {
        Ok(())
    }
    async fn delete_public_playlist(&self, _owner_id: &str, _playlist_id: &str) -> StoreResult<()> {
        Ok(())
    }
    /// Public profiles only, excluding self and blocks in either direction. A hidden
    /// section must be returned as None even if the store still has a snapshot.
    async fn discovery_candidates(&self, viewer: &str, limit: u32) -> StoreResult<Vec<DiscoveryCandidate>>;
    async fn search_public_profiles(&self, _viewer: Option<&str>, _query: &str, _limit: u32) -> StoreResult<Vec<ProfileHit>> {
        Ok(Vec::new())
    }

    /// Only readable playlists shown on public profiles.
    async fn search_public_playlists(&self, _viewer: &str, _query_lc: &str, _limit: u32) -> StoreResult<Vec<PublicPlaylist>> {
        Ok(Vec::new())
    }

    /// One confirmed catalog install per account, repository and plugin id.
    async fn record_plugin_download(&self, _user: &str, _plugin: &str) -> StoreResult<()> {
        Ok(())
    }

    async fn plugin_downloads(&self) -> StoreResult<BTreeMap<String, u64>> {
        Err(StoreError("plugin counts unavailable".into()))
    }

    // ---- MCP relay mailbox: short-lived entries per scope (a user id or an
    // internal namespace). Expired entries read as absent.

    /// Insert or replace `scope/key` until `expires` (ms).
    async fn mcp_put(&self, _scope: &str, _key: &str, _value: &str, _expires: u64) -> StoreResult<()> {
        Err(StoreError("MCP relay not supported by this store".into()))
    }
    async fn mcp_get(&self, _scope: &str, _key: &str, _now: u64) -> StoreResult<Option<String>> {
        Ok(None)
    }
    /// Removes and returns every live entry of `scope` whose key starts with `prefix`.
    async fn mcp_list(&self, _scope: &str, _prefix: &str, _now: u64) -> StoreResult<Vec<(String, String)>> {
        Ok(Vec::new())
    }
    async fn mcp_take(&self, _scope: &str, _prefix: &str, _now: u64) -> StoreResult<Vec<(String, String)>> {
        Ok(Vec::new())
    }
    async fn mcp_delete(&self, _scope: &str, _key: &str) -> StoreResult<()> {
        Ok(())
    }

    // ---- Aggregate Glyph artist follows (one row per (artist_key, voter_hash)).

    /// Records or removes a Glyph follow for `artist_key` by `voter_hash` and
    /// returns the updated Glyph follower count for `artist_key`.
    async fn set_artist_follow(&self, _artist_key: &str, _voter: &Voter, _on: bool, _now: u64) -> StoreResult<u64> {
        Ok(0)
    }
    /// Replaces `voter_hash`'s followed artists with `artist_keys`.
    async fn sync_artist_follows(&self, _voter: &Voter, _artist_keys: &[String], _now: u64) -> StoreResult<()> {
        Ok(())
    }
    /// Number of distinct Glyph followers for `artist_key`.
    async fn artist_follow_count(&self, _artist_key: &str) -> StoreResult<u64> {
        Ok(0)
    }
    /// `follower` follows `followee` (`on`) or stops.
    async fn set_user_follow(&self, _follower: &str, _followee: &str, _on: bool, _now: u64) -> StoreResult<()> {
        Ok(())
    }
    async fn follow_activity(&self, user_id: &str) -> StoreResult<Vec<FollowActivity>>;
    /// Follower and following counts, then whether the viewer follows this user and vice versa.
    async fn user_follow_stats(&self, _user_id: &str, _viewer: Option<&str>) -> StoreResult<(u64, u64, bool, bool)> {
        Ok((0, 0, false, false))
    }
    /// `requester` asks to follow `target` (`on`) or takes the request back.
    async fn set_follow_request(&self, _requester: &str, _target: &str, _on: bool, _now: u64) -> StoreResult<()> {
        Ok(())
    }
    /// `requester` has an open request to follow `target`.
    async fn follow_requested(&self, _requester: &str, _target: &str) -> StoreResult<bool> {
        Ok(false)
    }
    /// Open requests to the user (`incoming`) or sent by the user, newest first.
    async fn follow_requests(&self, _user_id: &str, _incoming: bool) -> StoreResult<Vec<FollowRequest>> {
        Ok(Vec::new())
    }
    /// Turns `requester`'s open request (or all requests when `None`) into follows of `target`.
    async fn accept_follow_requests(&self, _target: &str, _requester: Option<&str>, _now: u64) -> StoreResult<()> {
        Ok(())
    }
    /// People who are friends (follow each other) with both `viewer` and `user_id`, by handle.
    async fn mutual_friends(&self, _viewer: &str, _user_id: &str) -> StoreResult<Vec<ProfileHit>> {
        Ok(Vec::new())
    }

    // ---- Shared unavailable-track registry (visible to all clients).

    /// Returns the subset of `song_keys` currently marked unavailable.
    async fn unavailable_tracks_lookup(&self, _song_keys: &[String]) -> StoreResult<Vec<String>> {
        Ok(Vec::new())
    }
    /// Marks `song_key` as unavailable globally.
    async fn set_track_unavailable(&self, _song_key: &str, _reason: Option<&str>, _now: u64) -> StoreResult<()> {
        Ok(())
    }
    /// Clears the unavailable mark for `song_key` (e.g. once it resolves again).
    async fn clear_track_unavailable(&self, _song_key: &str) -> StoreResult<()> {
        Ok(())
    }

    // ---- Anonymous aggregate search-click relevance feedback ("satisfied clicks").

    /// Records a satisfied listen or early skip for `(query_key, song_key)`.
    async fn record_search_pick(
        &self,
        _query_key: &str,
        _song_key: &str,
        _satisfied_delta: f64,
        _skipped_delta: f64,
        _now: u64,
    ) -> StoreResult<()> {
        Ok(())
    }

    /// Top tracks picked and listened to for `query_key`.
    async fn search_picks_for_query(&self, _query_key: &str, _limit: usize) -> StoreResult<Vec<SearchPickStat>> {
        Ok(Vec::new())
    }

    async fn set_check_vote(&self, key: &str, voter: &Voter, vote: i8, now: u64) -> StoreResult<()>;
    async fn check_votes(&self, keys: &[String], voter: &Voter, since: u64) -> StoreResult<Vec<CheckVotes>>;

    // ---- Aggregate Glyph community charts (most liked & most played).

    /// Records or removes a like for `song_key` by `voter_hash` and stores `track_json`.
    async fn set_community_like(
        &self,
        _song_key: &str,
        _track_json: &str,
        _voter: &Voter,
        _on: bool,
        _now: u64,
    ) -> StoreResult<()> {
        Ok(())
    }
    /// Replaces `voter_hash`'s liked songs with `tracks` (`(song_key, track_json)`).
    async fn sync_community_likes(
        &self,
        _voter: &Voter,
        _tracks: &[(String, String)],
        _now: u64,
    ) -> StoreResult<()> {
        Ok(())
    }
    /// Records one play of `song_key` by `voter_hash` in `day_bucket` (capped at `max_per_day`).
    async fn record_community_play(
        &self,
        _song_key: &str,
        _track_json: &str,
        _voter: &Voter,
        _day_bucket: u64,
        _max_per_day: u32,
        _now: u64,
    ) -> StoreResult<()> {
        Ok(())
    }
    /// Available tracks with their anonymous save totals.
    async fn community_most_liked(&self, _limit: usize) -> StoreResult<Vec<(String, u64)>> {
        Ok(Vec::new())
    }
    /// Available tracks with anonymous play counts since the given UTC day.
    async fn community_hot(&self, _cutoff: u64, _day: u64, _limit: usize) -> StoreResult<Vec<(String, u64)>> {
        Ok(Vec::new())
    }

    async fn community_most_played(&self, _since_day: u64, _limit: usize) -> StoreResult<Vec<(String, u64)>> {
        Ok(Vec::new())
    }
    /// One representative track and total plays per canonical artist, across all songs.
    async fn community_artists(&self, since_day: u64, limit: usize) -> StoreResult<Vec<(String, u64)>>;
    /// Removes all community likes and plays belonging to `voter_hash`.
    async fn delete_community_for_voter(&self, _voter_hash: &str) -> StoreResult<()> {
        Ok(())
    }
}

/// Binary objects (cover images).
#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
pub trait BlobStore: MaybeSendSync {
    async fn get(&self, key: &str) -> StoreResult<Option<(Vec<u8>, String)>>;
    async fn put(&self, key: &str, bytes: Vec<u8>, content_type: &str) -> StoreResult<()>;
    async fn delete_prefix(&self, prefix: &str) -> StoreResult<()>;
    /// Total size of the objects under `prefix` (an account's pictures).
    async fn prefix_bytes(&self, prefix: &str) -> StoreResult<u64>;
}

// ------------------------------------------------------------------ memory

#[derive(Default)]
struct Mem {
    users: BTreeMap<String, User>,
    holds: BTreeMap<String, u64>,
    passkeys: BTreeMap<String, Passkey>,
    logins: BTreeMap<String, Login>,
    devices: BTreeMap<String, Device>,
    items: BTreeMap<(String, String, String), Item>,
    shares: BTreeMap<String, Share>,
    profiles: BTreeMap<String, Profile>,
    /// (owner, playlist, member) -> added_at.
    members: BTreeMap<(String, String, String), u64>,
    invites: BTreeMap<String, Invite>,
    public_playlists: BTreeMap<(String, String), PublicPlaylist>,
    default_limit: Option<u8>,
    admins: Vec<String>,
    playlist_saves: std::collections::BTreeSet<(String, String)>,
    plugin_downloads: std::collections::BTreeSet<(String, String)>,
    mailbox: BTreeMap<(String, String), (String, u64)>,
    artist_follows: BTreeMap<(String, String), u64>,
    user_blocks: std::collections::BTreeSet<(String, String)>,
    /// (follower, followee) -> since.
    user_follows: BTreeMap<(String, String), u64>,
    /// (requester, target) -> asked at.
    follow_requests: BTreeMap<(String, String), u64>,
    unavailable_tracks: BTreeMap<String, (Option<String>, u64)>,
    community_tracks: BTreeMap<String, (String, u64)>,
    check_votes: BTreeMap<(String, String), (i8, u64)>,
    community_likes: BTreeMap<(String, String), u64>,
    community_plays: BTreeMap<(String, String, u64), (u32, u64)>,
    /// (query_key, song_key) -> SearchPickStat.
    search_picks: BTreeMap<(String, String), SearchPickStat>,
}

impl Mem {
    fn blocked(&self, me: &str, other: &str) -> bool {
        self.user_blocks.contains(&(me.into(), other.into())) || self.user_blocks.contains(&(other.into(), me.into()))
    }

    fn can_vote(&self, voter: &Voter) -> bool {
        voter.account_id.as_ref().is_none_or(|id| self.users.contains_key(id))
    }

    fn delete_mailbox(&mut self, user: &User) {
        let id = user.id.as_str();
        let scopes = [super::mcp::session_scope(id), super::plugins::plugin_scope(id),
            super::plugins::plugin_blob_scope(id), format!("playback:{id}")];
        let field_matches = |raw: &str, field: &str, expected: &str| {
            serde_json::from_str::<serde_json::Value>(raw).is_ok_and(|v| v[field] == expected)
        };
        let hosted: Vec<_> = self.mailbox.iter()
            .filter(|((scope, key), (value, _))| scope.starts_with("_jam:") && key == "meta" && field_matches(value, "host_id", id))
            .map(|((scope, _), _)| scope.clone()).collect();
        self.mailbox.retain(|(scope, key), (value, _)| {
            if scope == id || scopes.contains(scope) || hosted.contains(scope) {
                return false;
            }
            match scope.as_str() {
                super::profile::NOW_SCOPE | super::COMPANION_BLOCKED | "_mcp_access" | "_supporter_total" | "_jam_host" => key != id,
                super::REMEMBER_SCOPE => value != id,
                super::PREV_ACCESS_SCOPE | super::PREV_REFRESH_SCOPE | "_ws_ticket" => {
                    !value.split_once(':').is_some_and(|(owner, _)| owner == id)
                }
                "_mcp_auth" | "_mcp_code" | "_mcp_token" | "_mcp_refresh" => value != id && !field_matches(value, "user_id", id),
                "_supporter_tx" => {
                    // Keep the transaction for duplicate and refund checks.
                    if let Ok(mut tx) = serde_json::from_str::<serde_json::Value>(value) {
                        if tx["redeemed_by"] == id {
                            tx["redeemed_by"] = serde_json::Value::Null;
                            *value = tx.to_string();
                        }
                    }
                    true
                }
                s if s.starts_with("_jam:") => match key.split_once(':') {
                    Some(("member" | "knock", _)) => !field_matches(value, "id", id),
                    Some(("ban" | "deny", owner)) => owner != id,
                    Some(("op", _)) => !field_matches(value, "from", &user.handle),
                    _ => true,
                },
                _ => true,
            }
        });
    }
}

/// Aggregate search-click listen stats for one song under a query.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SearchPickStat {
    pub song_key: String,
    pub satisfied: f64,
    pub skipped: f64,
    pub voters: u32,
    pub updated_at: u64,
}

#[derive(Default, serde::Deserialize)]
pub struct CheckVotes {
    pub key: String,
    pub total: u32,
    pub score: i32,
    pub mine: i8,
}

/// Device limit of accounts nobody configured.
pub const DEFAULT_DEVICE_LIMIT: u8 = 5;

/// In-process store for tests (and a reference for other implementations).
#[derive(Default)]
pub struct MemStore {
    m: Mutex<Mem>,
}

impl Mem {
    fn free(&self, handle: &str, now: u64) -> bool {
        !self.users.values().any(|u| u.handle == handle) && self.holds.get(handle).is_none_or(|&t| t <= now)
    }
    fn read(&self, u: &User) -> User {
        let default = self.default_limit.unwrap_or(DEFAULT_DEVICE_LIMIT);
        User { device_limit: if u.device_limit_set > 0 { u.device_limit_set } else { default }, ..u.clone() }
    }
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
impl AccountStore for MemStore {
    async fn user(&self, id: &str) -> StoreResult<Option<User>> {
        let m = self.m.lock().unwrap();
        Ok(m.users.get(id).map(|u| m.read(u)))
    }
    async fn user_by_handle(&self, handle: &str) -> StoreResult<Option<User>> {
        let m = self.m.lock().unwrap();
        Ok(m.users.values().find(|u| u.handle == handle).map(|u| m.read(u)))
    }
    async fn handle_free(&self, handle: &str, now: u64) -> StoreResult<bool> {
        Ok(self.m.lock().unwrap().free(handle, now))
    }
    async fn create_user(&self, user: &User, passkey: Option<&Passkey>, now: u64) -> StoreResult<bool> {
        let mut m = self.m.lock().unwrap();
        if !m.free(&user.handle, now) {
            return Ok(false);
        }
        m.users.insert(user.id.clone(), user.clone());
        if let Some(p) = passkey {
            m.passkeys.insert(p.cred_id.clone(), p.clone());
        }
        Ok(true)
    }
    async fn set_password(&self, user_id: &str, salt: &str, hash: &str) -> StoreResult<()> {
        if let Some(u) = self.m.lock().unwrap().users.get_mut(user_id) {
            u.pw_salt = Some(salt.to_string());
            u.pw_hash = Some(hash.to_string());
        }
        Ok(())
    }
    async fn change_handle(&self, user_id: &str, new: &str, now: u64, hold_until: u64) -> StoreResult<bool> {
        let mut m = self.m.lock().unwrap();
        if !m.free(new, now) {
            return Ok(false);
        }
        let Some(u) = m.users.get_mut(user_id) else { return Ok(false) };
        let old = std::mem::replace(&mut u.handle, new.to_string());
        u.handle_changed_at = now;
        m.holds.insert(old, hold_until);
        Ok(true)
    }
    async fn set_device_limit(&self, user_id: &str, limit: u8) -> StoreResult<()> {
        if let Some(u) = self.m.lock().unwrap().users.get_mut(user_id) {
            u.device_limit_set = limit;
        }
        Ok(())
    }
    async fn default_device_limit(&self) -> StoreResult<u8> {
        Ok(self.m.lock().unwrap().default_limit.unwrap_or(DEFAULT_DEVICE_LIMIT))
    }
    async fn set_default_device_limit(&self, limit: u8) -> StoreResult<()> {
        self.m.lock().unwrap().default_limit = Some(limit);
        Ok(())
    }
    async fn admins(&self) -> StoreResult<Vec<String>> {
        Ok(self.m.lock().unwrap().admins.clone())
    }
    async fn set_admins(&self, ids: &[String]) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        m.admins = ids.iter().filter(|id| m.users.contains_key(*id)).cloned().collect();
        Ok(())
    }
    async fn set_recovery(&self, user_id: &str, hash: &str) -> StoreResult<()> {
        if let Some(u) = self.m.lock().unwrap().users.get_mut(user_id) {
            u.recovery_hash = hash.to_string();
        }
        Ok(())
    }
    async fn delete_user(&self, user_id: &str, hold_until: u64) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        if let Some(u) = m.users.remove(user_id) {
            m.delete_mailbox(&u);
            m.holds.insert(u.handle, hold_until);
        }
        m.admins.retain(|id| id != user_id);
        m.playlist_saves.retain(|(key, user)| user != user_id && !key.starts_with(&format!("glyph:{user_id}:")));
        m.plugin_downloads.retain(|(user, _)| user != user_id);
        m.passkeys.retain(|_, p| p.user_id != user_id);
        m.devices.retain(|_, d| d.user_id != user_id);
        m.items.retain(|(u, _, _), _| u != user_id);
        let Mem { logins, mailbox, .. } = &mut *m;
        logins.retain(|key, l| {
            let remove = l.user_id.as_deref() == Some(user_id) || l.pending_user_id.as_deref() == Some(user_id);
            if remove {
                mailbox.remove(&(super::PAIR_SCOPE.into(), key.clone()));
            }
            !remove
        });
        m.shares.retain(|_, s| s.owner_id != user_id);
        m.profiles.remove(user_id);
        m.members.retain(|(o, _, mem), _| o != user_id && mem != user_id);
        m.invites.retain(|_, i| i.owner_id != user_id && i.invitee_id.as_deref() != Some(user_id));
        m.public_playlists.retain(|(o, _), _| o != user_id);
        m.user_blocks.retain(|(a, b)| a != user_id && b != user_id);
        m.user_follows.retain(|(a, b), _| a != user_id && b != user_id);
        m.follow_requests.retain(|(a, b), _| a != user_id && b != user_id);
        let voter = crate::artist::account_voter_hash(user_id);
        m.artist_follows.retain(|(_, v), _| v != &voter);
        m.check_votes.retain(|(_, v), _| v != &voter);
        m.community_likes.retain(|(_, v), _| v != &voter);
        m.community_plays.retain(|(_, v, _), _| v != &voter);
        Ok(())
    }
    async fn passkey(&self, cred_id: &str) -> StoreResult<Option<Passkey>> {
        Ok(self.m.lock().unwrap().passkeys.get(cred_id).cloned())
    }
    async fn add_passkey(&self, passkey: &Passkey) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        if m.users.contains_key(&passkey.user_id) {
            m.passkeys.insert(passkey.cred_id.clone(), passkey.clone());
        }
        Ok(())
    }
    async fn set_sign_count(&self, cred_id: &str, count: u32) -> StoreResult<()> {
        if let Some(p) = self.m.lock().unwrap().passkeys.get_mut(cred_id) {
            p.sign_count = count;
        }
        Ok(())
    }
    async fn put_login(&self, login: &Login) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        if login.user_id.as_ref().is_none_or(|id| m.users.contains_key(id))
            && (!login.link || login.pending_user_id.as_ref().is_some_and(|id| m.users.contains_key(id)))
        {
            m.logins.insert(login.id.clone(), login.clone());
        }
        Ok(())
    }
    async fn login(&self, id: &str) -> StoreResult<Option<Login>> {
        Ok(self.m.lock().unwrap().logins.get(id).cloned())
    }
    async fn login_by_code(&self, user_code: &str) -> StoreResult<Option<Login>> {
        Ok(self.m.lock().unwrap().logins.values().find(|l| l.user_code == user_code).cloned())
    }
    async fn claim_login(&self, login: &Login) -> StoreResult<bool> {
        let mut m = self.m.lock().unwrap();
        if !m.logins.get(&login.id).is_some_and(|l| l.user_id == login.user_id && l.poll_hash == login.poll_hash) {
            return Ok(false);
        }
        Ok(m.logins.remove(&login.id).is_some())
    }
    async fn insert_supporter_claim(&self, tx: (&str, &str, &str, u64), code: (&str, &str, &str, u64)) -> StoreResult<bool> {
        let mut m = self.m.lock().unwrap();
        let a = (tx.0.to_owned(), tx.1.to_owned());
        let b = (code.0.to_owned(), code.1.to_owned());
        if m.mailbox.contains_key(&a) || m.mailbox.contains_key(&b) { return Ok(false); }
        m.mailbox.insert(a, (tx.2.into(), tx.3));
        m.mailbox.insert(b, (code.2.into(), code.3));
        Ok(true)
    }
    async fn consume_entry(&self, scope: &str, key: &str, expected: &str) -> StoreResult<bool> {
        let mut m = self.m.lock().unwrap();
        let k = (scope.to_owned(), key.to_owned());
        if !m.mailbox.get(&k).is_some_and(|(v, _)| v == expected) { return Ok(false); }
        Ok(m.mailbox.remove(&k).is_some())
    }
    async fn reserve_storage(&self, user: &str, owner: &str, now: u64) -> StoreResult<bool> {
        let mut m = self.m.lock().unwrap();
        let k = ("storage_write".into(), user.to_owned());
        if !m.users.contains_key(user) || m.mailbox.get(&k).is_some_and(|(_, exp)| *exp > now) { return Ok(false); }
        m.mailbox.insert(k, (owner.into(), now + STORAGE_LEASE_MS));
        Ok(true)
    }
    async fn delete_login(&self, id: &str) -> StoreResult<()> {
        self.m.lock().unwrap().logins.remove(id);
        Ok(())
    }
    async fn devices(&self, user_id: &str) -> StoreResult<Vec<Device>> {
        let m = self.m.lock().unwrap();
        let mut v: Vec<Device> = m.devices.values().filter(|d| d.user_id == user_id).cloned().collect();
        v.sort_by_key(|d| d.created_at);
        Ok(v)
    }
    async fn device_by_access(&self, hash: &str) -> StoreResult<Option<Device>> {
        Ok(self.m.lock().unwrap().devices.values().find(|d| d.access_hash == hash).cloned())
    }
    async fn device_by_refresh(&self, hash: &str) -> StoreResult<Option<Device>> {
        Ok(self.m.lock().unwrap().devices.values().find(|d| d.refresh_hash == hash).cloned())
    }
    async fn put_device(&self, device: &Device) -> StoreResult<()> {
        if let Some(row) = self.m.lock().unwrap().devices.get_mut(&device.id) { *row = device.clone(); }
        Ok(())
    }
    async fn add_device(&self, device: &Device, limit: Option<u8>) -> StoreResult<bool> {
        let mut m = self.m.lock().unwrap();
        if !m.users.contains_key(&device.user_id) { return Ok(false); }
        if let Some(limit) = limit {
            if m.devices.values().filter(|d| d.user_id == device.user_id).count() >= limit as usize {
                return Ok(false);
            }
        }
        m.devices.insert(device.id.clone(), device.clone());
        Ok(true)
    }
    async fn touch_device(&self, id: &str, last_seen: u64, approximate_location: Option<&str>) -> StoreResult<()> {
        if let Some(d) = self.m.lock().unwrap().devices.get_mut(id) {
            d.last_seen = last_seen;
            if let Some(location) = approximate_location { d.approximate_location = Some(location.to_string()); }
        }
        Ok(())
    }
    async fn delete_device(&self, user_id: &str, id: &str) -> StoreResult<bool> {
        let mut m = self.m.lock().unwrap();
        if m.devices.get(id).is_some_and(|d| d.user_id == user_id) {
            m.devices.remove(id);
            return Ok(true);
        }
        Ok(false)
    }
    async fn delete_user_devices(&self, user_id: &str) -> StoreResult<()> {
        self.m.lock().unwrap().devices.retain(|_, d| d.user_id != user_id);
        Ok(())
    }
    async fn mark_device(&self, id: &str, ip_hash: Option<&str>, hw_hash: Option<&str>, app_version: Option<&str>) -> StoreResult<()> {
        if let Some(d) = self.m.lock().unwrap().devices.get_mut(id) {
            if ip_hash.is_some() { d.ip_hash = ip_hash.map(str::to_string); }
            if hw_hash.is_some() { d.hw_hash = hw_hash.map(str::to_string); }
            if app_version.is_some() { d.app_version = app_version.map(str::to_string); }
        }
        Ok(())
    }
    async fn account_stats(&self, now: u64) -> StoreResult<Option<AccountStats>> {
        let m = self.m.lock().unwrap();
        let active = |days: u64| {
            let since = now.saturating_sub(days * 86_400_000);
            m.users.keys().filter(|u| m.devices.values().any(|d| &d.user_id == *u && d.last_seen >= since)).count() as u64
        };
        Ok(Some(AccountStats { accounts: m.users.len() as u64, devices: m.devices.len() as u64, active_1d: active(1), active_7d: active(7), active_30d: active(30) }))
    }
    async fn user_count(&self) -> StoreResult<u64> {
        Ok(self.m.lock().unwrap().users.len() as u64)
    }
    async fn list_users(&self, limit: u32, offset: u32, query: Option<&str>) -> StoreResult<(Vec<UserSummary>, u64)> {
        let m = self.m.lock().unwrap();
        let q = query.map(|s| s.trim().trim_start_matches('@').to_ascii_lowercase()).filter(|s| !s.is_empty());
        let mut users: Vec<User> = m
            .users
            .values()
            .filter(|u| q.as_deref().is_none_or(|needle| u.handle.contains(needle)))
            .map(|u| m.read(u))
            .collect();
        users.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| a.id.cmp(&b.id)));
        let total = users.len() as u64;
        let page = users
            .into_iter()
            .skip(offset as usize)
            .take(limit as usize)
            .map(|u| {
                let mut devices = 0u64;
                let mut last_seen: Option<u64> = None;
                for d in m.devices.values().filter(|d| d.user_id == u.id) {
                    devices += 1;
                    last_seen = Some(last_seen.map_or(d.last_seen, |prev| prev.max(d.last_seen)));
                }
                let sync_bytes = m
                    .items
                    .iter()
                    .filter(|((uid, _, _), i)| uid == &u.id && !i.deleted)
                    .map(|(_, i)| i.value.as_ref().map_or(0, |v| v.len() as u64))
                    .sum();
                let prof = m.profiles.get(&u.id);
                UserSummary {
                    id: u.id,
                    handle: u.handle,
                    created_at: u.created_at,
                    device_limit: u.device_limit,
                    device_limit_set: u.device_limit_set,
                    devices,
                    last_seen,
                    sync_bytes,
                    avatar: prof.and_then(|p| p.avatar.clone()),
                    banner: prof.and_then(|p| p.banner.clone()),
                }
            })
            .collect();
        Ok((page, total))
    }
    async fn push_items(&self, user_id: &str, items: &[Item]) -> StoreResult<(Vec<bool>, u64)> {
        let mut m = self.m.lock().unwrap();
        let Some(mut rev) = m.users.get(user_id).map(|u| u.rev) else {
            return Err(StoreError("no such user".into()));
        };
        let mut accepted = Vec::with_capacity(items.len());
        for it in items {
            let k = (user_id.to_string(), it.kind.clone(), it.key.clone());
            let ok = m.items.get(&k).is_none_or(|old| wins(it, old) && (!checks_rev(&it.kind) || it.rev == old.rev));
            if ok {
                rev += 1;
                m.items.insert(k, Item { rev, ..it.clone() });
            }
            accepted.push(ok);
        }
        m.users.get_mut(user_id).unwrap().rev = rev;
        Ok((accepted, rev))
    }
    async fn items(&self, user_id: &str, keys: &[(String, String)]) -> StoreResult<Vec<Item>> {
        let m = self.m.lock().unwrap();
        Ok(keys
            .iter()
            .filter_map(|(kind, key)| m.items.get(&(user_id.to_string(), kind.clone(), key.clone())).cloned())
            .collect())
    }
    async fn item_bytes(&self, user_id: &str) -> StoreResult<u64> {
        let m = self.m.lock().unwrap();
        let scope = super::plugins::plugin_blob_scope(user_id);
        let blobs: u64 = m.mailbox.iter().filter(|((s, _), _)| s == &scope).map(|(_, (v, _))| v.len() as u64).sum();
        Ok(blobs + m.items.iter().filter(|((u, _, _), i)| u == user_id && !i.deleted).map(|(_, i)| i.value.as_ref().map_or(0, |v| v.len() as u64)).sum::<u64>())
    }
    async fn items_since(&self, user_id: &str, since: u64, limit: u32) -> StoreResult<Vec<Item>> {
        let m = self.m.lock().unwrap();
        let mut v: Vec<Item> = m.items.iter().filter(|((u, _, _), i)| u == user_id && i.rev > since).map(|(_, i)| i.clone()).collect();
        v.sort_by_key(|i| i.rev);
        v.truncate(limit as usize);
        Ok(v)
    }
    async fn purge_tombstones(&self, user_id: &str, before: u64) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        let mut max = 0;
        m.items.retain(|(u, _, _), i| {
            let drop = u == user_id && i.deleted && i.updated_at < before;
            if drop {
                max = max.max(i.rev);
            }
            !drop
        });
        if let Some(u) = m.users.get_mut(user_id) {
            u.purged_rev = u.purged_rev.max(max);
        }
        Ok(())
    }
    async fn put_share(&self, share: &Share) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        if m.users.contains_key(&share.owner_id) {
            m.shares.insert(share.id.clone(), share.clone());
        }
        Ok(())
    }
    async fn share(&self, id: &str) -> StoreResult<Option<Share>> {
        Ok(self.m.lock().unwrap().shares.get(id).cloned())
    }
    async fn delete_share(&self, user_id: &str, id: &str) -> StoreResult<bool> {
        let mut m = self.m.lock().unwrap();
        if m.shares.get(id).is_some_and(|s| s.owner_id == user_id) {
            m.shares.remove(id);
            return Ok(true);
        }
        Ok(false)
    }

    async fn profile(&self, user_id: &str) -> StoreResult<Option<Profile>> {
        Ok(self.m.lock().unwrap().profiles.get(user_id).cloned())
    }
    async fn save_profile(&self, user_id: &str, profile: &Profile, audience: Option<TasteMatch>) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        if m.users.contains_key(user_id) {
            let taste_match = audience.or_else(|| m.profiles.get(user_id).map(|p| p.taste_match)).unwrap_or_default();
            m.profiles.insert(user_id.to_string(), Profile { taste_match, ..profile.clone() });
        }
        Ok(())
    }

    async fn collab_members(&self, owner_id: &str, playlist_id: &str) -> StoreResult<Vec<(String, u64)>> {
        let m = self.m.lock().unwrap();
        let mut v: Vec<(String, u64)> = m
            .members
            .iter()
            .filter(|((o, p, _), _)| o == owner_id && p == playlist_id)
            .map(|((_, _, mem), at)| (mem.clone(), *at))
            .collect();
        v.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
        Ok(v)
    }
    async fn collab_add_member(&self, owner_id: &str, playlist_id: &str, member_id: &str, now: u64) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        if m.users.contains_key(owner_id) && m.users.contains_key(member_id) && !m.blocked(owner_id, member_id) {
            m.members.entry((owner_id.into(), playlist_id.into(), member_id.into())).or_insert(now);
        }
        Ok(())
    }
    async fn collab_remove_member(&self, owner_id: &str, playlist_id: &str, member_id: &str) -> StoreResult<bool> {
        Ok(self.m.lock().unwrap().members.remove(&(owner_id.into(), playlist_id.into(), member_id.into())).is_some())
    }
    async fn collab_memberships(&self, member_id: &str) -> StoreResult<Vec<(String, String)>> {
        let m = self.m.lock().unwrap();
        Ok(m.members.keys().filter(|(owner, _, mem)| mem == member_id && !m.blocked(owner, member_id)).map(|(o, p, _)| (o.clone(), p.clone())).collect())
    }
    async fn collab_member_playlists(&self, owner_id: &str) -> StoreResult<Vec<String>> {
        let m = self.m.lock().unwrap();
        let mut v: Vec<String> = m.members.keys().filter(|(o, _, _)| o == owner_id).map(|(_, p, _)| p.clone()).collect();
        v.dedup();
        Ok(v)
    }
    async fn put_invite(&self, invite: &Invite) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        if m.users.contains_key(&invite.owner_id)
            && invite.invitee_id.as_ref().is_none_or(|to| m.users.contains_key(to) && !m.blocked(&invite.owner_id, to))
        {
            m.invites.insert(invite.code.clone(), invite.clone());
        }
        Ok(())
    }
    async fn invite(&self, code: &str) -> StoreResult<Option<Invite>> {
        Ok(self.m.lock().unwrap().invites.get(code).cloned())
    }
    async fn delete_invite(&self, code: &str) -> StoreResult<bool> {
        Ok(self.m.lock().unwrap().invites.remove(code).is_some())
    }
    async fn invites_of_owner(&self, owner_id: &str) -> StoreResult<Vec<Invite>> {
        let m = self.m.lock().unwrap();
        let mut v: Vec<Invite> = m.invites.values().filter(|i| i.owner_id == owner_id).cloned().collect();
        v.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.code.cmp(&b.code)));
        Ok(v)
    }
    async fn invites_for_invitee(&self, invitee_id: &str) -> StoreResult<Vec<Invite>> {
        let m = self.m.lock().unwrap();
        let mut v: Vec<Invite> = m.invites.values().filter(|i| i.invitee_id.as_deref() == Some(invitee_id)).cloned().collect();
        v.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| a.code.cmp(&b.code)));
        Ok(v)
    }

    async fn replace_public_playlists(&self, owner_id: &str, rows: &[PublicPlaylist]) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        m.public_playlists.retain(|(o, _), _| o != owner_id);
        if m.users.contains_key(owner_id) {
            for r in rows {
                m.public_playlists.insert((r.owner_id.clone(), r.playlist_id.clone()), r.clone());
            }
        }
        Ok(())
    }
    async fn put_public_playlist(&self, row: &PublicPlaylist) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        if m.users.contains_key(&row.owner_id) {
            m.public_playlists.insert((row.owner_id.clone(), row.playlist_id.clone()), row.clone());
        }
        Ok(())
    }
    async fn delete_public_playlist(&self, owner_id: &str, playlist_id: &str) -> StoreResult<()> {
        self.m.lock().unwrap().public_playlists.remove(&(owner_id.to_string(), playlist_id.to_string()));
        Ok(())
    }
    async fn discovery_candidates(&self, viewer: &str, limit: u32) -> StoreResult<Vec<DiscoveryCandidate>> {
        let m = self.m.lock().unwrap();
        let mut rows: Vec<_> = m.users.values().filter_map(|u| {
            let p = m.profiles.get(&u.id)?;
            if !p.public || u.id == viewer || m.blocked(viewer, &u.id) { return None; }
            let top = p.top.as_ref().filter(|_| p.show_top || p.taste_match != TasteMatch::Nobody);
            let artists = p.artists.as_ref().filter(|_| p.show_artists);
            if top.is_none() && artists.is_none() { return None; }
            Some((p.updated_at, u, p, top, artists))
        }).collect();
        rows.sort_by_key(|r| (std::cmp::Reverse(r.0), &r.1.handle));
        Ok(rows.into_iter().take(limit as usize).map(|(_, u, p, top, artists)| DiscoveryCandidate {
            handle: u.handle.clone(), avatar: p.avatar.clone(), taste_match: p.taste_match,
            show_top: p.show_top as u8, top: top.cloned(), artists: artists.cloned(),
            follows: m.user_follows.contains_key(&(viewer.into(), u.id.clone())) as u8,
            follows_back: m.user_follows.contains_key(&(u.id.clone(), viewer.into())) as u8,
        }).collect())
    }

    async fn search_public_profiles(&self, viewer: Option<&str>, query: &str, limit: u32) -> StoreResult<Vec<ProfileHit>> {
        let m = self.m.lock().unwrap();
        let rows = m.users.values().filter_map(|u| {
            let p = m.profiles.get(&u.id)?;
            let blocked = match viewer {
                Some(id) => m.blocked(id, &u.id),
                None => m.user_blocks.iter().any(|(id, _)| id == &u.id),
            };
            (p.public && !blocked).then(|| ProfileHit { handle: u.handle.clone(), avatar: p.avatar.clone() })
        }).collect();
        Ok(rank_profiles(rows, query, limit))
    }

    async fn search_public_playlists(&self, viewer: &str, query_lc: &str, limit: u32) -> StoreResult<Vec<PublicPlaylist>> {
        let m = self.m.lock().unwrap();
        let mut v: Vec<PublicPlaylist> = m
            .public_playlists
            .values()
            .filter(|r| !m.blocked(viewer, &r.owner_id) && m.profiles.get(&r.owner_id).is_some_and(|p| p.public))
            .cloned()
            .collect();
        for row in &mut v {
            let key = format!("glyph:{}:{}", row.owner_id, row.playlist_id);
            row.saves = m.playlist_saves.iter().filter(|(k, _)| k == &key).count() as u64;
        }
        v.sort_by(|a, b| b.saves.cmp(&a.saves).then_with(|| b.updated_at.cmp(&a.updated_at)).then_with(|| a.owner_id.cmp(&b.owner_id)).then_with(|| a.playlist_id.cmp(&b.playlist_id)));
        Ok(rank_public(v, query_lc, limit, |r| &r.name))
    }

    async fn playlist_saves(&self, keys: &[String], change: Option<(&str, bool)>) -> StoreResult<BTreeMap<String, u64>> {
        let mut m = self.m.lock().unwrap();
        if let Some((user, on)) = change {
            let pair = (keys[0].clone(), user.to_owned());
            if !on {
                m.playlist_saves.remove(&pair);
            } else if let Some(id) = keys[0].strip_prefix("share:") {
                if m.shares.get(id).is_some_and(|s| s.owner_id != user && s.kind == "playlist") {
                    m.playlist_saves.insert(pair);
                }
            } else if !keys[0].starts_with("glyph:") || m.public_playlists.keys().any(|(owner, id)| {
                owner != user && !m.blocked(user, owner) && keys[0] == format!("glyph:{owner}:{id}")
            }) {
                m.playlist_saves.insert(pair);
            }
        }
        Ok(keys.iter().map(|key| (key.clone(), m.playlist_saves.iter().filter(|(k, _)| k == key).count() as u64)).collect())
    }

    async fn record_plugin_download(&self, user: &str, plugin: &str) -> StoreResult<()> {
        self.m.lock().unwrap().plugin_downloads.insert((user.into(), plugin.into()));
        Ok(())
    }

    async fn plugin_downloads(&self) -> StoreResult<BTreeMap<String, u64>> {
        let mut counts = BTreeMap::new();
        for (_, plugin) in &self.m.lock().unwrap().plugin_downloads {
            *counts.entry(plugin.clone()).or_default() += 1;
        }
        Ok(counts)
    }

    async fn mcp_put(&self, scope: &str, key: &str, value: &str, expires: u64) -> StoreResult<()> {
        self.m.lock().unwrap().mailbox.insert((scope.into(), key.into()), (value.into(), expires));
        Ok(())
    }

    async fn mcp_get(&self, scope: &str, key: &str, now: u64) -> StoreResult<Option<String>> {
        let m = self.m.lock().unwrap();
        Ok(m.mailbox.get(&(scope.to_string(), key.to_string())).filter(|(_, e)| *e > now).map(|(v, _)| v.clone()))
    }

    async fn mcp_list(&self, scope: &str, prefix: &str, now: u64) -> StoreResult<Vec<(String, String)>> {
        let m = self.m.lock().unwrap();
        Ok(m.mailbox.iter().filter(|((s, k), (_, expires))| s == scope && k.starts_with(prefix) && *expires > now).take(100).map(|((_, k), (v, _))| (k.clone(), v.clone())).collect())
    }

    async fn mcp_take(&self, scope: &str, prefix: &str, now: u64) -> StoreResult<Vec<(String, String)>> {
        let mut m = self.m.lock().unwrap();
        let keys: Vec<(String, String)> = m.mailbox.keys().filter(|(s, k)| s == scope && k.starts_with(prefix)).cloned().collect();
        let mut out = Vec::new();
        for k in keys {
            if let Some((v, e)) = m.mailbox.remove(&k) {
                if e > now {
                    out.push((k.1, v));
                }
            }
        }
        Ok(out)
    }

    async fn mcp_delete(&self, scope: &str, key: &str) -> StoreResult<()> {
        self.m.lock().unwrap().mailbox.remove(&(scope.to_string(), key.to_string()));
        Ok(())
    }

    async fn set_artist_follow(&self, artist_key: &str, voter: &Voter, on: bool, now: u64) -> StoreResult<u64> {
        let mut m = self.m.lock().unwrap();
        let k = (artist_key.to_string(), voter.hash.clone());
        if on && m.can_vote(voter) {
            m.artist_follows.insert(k, now);
        } else {
            m.artist_follows.remove(&k);
        }
        Ok(m.artist_follows.keys().filter(|(a, _)| a == artist_key).count() as u64)
    }

    async fn sync_artist_follows(&self, voter: &Voter, artist_keys: &[String], now: u64) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        if !m.can_vote(voter) { return Ok(()); }
        m.artist_follows.retain(|(_, v), _| v != &voter.hash);
        for key in artist_keys {
            m.artist_follows.insert((key.clone(), voter.hash.clone()), now);
        }
        Ok(())
    }

    async fn blocked_pair(&self, me: &str, other: &str) -> StoreResult<bool> {
        Ok(self.m.lock().unwrap().blocked(me, other))
    }

    async fn has_blocks(&self, me: &str) -> StoreResult<bool> {
        Ok(self.m.lock().unwrap().user_blocks.iter().any(|(id, _)| id == me))
    }

    async fn blocked_handles(&self, me: &str) -> StoreResult<Vec<String>> {
        let m = self.m.lock().unwrap();
        let mut handles: Vec<_> = m.user_blocks.iter().filter(|(a, _)| a == me)
            .filter_map(|(_, id)| m.users.get(id).map(|u| u.handle.clone())).collect();
        handles.sort();
        Ok(handles)
    }

    async fn set_user_block(&self, me: &str, other: &str, on: bool) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        let pair = (me.to_string(), other.to_string());
        if on {
            m.user_follows.remove(&pair);
            m.user_follows.remove(&(other.into(), me.into()));
            m.follow_requests.remove(&pair);
            m.follow_requests.remove(&(other.into(), me.into()));
            m.invites.retain(|_, i| !((i.owner_id == me && i.invitee_id.as_deref() == Some(other))
                || (i.owner_id == other && i.invitee_id.as_deref() == Some(me))));
            m.user_blocks.insert(pair);
        } else {
            m.user_blocks.remove(&pair);
        }
        Ok(())
    }

    async fn set_user_follow(&self, follower: &str, followee: &str, on: bool, now: u64) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        let k = (follower.to_string(), followee.to_string());
        if on && m.users.contains_key(follower) && m.users.contains_key(followee) && !m.blocked(follower, followee) {
            m.user_follows.entry(k).or_insert(now);
        } else {
            m.user_follows.remove(&k);
        }
        Ok(())
    }

    async fn follow_activity(&self, user_id: &str) -> StoreResult<Vec<FollowActivity>> {
        let m = self.m.lock().unwrap();
        let mut rows: Vec<_> = m.user_follows.iter().filter_map(|((from, to), &at)| {
            if to != user_id || m.blocked(to, from) { return None; }
            let u = m.users.get(from)?;
            let p = m.profiles.get(from).filter(|p| p.public)?;
            let mutual_at = m.user_follows.get(&(to.clone(), from.clone())).map(|&back| at.max(back));
            Some(FollowActivity { id: from.clone(), handle: u.handle.clone(), avatar: p.avatar.clone(), at, mutual_at })
        }).collect();
        rows.sort_by(|a, b| b.mutual_at.unwrap_or(b.at).cmp(&a.mutual_at.unwrap_or(a.at)).then(a.id.cmp(&b.id)));
        rows.truncate(40);
        Ok(rows)
    }

    async fn user_follow_stats(&self, user_id: &str, viewer: Option<&str>) -> StoreResult<(u64, u64, bool, bool)> {
        let m = self.m.lock().unwrap();
        let followers = m.user_follows.keys().filter(|(_, b)| b == user_id).count() as u64;
        let following = m.user_follows.keys().filter(|(a, _)| a == user_id).count() as u64;
        let follows = viewer.is_some_and(|v| m.user_follows.contains_key(&(v.to_string(), user_id.to_string())));
        let follows_back = viewer.is_some_and(|v| m.user_follows.contains_key(&(user_id.into(), v.into())));
        Ok((followers, following, follows, follows_back))
    }

    async fn set_follow_request(&self, requester: &str, target: &str, on: bool, now: u64) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        let k = (requester.to_string(), target.to_string());
        if on && m.users.contains_key(requester) && m.users.contains_key(target) && !m.blocked(requester, target) {
            m.follow_requests.entry(k).or_insert(now);
        } else {
            m.follow_requests.remove(&k);
        }
        Ok(())
    }

    async fn follow_requested(&self, requester: &str, target: &str) -> StoreResult<bool> {
        Ok(self.m.lock().unwrap().follow_requests.contains_key(&(requester.to_string(), target.to_string())))
    }

    async fn follow_requests(&self, user_id: &str, incoming: bool) -> StoreResult<Vec<FollowRequest>> {
        let m = self.m.lock().unwrap();
        let mut rows: Vec<_> = m.follow_requests.iter().filter_map(|((from, to), &at)| {
            let other = if incoming { (to == user_id).then_some(from) } else { (from == user_id).then_some(to) }?;
            let u = m.users.get(other)?;
            Some(FollowRequest { handle: u.handle.clone(), avatar: m.profiles.get(other).and_then(|p| p.avatar.clone()), at })
        }).collect();
        rows.sort_by(|a, b| b.at.cmp(&a.at).then(a.handle.cmp(&b.handle)));
        rows.truncate(200);
        Ok(rows)
    }

    async fn accept_follow_requests(&self, target: &str, requester: Option<&str>, now: u64) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        let keys: Vec<_> = m.follow_requests.keys().filter(|(a, b)| b == target && requester.is_none_or(|r| r == a)).cloned().collect();
        for k in keys {
            m.follow_requests.remove(&k);
            m.user_follows.entry(k).or_insert(now);
        }
        Ok(())
    }

    async fn mutual_friends(&self, viewer: &str, user_id: &str) -> StoreResult<Vec<ProfileHit>> {
        let m = self.m.lock().unwrap();
        let friends = |a: &str, b: &str| m.user_follows.contains_key(&(a.into(), b.into())) && m.user_follows.contains_key(&(b.into(), a.into()));
        let mut rows: Vec<_> = m.users.values()
            .filter(|u| u.id != viewer && u.id != user_id && !m.blocked(viewer, &u.id) && friends(viewer, &u.id) && friends(user_id, &u.id))
            .map(|u| ProfileHit { handle: u.handle.clone(), avatar: m.profiles.get(&u.id).and_then(|p| p.avatar.clone()) })
            .collect();
        rows.sort_by(|a, b| a.handle.cmp(&b.handle));
        rows.truncate(100);
        Ok(rows)
    }

    async fn artist_follow_count(&self, artist_key: &str) -> StoreResult<u64> {
        let m = self.m.lock().unwrap();
        Ok(m.artist_follows.keys().filter(|(a, _)| a == artist_key).count() as u64)
    }

    async fn unavailable_tracks_lookup(&self, song_keys: &[String]) -> StoreResult<Vec<String>> {
        let m = self.m.lock().unwrap();
        Ok(song_keys
            .iter()
            .filter(|k| m.unavailable_tracks.contains_key(k.as_str()))
            .cloned()
            .collect())
    }

    async fn set_track_unavailable(&self, song_key: &str, reason: Option<&str>, now: u64) -> StoreResult<()> {
        self.m
            .lock()
            .unwrap()
            .unavailable_tracks
            .insert(song_key.to_string(), (reason.map(str::to_string), now));
        Ok(())
    }

    async fn clear_track_unavailable(&self, song_key: &str) -> StoreResult<()> {
        self.m.lock().unwrap().unavailable_tracks.remove(song_key);
        Ok(())
    }

    async fn record_search_pick(
        &self,
        query_key: &str,
        song_key: &str,
        satisfied_delta: f64,
        skipped_delta: f64,
        now: u64,
    ) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        let key = (query_key.to_string(), song_key.to_string());
        let entry = m.search_picks.entry(key).or_insert_with(|| SearchPickStat {
            song_key: song_key.to_string(),
            satisfied: 0.0,
            skipped: 0.0,
            voters: 0,
            updated_at: now,
        });
        let age_ms = now.saturating_sub(entry.updated_at) as f64;
        let decay = (1.0 - age_ms / 2_419_200_000.0).max(0.15);
        entry.satisfied = entry.satisfied * decay + satisfied_delta;
        entry.skipped = entry.skipped * decay + skipped_delta;
        entry.voters = entry.voters.saturating_add(1);
        entry.updated_at = now;
        Ok(())
    }

    async fn search_picks_for_query(&self, query_key: &str, limit: usize) -> StoreResult<Vec<SearchPickStat>> {
        let m = self.m.lock().unwrap();
        let mut out: Vec<SearchPickStat> = m
            .search_picks
            .iter()
            .filter(|((qk, _), _)| qk == query_key)
            .map(|(_, st)| st.clone())
            .collect();
        out.sort_by(|a, b| b.satisfied.partial_cmp(&a.satisfied).unwrap_or(std::cmp::Ordering::Equal));
        out.truncate(limit);
        Ok(out)
    }

    async fn set_check_vote(&self, key: &str, voter: &Voter, vote: i8, now: u64) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        if !m.can_vote(voter) { return Err(StoreError("account removed".into())); }
        let pair = (key.to_owned(), voter.hash.clone());
        if vote == 0 {
            m.check_votes.remove(&pair);
        } else {
            m.check_votes.insert(pair, (vote, now));
        }
        Ok(())
    }

    async fn check_votes(&self, keys: &[String], voter: &Voter, since: u64) -> StoreResult<Vec<CheckVotes>> {
        let m = self.m.lock().unwrap();
        let mut rows = Vec::new();
        for key in keys {
            let mut row = CheckVotes { key: key.clone(), ..Default::default() };
            for ((k, hash), &(vote, ts)) in m.check_votes.range((key.clone(), String::new())..) {
                if k != key { break; }
                if ts < since { continue; }
                row.total += 1;
                row.score += i32::from(vote);
                if hash == &voter.hash { row.mine = vote; }
            }
            if row.total > 0 { rows.push(row); }
        }
        Ok(rows)
    }

    async fn set_community_like(
        &self,
        song_key: &str,
        track_json: &str,
        voter: &Voter,
        on: bool,
        now: u64,
    ) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        if !m.can_vote(voter) { return Ok(()); }
        if on {
            m.community_tracks.insert(song_key.to_string(), (track_json.to_string(), now));
            m.community_likes.insert((song_key.to_string(), voter.hash.clone()), now);
        } else {
            m.community_likes.remove(&(song_key.to_string(), voter.hash.clone()));
        }
        Ok(())
    }

    async fn sync_community_likes(
        &self,
        voter: &Voter,
        tracks: &[(String, String)],
        now: u64,
    ) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        if !m.can_vote(voter) { return Ok(()); }
        m.community_likes.retain(|(_, v), _| v != &voter.hash);
        for (song_key, track_json) in tracks {
            m.community_tracks.insert(song_key.clone(), (track_json.clone(), now));
            m.community_likes.insert((song_key.clone(), voter.hash.clone()), now);
        }
        Ok(())
    }

    async fn record_community_play(
        &self,
        song_key: &str,
        track_json: &str,
        voter: &Voter,
        day_bucket: u64,
        max_per_day: u32,
        now: u64,
    ) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        if !m.can_vote(voter) { return Ok(()); }
        m.community_tracks.insert(song_key.to_string(), (track_json.to_string(), now));
        let entry = m
            .community_plays
            .entry((song_key.to_string(), voter.hash.clone(), day_bucket))
            .or_insert((0, now));
        entry.0 = entry.0.saturating_add(1).min(max_per_day);
        entry.1 = now;
        Ok(())
    }

    async fn community_most_liked(&self, limit: usize) -> StoreResult<Vec<(String, u64)>> {
        let m = self.m.lock().unwrap();
        let mut counts: BTreeMap<&str, (u64, u64)> = BTreeMap::new();
        for ((k, _), &ts) in &m.community_likes {
            if m.unavailable_tracks.contains_key(k.as_str()) {
                continue;
            }
            let e = counts.entry(k.as_str()).or_insert((0, 0));
            e.0 += 1;
            e.1 = e.1.max(ts);
        }
        let mut ranked: Vec<(&str, u64, u64)> = counts.into_iter().map(|(k, (c, ts))| (k, c, ts)).collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)));
        Ok(ranked
            .into_iter()
            .filter_map(|(k, count, _)| m.community_tracks.get(k).map(|(j, _)| (j.clone(), count)))
            .take(limit)
            .collect())
    }

    async fn community_hot(&self, cutoff: u64, day: u64, limit: usize) -> StoreResult<Vec<(String, u64)>> {
        let m = self.m.lock().unwrap();
        let mut songs = BTreeMap::new();
        for ((key, voter, bucket), &(_, ts)) in &m.community_plays {
            if *bucket < day.saturating_sub(7) || m.unavailable_tracks.contains_key(key.as_str()) {
                continue;
            }
            let (listeners, baseline, last) = songs.entry(key).or_insert((std::collections::BTreeSet::new(), 0u64, 0u64));
            if ts >= cutoff {
                listeners.insert(voter);
                *last = (*last).max(ts);
            } else if *bucket < day {
                *baseline += 1;
            }
        }
        let mut ranked = Vec::new();
        for (key, (listeners, baseline, last)) in songs {
            let count = listeners.len() as u64;
            if count >= 2 && count * 14 > baseline {
                ranked.push((std::cmp::Reverse((count * 14 - baseline, count, last)), key));
            }
        }
        ranked.sort_unstable();
        Ok(ranked.into_iter().take(limit).filter_map(|(std::cmp::Reverse((_, count, _)), key)| {
            m.community_tracks.get(key).map(|(json, _)| (json.clone(), count))
        }).collect())
    }

    async fn community_most_played(&self, since_day: u64, limit: usize) -> StoreResult<Vec<(String, u64)>> {
        Ok(self.play_ranking(since_day, limit, false))
    }

    async fn community_artists(&self, since_day: u64, limit: usize) -> StoreResult<Vec<(String, u64)>> {
        Ok(self.play_ranking(since_day, limit, true))
    }

    async fn delete_community_for_voter(&self, voter_hash: &str) -> StoreResult<()> {
        let mut m = self.m.lock().unwrap();
        m.check_votes.retain(|(_, v), _| v != voter_hash);
        m.community_likes.retain(|(_, v), _| v != voter_hash);
        m.community_plays.retain(|(_, v, _), _| v != voter_hash);
        Ok(())
    }
}

impl MemStore {
    fn play_ranking(&self, since_day: u64, limit: usize, by_artist: bool) -> Vec<(String, u64)> {
        let m = self.m.lock().unwrap();
        let mut totals = BTreeMap::new();
        for ((key, _, day), &(count, ts)) in &m.community_plays {
            if *day < since_day || m.unavailable_tracks.contains_key(key) { continue; }
            let group = if by_artist {
                let Some((artist, _)) = key.split_once(':') else { continue };
                artist
            } else {
                key.as_str()
            };
            let row = totals.entry(group).or_insert((key, 0u64, 0));
            row.1 += u64::from(count);
            if ts > row.2 { row.0 = key; row.2 = ts; }
        }
        let mut rows: Vec<_> = totals.into_values().collect();
        rows.sort_by_key(|(_, count, ts)| std::cmp::Reverse((*count, *ts)));
        rows.into_iter().filter_map(|(k, count, _)| {
            m.community_tracks.get(k).map(|(j, _)| (j.clone(), count))
        }).take(limit).collect()
    }
}

#[derive(Default)]
pub struct MemBlobs {
    pub objects: Mutex<BTreeMap<String, (Vec<u8>, String)>>,
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
impl BlobStore for MemBlobs {
    async fn get(&self, key: &str) -> StoreResult<Option<(Vec<u8>, String)>> {
        Ok(self.objects.lock().unwrap().get(key).cloned())
    }
    async fn put(&self, key: &str, bytes: Vec<u8>, content_type: &str) -> StoreResult<()> {
        self.objects.lock().unwrap().insert(key.to_string(), (bytes, content_type.to_string()));
        Ok(())
    }
    async fn delete_prefix(&self, prefix: &str) -> StoreResult<()> {
        self.objects.lock().unwrap().retain(|k, _| !k.starts_with(prefix));
        Ok(())
    }
    async fn prefix_bytes(&self, prefix: &str) -> StoreResult<u64> {
        Ok(self.objects.lock().unwrap().iter().filter(|(k, _)| k.starts_with(prefix)).map(|(_, (b, _))| b.len() as u64).sum())
    }
}
