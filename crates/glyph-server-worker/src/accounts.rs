//! D1 / R2 implementations of the account storage seams.
//!
//! Every rule that must be atomic (handle uniqueness, last-writer-wins,
//! revision order) runs inside one D1 batch, which D1 executes as a single
//! transaction. Pushes send all items as one JSON parameter (`json_each`), so a
//! push costs a handful of queries no matter how many items it carries.

use async_trait::async_trait;
use glyph_server_core::accounts::store::{
    AccountStats, AccountStore, BlobStore, CheckVotes, Device, DiscoveryCandidate, FollowActivity, FollowRequest, Invite, Item, Login, Passkey, Profile, ProfileHit, PublicPlaylist, rank_profiles, rank_public, Share, StoreError,
    StoreResult, TasteMatch, User, UserSummary, Voter,
};
use glyph_server_core::accounts::{Entropy, STORAGE_LEASE_MS};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use worker::wasm_bindgen::JsValue;
use worker::{D1Database, D1PreparedStatement};

#[derive(Deserialize)]
struct ChartRow {
    track_json: String,
    total: u64,
}

impl D1Store {
    async fn play_ranking(&self, since_day: u64, limit: usize, artists: bool) -> StoreResult<Vec<(String, u64)>> {
        // availability::song_key is "artist:title". Aggregate before applying the limit.
        let group = if artists { "substr(p.song_key, 1, instr(p.song_key, ':') - 1)" } else { "p.song_key" };
        let rows = self.all::<ChartRow>(&format!(
            "SELECT t.track_json, SUM(p.play_count) AS total
             FROM community_plays p JOIN community_tracks t ON t.song_key = p.song_key
             LEFT JOIN unavailable_tracks u ON u.song_key = p.song_key
             WHERE u.song_key IS NULL AND p.day_bucket >= ?1
             GROUP BY {group} ORDER BY total DESC, MAX(p.updated_at) DESC, {group} LIMIT ?2"
        ), &[n(since_day), n(limit as u64)]).await?;
        Ok(rows.into_iter().map(|r| (r.track_json, r.total)).collect())
    }
}

// Bound D1 transfer and edit-distance work. Prefer exact and literal hits,
// then candidates sharing pieces of the longest word, even after a typo.
fn search_candidates(column: &str, query: &str, viewer: Option<&str>) -> (String, Vec<JsValue>) {
    let word = query.split(|c: char| !c.is_alphanumeric()).max_by_key(|w| w.chars().count()).unwrap_or("");
    let chars: Vec<char> = word.chars().collect();
    let mut args = vec![s(query)];
    let visible = if let Some(viewer) = viewer {
        args.push(s(viewer));
        "NOT EXISTS (SELECT 1 FROM blocked_pairs WHERE viewer = ?2 AND other = f.user_id)"
    } else {
        "NOT EXISTS (SELECT 1 FROM user_blocks WHERE blocker_id = f.user_id)"
    };
    let mut scores = Vec::new();
    if chars.len() >= 3 {
        let parts = if chars.len() >= 7 { 5 } else { 3 };
        for i in 0..parts {
            let fragment: String = chars[i * chars.len() / parts..(i + 1) * chars.len() / parts].iter().collect();
            args.push(s(&fragment));
            scores.push(format!("(instr({column}, ?{}) > 0)", args.len()));
        }
    }
    let score = if scores.is_empty() { "0".into() } else { scores.join(" + ") };
    let sql = format!("{visible}
        AND (instr({column}, ?1) > 0 OR ({score}) > 0)
        ORDER BY CASE WHEN {column} = ?1 THEN 10 WHEN instr({column}, ?1) = 1 THEN 9
        WHEN instr({column}, ?1) > 0 THEN 8 ELSE ({score}) END DESC");
    (sql, args)
}

fn err(_: worker::Error) -> StoreError {
    // Never forward D1 error texts (they can contain SQL / values).
    StoreError("d1 failed".into())
}

fn s(v: &str) -> JsValue {
    JsValue::from_str(v)
}
fn n(v: u64) -> JsValue {
    JsValue::from_f64(v as f64)
}
fn opt(v: &Option<String>) -> JsValue {
    v.as_deref().map(JsValue::from_str).unwrap_or(JsValue::NULL)
}

pub struct D1Store {
    pub db: D1Database,
    cached_device: std::cell::RefCell<Option<(String, Device)>>,
    cached_user: std::cell::RefCell<Option<User>>,
}

impl D1Store {
    pub fn new(db: D1Database) -> Self {
        Self { db, cached_device: std::cell::RefCell::new(None), cached_user: std::cell::RefCell::new(None) }
    }

    fn clear_cache(&self) {
        *self.cached_device.borrow_mut() = None;
        *self.cached_user.borrow_mut() = None;
    }

    fn stmt(&self, sql: &str, args: &[JsValue]) -> StoreResult<D1PreparedStatement> {
        self.db.prepare(sql).bind(args).map_err(err)
    }

    async fn first<T: DeserializeOwned>(&self, sql: &str, args: &[JsValue]) -> StoreResult<Option<T>> {
        self.stmt(sql, args)?.first::<T>(None).await.map_err(err)
    }

    async fn all<T: DeserializeOwned>(&self, sql: &str, args: &[JsValue]) -> StoreResult<Vec<T>> {
        self.stmt(sql, args)?.all().await.map_err(err)?.results::<T>().map_err(err)
    }

    async fn run(&self, sql: &str, args: &[JsValue]) -> StoreResult<usize> {
        self.clear_cache();
        let stmt = self.stmt(sql, args)?;
        let r = if sql.trim_start().starts_with("DELETE ") {
            stmt.run().await
        } else {
            super::storage::guarded(&self.db, 32*1024*1024, stmt.run()).await
        }.map_err(err)?;
        Ok(r.meta().map_err(err)?.and_then(|m| m.changes).unwrap_or(0))
    }

    /// Sign-in and session rows: small, and replaced or expired soon. They use
    /// the room the pressure guard always keeps free, so signing in takes one
    /// query instead of five, and a hiccup of D1 is tried again. Only for
    /// statements that may run twice.
    async fn run_session(&self, sql: &str, args: &[JsValue]) -> StoreResult<usize> {
        self.clear_cache();
        for wait_ms in [150u64, 500, 0] {
            match self.stmt(sql, args)?.run().await {
                Ok(r) => return Ok(changes(&r)),
                Err(e) if wait_ms > 0 && transient(&e) => worker::Delay::from(std::time::Duration::from_millis(wait_ms)).await,
                Err(e) => return Err(err(e)),
            }
        }
        Err(StoreError("d1 failed".into()))
    }

    async fn batch(&self, stmts: Vec<D1PreparedStatement>) -> StoreResult<Vec<worker::D1Result>> {
        self.clear_cache();
        super::storage::guarded(&self.db, 32*1024*1024, self.db.batch(stmts)).await.map_err(err)
    }
}

/// Worth asking again: not a rule of the schema, a broken statement or a used-up quota.
fn transient(e: &worker::Error) -> bool {
    let m = e.to_string().to_ascii_lowercase();
    !["constraint", "syntax", "no such", "type_error", "limit exceeded"].iter().any(|s| m.contains(s))
}

fn changes(r: &worker::D1Result) -> usize {
    r.meta().ok().flatten().and_then(|m| m.changes).unwrap_or(0)
}

#[derive(Deserialize)]
struct UserRow {
    id: String,
    handle: String,
    created_at: u64,
    device_limit: u8,
    device_limit_set: u8,
    rev: u64,
    purged_rev: u64,
    recovery_hash: String,
    handle_changed_at: u64,
    pw_salt: Option<String>,
    pw_hash: Option<String>,
}
impl From<UserRow> for User {
    fn from(r: UserRow) -> Self {
        User {
            id: r.id,
            handle: r.handle,
            created_at: r.created_at,
            device_limit: r.device_limit,
            device_limit_set: r.device_limit_set,
            rev: r.rev,
            purged_rev: r.purged_rev,
            recovery_hash: r.recovery_hash,
            handle_changed_at: r.handle_changed_at,
            pw_salt: r.pw_salt,
            pw_hash: r.pw_hash,
        }
    }
}

#[derive(Deserialize)]
struct PasskeyRow {
    cred_id: String,
    user_id: String,
    alg: i64,
    public_key: String,
    sign_count: u32,
    created_at: u64,
}

#[derive(Deserialize)]
struct DeviceRow {
    approximate_location: Option<String>,
    id: String,
    user_id: String,
    name: String,
    platform: String,
    created_at: u64,
    last_seen: u64,
    access_hash: String,
    access_exp: u64,
    refresh_hash: String,
    refresh_exp: u64,
    #[serde(default)]
    ip_hash: Option<String>,
    #[serde(default)]
    hw_hash: Option<String>,
    #[serde(default)]
    app_version: Option<String>,
    #[serde(default = "music_service")]
    service: String,
}
fn music_service() -> String {
    "music".into()
}
impl From<DeviceRow> for Device {
    fn from(r: DeviceRow) -> Self {
        Device {
            approximate_location: r.approximate_location,
            id: r.id,
            user_id: r.user_id,
            name: r.name,
            platform: r.platform,
            created_at: r.created_at,
            last_seen: r.last_seen,
            access_hash: r.access_hash,
            access_exp: r.access_exp,
            refresh_hash: r.refresh_hash,
            ip_hash: r.ip_hash,
            hw_hash: r.hw_hash,
            app_version: r.app_version,
            service: r.service,
            refresh_exp: r.refresh_exp,
        }
    }
}

#[derive(Deserialize)]
struct LoginRow {
    id: String,
    poll_hash: String,
    user_code: String,
    device_name: String,
    platform: String,
    challenge: Option<String>,
    pending_handle: Option<String>,
    pending_user_id: Option<String>,
    user_id: Option<String>,
    page_hash: Option<String>,
    expires: u64,
    link: u8,
}

#[derive(Deserialize)]
struct ItemRow {
    kind: String,
    key: String,
    value: Option<String>,
    updated_at: u64,
    device_id: String,
    deleted: u8,
    rev: u64,
}
impl From<ItemRow> for Item {
    fn from(r: ItemRow) -> Self {
        Item { kind: r.kind, key: r.key, value: r.value, updated_at: r.updated_at, device_id: r.device_id, deleted: r.deleted != 0, rev: r.rev }
    }
}

#[derive(Deserialize)]
struct InviteRow {
    code: String,
    owner_id: String,
    playlist_id: String,
    invitee_id: Option<String>,
    name: String,
    created_at: u64,
}
impl From<InviteRow> for Invite {
    fn from(r: InviteRow) -> Self {
        Invite { code: r.code, owner_id: r.owner_id, playlist_id: r.playlist_id, invitee_id: r.invitee_id, name: r.name, created_at: r.created_at }
    }
}

#[derive(Deserialize)]
struct RevRow {
    rev: u64,
}

/// `device_limit` is the limit in force: the account's own one, else the
/// operator default from `settings`, else store::DEFAULT_DEVICE_LIMIT (5).
const USER_COLS: &str = "id, handle, created_at,
    COALESCE(NULLIF(device_limit, 0), (SELECT CAST(value AS INTEGER) FROM settings WHERE key = 'default_device_limit'), 5) AS device_limit,
    device_limit AS device_limit_set, rev, purged_rev, recovery_hash, handle_changed_at, pw_salt, pw_hash";
const DEVICE_COLS: &str = "id, user_id, name, platform, created_at, last_seen, access_hash, access_exp, refresh_hash, refresh_exp, approximate_location, ip_hash, hw_hash, app_version, service";
const ITEM_COLS: &str = "kind, key, value, updated_at, device_id, deleted, rev";

#[async_trait(?Send)]
impl AccountStore for D1Store {
    async fn user(&self, id: &str) -> StoreResult<Option<User>> {
        if let Some(u) = self.cached_user.borrow().as_ref().filter(|u| u.id == id) {
            return Ok(Some(u.clone()));
        }
        let u: Option<User> = self.first::<UserRow>(&format!("SELECT {USER_COLS} FROM users WHERE id = ?1"), &[s(id)]).await?.map(Into::into);
        if let Some(u) = &u {
            *self.cached_user.borrow_mut() = Some(u.clone());
        }
        Ok(u)
    }

    async fn user_by_handle(&self, handle: &str) -> StoreResult<Option<User>> {
        Ok(self.first::<UserRow>(&format!("SELECT {USER_COLS} FROM users WHERE handle = ?1"), &[s(handle)]).await?.map(Into::into))
    }

    async fn handle_free(&self, handle: &str, now: u64) -> StoreResult<bool> {
        #[derive(Deserialize)]
        struct C {
            c: u64,
        }
        let c = self
            .first::<C>(
                "SELECT (SELECT count(*) FROM users WHERE handle = ?1) + (SELECT count(*) FROM handle_holds WHERE handle = ?1 AND until > ?2) AS c",
                &[s(handle), n(now)],
            )
            .await?;
        Ok(c.map_or(0, |c| c.c) == 0)
    }

    async fn create_user(&self, u: &User, p: Option<&Passkey>, now: u64) -> StoreResult<bool> {
        let mut stmts = vec![
            self.stmt("DELETE FROM handle_holds WHERE handle = ?1 AND until <= ?2", &[s(&u.handle), n(now)])?,
            self.stmt(
                "INSERT OR IGNORE INTO users (id, handle, created_at, device_limit, rev, purged_rev, recovery_hash, handle_changed_at, pw_salt, pw_hash)
                 SELECT ?1, ?2, ?3, ?4, 0, 0, ?5, 0, ?6, ?7 WHERE NOT EXISTS (SELECT 1 FROM handle_holds WHERE handle = ?2)",
                &[s(&u.id), s(&u.handle), n(u.created_at), n(u.device_limit_set as u64), s(&u.recovery_hash), opt(&u.pw_salt), opt(&u.pw_hash)],
            )?,
        ];
        if let Some(p) = p {
            stmts.push(self.stmt(
                "INSERT INTO passkeys (cred_id, user_id, alg, public_key, sign_count, created_at)
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6 WHERE EXISTS (SELECT 1 FROM users WHERE id = ?2 AND handle = ?7)",
                &[s(&p.cred_id), s(&p.user_id), JsValue::from_f64(p.alg as f64), s(&p.public_key), n(p.sign_count as u64), n(p.created_at), s(&u.handle)],
            )?);
        }
        let r = self.batch(stmts).await?;
        Ok(r.get(1).map(changes).unwrap_or(0) == 1)
    }

    async fn set_password(&self, user_id: &str, salt: &str, hash: &str) -> StoreResult<()> {
        self.run("UPDATE users SET pw_salt = ?1, pw_hash = ?2 WHERE id = ?3", &[s(salt), s(hash), s(user_id)]).await.map(|_| ())
    }

    async fn change_handle(&self, user_id: &str, new: &str, now: u64, hold_until: u64) -> StoreResult<bool> {
        let Some(old) = self.user(user_id).await? else { return Ok(false) };
        let r = self
            .batch(vec![
                self.stmt("DELETE FROM handle_holds WHERE handle = ?1 AND until <= ?2", &[s(new), n(now)])?,
                self.stmt(
                    "UPDATE OR IGNORE users SET handle = ?1, handle_changed_at = ?2
                     WHERE id = ?3 AND NOT EXISTS (SELECT 1 FROM handle_holds WHERE handle = ?1)",
                    &[s(new), n(now), s(user_id)],
                )?,
                self.stmt(
                    "INSERT OR REPLACE INTO handle_holds (handle, until)
                     SELECT ?1, ?2 WHERE EXISTS (SELECT 1 FROM users WHERE id = ?3 AND handle = ?4)",
                    &[s(&old.handle), n(hold_until), s(user_id), s(new)],
                )?,
            ])
            .await?;
        Ok(r.get(1).map(changes).unwrap_or(0) == 1)
    }

    async fn set_device_limit(&self, user_id: &str, limit: u8) -> StoreResult<()> {
        self.run("UPDATE users SET device_limit = ?1 WHERE id = ?2", &[n(limit as u64), s(user_id)]).await.map(|_| ())
    }

    async fn default_device_limit(&self) -> StoreResult<u8> {
        #[derive(Deserialize)]
        struct V {
            v: u8,
        }
        let row = self.first::<V>("SELECT CAST(value AS INTEGER) AS v FROM settings WHERE key = 'default_device_limit'", &[]).await?;
        Ok(row.map_or(glyph_server_core::accounts::store::DEFAULT_DEVICE_LIMIT, |r| r.v))
    }

    async fn set_default_device_limit(&self, limit: u8) -> StoreResult<()> {
        self.run(
            "INSERT INTO settings (key, value) VALUES ('default_device_limit', ?1) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            &[s(&limit.to_string())],
        )
        .await
        .map(|_| ())
    }

    async fn admins(&self) -> StoreResult<Vec<String>> {
        #[derive(Deserialize)]
        struct V {
            value: String,
        }
        let row = self.first::<V>("SELECT value FROM settings WHERE key = 'admins'", &[]).await?;
        Ok(row.and_then(|r| serde_json::from_str(&r.value).ok()).unwrap_or_default())
    }

    async fn set_admins(&self, ids: &[String]) -> StoreResult<()> {
        let value = serde_json::to_string(ids).map_err(|e| StoreError(e.to_string()))?;
        self.run(
            "INSERT INTO settings (key, value) VALUES ('admins',
             (SELECT json_group_array(value) FROM json_each(?1) WHERE value IN (SELECT id FROM users)))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            &[s(&value)],
        )
        .await
        .map(|_| ())
    }

    async fn set_recovery(&self, user_id: &str, hash: &str) -> StoreResult<()> {
        self.run("UPDATE users SET recovery_hash = ?1 WHERE id = ?2", &[s(hash), s(user_id)]).await.map(|_| ())
    }

    async fn delete_user(&self, user_id: &str, hold_until: u64) -> StoreResult<()> {
        let id = s(user_id);
        let voter = s(&glyph_server_core::artist::account_voter_hash(user_id));
        let by_id = |sql| self.stmt(sql, std::slice::from_ref(&id));
        let by_voter = |sql| self.stmt(sql, std::slice::from_ref(&voter));
        self.batch(vec![
            self.stmt("INSERT OR REPLACE INTO handle_holds (handle, until) SELECT handle, ?2 FROM users WHERE id = ?1", &[id.clone(), n(hold_until)])?,
            by_id("DELETE FROM passkeys WHERE user_id = ?1")?,
            by_id("DELETE FROM devices WHERE user_id = ?1")?,
            by_id("DELETE FROM sync_items WHERE user_id = ?1")?,
            by_id("DELETE FROM mcp_mailbox WHERE scope = '_pair' AND key IN
                   (SELECT id FROM logins WHERE user_id = ?1 OR pending_user_id = ?1)")?,
            by_id("DELETE FROM logins WHERE user_id = ?1 OR pending_user_id = ?1")?,
            by_id("DELETE FROM shares WHERE owner_id = ?1")?,
            by_id("DELETE FROM profiles WHERE user_id = ?1")?,
            by_id("DELETE FROM playlist_members WHERE owner_id = ?1 OR member_id = ?1")?,
            by_id("DELETE FROM playlist_invites WHERE owner_id = ?1 OR invitee_id = ?1")?,
            by_id("DELETE FROM playlist_saves WHERE user_id = ?1")?,
            by_id("DELETE FROM playlist_saves WHERE source GLOB 'glyph:' || ?1 || ':*'")?,
            by_id("DELETE FROM public_playlists WHERE owner_id = ?1")?,
            by_id("DELETE FROM user_follows WHERE follower_id = ?1 OR followee_id = ?1")?,
            by_id("DELETE FROM user_follow_requests WHERE requester_id = ?1 OR target_id = ?1")?,
            by_voter("DELETE FROM artist_follows WHERE voter_hash = ?1")?,
            by_voter("DELETE FROM playlist_check_votes WHERE voter_hash = ?1")?,
            by_voter("DELETE FROM community_likes WHERE voter_hash = ?1")?,
            by_voter("DELETE FROM community_plays WHERE voter_hash = ?1")?,
            by_id("UPDATE settings SET value = (SELECT json_group_array(j.value)
                   FROM json_each(settings.value) AS j WHERE j.value <> ?1) WHERE key = 'admins'")?,
            by_id("DELETE FROM mcp_mailbox WHERE scope IN (?1, 'mcp_sess:' || ?1, 'plugins:' || ?1,
                   'plugin_blob:' || ?1, 'playback:' || ?1)")?,
            by_id("DELETE FROM mcp_mailbox WHERE key = ?1 AND scope IN
                   ('profile_now', '_mcp_access', '_companion_block', '_supporter_total', '_jam_host')")?,
            by_id("DELETE FROM mcp_mailbox WHERE scope = '_remember' AND value = ?1")?,
            by_id("DELETE FROM mcp_mailbox WHERE scope IN ('_prev_access', '_prev_refresh', '_ws_ticket')
                   AND instr(value, ?1 || ':') = 1")?,
            // Legacy MCP tokens store a bare id instead of JSON.
            by_id("DELETE FROM mcp_mailbox WHERE scope IN ('_mcp_auth', '_mcp_code', '_mcp_token', '_mcp_refresh')
                   AND CASE WHEN json_valid(value) THEN json_extract(value, '$.user_id') ELSE value END = ?1")?,
            by_id("UPDATE mcp_mailbox SET value = json_remove(value, '$.redeemed_by') WHERE scope = '_supporter_tx'
                   AND CASE WHEN json_valid(value) THEN json_extract(value, '$.redeemed_by') END = ?1")?,
            by_id("DELETE FROM mcp_mailbox WHERE scope IN (SELECT scope FROM mcp_mailbox
                   WHERE scope GLOB '_jam:*' AND key = 'meta'
                   AND CASE WHEN json_valid(value) THEN json_extract(value, '$.host_id') END = ?1)")?,
            by_id("DELETE FROM mcp_mailbox WHERE scope GLOB '_jam:*' AND (
                   key IN ('ban:' || ?1, 'deny:' || ?1)
                   OR ((key GLOB 'member:*' OR key GLOB 'knock:*')
                       AND CASE WHEN json_valid(value) THEN json_extract(value, '$.id') END = ?1)
                   OR (key GLOB 'op:*' AND CASE WHEN json_valid(value) THEN json_extract(value, '$.from') END
                       = (SELECT handle FROM users WHERE id = ?1)))")?,
            // Foreign keys cascade to user_blocks and plugin_downloads.
            by_id("DELETE FROM users WHERE id = ?1")?,
        ])
        .await
        .map(|_| ())
    }

    async fn passkey(&self, cred_id: &str) -> StoreResult<Option<Passkey>> {
        let r = self
            .first::<PasskeyRow>("SELECT cred_id, user_id, alg, public_key, sign_count, created_at FROM passkeys WHERE cred_id = ?1", &[s(cred_id)])
            .await?;
        Ok(r.map(|r| Passkey { cred_id: r.cred_id, user_id: r.user_id, alg: r.alg, public_key: r.public_key, sign_count: r.sign_count, created_at: r.created_at }))
    }

    async fn add_passkey(&self, p: &Passkey) -> StoreResult<()> {
        self.run(
            "INSERT INTO passkeys (cred_id, user_id, alg, public_key, sign_count, created_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6 WHERE EXISTS (SELECT 1 FROM users WHERE id = ?2)",
            &[s(&p.cred_id), s(&p.user_id), JsValue::from_f64(p.alg as f64), s(&p.public_key), n(p.sign_count as u64), n(p.created_at)],
        )
        .await
        .map(|_| ())
    }

    async fn set_sign_count(&self, cred_id: &str, count: u32) -> StoreResult<()> {
        self.run("UPDATE passkeys SET sign_count = ?1 WHERE cred_id = ?2", &[n(count as u64), s(cred_id)]).await.map(|_| ())
    }

    async fn put_login(&self, l: &Login) -> StoreResult<()> {
        // Expired sign-ins are removed by the scheduled run (`storage::maintain`).
        self.run_session(
                "INSERT OR REPLACE INTO logins (id, poll_hash, user_code, device_name, platform, challenge, pending_handle, pending_user_id, user_id, page_hash, expires, link)
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12
                 WHERE (?9 IS NULL OR EXISTS (SELECT 1 FROM users WHERE id = ?9))
                 AND (?12 = 0 OR EXISTS (SELECT 1 FROM users WHERE id = ?8))",
                &[
                    s(&l.id),
                    s(&l.poll_hash),
                    s(&l.user_code),
                    s(&l.device_name),
                    s(&l.platform),
                    opt(&l.challenge),
                    opt(&l.pending_handle),
                    opt(&l.pending_user_id),
                    opt(&l.user_id),
                    opt(&l.page_hash),
                    n(l.expires),
                    n(l.link as u64),
                ],
            )
        .await
        .map(|_| ())
    }

    async fn login(&self, id: &str) -> StoreResult<Option<Login>> {
        self.login_where("id", id).await
    }

    async fn login_by_code(&self, user_code: &str) -> StoreResult<Option<Login>> {
        self.login_where("user_code", user_code).await
    }

    async fn claim_login(&self, login: &Login) -> StoreResult<bool> {
        self.run_session("DELETE FROM logins WHERE id=?1 AND poll_hash=?2 AND user_id=?3",
            &[s(&login.id), s(&login.poll_hash), opt(&login.user_id)]).await.map(|n| n == 1)
    }
    async fn insert_supporter_claim(&self, tx: (&str, &str, &str, u64), code: (&str, &str, &str, u64)) -> StoreResult<bool> {
        self.run("INSERT INTO mcp_mailbox(scope,key,value,expires)
                  SELECT * FROM (SELECT ?1,?2,?3,?4 UNION ALL SELECT ?5,?6,?7,?8)
                  WHERE NOT EXISTS (SELECT 1 FROM mcp_mailbox WHERE (scope=?1 AND key=?2) OR (scope=?5 AND key=?6))",
            &[s(tx.0), s(tx.1), s(tx.2), n(tx.3), s(code.0), s(code.1), s(code.2), n(code.3)]).await.map(|n| n == 2)
    }
    async fn consume_entry(&self, scope: &str, key: &str, expected: &str) -> StoreResult<bool> {
        self.run("DELETE FROM mcp_mailbox WHERE scope=?1 AND key=?2 AND value=?3",
            &[s(scope), s(key), s(expected)]).await.map(|n| n == 1)
    }
    async fn reserve_storage(&self, user: &str, owner: &str, now: u64) -> StoreResult<bool> {
        self.run("INSERT INTO mcp_mailbox(scope,key,value,expires)
                  SELECT 'storage_write',?1,?2,?3 WHERE EXISTS (SELECT 1 FROM users WHERE id = ?1)
                  ON CONFLICT(scope,key) DO UPDATE SET value=excluded.value, expires=excluded.expires
                  WHERE mcp_mailbox.expires <= ?4", &[s(user), s(owner), n(now + STORAGE_LEASE_MS), n(now)]).await.map(|n| n == 1)
    }
    async fn delete_login(&self, id: &str) -> StoreResult<()> {
        self.run_session("DELETE FROM logins WHERE id = ?1", &[s(id)]).await.map(|_| ())
    }

    async fn devices(&self, user_id: &str) -> StoreResult<Vec<Device>> {
        Ok(self
            .all::<DeviceRow>(&format!("SELECT {DEVICE_COLS} FROM devices WHERE user_id = ?1 ORDER BY created_at"), &[s(user_id)])
            .await?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    async fn device_by_access(&self, hash: &str) -> StoreResult<Option<Device>> {
        if let Some((_, d)) = self.cached_device.borrow().as_ref().filter(|(h, _)| h == hash) {
            return Ok(Some(d.clone()));
        }
        let h = s(hash);
        let r = self.db.batch(vec![
            self.stmt(&format!("SELECT {DEVICE_COLS} FROM devices WHERE access_hash = ?1"), &[h.clone()])?,
            self.stmt(&format!("SELECT {USER_COLS} FROM users WHERE id = (SELECT user_id FROM devices WHERE access_hash = ?1)"), &[h])?,
        ]).await.map_err(err)?;
        let d: Option<Device> = r.first().and_then(|x| x.results::<DeviceRow>().ok()).and_then(|mut v| v.pop()).map(Into::into);
        let u: Option<User> = r.get(1).and_then(|x| x.results::<UserRow>().ok()).and_then(|mut v| v.pop()).map(Into::into);
        if let Some(d) = &d {
            *self.cached_device.borrow_mut() = Some((hash.to_string(), d.clone()));
        }
        if let Some(u) = u {
            *self.cached_user.borrow_mut() = Some(u);
        }
        Ok(d)
    }

    async fn device_by_refresh(&self, hash: &str) -> StoreResult<Option<Device>> {
        Ok(self.first::<DeviceRow>(&format!("SELECT {DEVICE_COLS} FROM devices WHERE refresh_hash = ?1"), &[s(hash)]).await?.map(Into::into))
    }

    async fn put_device(&self, d: &Device) -> StoreResult<()> {
        self.run_session(
            &format!("UPDATE devices SET ({DEVICE_COLS}) = (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15) WHERE id=?1 AND user_id=?2"),
            &[
                s(&d.id),
                s(&d.user_id),
                s(&d.name),
                s(&d.platform),
                n(d.created_at),
                n(d.last_seen),
                s(&d.access_hash),
                n(d.access_exp),
                s(&d.refresh_hash),
                n(d.refresh_exp),
                opt(&d.approximate_location),
                opt(&d.ip_hash),
                opt(&d.hw_hash),
                opt(&d.app_version),
                s(&d.service),
            ],
        )
        .await
        .map(|_| ())
    }

    async fn add_device(&self, d: &Device, limit: Option<u8>) -> StoreResult<bool> {
        // One statement: the count and the insert cannot interleave with another sign-in.
        // All service labels count; no limit is a limit nobody reaches.
        let limit = limit.map_or(1_000_000, u64::from);
        let added = self.run_session(
            &format!(
                "INSERT INTO devices ({DEVICE_COLS}) SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15
                 WHERE EXISTS (SELECT 1 FROM users WHERE id = ?2)
                 AND (SELECT COUNT(*) FROM devices WHERE user_id = ?2) < ?16"
            ),
            &[
                s(&d.id),
                s(&d.user_id),
                s(&d.name),
                s(&d.platform),
                n(d.created_at),
                n(d.last_seen),
                s(&d.access_hash),
                n(d.access_exp),
                s(&d.refresh_hash),
                n(d.refresh_exp),
                opt(&d.approximate_location),
                opt(&d.ip_hash),
                opt(&d.hw_hash),
                opt(&d.app_version),
                s(&d.service),
                n(limit),
            ],
        )
        .await;
        if matches!(added, Ok(1)) {
            return Ok(true);
        }
        // A first try may have been stored although its answer got lost.
        #[derive(Deserialize)]
        struct Row {
            #[allow(dead_code)]
            id: String,
        }
        let stored = self.first::<Row>("SELECT id FROM devices WHERE id = ?1 AND access_hash = ?2", &[s(&d.id), s(&d.access_hash)]).await?.is_some();
        if stored { Ok(true) } else { added.map(|_| false) }
    }

    async fn touch_device(&self, id: &str, last_seen: u64, approximate_location: Option<&str>) -> StoreResult<()> {
        self.stmt("UPDATE devices SET last_seen = ?1, approximate_location = COALESCE(?3, approximate_location) WHERE id = ?2", &[n(last_seen), s(id), opt(&approximate_location.map(str::to_string))])?
            .run().await.map_err(err).map(|_| ())
    }

    async fn delete_device(&self, user_id: &str, id: &str) -> StoreResult<bool> {
        Ok(self.run("DELETE FROM devices WHERE id = ?1 AND user_id = ?2", &[s(id), s(user_id)]).await? > 0)
    }

    async fn delete_user_devices(&self, user_id: &str) -> StoreResult<()> {
        self.run("DELETE FROM devices WHERE user_id = ?1", &[s(user_id)]).await?;
        Ok(())
    }

    async fn mark_device(&self, id: &str, ip_hash: Option<&str>, hw_hash: Option<&str>, app_version: Option<&str>) -> StoreResult<()> {
        let o = |v: Option<&str>| opt(&v.map(str::to_string));
        // Fixed-row update (no storage growth): bypass `storage::guarded` and keep per-request auth cache intact.
        self.stmt(
            "UPDATE devices SET ip_hash = COALESCE(?2, ip_hash), hw_hash = COALESCE(?3, hw_hash), app_version = COALESCE(?4, app_version) WHERE id = ?1",
            &[s(id), o(ip_hash), o(hw_hash), o(app_version)],
        )?
        .run()
        .await
        .map_err(err)
        .map(|_| ())
    }

    async fn account_stats(&self, now: u64) -> StoreResult<Option<AccountStats>> {
        let day = 86_400_000u64;
        let active = "SELECT COUNT(DISTINCT user_id) FROM devices WHERE last_seen >= ";
        let row: Option<AccountStats> = self
            .first(
                &format!(
                    "SELECT (SELECT COUNT(*) FROM users) AS accounts, (SELECT COUNT(*) FROM devices) AS devices,
                     ({active}?1) AS active_1d, ({active}?2) AS active_7d, ({active}?3) AS active_30d"
                ),
                &[n(now.saturating_sub(day)), n(now.saturating_sub(7 * day)), n(now.saturating_sub(30 * day))],
            )
            .await?;
        Ok(row)
    }

    async fn user_count(&self) -> StoreResult<u64> {
        #[derive(Deserialize)]
        struct C {
            c: u64,
        }
        Ok(self.first::<C>("SELECT COUNT(*) AS c FROM users", &[]).await?.map_or(0, |r| r.c))
    }

    async fn list_users(&self, limit: u32, offset: u32, query: Option<&str>) -> StoreResult<(Vec<UserSummary>, u64)> {
        #[derive(Deserialize)]
        struct C {
            c: u64,
        }
        #[derive(Deserialize)]
        struct Row {
            id: String,
            handle: String,
            created_at: u64,
            device_limit: u8,
            device_limit_set: u8,
            devices: u64,
            last_seen: Option<u64>,
            sync_bytes: Option<f64>,
            avatar: Option<String>,
            banner: Option<String>,
        }
        let q = query
            .map(|v| v.trim().trim_start_matches('@').to_ascii_lowercase())
            .filter(|v| !v.is_empty());
        let select_cols = "u.id, u.handle, u.created_at,
            COALESCE(NULLIF(u.device_limit, 0), (SELECT CAST(value AS INTEGER) FROM settings WHERE key = 'default_device_limit'), 5) AS device_limit,
            u.device_limit AS device_limit_set,
            (SELECT COUNT(*) FROM devices d WHERE d.user_id = u.id) AS devices,
            NULLIF(MAX(u.removed_device_last_seen,
                COALESCE((SELECT MAX(d.last_seen) FROM devices d WHERE d.user_id = u.id), 0)), 0) AS last_seen,
            (SELECT SUM(LENGTH(CAST(si.value AS BLOB))) FROM sync_items si WHERE si.user_id = u.id AND si.deleted = 0) AS sync_bytes,
            p.avatar AS avatar,
            p.banner AS banner";
        let (count_stmt, list_stmt) = match q {
            Some(needle) => {
                let escaped = needle.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
                let pattern = format!("%{escaped}%");
                (
                    self.stmt("SELECT COUNT(*) AS c FROM users WHERE handle LIKE ?1 ESCAPE '\\'", &[s(&pattern)])?,
                    self.stmt(
                        &format!("SELECT {select_cols} FROM users u LEFT JOIN profiles p ON p.user_id = u.id WHERE u.handle LIKE ?1 ESCAPE '\\' ORDER BY u.created_at DESC, u.id ASC LIMIT ?2 OFFSET ?3"),
                        &[s(&pattern), n(limit as u64), n(offset as u64)],
                    )?,
                )
            }
            None => (
                self.stmt("SELECT COUNT(*) AS c FROM users", &[])?,
                self.stmt(
                    &format!("SELECT {select_cols} FROM users u LEFT JOIN profiles p ON p.user_id = u.id ORDER BY u.created_at DESC, u.id ASC LIMIT ?1 OFFSET ?2"),
                    &[n(limit as u64), n(offset as u64)],
                )?,
            ),
        };
        let results = self.db.batch(vec![count_stmt, list_stmt]).await.map_err(err)?;
        let total = results
            .first()
            .and_then(|r| r.results::<C>().ok())
            .and_then(|mut v| v.pop())
            .map_or(0, |r| r.c);
        let rows: Vec<Row> = results
            .get(1)
            .map(|r| r.results::<Row>())
            .transpose()
            .map_err(err)?
            .unwrap_or_default();
        let out = rows
            .into_iter()
            .map(|r| UserSummary {
                id: r.id,
                handle: r.handle,
                created_at: r.created_at,
                device_limit: r.device_limit,
                device_limit_set: r.device_limit_set,
                devices: r.devices,
                last_seen: r.last_seen,
                sync_bytes: r.sync_bytes.unwrap_or(0.0) as u64,
                avatar: r.avatar,
                banner: r.banner,
            })
            .collect();
        Ok((out, total))
    }

    async fn item_bytes(&self, user_id: &str) -> StoreResult<u64> {
        #[derive(Deserialize)]
        struct B {
            b: Option<f64>,
        }
        let row = self.first::<B>("SELECT COALESCE(SUM(LENGTH(CAST(value AS BLOB))), 0) +
            (SELECT COALESCE(SUM(LENGTH(value)), 0) FROM mcp_mailbox WHERE scope = 'plugin_blob:' || ?1) AS b
            FROM sync_items WHERE user_id = ?1 AND deleted = 0", &[s(user_id)]).await?;
        Ok(row.and_then(|r| r.b).unwrap_or(0.0) as u64)
    }

    async fn push_items(&self, user_id: &str, items: &[Item]) -> StoreResult<(Vec<bool>, u64)> {
        let count = items.len() as u64;
        let payload: Vec<serde_json::Value> = items
            .iter()
            .map(|i| {
                serde_json::json!({
                    "kind": i.kind, "key": i.key, "value": i.value, "updated_at": i.updated_at,
                    "device_id": i.device_id, "deleted": if i.deleted { 1 } else { 0 }, "base_rev": i.rev,
                })
            })
            .collect();
        let json = serde_json::Value::Array(payload).to_string();
        let uid = s(user_id);
        let r = self
            .batch(vec![
                self.stmt("UPDATE users SET rev = rev + ?2 WHERE id = ?1", &[uid.clone(), n(count)])?,
                // Revision of item i = (rev after the reservation) - count + i + 1.
                self.stmt(
                    "INSERT INTO sync_items (user_id, kind, key, value, updated_at, device_id, deleted, rev)
                     SELECT ?1, j.value ->> 'kind', j.value ->> 'key', j.value ->> 'value', j.value ->> 'updated_at',
                            j.value ->> 'device_id', j.value ->> 'deleted',
                            (SELECT rev FROM users WHERE id = ?1) - ?2 + j.key + 1
                     FROM json_each(?3) AS j WHERE true
                     ON CONFLICT (user_id, kind, key) DO UPDATE SET
                       value = excluded.value, updated_at = excluded.updated_at, device_id = excluded.device_id,
                       deleted = excluded.deleted, rev = excluded.rev
                     WHERE (excluded.updated_at > sync_items.updated_at
                        OR (excluded.updated_at = sync_items.updated_at AND excluded.device_id > sync_items.device_id))
                       AND (excluded.kind NOT IN ('playlist', 'sealed_playlist') OR sync_items.rev = (
                         SELECT j.value ->> 'base_rev' FROM json_each(?3) AS j
                         WHERE j.value ->> 'kind' = excluded.kind AND j.value ->> 'key' = excluded.key LIMIT 1))
                     RETURNING rev",
                    &[uid.clone(), n(count), s(&json)],
                )?,
                self.stmt("SELECT rev FROM users WHERE id = ?1", &[uid])?,
            ])
            .await?;
        let rev = r.get(2).and_then(|x| x.results::<RevRow>().ok()).and_then(|v| v.into_iter().next()).map(|r| r.rev).ok_or_else(|| StoreError("no such user".into()))?;
        let base = rev - count;
        let mut accepted = vec![false; items.len()];
        for row in r.get(1).map(|x| x.results::<RevRow>()).transpose().map_err(err)?.unwrap_or_default() {
            if let Some(slot) = row.rev.checked_sub(base + 1).and_then(|i| accepted.get_mut(i as usize)) {
                *slot = true;
            }
        }
        Ok((accepted, rev))
    }

    async fn items(&self, user_id: &str, keys: &[(String, String)]) -> StoreResult<Vec<Item>> {
        let json = serde_json::to_string(keys).unwrap_or_else(|_| "[]".into());
        Ok(self
            .all::<ItemRow>(
                &format!(
                    "SELECT {ITEM_COLS} FROM sync_items WHERE user_id = ?1
                     AND (kind, key) IN (SELECT j.value ->> 0, j.value ->> 1 FROM json_each(?2) AS j)"
                ),
                &[s(user_id), s(&json)],
            )
            .await?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    async fn items_since(&self, user_id: &str, since: u64, limit: u32) -> StoreResult<Vec<Item>> {
        Ok(self
            .all::<ItemRow>(
                &format!("SELECT {ITEM_COLS} FROM sync_items WHERE user_id = ?1 AND rev > ?2 ORDER BY rev LIMIT ?3"),
                &[s(user_id), n(since), n(limit as u64)],
            )
            .await?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    async fn purge_tombstones(&self, user_id: &str, before: u64) -> StoreResult<()> {
        let (uid, b) = (s(user_id), n(before));
        self.db.batch(vec![
            self.stmt(
                "UPDATE users SET purged_rev = max(purged_rev, coalesce(
                   (SELECT max(rev) FROM sync_items WHERE user_id = ?1 AND deleted = 1 AND updated_at < ?2), 0))
                 WHERE id = ?1 AND EXISTS (SELECT 1 FROM sync_items WHERE user_id = ?1 AND deleted = 1 AND updated_at < ?2)",
                &[uid.clone(), b.clone()],
            )?,
            self.stmt("DELETE FROM sync_items WHERE user_id = ?1 AND deleted = 1 AND updated_at < ?2", &[uid, b])?,
        ])
        .await
        .map_err(err)
        .map(|_| ())
    }

    async fn put_share(&self, sh: &Share) -> StoreResult<()> {
        self.run(
            "INSERT OR REPLACE INTO shares (id, owner_id, code, name, songs, kind, created_at, cover, color)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9 WHERE EXISTS (SELECT 1 FROM users WHERE id = ?2)",
            &[s(&sh.id), s(&sh.owner_id), s(&sh.code), s(&sh.name), n(sh.songs as u64), s(&sh.kind), n(sh.created_at), opt(&sh.cover), opt(&sh.color)],
        )
        .await
        .map(|_| ())
    }

    async fn profile(&self, user_id: &str) -> StoreResult<Option<Profile>> {
        #[derive(Deserialize)]
        struct Row {
            public: u8,
            show_recent: u8,
            playlists: String,
            avatar: Option<String>,
            banner: Option<String>,
            recent: Option<String>,
            #[serde(default)]
            show_top: u8,
            #[serde(default)]
            top: Option<String>,
            #[serde(default)]
            badges: Option<String>,
            #[serde(default)]
            links: Option<String>,
            #[serde(default)]
            color: Option<String>,
            #[serde(default)]
            show_now: u8,
            #[serde(default)]
            show_artists: u8,
            display_name: Option<String>,
            setup_done: u8,
            taste_match: TasteMatch,
            #[serde(default)]
            follow_requests: u8,
            #[serde(default)]
            artists: Option<String>,
            #[serde(default)]
            sections: Option<String>,
            updated_at: u64,
        }
        let r = self
            .first::<Row>("SELECT public, show_recent, playlists, avatar, banner, recent, show_top, top, badges, links, color, show_now, show_artists, artists, sections, updated_at, taste_match, display_name, setup_done, follow_requests FROM profiles WHERE user_id = ?1", &[s(user_id)])
            .await?;
        Ok(r.map(|r| Profile {
            public: r.public != 0,
            show_recent: r.show_recent != 0,
            playlists: serde_json::from_str(&r.playlists).unwrap_or_default(),
            avatar: r.avatar,
            banner: r.banner,
            recent: r.recent,
            show_top: r.show_top != 0,
            top: r.top,
            badges: r.badges.and_then(|b| serde_json::from_str(&b).ok()).unwrap_or_default(),
            links: r.links.and_then(|b| serde_json::from_str(&b).ok()).unwrap_or_default(),
            color: r.color,
            show_now: r.show_now != 0,
            show_artists: r.show_artists != 0,
            display_name: r.display_name,
            setup_done: r.setup_done != 0,
            taste_match: r.taste_match,
            follow_requests: r.follow_requests != 0,
            artists: r.artists,
            sections: r.sections.and_then(|b| serde_json::from_str(&b).ok()).unwrap_or_default(),
            updated_at: r.updated_at,
        }))
    }

    async fn save_profile(&self, user_id: &str, p: &Profile, audience: Option<TasteMatch>) -> StoreResult<()> {
        let audience = match audience {
            Some(TasteMatch::Everyone) => s("everyone"),
            Some(TasteMatch::Mutual) => s("mutual"),
            Some(TasteMatch::Nobody) => s("nobody"),
            None => JsValue::NULL,
        };
        let playlists = serde_json::to_string(&p.playlists).unwrap_or_else(|_| "[]".into());
        let badges = serde_json::to_string(&p.badges).unwrap_or_else(|_| "[]".into());
        let links = serde_json::to_string(&p.links).unwrap_or_else(|_| "[]".into());
        let sections = serde_json::to_string(&p.sections).unwrap_or_else(|_| "[]".into());
        self.run(
            "INSERT OR REPLACE INTO profiles (user_id, public, show_recent, playlists, avatar, banner, recent, show_top, top, badges, links, color, show_now, show_artists, artists, sections, updated_at, taste_match, display_name, setup_done, follow_requests)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                    COALESCE(?18, (SELECT taste_match FROM profiles WHERE user_id = ?1), 'mutual'), ?19, ?20, ?21
             WHERE EXISTS (SELECT 1 FROM users WHERE id = ?1)",
            &[s(user_id), n(p.public as u64), n(p.show_recent as u64), s(&playlists), opt(&p.avatar), opt(&p.banner), opt(&p.recent), n(p.show_top as u64), opt(&p.top), s(&badges), s(&links), opt(&p.color), n(p.show_now as u64), n(p.show_artists as u64), opt(&p.artists), s(&sections), n(p.updated_at), audience, opt(&p.display_name), n(p.setup_done as u64), n(p.follow_requests as u64)],
        )
        .await
        .map(|_| ())
    }

    async fn share(&self, id: &str) -> StoreResult<Option<Share>> {
        #[derive(Deserialize)]
        struct Row {
            id: String,
            owner_id: String,
            code: String,
            name: String,
            songs: u32,
            kind: String,
            created_at: u64,
            #[serde(default)]
            cover: Option<String>,
            #[serde(default)]
            color: Option<String>,
        }
        let r = self.first::<Row>("SELECT id, owner_id, code, name, songs, kind, created_at, cover, color FROM shares WHERE id = ?1", &[s(id)]).await?;
        Ok(r.map(|r| Share { id: r.id, owner_id: r.owner_id, code: r.code, name: r.name, songs: r.songs, kind: r.kind, created_at: r.created_at, cover: r.cover, color: r.color }))
    }

    async fn delete_share(&self, user_id: &str, id: &str) -> StoreResult<bool> {
        Ok(self.run("DELETE FROM shares WHERE id = ?1 AND owner_id = ?2", &[s(id), s(user_id)]).await? > 0)
    }

    async fn collab_members(&self, owner_id: &str, playlist_id: &str) -> StoreResult<Vec<(String, u64)>> {
        #[derive(Deserialize)]
        struct Row {
            member_id: String,
            added_at: u64,
        }
        Ok(self
            .all::<Row>(
                "SELECT member_id, added_at FROM playlist_members WHERE owner_id = ?1 AND playlist_id = ?2 ORDER BY added_at, member_id",
                &[s(owner_id), s(playlist_id)],
            )
            .await?
            .into_iter()
            .map(|r| (r.member_id, r.added_at))
            .collect())
    }

    async fn collab_add_member(&self, owner_id: &str, playlist_id: &str, member_id: &str, now: u64) -> StoreResult<()> {
        self.run(
            "INSERT OR IGNORE INTO playlist_members (owner_id, playlist_id, member_id, added_at)
             SELECT ?1, ?2, ?3, ?4 WHERE EXISTS (SELECT 1 FROM users WHERE id = ?1) AND EXISTS (SELECT 1 FROM users WHERE id = ?3)
             AND NOT EXISTS (SELECT 1 FROM blocked_pairs WHERE viewer = ?1 AND other = ?3)",
            &[s(owner_id), s(playlist_id), s(member_id), n(now)],
        )
        .await
        .map(|_| ())
    }

    async fn collab_remove_member(&self, owner_id: &str, playlist_id: &str, member_id: &str) -> StoreResult<bool> {
        Ok(self
            .run("DELETE FROM playlist_members WHERE owner_id = ?1 AND playlist_id = ?2 AND member_id = ?3", &[s(owner_id), s(playlist_id), s(member_id)])
            .await?
            > 0)
    }

    async fn collab_memberships(&self, member_id: &str) -> StoreResult<Vec<(String, String)>> {
        #[derive(Deserialize)]
        struct Row {
            owner_id: String,
            playlist_id: String,
        }
        Ok(self
            .all::<Row>("SELECT owner_id, playlist_id FROM playlist_members WHERE member_id = ?1 AND NOT EXISTS (SELECT 1 FROM blocked_pairs WHERE viewer = ?1 AND other = owner_id) ORDER BY added_at LIMIT 500", &[s(member_id)])
            .await?
            .into_iter()
            .map(|r| (r.owner_id, r.playlist_id))
            .collect())
    }

    async fn collab_member_playlists(&self, owner_id: &str) -> StoreResult<Vec<String>> {
        #[derive(Deserialize)]
        struct Row {
            playlist_id: String,
        }
        Ok(self
            .all::<Row>("SELECT DISTINCT playlist_id FROM playlist_members WHERE owner_id = ?1 ORDER BY playlist_id LIMIT 500", &[s(owner_id)])
            .await?
            .into_iter()
            .map(|r| r.playlist_id)
            .collect())
    }

    async fn put_invite(&self, i: &Invite) -> StoreResult<()> {
        self.run(
            "INSERT OR REPLACE INTO playlist_invites (code, owner_id, playlist_id, invitee_id, name, created_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6 WHERE EXISTS (SELECT 1 FROM users WHERE id = ?2)
             AND (?4 IS NULL OR EXISTS (SELECT 1 FROM users WHERE id = ?4))
             AND NOT EXISTS (SELECT 1 FROM blocked_pairs WHERE viewer = ?2 AND other = ?4)",
            &[s(&i.code), s(&i.owner_id), s(&i.playlist_id), opt(&i.invitee_id), s(&i.name), n(i.created_at)],
        )
        .await
        .map(|_| ())
    }

    async fn invite(&self, code: &str) -> StoreResult<Option<Invite>> {
        Ok(self
            .first::<InviteRow>("SELECT code, owner_id, playlist_id, invitee_id, name, created_at FROM playlist_invites WHERE code = ?1", &[s(code)])
            .await?
            .map(Into::into))
    }

    async fn delete_invite(&self, code: &str) -> StoreResult<bool> {
        Ok(self.run("DELETE FROM playlist_invites WHERE code = ?1", &[s(code)]).await? > 0)
    }

    async fn invites_of_owner(&self, owner_id: &str) -> StoreResult<Vec<Invite>> {
        Ok(self
            .all::<InviteRow>(
                "SELECT code, owner_id, playlist_id, invitee_id, name, created_at FROM playlist_invites WHERE owner_id = ?1 ORDER BY created_at, code LIMIT 1000",
                &[s(owner_id)],
            )
            .await?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    async fn invites_for_invitee(&self, invitee_id: &str) -> StoreResult<Vec<Invite>> {
        Ok(self
            .all::<InviteRow>(
                "SELECT code, owner_id, playlist_id, invitee_id, name, created_at FROM playlist_invites WHERE invitee_id = ?1 ORDER BY created_at DESC, code LIMIT 200",
                &[s(invitee_id)],
            )
            .await?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    async fn replace_public_playlists(&self, owner_id: &str, rows: &[PublicPlaylist]) -> StoreResult<()> {
        let mut stmts = vec![self.stmt("DELETE FROM public_playlists WHERE owner_id = ?1", &[s(owner_id)])?];
        for r in rows {
            stmts.push(self.stmt(
                "INSERT OR REPLACE INTO public_playlists (owner_id, playlist_id, name, name_lc, songs, cover, updated_at, created_at)
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8 WHERE EXISTS (SELECT 1 FROM users WHERE id = ?1)",
                &[s(owner_id), s(&r.playlist_id), s(&r.name), s(&r.name.to_lowercase()), n(r.songs as u64), opt(&r.cover), n(r.updated_at), r.created_at.map(n).unwrap_or(JsValue::NULL)],
            )?);
        }
        self.batch(stmts).await.map(|_| ())
    }

    async fn put_public_playlist(&self, r: &PublicPlaylist) -> StoreResult<()> {
        self.run(
            "INSERT OR REPLACE INTO public_playlists (owner_id, playlist_id, name, name_lc, songs, cover, updated_at, created_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8 WHERE EXISTS (SELECT 1 FROM users WHERE id = ?1)",
            &[s(&r.owner_id), s(&r.playlist_id), s(&r.name), s(&r.name.to_lowercase()), n(r.songs as u64), opt(&r.cover), n(r.updated_at), r.created_at.map(n).unwrap_or(JsValue::NULL)],
        )
        .await
        .map(|_| ())
    }

    async fn delete_public_playlist(&self, owner_id: &str, playlist_id: &str) -> StoreResult<()> {
        self.run("DELETE FROM public_playlists WHERE owner_id = ?1 AND playlist_id = ?2", &[s(owner_id), s(playlist_id)]).await.map(|_| ())
    }

    async fn discovery_candidates(&self, viewer: &str, limit: u32) -> StoreResult<Vec<DiscoveryCandidate>> {
        self.all(
            "SELECT u.handle, p.avatar, p.taste_match,
                    p.show_top, p.top,
                    CASE WHEN p.show_artists = 1 THEN p.artists END AS artists,
                    EXISTS(SELECT 1 FROM user_follows WHERE follower_id = ?1 AND followee_id = p.user_id) AS follows,
                    EXISTS(SELECT 1 FROM user_follows WHERE follower_id = p.user_id AND followee_id = ?1) AS follows_back
             FROM profiles p JOIN users u ON u.id = p.user_id
             WHERE p.public = 1 AND p.user_id <> ?1
               AND (((p.show_top = 1 OR p.taste_match <> 'nobody') AND p.top IS NOT NULL) OR (p.show_artists = 1 AND p.artists IS NOT NULL))
               AND NOT EXISTS (SELECT 1 FROM blocked_pairs WHERE viewer = ?1 AND other = p.user_id)
             ORDER BY p.updated_at DESC, u.handle LIMIT ?2",
            &[s(viewer), n(limit as u64)],
        ).await
    }

    async fn search_public_profiles(&self, viewer: Option<&str>, query: &str, limit: u32) -> StoreResult<Vec<ProfileHit>> {
        let (search, args) = search_candidates("u.handle", query, viewer);
        let rows = self.all::<ProfileHit>(&format!(
            "SELECT u.handle, f.avatar FROM profiles f JOIN users u ON u.id = f.user_id
             WHERE f.public = 1 AND {search}, abs(length(u.handle) - length(?1)), u.handle LIMIT 256"
        ), &args).await?;
        Ok(rank_profiles(rows, query, limit))
    }

    async fn search_public_playlists(&self, viewer: &str, query_lc: &str, limit: u32) -> StoreResult<Vec<PublicPlaylist>> {
        #[derive(Deserialize)]
        struct Row {
            owner_id: String,
            playlist_id: String,
            name: String,
            songs: u32,
            cover: Option<String>,
            created_at: Option<u64>,
            updated_at: u64,
            saves: u64,
        }
        let (search, args) = search_candidates("p.name_lc", query_lc, Some(viewer));
        let rows = self.all::<Row>(&format!(
            "SELECT p.owner_id, p.playlist_id, p.name, p.songs, p.cover, p.created_at, p.updated_at,
                    (SELECT count(*) FROM playlist_saves WHERE source = 'glyph:' || p.owner_id || ':' || p.playlist_id) AS saves
             FROM public_playlists p JOIN profiles f ON f.user_id = p.owner_id AND f.public = 1
             WHERE {search}, saves DESC, p.updated_at DESC LIMIT 256"
        ), &args).await?;
        Ok(rank_public(rows, query_lc, limit, |r| &r.name).into_iter()
            .map(|r| PublicPlaylist { saves: r.saves, created_at: r.created_at, owner_id: r.owner_id, playlist_id: r.playlist_id, name: r.name, songs: r.songs, cover: r.cover, updated_at: r.updated_at })
            .collect())
    }

    async fn playlist_saves(&self, keys: &[String], change: Option<(&str, bool)>) -> StoreResult<std::collections::BTreeMap<String, u64>> {
        if let Some((user, on)) = change {
            let key = &keys[0];
            if !on {
                self.run("DELETE FROM playlist_saves WHERE source = ?1 AND user_id = ?2", &[s(key), s(user)]).await?;
            } else if let Some(id) = key.strip_prefix("share:") {
                self.run("INSERT OR IGNORE INTO playlist_saves(source, user_id)
                    SELECT ?1, ?2 FROM shares WHERE id = ?3 AND owner_id <> ?2 AND kind = 'playlist'",
                    &[s(key), s(user), s(id)]).await?;
            } else if let Some((owner, id)) = key.strip_prefix("glyph:").and_then(|k| k.split_once(':')) {
                self.run("INSERT OR IGNORE INTO playlist_saves(source, user_id)
                    SELECT ?1, ?2 FROM public_playlists WHERE owner_id = ?3 AND playlist_id = ?4 AND owner_id <> ?2
                    AND NOT EXISTS (SELECT 1 FROM blocked_pairs WHERE viewer = ?2 AND other = ?3)",
                    &[s(key), s(user), s(owner), s(id)]).await?;
            } else {
                self.run("INSERT OR IGNORE INTO playlist_saves(source, user_id) VALUES (?1, ?2)", &[s(key), s(user)]).await?;
            }
        }
        #[derive(Deserialize)]
        struct Count { source: String, saves: u64 }
        let rows = self.all::<Count>("SELECT source, count(*) AS saves FROM playlist_saves
            WHERE source IN (SELECT value FROM json_each(?1)) GROUP BY source",
            &[s(&serde_json::json!(keys).to_string())]).await?;
        Ok(rows.into_iter().map(|r| (r.source, r.saves)).collect())
    }

    async fn record_plugin_download(&self, user: &str, plugin: &str) -> StoreResult<()> {
        self.run("INSERT OR IGNORE INTO plugin_downloads (plugin, user_id) VALUES (?1, ?2)", &[s(plugin), s(user)])
            .await
            .map(|_| ())
    }

    async fn plugin_downloads(&self) -> StoreResult<std::collections::BTreeMap<String, u64>> {
        #[derive(Deserialize)]
        struct Row { plugin: String, total: u64 }
        let rows = self.all::<Row>("SELECT plugin, count(*) AS total FROM plugin_downloads GROUP BY plugin", &[]).await?;
        Ok(rows.into_iter().map(|r| (r.plugin, r.total)).collect())
    }

    async fn mcp_put(&self, scope: &str, key: &str, value: &str, expires: u64) -> StoreResult<()> {
        let sql = "INSERT OR REPLACE INTO mcp_mailbox (scope, key, value, expires) VALUES (?1, ?2, ?3, ?4)";
        let args = [s(scope), s(key), s(value), n(expires)];
        // Session marks are a few bytes; relay messages can be large.
        if value.len() <= 256 { self.run_session(sql, &args).await } else { self.run(sql, &args).await }.map(|_| ())
    }

    async fn mcp_get(&self, scope: &str, key: &str, now: u64) -> StoreResult<Option<String>> {
        #[derive(Deserialize)]
        struct Row {
            value: String,
        }
        Ok(self
            .first::<Row>("SELECT value FROM mcp_mailbox WHERE scope = ?1 AND key = ?2 AND expires > ?3", &[s(scope), s(key), n(now)])
            .await?
            .map(|r| r.value))
    }

    async fn mcp_take(&self, scope: &str, prefix: &str, now: u64) -> StoreResult<Vec<(String, String)>> {
        #[derive(Deserialize)]
        struct Row {
            key: String,
            value: String,
        }
        // Exclusive upper bound for an indexed PRIMARY KEY (scope, key) range scan.
        let upper = format!("{prefix}\u{10FFFF}");
        // Read-first check: when empty (99% of long-poll ticks), return immediately
        // with ZERO D1 writes and ZERO storage reservations!
        let peek: Vec<Row> = self
            .all::<Row>(
                "SELECT key, value FROM mcp_mailbox WHERE scope = ?1 AND key >= ?2 AND key < ?3 AND expires > ?4 LIMIT 1",
                &[s(scope), s(prefix), s(&upper), n(now)],
            )
            .await?;
        if peek.is_empty() {
            return Ok(Vec::new());
        }
        // Atomic SELECT + DELETE batch (no storage::guarded since DELETE shrinks DB).
        let r = self
            .db
            .batch(vec![
                self.stmt(
                    "SELECT key, value FROM mcp_mailbox WHERE scope = ?1 AND key >= ?2 AND key < ?3 AND expires > ?4",
                    &[s(scope), s(prefix), s(&upper), n(now)],
                )?,
                self.stmt(
                    "DELETE FROM mcp_mailbox WHERE scope = ?1 AND key >= ?2 AND key < ?3",
                    &[s(scope), s(prefix), s(&upper)],
                )?,
            ])
            .await
            .map_err(err)?;
        let rows: Vec<Row> = r.first().map(|x| x.results::<Row>().unwrap_or_default()).unwrap_or_default();
        Ok(rows.into_iter().map(|r| (r.key, r.value)).collect())
    }

    async fn mcp_list(&self, scope: &str, prefix: &str, now: u64) -> StoreResult<Vec<(String, String)>> {
        #[derive(Deserialize)]
        struct Row { key: String, value: String }
        let upper = format!("{prefix}\u{10FFFF}");
        Ok(self
            .all::<Row>(
                "SELECT key, value FROM mcp_mailbox WHERE scope = ?1 AND key >= ?2 AND key < ?3 AND expires > ?4 ORDER BY key LIMIT 250",
                &[s(scope), s(prefix), s(&upper), n(now)],
            )
            .await?
            .into_iter()
            .map(|r| (r.key, r.value))
            .collect())
    }

    async fn mcp_delete(&self, scope: &str, key: &str) -> StoreResult<()> {
        self.run("DELETE FROM mcp_mailbox WHERE scope = ?1 AND key = ?2", &[s(scope), s(key)]).await.map(|_| ())
    }

    async fn set_artist_follow(&self, artist_key: &str, voter: &Voter, on: bool, now: u64) -> StoreResult<u64> {
        if on {
            self.run(
                "INSERT INTO artist_follows (artist_key, voter_hash, updated_at)
                 SELECT ?1, ?2, ?3 WHERE ?4 IS NULL OR EXISTS (SELECT 1 FROM users WHERE id = ?4)
                 ON CONFLICT(artist_key, voter_hash) DO UPDATE SET updated_at = excluded.updated_at",
                &[s(artist_key), s(&voter.hash), n(now), opt(&voter.account_id)],
            )
            .await?;
        } else {
            self.run(
                "DELETE FROM artist_follows WHERE artist_key = ?1 AND voter_hash = ?2",
                &[s(artist_key), s(&voter.hash)],
            )
            .await?;
        }
        self.artist_follow_count(artist_key).await
    }

    async fn sync_artist_follows(&self, voter: &Voter, artist_keys: &[String], now: u64) -> StoreResult<()> {
        let mut stmts = vec![self.stmt("DELETE FROM artist_follows WHERE voter_hash = ?1", &[s(&voter.hash)])?];
        if !artist_keys.is_empty() {
            let payload = serde_json::to_string(artist_keys).map_err(|_| StoreError("encode failed".into()))?;
            stmts.push(self.stmt(
                "INSERT OR REPLACE INTO artist_follows (artist_key, voter_hash, updated_at)
                 SELECT value, ?2, ?3 FROM json_each(?1) WHERE value IS NOT NULL AND value != ''
                   AND (?4 IS NULL OR EXISTS (SELECT 1 FROM users WHERE id = ?4))",
                &[s(&payload), s(&voter.hash), n(now), opt(&voter.account_id)],
            )?);
        }
        self.batch(stmts).await.map(|_| ())
    }

    async fn blocked_pair(&self, me: &str, other: &str) -> StoreResult<bool> {
        #[derive(Deserialize)]
        struct Hit { present: u8 }
        let row = self.first::<Hit>("SELECT EXISTS (SELECT 1 FROM blocked_pairs WHERE viewer = ?1 AND other = ?2) AS present",
            &[s(me), s(other)]).await?;
        Ok(row.is_none_or(|r| r.present != 0))
    }

    async fn has_blocks(&self, me: &str) -> StoreResult<bool> {
        #[derive(Deserialize)]
        struct Hit { present: u8 }
        let row = self.first::<Hit>("SELECT EXISTS (SELECT 1 FROM user_blocks WHERE blocker_id = ?1) AS present",
            &[s(me)]).await?;
        Ok(row.is_none_or(|r| r.present != 0))
    }

    async fn blocked_handles(&self, me: &str) -> StoreResult<Vec<String>> {
        #[derive(Deserialize)]
        struct Row { handle: String }
        let rows = self.all::<Row>("SELECT u.handle FROM user_blocks b JOIN users u ON u.id = b.blocked_id
            WHERE b.blocker_id = ?1 ORDER BY u.handle", &[s(me)]).await?;
        Ok(rows.into_iter().map(|r| r.handle).collect())
    }

    async fn set_user_block(&self, me: &str, other: &str, on: bool) -> StoreResult<()> {
        let args = [s(me), s(other)];
        if on {
            self.batch(vec![
                self.stmt("INSERT OR IGNORE INTO user_blocks (blocker_id, blocked_id) VALUES (?1, ?2)", &args)?,
                self.stmt("DELETE FROM user_follows WHERE (follower_id = ?1 AND followee_id = ?2)
                    OR (follower_id = ?2 AND followee_id = ?1)", &args)?,
                self.stmt("DELETE FROM user_follow_requests WHERE (requester_id = ?1 AND target_id = ?2)
                    OR (requester_id = ?2 AND target_id = ?1)", &args)?,
                self.stmt("DELETE FROM playlist_invites WHERE (owner_id = ?1 AND invitee_id = ?2)
                    OR (owner_id = ?2 AND invitee_id = ?1)", &args)?,
            ]).await?;
        } else {
            self.run("DELETE FROM user_blocks WHERE blocker_id = ?1 AND blocked_id = ?2", &args).await?;
        }
        Ok(())
    }

    async fn set_user_follow(&self, follower: &str, followee: &str, on: bool, now: u64) -> StoreResult<()> {
        if on {
            self.run(
                "INSERT OR IGNORE INTO user_follows (follower_id, followee_id, created_at)
                 SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM users WHERE id = ?1)
                 AND EXISTS (SELECT 1 FROM users WHERE id = ?2)
                 AND NOT EXISTS (SELECT 1 FROM blocked_pairs WHERE viewer = ?1 AND other = ?2)",
                &[s(follower), s(followee), n(now)],
            )
            .await?;
        } else {
            self.run("DELETE FROM user_follows WHERE follower_id = ?1 AND followee_id = ?2", &[s(follower), s(followee)]).await?;
        }
        Ok(())
    }

    async fn follow_activity(&self, user_id: &str) -> StoreResult<Vec<FollowActivity>> {
        self.all(
            "SELECT u.id, u.handle, p.avatar, f.created_at AS at,
                    MAX(f.created_at, back.created_at) AS mutual_at
             FROM user_follows f JOIN users u ON u.id = f.follower_id
             JOIN profiles p ON p.user_id = u.id AND p.public = 1
             LEFT JOIN user_follows back ON back.follower_id = ?1 AND back.followee_id = u.id
             WHERE f.followee_id = ?1
               AND NOT EXISTS (SELECT 1 FROM blocked_pairs WHERE viewer = ?1 AND other = u.id)
             ORDER BY COALESCE(MAX(f.created_at, back.created_at), f.created_at) DESC, u.id LIMIT 40",
            &[s(user_id)],
        ).await
    }

    async fn user_follow_stats(&self, user_id: &str, viewer: Option<&str>) -> StoreResult<(u64, u64, bool, bool)> {
        #[derive(Deserialize)]
        struct R {
            followers: u64,
            following: u64,
            follows: u64,
            follows_back: u64,
        }
        let r = self
            .first::<R>(
                "SELECT (SELECT COUNT(*) FROM user_follows WHERE followee_id = ?1) AS followers,
                        (SELECT COUNT(*) FROM user_follows WHERE follower_id = ?1) AS following,
                        (SELECT COUNT(*) FROM user_follows WHERE follower_id = ?2 AND followee_id = ?1) AS follows,
                        (SELECT COUNT(*) FROM user_follows WHERE follower_id = ?1 AND followee_id = ?2) AS follows_back",
                &[s(user_id), s(viewer.unwrap_or(""))],
            )
            .await?;
        Ok(r.map_or((0, 0, false, false), |r| (r.followers, r.following, r.follows > 0, r.follows_back > 0)))
    }

    async fn set_follow_request(&self, requester: &str, target: &str, on: bool, now: u64) -> StoreResult<()> {
        if on {
            self.run(
                "INSERT OR IGNORE INTO user_follow_requests (requester_id, target_id, created_at)
                 SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM users WHERE id = ?1)
                 AND EXISTS (SELECT 1 FROM users WHERE id = ?2)
                 AND NOT EXISTS (SELECT 1 FROM blocked_pairs WHERE viewer = ?1 AND other = ?2)",
                &[s(requester), s(target), n(now)],
            )
            .await?;
        } else {
            self.run("DELETE FROM user_follow_requests WHERE requester_id = ?1 AND target_id = ?2", &[s(requester), s(target)]).await?;
        }
        Ok(())
    }

    async fn follow_requested(&self, requester: &str, target: &str) -> StoreResult<bool> {
        #[derive(Deserialize)]
        struct Hit { present: u8 }
        let row = self.first::<Hit>("SELECT EXISTS (SELECT 1 FROM user_follow_requests WHERE requester_id = ?1 AND target_id = ?2) AS present",
            &[s(requester), s(target)]).await?;
        Ok(row.is_some_and(|r| r.present != 0))
    }

    async fn follow_requests(&self, user_id: &str, incoming: bool) -> StoreResult<Vec<FollowRequest>> {
        let (me, other) = if incoming { ("target_id", "requester_id") } else { ("requester_id", "target_id") };
        self.all(
            &format!("SELECT u.handle, p.avatar, r.created_at AS at
             FROM user_follow_requests r JOIN users u ON u.id = r.{other}
             LEFT JOIN profiles p ON p.user_id = u.id
             WHERE r.{me} = ?1 ORDER BY r.created_at DESC, u.handle LIMIT 200"),
            &[s(user_id)],
        ).await
    }

    async fn accept_follow_requests(&self, target: &str, requester: Option<&str>, now: u64) -> StoreResult<()> {
        let args = [s(target), s(requester.unwrap_or("")), n(now)];
        self.batch(vec![
            self.stmt("INSERT OR IGNORE INTO user_follows (follower_id, followee_id, created_at)
                SELECT requester_id, target_id, ?3 FROM user_follow_requests
                WHERE target_id = ?1 AND (?2 = '' OR requester_id = ?2)", &args)?,
            // D1 refuses a statement with more values than it uses.
            self.stmt("DELETE FROM user_follow_requests WHERE target_id = ?1 AND (?2 = '' OR requester_id = ?2)", &args[..2])?,
        ]).await?;
        Ok(())
    }

    async fn mutual_friends(&self, viewer: &str, user_id: &str) -> StoreResult<Vec<ProfileHit>> {
        self.all(
            "SELECT u.handle, p.avatar
             FROM user_follows a
             JOIN user_follows a2 ON a2.follower_id = a.followee_id AND a2.followee_id = ?1
             JOIN user_follows b ON b.follower_id = ?2 AND b.followee_id = a.followee_id
             JOIN user_follows b2 ON b2.follower_id = a.followee_id AND b2.followee_id = ?2
             JOIN users u ON u.id = a.followee_id
             LEFT JOIN profiles p ON p.user_id = u.id
             WHERE a.follower_id = ?1 AND u.id <> ?2
               AND NOT EXISTS (SELECT 1 FROM blocked_pairs WHERE viewer = ?1 AND other = u.id)
             ORDER BY u.handle LIMIT 100",
            &[s(viewer), s(user_id)],
        ).await
    }

    async fn artist_follow_count(&self, artist_key: &str) -> StoreResult<u64> {
        #[derive(Deserialize)]
        struct C {
            c: u64,
        }
        Ok(self
            .first::<C>("SELECT COUNT(*) AS c FROM artist_follows WHERE artist_key = ?1", &[s(artist_key)])
            .await?
            .map_or(0, |r| r.c))
    }

    async fn unavailable_tracks_lookup(&self, song_keys: &[String]) -> StoreResult<Vec<String>> {
        if song_keys.is_empty() {
            return Ok(Vec::new());
        }
        #[derive(Deserialize)]
        struct R {
            song_key: String,
        }
        let payload = serde_json::to_string(song_keys).map_err(|_| StoreError("encode failed".into()))?;
        let rows = self
            .all::<R>(
                "SELECT song_key FROM unavailable_tracks WHERE song_key IN (SELECT value FROM json_each(?1))",
                &[s(&payload)],
            )
            .await?;
        Ok(rows.into_iter().map(|r| r.song_key).collect())
    }

    async fn set_track_unavailable(&self, song_key: &str, reason: Option<&str>, now: u64) -> StoreResult<()> {
        self.run(
            "INSERT INTO unavailable_tracks (song_key, reason, fail_count, updated_at) VALUES (?1, ?2, 1, ?3)
             ON CONFLICT(song_key) DO UPDATE SET
               reason = COALESCE(excluded.reason, unavailable_tracks.reason),
               fail_count = unavailable_tracks.fail_count + 1,
               updated_at = excluded.updated_at",
            &[s(song_key), reason.map(JsValue::from_str).unwrap_or(JsValue::NULL), n(now)],
        )
        .await
        .map(|_| ())
    }

    async fn clear_track_unavailable(&self, song_key: &str) -> StoreResult<()> {
        // Read-first: 99.9%+ of resolved tracks are not marked unavailable, so avoid a D1 write.
        let exists: Option<serde_json::Value> = self
            .first("SELECT 1 AS x FROM unavailable_tracks WHERE song_key = ?1 LIMIT 1", &[s(song_key)])
            .await?;
        if exists.is_none() {
            return Ok(());
        }
        self.stmt("DELETE FROM unavailable_tracks WHERE song_key = ?1", &[s(song_key)])?
            .run()
            .await
            .map_err(err)
            .map(|_| ())
    }

    async fn record_search_pick(
        &self,
        query_key: &str,
        song_key: &str,
        satisfied_delta: f64,
        skipped_delta: f64,
        now: u64,
    ) -> StoreResult<()> {
        self.run(
            "INSERT INTO search_picks (query_key, song_key, satisfied, skipped, voters, updated_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5)
             ON CONFLICT(query_key, song_key) DO UPDATE SET
               satisfied = search_picks.satisfied * MAX(0.15, 1.0 - CAST(MAX(0, ?5 - search_picks.updated_at) AS REAL) / 2419200000.0) + ?3,
               skipped = search_picks.skipped * MAX(0.15, 1.0 - CAST(MAX(0, ?5 - search_picks.updated_at) AS REAL) / 2419200000.0) + ?4,
               voters = search_picks.voters + 1,
               updated_at = ?5",
            &[
                s(query_key),
                s(song_key),
                JsValue::from_f64(satisfied_delta),
                JsValue::from_f64(skipped_delta),
                n(now),
            ],
        )
        .await
        .map(|_| ())
    }

    async fn search_picks_for_query(
        &self,
        query_key: &str,
        limit: usize,
    ) -> StoreResult<Vec<glyph_server_core::accounts::store::SearchPickStat>> {
        #[derive(Deserialize)]
        struct Row {
            song_key: String,
            satisfied: f64,
            skipped: f64,
            voters: u32,
            updated_at: u64,
        }
        let rows: Vec<Row> = self
            .all(
                "SELECT song_key, satisfied, skipped, voters, updated_at
                 FROM search_picks
                 WHERE query_key = ?1
                 ORDER BY satisfied DESC
                 LIMIT ?2",
                &[s(query_key), n(limit as u64)],
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| glyph_server_core::accounts::store::SearchPickStat {
                song_key: r.song_key,
                satisfied: r.satisfied,
                skipped: r.skipped,
                voters: r.voters,
                updated_at: r.updated_at,
            })
            .collect())
    }

    async fn set_check_vote(&self, key: &str, voter: &Voter, vote: i8, now: u64) -> StoreResult<()> {
        if vote == 0 {
            self.run(
                "DELETE FROM playlist_check_votes WHERE issue_key = ?1 AND voter_hash = ?2",
                &[s(key), s(&voter.hash)],
            ).await?;
        } else {
            let changed = self.run(
                "INSERT INTO playlist_check_votes (issue_key, voter_hash, vote, updated_at)
                 SELECT ?1, ?2, ?3, ?4 WHERE EXISTS (SELECT 1 FROM users WHERE id = ?5)
                 ON CONFLICT(issue_key, voter_hash) DO UPDATE SET vote = excluded.vote, updated_at = excluded.updated_at",
                &[s(key), s(&voter.hash), JsValue::from_f64(vote.into()), n(now), opt(&voter.account_id)],
            ).await?;
            if changed == 0 { return Err(StoreError("account removed".into())); }
        }
        Ok(())
    }

    async fn check_votes(&self, keys: &[String], voter: &Voter, since: u64) -> StoreResult<Vec<CheckVotes>> {
        let json = serde_json::to_string(keys).map_err(|e| StoreError(e.to_string()))?;
        self.all(
            "SELECT issue_key AS key, COUNT(*) AS total, SUM(vote) AS score,
                    SUM(CASE WHEN voter_hash = ?1 THEN vote ELSE 0 END) AS mine
             FROM playlist_check_votes
             WHERE issue_key IN (SELECT value FROM json_each(?2)) AND updated_at >= ?3
             GROUP BY issue_key",
            &[s(&voter.hash), s(&json), n(since)],
        ).await
    }

    async fn set_community_like(
        &self,
        song_key: &str,
        track_json: &str,
        voter: &Voter,
        on: bool,
        now: u64,
    ) -> StoreResult<()> {
        if on {
            let stmts = vec![
                self.stmt(
                    "INSERT INTO community_tracks (song_key, track_json, updated_at) VALUES (?1, ?2, ?3)
                     ON CONFLICT(song_key) DO UPDATE SET track_json = excluded.track_json, updated_at = excluded.updated_at",
                    &[s(song_key), s(track_json), n(now)],
                )?,
                self.stmt(
                    "INSERT INTO community_likes (song_key, voter_hash, updated_at)
                     SELECT ?1, ?2, ?3 WHERE ?4 IS NULL OR EXISTS (SELECT 1 FROM users WHERE id = ?4)
                     ON CONFLICT(song_key, voter_hash) DO UPDATE SET updated_at = excluded.updated_at",
                    &[s(song_key), s(&voter.hash), n(now), opt(&voter.account_id)],
                )?,
            ];
            self.batch(stmts).await.map(|_| ())
        } else {
            self.run(
                "DELETE FROM community_likes WHERE song_key = ?1 AND voter_hash = ?2",
                &[s(song_key), s(&voter.hash)],
            )
            .await
            .map(|_| ())
        }
    }

    async fn sync_community_likes(
        &self,
        voter: &Voter,
        tracks: &[(String, String)],
        now: u64,
    ) -> StoreResult<()> {
        #[derive(serde::Serialize)]
        struct Entry<'a> {
            k: &'a str,
            t: &'a str,
        }
        let mut stmts = vec![self.stmt("DELETE FROM community_likes WHERE voter_hash = ?1", &[s(&voter.hash)])?];
        if !tracks.is_empty() {
            let items: Vec<Entry<'_>> = tracks.iter().map(|(k, t)| Entry { k, t }).collect();
            let payload = serde_json::to_string(&items).map_err(|_| StoreError("encode failed".into()))?;
            stmts.push(self.stmt(
                "INSERT INTO community_tracks (song_key, track_json, updated_at)
                 SELECT json_extract(value, '$.k'), json_extract(value, '$.t'), ?2
                 FROM json_each(?1)
                 WHERE json_extract(value, '$.k') IS NOT NULL AND json_extract(value, '$.t') IS NOT NULL
                 ON CONFLICT(song_key) DO UPDATE SET track_json = excluded.track_json, updated_at = excluded.updated_at",
                &[s(&payload), n(now)],
            )?);
            stmts.push(self.stmt(
                "INSERT OR REPLACE INTO community_likes (song_key, voter_hash, updated_at)
                 SELECT json_extract(value, '$.k'), ?2, ?3
                 FROM json_each(?1)
                 WHERE json_extract(value, '$.k') IS NOT NULL
                   AND (?4 IS NULL OR EXISTS (SELECT 1 FROM users WHERE id = ?4))",
                &[s(&payload), s(&voter.hash), n(now), opt(&voter.account_id)],
            )?);
        }
        self.batch(stmts).await.map(|_| ())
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
        let stmts = vec![
            self.stmt(
                "INSERT INTO community_tracks (song_key, track_json, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(song_key) DO UPDATE SET track_json = excluded.track_json, updated_at = excluded.updated_at",
                &[s(song_key), s(track_json), n(now)],
            )?,
            self.stmt(
                "INSERT INTO community_plays (song_key, voter_hash, day_bucket, play_count, updated_at)
                 SELECT ?1, ?2, ?3, 1, ?4 WHERE ?6 IS NULL OR EXISTS (SELECT 1 FROM users WHERE id = ?6)
                 ON CONFLICT(song_key, voter_hash, day_bucket) DO UPDATE SET
                   play_count = MIN(community_plays.play_count + 1, ?5),
                   updated_at = excluded.updated_at",
                &[s(song_key), s(&voter.hash), n(day_bucket), n(now), n(u64::from(max_per_day)), opt(&voter.account_id)],
            )?,
        ];
        self.batch(stmts).await.map(|_| ())
    }

    async fn community_most_liked(&self, limit: usize) -> StoreResult<Vec<(String, u64)>> {
        let rows = self.all::<ChartRow>(
            "SELECT t.track_json, COUNT(*) AS total
             FROM community_likes l JOIN community_tracks t ON t.song_key = l.song_key
             LEFT JOIN unavailable_tracks u ON u.song_key = l.song_key
             WHERE u.song_key IS NULL GROUP BY l.song_key
             ORDER BY total DESC, MAX(l.updated_at) DESC, l.song_key LIMIT ?1",
            &[n(limit as u64)],
        ).await?;
        Ok(rows.into_iter().map(|r| (r.track_json, r.total)).collect())
    }

    async fn community_hot(&self, cutoff: u64, day: u64, limit: usize) -> StoreResult<Vec<(String, u64)>> {
        // One row per song, voter and day. Count each recent voter once across midnight.
        let rows = self.all::<ChartRow>(
            "SELECT t.track_json, r.total FROM (
                SELECT p.song_key, COUNT(DISTINCT CASE WHEN p.updated_at >= ?1 THEN p.voter_hash END) AS total,
                       SUM(CASE WHEN p.day_bucket < ?2 THEN 1 ELSE 0 END) AS baseline,
                       MAX(p.updated_at) AS latest
                FROM community_plays p
                WHERE p.day_bucket >= ?3
                GROUP BY p.song_key
             ) r JOIN community_tracks t ON t.song_key = r.song_key
             LEFT JOIN unavailable_tracks u ON u.song_key = r.song_key
             WHERE u.song_key IS NULL AND r.total >= 2 AND r.total * 14 > r.baseline
             ORDER BY r.total * 14 - r.baseline DESC, r.total DESC, r.latest DESC, r.song_key LIMIT ?4",
            &[n(cutoff), n(day), n(day.saturating_sub(7)), n(limit as u64)],
        ).await?;
        Ok(rows.into_iter().map(|r| (r.track_json, r.total)).collect())
    }

    async fn community_most_played(&self, since_day: u64, limit: usize) -> StoreResult<Vec<(String, u64)>> {
        self.play_ranking(since_day, limit, false).await
    }

    async fn community_artists(&self, since_day: u64, limit: usize) -> StoreResult<Vec<(String, u64)>> {
        self.play_ranking(since_day, limit, true).await
    }

    async fn delete_community_for_voter(&self, voter_hash: &str) -> StoreResult<()> {
        let stmts = vec![
            self.stmt("DELETE FROM playlist_check_votes WHERE voter_hash = ?1", &[s(voter_hash)])?,
            self.stmt("DELETE FROM community_likes WHERE voter_hash = ?1", &[s(voter_hash)])?,
            self.stmt("DELETE FROM community_plays WHERE voter_hash = ?1", &[s(voter_hash)])?,
        ];
        self.batch(stmts).await.map(|_| ())
    }
}

impl D1Store {
    async fn login_where(&self, col: &str, v: &str) -> StoreResult<Option<Login>> {
        let r = self
            .first::<LoginRow>(
                &format!(
                    "SELECT id, poll_hash, user_code, device_name, platform, challenge, pending_handle, pending_user_id, user_id, page_hash, expires, link
                     FROM logins WHERE {col} = ?1"
                ),
                &[s(v)],
            )
            .await?;
        Ok(r.map(|r| Login {
            id: r.id,
            poll_hash: r.poll_hash,
            user_code: r.user_code,
            device_name: r.device_name,
            platform: r.platform,
            challenge: r.challenge,
            pending_handle: r.pending_handle,
            pending_user_id: r.pending_user_id,
            user_id: r.user_id,
            page_hash: r.page_hash,
            expires: r.expires,
            link: r.link != 0,
        }))
    }
}

// ------------------------------------------------------------------ R2

pub struct R2Blobs {
    pub bucket: worker::Bucket,
}

#[async_trait(?Send)]
impl BlobStore for R2Blobs {
    async fn get(&self, key: &str) -> StoreResult<Option<(Vec<u8>, String)>> {
        let Some(obj) = self.bucket.get(key).execute().await.map_err(err)? else { return Ok(None) };
        let ct = obj.http_metadata().content_type.unwrap_or_else(|| "application/octet-stream".into());
        let Some(body) = obj.body() else { return Ok(None) };
        Ok(Some((body.bytes().await.map_err(err)?, ct)))
    }

    async fn put(&self, key: &str, bytes: Vec<u8>, content_type: &str) -> StoreResult<()> {
        if bytes.is_empty() || bytes.len() > 32 * 1024 * 1024 {
            return Err(StoreError("invalid upload size".into()));
        }
        let meta = worker::HttpMetadata { content_type: Some(content_type.into()), ..Default::default() };
        self.bucket.put(key, bytes).http_metadata(meta).execute().await.map_err(err)?;
        Ok(())
    }

    async fn delete_prefix(&self, prefix: &str) -> StoreResult<()> {
        loop {
            let list = self.bucket.list().prefix(prefix).limit(1000).execute().await.map_err(err)?;
            let keys: Vec<String> = list.objects().iter().map(|o| o.key()).collect();
            if keys.is_empty() {
                return Ok(());
            }
            self.bucket.delete_multiple(keys).await.map_err(err)?;
            if !list.truncated() {
                return Ok(());
            }
        }
    }

    async fn prefix_bytes(&self, prefix: &str) -> StoreResult<u64> {
        let mut total = 0u64;
        let mut cursor: Option<String> = None;
        loop {
            let mut q = self.bucket.list().prefix(prefix).limit(1000);
            if let Some(c) = cursor.take() {
                q = q.cursor(c);
            }
            let list = q.execute().await.map_err(err)?;
            total += list.objects().iter().map(|o| o.size() as u64).sum::<u64>();
            match (list.truncated(), list.cursor()) {
                (true, Some(c)) => cursor = Some(c),
                _ => return Ok(total),
            }
        }
    }
}

pub struct R2CacheBlobs {
    pub bucket: worker::Bucket,
    pub db: Option<D1Database>,
}

#[async_trait(?Send)]
impl BlobStore for R2CacheBlobs {
    async fn get(&self, key: &str) -> StoreResult<Option<(Vec<u8>, String)>> {
        let Some(obj) = self.bucket.get(key).execute().await.map_err(err)? else { return Ok(None) };
        let ct = obj.http_metadata().content_type.unwrap_or_else(|| "application/octet-stream".into());
        let Some(body) = obj.body() else { return Ok(None) };
        if let Some(db) = &self.db { super::audio_cache::touch(db, key).await; }
        Ok(Some((body.bytes().await.map_err(err)?, ct)))
    }

    async fn put(&self, key: &str, bytes: Vec<u8>, content_type: &str) -> StoreResult<()> {
        let db = self.db.as_ref().ok_or_else(|| StoreError("storage accounting unavailable".into()))?;
        match super::audio_cache::store(db, &self.bucket, key, bytes, content_type.into(), 15, 10_000_000_000).await.map_err(err)? {
            true => Ok(()),
            false => Err(StoreError("storage capacity unavailable; retry later".into())),
        }
    }

    async fn delete_prefix(&self, prefix: &str) -> StoreResult<()> {
        loop {
            let list = self.bucket.list().prefix(prefix).limit(1000).execute().await.map_err(err)?;
            let keys: Vec<String> = list.objects().iter().map(|o| o.key()).collect();
            if keys.is_empty() {
                return Ok(());
            }
            self.bucket.delete_multiple(keys.clone()).await.map_err(err)?;
            if let Some(db) = &self.db {
                let keys = serde_json::to_string(&keys).map_err(|_| StoreError("storage accounting failed".into()))?;
                db.prepare("DELETE FROM audio_cache WHERE state='ready' AND key IN (SELECT value FROM json_each(?1))")
                    .bind(&[s(&keys)]).map_err(err)?.run().await.map_err(err)?;
            }
            if !list.truncated() {
                return Ok(());
            }
        }
    }

    async fn prefix_bytes(&self, prefix: &str) -> StoreResult<u64> {
        let mut total = 0u64;
        let mut cursor: Option<String> = None;
        loop {
            let mut q = self.bucket.list().prefix(prefix).limit(1000);
            if let Some(c) = cursor.take() {
                q = q.cursor(c);
            }
            let list = q.execute().await.map_err(err)?;
            total += list.objects().iter().map(|o| o.size() as u64).sum::<u64>();
            match (list.truncated(), list.cursor()) {
                (true, Some(c)) => cursor = Some(c),
                _ => return Ok(total),
            }
        }
    }
}

// ------------------------------------------------------------------ entropy

/// `crypto.getRandomValues` through getrandom's JS backend.
pub struct WebCrypto;

impl Entropy for WebCrypto {
    fn fill(&self, buf: &mut [u8]) {
        getrandom::getrandom(buf).expect("crypto.getRandomValues unavailable");
    }
}
