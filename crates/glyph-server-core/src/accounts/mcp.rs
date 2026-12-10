//! MCP relay: AI assistants control a user's signed-in Glyph app through this
//! server (the app has no address of its own on the internet).
//!
//! * `POST /mcp`: the MCP endpoint (Streamable HTTP, JSON answers).
//!   - Docs (`docs_search`, `docs_read`), plugin validation/sync (`check_own_plugin`,
//!     `install_own_plugin`, `install_plugin`, `list_plugins`, `uninstall_plugin`,
//!     `enable_plugin`), and device listing (`list_devices`) can be answered
//!     directly on the server, working in milliseconds even when zero devices
//!     are online (offline devices receive synced/targeted plugins automatically
//!     as soon as they reconnect).
//!   - Live playback/library/settings tool calls are queued in the user's mailbox;
//!     online apps pull them with `GET /v1/mcp/pull` and answer via
//!     `POST /v1/mcp/result`.
//! * Sign-in follows the MCP authorization spec: OAuth 2.1 with PKCE and
//!   Dynamic Client Registration. The assistant opens `/oauth/authorize`;
//!   the user confirms in Glyph Web or enters their @handle and confirms on any
//!   signed-in device (the page and the app show the same code). A manual token
//!   can also be created in the app (`POST /v1/mcp/token`).
//!
//! The server owner switches all of it off with `remote mcp off`
//! (`Config::mcp_relay`).

use super::services;
use super::*;
use futures::future::join_all;

const CODE_TTL: u64 = 5 * MIN;
const AUTH_TTL: u64 = 10 * MIN;
const ACCESS_TTL_MCP: u64 = 30 * DAY;
const REFRESH_TTL_MCP: u64 = 365 * DAY;
const CLIENT_TTL: u64 = 365 * DAY;
/// Calls nobody picked up are dropped after this.
const CALL_TTL: u64 = 2 * MIN;
/// How long an MCP-polling device counts as online for routing/status.
const ONLINE_TTL: u64 = 45 * SEC;
/// How frequently a polling device refreshes its online heartbeat.
const ONLINE_REFRESH: u64 = 20 * SEC;
/// Fast polling intervals (paired with read-first zero-write D1 `mcp_take`).
const POLL_MS: u64 = 100;
const PULL_POLL_MS: u64 = 200;
/// Cap active MCP sessions per user so none disappear past the list limit.
const MAX_SESSIONS: usize = 50;

const CLIENTS: &str = "_mcp_client";
const AUTHS: &str = "_mcp_auth";
const CODES: &str = "_mcp_code";
const TOKENS: &str = "_mcp_token";
const REFRESH: &str = "_mcp_refresh";
/// Account-wide MCP access & enabled settings (Settings › Integrations › AI assistants).
const ACCESS: &str = "_mcp_access";
/// Kept virtually forever (10 years, refreshed on update).
const ACCESS_TTL: u64 = 10 * 365 * DAY;

/// Paths this module serves.
pub fn owns(path: &str) -> bool {
    path == "/mcp"
        || path.starts_with("/v1/mcp/")
        || path.starts_with("/oauth/")
        || path.starts_with("/.well-known/oauth-protected-resource")
        || path == "/.well-known/oauth-authorization-server"
        || path == "/.well-known/openid-configuration"
}

#[derive(Serialize, Deserialize)]
struct Client {
    name: String,
    redirect_uris: Vec<String>,
    /// Empty for clients registered before Glyph ID; those keep `mcp`.
    #[serde(default)]
    scopes: Vec<String>,
    /// Reserved for built-in first-party clients, whose name comes from
    /// [`services::SERVICES`]. Dynamic clients leave this unset.
    #[serde(default)]
    service: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
struct Auth {
    client_id: String,
    client_name: String,
    redirect_uri: String,
    code_challenge: String,
    state: Option<String>,
    /// Set once a handle was entered or `/web` claimed this request.
    user_id: Option<String>,
    code: String,
    /// "pending" | "allowed" | "denied"
    status: String,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default)]
    service: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Grant {
    user_id: String,
    client_id: String,
    #[serde(default)]
    client_name: String,
    redirect_uri: String,
    code_challenge: String,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default)]
    service: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct TokenRecord {
    user_id: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default)]
    client_id: String,
}

/// The account and grant behind a bearer token.
struct OAuthUser {
    user_id: String,
    client_id: String,
    scopes: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone)]
struct SessionRecord {
    id: String,
    name: String,
    client_name: String,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    site: Option<String>,
    kind: String,
    created_at: u64,
    #[serde(default)]
    last_used_at: Option<u64>,
    #[serde(default)]
    token_hashes: Vec<String>,
    #[serde(default)]
    refresh_hashes: Vec<String>,
    /// Permissions this grant holds. Empty means `mcp` (older sessions).
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default)]
    service: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
struct OnlineDevice {
    device_id: String,
    name: String,
    platform: String,
    plugins: bool,
    at: u64,
}

/// Stored under `_mcp_access/<user_id>`. Also deserializes legacy bare
/// `Permissions` JSON cleanly.
#[derive(Serialize, Deserialize, Clone)]
struct StoredAccess {
    access: glyph_protocol::mcp::Permissions,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    updated_at: Option<u64>,
}

fn parse_stored_access(raw: &str) -> Option<StoredAccess> {
    if let Ok(s) = serde_json::from_str::<StoredAccess>(raw) {
        return Some(s);
    }
    serde_json::from_str::<glyph_protocol::mcp::Permissions>(raw)
        .ok()
        .map(|access| StoredAccess { access, enabled: None, updated_at: None })
}

pub(super) fn session_scope(user_id: &str) -> String {
    format!("mcp_sess:{user_id}")
}

fn clean_session_label(s: &str, fallback: &str) -> String {
    let cleaned: String = s.trim().chars().filter(|c| !c.is_control()).take(60).collect();
    if cleaned.is_empty() { fallback.to_string() } else { cleaned }
}

fn site_from_uri(uri: &str) -> Option<String> {
    let u = url::Url::parse(uri).ok()?;
    if matches!(u.scheme(), "http" | "https") {
        let host = u.host_str()?;
        return Some(match u.port() {
            Some(p) => format!("{host}:{p}"),
            None => host.to_string(),
        });
    }
    let s = u.scheme();
    (!s.is_empty()).then(|| s.to_string())
}

impl SessionRecord {
    fn to_wire(&self) -> glyph_protocol::mcp::Session {
        glyph_protocol::mcp::Session {
            id: self.id.clone(),
            name: self.name.clone(),
            client_name: self.client_name.clone(),
            site: self.site.clone(),
            kind: self.kind.clone(),
            created_at: self.created_at,
            last_used_at: self.last_used_at,
        }
    }
}

fn form(body: &[u8]) -> std::collections::HashMap<String, String> {
    url::form_urlencoded::parse(body).into_owned().collect()
}

fn oauth_err(status: u16, code: &str, desc: &str) -> Response {
    let gx = glyph_errors::from_api_error(status, code, None);
    let mut r = Response::json(status, &serde_json::json!({ "error": code, "error_description": desc, "code": gx.as_ref() }));
    r.headers.push(("access-control-allow-origin".into(), "*".into()));
    r
}

fn cors(mut r: Response) -> Response {
    r.headers.push(("access-control-allow-origin".into(), "*".into()));
    r.headers.push((
        "access-control-allow-headers".into(),
        "authorization, content-type, accept, mcp-protocol-version, mcp-session-id".into(),
    ));
    r.headers.push(("access-control-allow-methods".into(), "GET, POST, PUT, PATCH, DELETE, OPTIONS".into()));
    r.headers.push(("access-control-expose-headers".into(), "mcp-protocol-version".into()));
    r
}

/// A redirect URI an assistant may register: HTTPS, or loopback HTTP
/// (desktop clients including IPv6 `[::1]`), or a private app scheme;
/// never with userinfo or a fragment.
fn redirect_ok(u: &str) -> bool {
    if u.len() > 2000 || u.contains('#') {
        return false;
    }
    let Ok(parsed) = url::Url::parse(u) else {
        return false;
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    match parsed.scheme() {
        "https" => parsed.host().is_some(),
        "http" => match parsed.host() {
            Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        },
        s if matches!(s, "javascript" | "data" | "file" | "vbscript" | "blob") => false,
        s => !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c)),
    }
}

fn valid_pkce_challenge(c: &str) -> bool {
    (43..=128).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Accounts {
    fn random_hex(&self, n: usize) -> String {
        let mut b = vec![0u8; n];
        self.entropy.fill(&mut b);
        hex(&b)
    }

    /// `ABCD-1234` style confirmation code shown on the page and in the app.
    fn confirm_code(&self) -> String {
        let mut b = [0u8; 8];
        self.entropy.fill(&mut b);
        let c: String = b.iter().map(|x| USER_CODE_ALPHABET[*x as usize % USER_CODE_ALPHABET.len()] as char).collect();
        format!("{}-{}", &c[..4], &c[4..])
    }

    fn mcp_off(svc: &Services) -> Option<ApiErr> {
        (!svc.config.mcp_relay).then(|| ApiErr::new(404, "mcp_disabled", "the owner of this server turned AI assistant access (MCP) off"))
    }

    /// Lightweight user lookup for `Server::admit` on `POST /mcp` so cloud AI
    /// assistants sharing egress IPs are rate-limited per account, not banned
    /// by the guest IP bucket.
    pub(crate) async fn abuse_mcp_user(&self, svc: &Services, req: &Request) -> Option<String> {
        let token = req.header("authorization")?.strip_prefix("Bearer ")?.trim();
        if token.len() < 32 || token.len() > 200 {
            return None;
        }
        let now = svc.rt.now_ms();
        let raw = self.store.mcp_get(TOKENS, &hash(token), now).await.ok()??;
        let user_id = match serde_json::from_str::<TokenRecord>(&raw) {
            Ok(rec) => {
                if let Some(sid) = rec.session_id.as_deref() {
                    self.store.mcp_get(&session_scope(&rec.user_id), sid, now).await.ok()??;
                }
                rec.user_id
            }
            Err(_) => raw,
        };
        let _ = self.store.user(&user_id).await.ok()??;
        Some(user_id)
    }

    /// The account behind an OAuth bearer token, if the grant still exists and
    /// holds `need`. Rejects tokens whose session was revoked, whose account
    /// was deleted or banned, and updates `last_used_at` (throttled to 60s).
    /// Older tokens have no scopes stored and keep the `mcp` grant they were
    /// created for.
    async fn oauth_user(&self, svc: &Services, req: &Request, need: &str) -> Option<OAuthUser> {
        let token = req.header("authorization")?.strip_prefix("Bearer ")?.trim();
        if token.len() < 32 || token.len() > 200 {
            return None;
        }
        let now = svc.rt.now_ms();
        let raw = self.store.mcp_get(TOKENS, &hash(token), now).await.ok()??;
        let rec = match serde_json::from_str::<TokenRecord>(&raw) {
            Ok(r) => r,
            Err(_) => TokenRecord {
                user_id: raw,
                session_id: None,
                scopes: Vec::new(),
                client_id: String::new(),
            },
        };
        // Reject deleted or banned accounts immediately.
        self.store.user(&rec.user_id).await.ok()??;
        let who = crate::bans::Subject {
            ip: req.client_ip.as_deref(),
            install: None,
            hardware: None,
            account: Some(rec.user_id.as_str()),
        };
        if svc.config.bans.find(&who, now).is_some() {
            return None;
        }
        let mut scopes = rec.scopes.clone();
        let mut client_id = rec.client_id.clone();
        if let Some(sid) = rec.session_id.as_deref() {
            let scope = session_scope(&rec.user_id);
            let raw_sess = self.store.mcp_get(&scope, sid, now).await.ok()??;
            let mut s: SessionRecord = serde_json::from_str(&raw_sess).ok()?;
            if scopes.is_empty() {
                scopes = s.scopes.clone();
            }
            if client_id.is_empty() {
                client_id = s.client_id.clone().unwrap_or_default();
            }
            if s.last_used_at.is_none_or(|t| now.saturating_sub(t) >= 60_000) {
                s.last_used_at = Some(now);
                let _ = self.store.mcp_put(&scope, sid, &serde_json::to_string(&s).unwrap_or_default(), now + REFRESH_TTL_MCP).await;
            }
        }
        if scopes.is_empty() {
            scopes.push("mcp".into());
        }
        if !need.is_empty() && !scopes.iter().any(|s| s == need) {
            return None;
        }
        Some(OAuthUser { user_id: rec.user_id, client_id, scopes })
    }

    fn unauth_mcp(&self) -> Response {
        let mut r = Response::json(401, &serde_json::json!({ "error": "invalid_token", "error_description": "sign in with the Glyph server", "code": glyph_errors::codes::GX_MCP_002 }));
        r.headers.push((
            "www-authenticate".into(),
            format!("Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\"", self.origin.trim_end_matches('/')),
        ));
        cors(r)
    }

    /// Evicts oldest sessions if user exceeds `MAX_SESSIONS`.
    async fn enforce_session_cap(&self, user_id: &str, now: u64) {
        let scope = session_scope(user_id);
        let Ok(rows) = self.store.mcp_list(&scope, "ms_", now).await else { return };
        if rows.len() < MAX_SESSIONS {
            return;
        }
        let mut sessions: Vec<SessionRecord> = rows.into_iter().filter_map(|(_, v)| serde_json::from_str(&v).ok()).collect();
        sessions.sort_by_key(|s| s.last_used_at.unwrap_or(s.created_at));
        let drop_n = sessions.len().saturating_sub(MAX_SESSIONS - 1);
        for s in sessions.into_iter().take(drop_n) {
            for th in &s.token_hashes {
                let _ = self.store.mcp_delete(TOKENS, th).await;
            }
            for rh in &s.refresh_hashes {
                let _ = self.store.mcp_delete(REFRESH, rh).await;
            }
            let _ = self.store.mcp_delete(&scope, &s.id).await;
        }
    }

    /// Currently active MCP-polling devices for `user_id`.
    async fn online_mcp_devices(&self, user_id: &str, now: u64) -> Vec<OnlineDevice> {
        self.store
            .mcp_list(user_id, "mcp_online:", now)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(_, v)| serde_json::from_str::<OnlineDevice>(&v).ok())
            .collect()
    }

    /// Every app/session connected to the account, for `glyph.my/id` and
    /// `GET /v1/account/services`. Older sessions have no scopes stored and
    /// were all created for the AI relay.
    pub(crate) async fn service_sessions(&self, user_id: &str, now: u64) -> Result<Vec<serde_json::Value>, ApiErr> {
        let scope = session_scope(user_id);
        let mut rows: Vec<SessionRecord> = self
            .store
            .mcp_list(&scope, "ms_", now)
            .await
            .map_err(store_err)?
            .into_iter()
            .filter_map(|(_, v)| serde_json::from_str::<SessionRecord>(&v).ok())
            .collect();
        rows.sort_by(|x, y| y.last_used_at.unwrap_or(y.created_at).cmp(&x.last_used_at.unwrap_or(x.created_at)));
        Ok(rows
            .into_iter()
            .map(|s| {
                let scopes = if s.scopes.is_empty() { vec!["mcp".to_string()] } else { s.scopes };
                serde_json::json!({
                    "id": s.id,
                    "name": s.name,
                    "client_id": s.client_id,
                    "client_name": s.client_name,
                    "site": s.site,
                    "kind": s.kind,
                    "service": s.service,
                    "scopes": scopes,
                    "created_at": s.created_at,
                    "last_used_at": s.last_used_at,
                })
            })
            .collect())
    }

    /// Revoke one grant and all of its tokens. `false`: no such session.
    pub(crate) async fn revoke_service_session(&self, user_id: &str, sid: &str, now: u64) -> Result<bool, ApiErr> {
        let scope = session_scope(user_id);
        let Some(raw) = self.store.mcp_get(&scope, sid, now).await.map_err(store_err)? else {
            return Ok(false);
        };
        if let Ok(s) = serde_json::from_str::<SessionRecord>(&raw) {
            for th in &s.token_hashes {
                let _ = self.store.mcp_delete(TOKENS, th).await;
            }
            for rh in &s.refresh_hashes {
                let _ = self.store.mcp_delete(REFRESH, rh).await;
            }
        }
        self.store.mcp_delete(&scope, sid).await.map_err(store_err)?;
        Ok(true)
    }

    pub(crate) async fn mcp_route(&self, svc: &Arc<Services>, req: &Request, path: &str) -> Result<Response, ApiErr> {
        // Glyph ID uses the same OAuth issuer and the same approval mailbox as
        // the AI relay. Turning the relay off must not break "Sign in with
        // Glyph": keep the issuer, the approval poll and session management.
        let glyph_id = path.starts_with("/oauth/")
            || path.starts_with("/.well-known/oauth-")
            || path == "/.well-known/openid-configuration"
            || path == "/v1/mcp/pull"
            || path == "/v1/mcp/approve"
            || path == "/v1/mcp/oauth/claim"
            || path.starts_with("/v1/mcp/sessions");
        if !glyph_id {
            if let Some(e) = Self::mcp_off(svc) {
                return Err(e);
            }
        }
        let origin = self.origin.trim_end_matches('/').to_string();
        let web_origin = svc
            .config
            .share_origin
            .as_deref()
            .map(|s| s.trim_end_matches('/').to_string())
            .unwrap_or_else(|| origin.clone());
        let id_origin = if crate::site::is_official_host(req) || web_origin.eq_ignore_ascii_case(&crate::site::main_origin()) {
            crate::site::id_domain_origin()
        } else {
            format!("{web_origin}/id")
        };
        let m = req.method;
        if m == Method::Options {
            return Ok(cors(Response { status: 204, headers: Vec::new(), body: Body::Bytes(Vec::new()) }));
        }
        let now = svc.rt.now_ms();
        let ip = req.limit_ip().unwrap_or_else(|| "unknown".into());
        match (path, m) {
            (p, Method::Get) if p.starts_with("/.well-known/oauth-protected-resource") => Ok(cors(Response::json(
                200,
                &serde_json::json!({
                    "resource": format!("{origin}/mcp"),
                    "authorization_servers": [origin],
                    "bearer_methods_supported": ["header"],
                    "resource_name": "Glyph",
                }),
            ))),
            ("/.well-known/oauth-authorization-server" | "/.well-known/openid-configuration", Method::Get) => Ok(cors(Response::json(
                200,
                &serde_json::json!({
                    "issuer": origin,
                    "authorization_endpoint": format!("{origin}/oauth/authorize"),
                    "token_endpoint": format!("{origin}/oauth/token"),
                    "registration_endpoint": format!("{origin}/oauth/register"),
                    "response_types_supported": ["code"],
                    "grant_types_supported": ["authorization_code", "refresh_token"],
                    "code_challenge_methods_supported": ["S256"],
                    "token_endpoint_auth_methods_supported": ["none"],
                    "scopes_supported": services::SCOPES.iter().map(|s| s.id).collect::<Vec<_>>(),
                    "userinfo_endpoint": format!("{origin}/oauth/userinfo"),
                    "revocation_endpoint": format!("{origin}/oauth/revoke"),
                    "claims_supported": ["sub", "preferred_username", "picture", "created_at"],
                }),
            ))),
            ("/oauth/register", Method::Post) => {
                self.limit(svc, &format!("mcp-register:{ip}"), 10, 3600).await?;
                let v: serde_json::Value = json_body(req, 16 * 1024)?;
                let uris: Vec<String> = v["redirect_uris"].as_array().map(|a| a.iter().filter_map(|u| u.as_str().map(str::to_string)).collect()).unwrap_or_default();
                if uris.is_empty() || uris.len() > 10 || !uris.iter().all(|u| redirect_ok(u)) {
                    return Ok(oauth_err(400, "invalid_redirect_uri", "redirect_uris must be https, loopback http or an app scheme"));
                }
                let name: String = v["client_name"].as_str().unwrap_or("AI assistant").chars().filter(|c| !c.is_control()).take(60).collect();
                // `scope` is what clients send; `scopes` is the JSON form. No
                // scope at all keeps the old MCP grant, so existing assistants
                // keep working.
                let mut requested: Vec<String> = Vec::new();
                if let Some(raw) = v["scope"].as_str() {
                    requested.extend(raw.split_whitespace().map(str::to_string));
                }
                if let Some(list) = v["scopes"].as_array() {
                    requested.extend(list.iter().filter_map(|s| s.as_str().map(str::to_string)));
                }
                let Some(mut scopes) = services::normalize(&requested) else {
                    return Ok(oauth_err(400, "invalid_scope", "one of the requested scopes is unknown"));
                };
                if scopes.is_empty() {
                    scopes.push("mcp".into());
                }
                let id = format!("mcp_{}", self.random_hex(16));
                let c = Client { name: name.clone(), redirect_uris: uris.clone(), scopes: scopes.clone(), service: None };
                self.store.mcp_put(CLIENTS, &id, &serde_json::to_string(&c).unwrap_or_default(), now + CLIENT_TTL).await.map_err(store_err)?;
                Ok(cors(Response::json(
                    201,
                    &serde_json::json!({
                        "client_id": id,
                        "client_id_issued_at": now / 1000,
                        "client_name": name,
                        "redirect_uris": uris,
                        "grant_types": ["authorization_code", "refresh_token"],
                        "response_types": ["code"],
                        "token_endpoint_auth_method": "none",
                        "scope": scopes.join(" "),
                    }),
                )))
            }
            ("/oauth/authorize", Method::Get) => {
                self.limit(svc, &format!("mcp-auth-page:{ip}"), 30, 60).await?;
                let q = |k: &str| req.query.get(k).map(str::to_string);
                let (Some(client_id), Some(redirect_uri), Some(challenge)) = (q("client_id"), q("redirect_uri"), q("code_challenge")) else {
                    return Ok(authorize_page(None, "Missing client_id, redirect_uri or code_challenge.", &id_origin, &web_origin));
                };
                if q("response_type").as_deref() != Some("code") || q("code_challenge_method").as_deref().unwrap_or("S256") != "S256" {
                    return Ok(authorize_page(None, "Only response_type=code with S256 PKCE is supported.", &id_origin, &web_origin));
                }
                if !valid_pkce_challenge(&challenge) {
                    return Ok(authorize_page(None, "Invalid PKCE code_challenge.", &id_origin, &web_origin));
                }
                let Some(client) = self.store.mcp_get(CLIENTS, &client_id, now).await.map_err(store_err)?.and_then(|c| serde_json::from_str::<Client>(&c).ok()) else {
                    return Ok(authorize_page(None, "Unknown client. The app has to register again.", &id_origin, &web_origin));
                };
                if !client.redirect_uris.contains(&redirect_uri) {
                    return Ok(authorize_page(None, "This redirect address was not registered.", &id_origin, &web_origin));
                }
                let registered = if client.scopes.is_empty() { vec!["mcp".to_string()] } else { client.scopes.clone() };
                let requested = match q("scope").filter(|s| !s.trim().is_empty()) {
                    Some(raw) => match services::parse(&raw) {
                        Some(list) => list,
                        None => return Ok(authorize_page(None, "This app asked for a permission Glyph does not know.", &id_origin, &web_origin)),
                    },
                    None => registered.clone(),
                };
                let scopes = if requested.is_empty() { registered.clone() } else { requested };
                if !scopes.iter().all(|s| registered.contains(s)) {
                    return Ok(authorize_page(None, "This app did not register that permission.", &id_origin, &web_origin));
                }
                let name = client
                    .service
                    .as_deref()
                    .and_then(services::service)
                    .map(|s| s.name)
                    .unwrap_or(&client.name)
                    .to_string();
                let id = self.random_hex(16);
                let auth = Auth {
                    client_id,
                    client_name: name,
                    redirect_uri,
                    code_challenge: challenge,
                    state: q("state"),
                    user_id: None,
                    code: self.confirm_code(),
                    status: "pending".into(),
                    scopes: scopes.clone(),
                    service: client.service,
                };
                self.store.mcp_put(AUTHS, &id, &serde_json::to_string(&auth).unwrap_or_default(), now + AUTH_TTL).await.map_err(store_err)?;
                Ok(authorize_page(Some((&id, &auth.client_name, &auth.code, &scopes)), "", &id_origin, &web_origin))
            }
            ("/oauth/authorize/start", Method::Post) => {
                self.limit(svc, &format!("mcp-auth:{ip}"), 20, 600).await?;
                let v: serde_json::Value = json_body(req, 4096)?;
                let id = v["id"].as_str().unwrap_or("");
                let Some(mut auth) = self.store.mcp_get(AUTHS, id, now).await.map_err(store_err)?.and_then(|a| serde_json::from_str::<Auth>(&a).ok()) else {
                    return Err(ApiErr::not_found("this sign-in expired; start again in the app"));
                };
                if auth.status != "pending" {
                    return Err(ApiErr::not_found("this sign-in expired; start again in the app"));
                }
                let handle = normalize_handle(v["handle"].as_str().unwrap_or("")).map_err(|_| ApiErr::bad_request("not a valid @handle"))?;
                let user = self.store.user_by_handle(&handle).await.map_err(store_err)?;
                // Unknown handles look the same as known ones (no account probing).
                if let Some(u) = user {
                    auth.user_id = Some(u.id.clone());
                    let a = glyph_protocol::mcp::Approval { id: id.to_string(), client: auth.client_name.clone(), code: auth.code.clone() };
                    self.store
                        .mcp_put(&u.id, &format!("approve:{id}"), &serde_json::to_string(&a).unwrap_or_default(), now + AUTH_TTL)
                        .await
                        .map_err(store_err)?;
                }
                self.store.mcp_put(AUTHS, id, &serde_json::to_string(&auth).unwrap_or_default(), now + AUTH_TTL).await.map_err(store_err)?;
                Ok(Response::json(200, &serde_json::json!({ "ok": true })))
            }
            ("/oauth/authorize/poll", Method::Get) => {
                let id = req.query.required("id")?;
                let Some(auth) = self.store.mcp_get(AUTHS, id, now).await.map_err(store_err)?.and_then(|a| serde_json::from_str::<Auth>(&a).ok()) else {
                    return Ok(Response::json(200, &serde_json::json!({ "status": "expired" })));
                };
                if auth.status != "allowed" {
                    return Ok(Response::json(200, &serde_json::json!({ "status": auth.status })));
                }
                let Some(user_id) = auth.user_id.clone() else { return Ok(Response::json(200, &serde_json::json!({ "status": "pending" }))) };
                // Atomically consume the authorization entry so concurrent polls cannot mint 2 codes.
                let taken = self.store.mcp_take(AUTHS, id, now).await.map_err(store_err)?;
                if !taken.iter().any(|(k, _)| k == id) {
                    return Ok(Response::json(200, &serde_json::json!({ "status": "expired" })));
                }
                let code = self.random_hex(24);
                let g = Grant {
                    user_id,
                    client_id: auth.client_id,
                    client_name: auth.client_name,
                    redirect_uri: auth.redirect_uri.clone(),
                    code_challenge: auth.code_challenge,
                    scopes: auth.scopes,
                    service: auth.service,
                };
                self.store.mcp_put(CODES, &hash(&code), &serde_json::to_string(&g).unwrap_or_default(), now + CODE_TTL).await.map_err(store_err)?;
                let mut target = url::Url::parse(&auth.redirect_uri).map_err(|_| ApiErr::bad_request("bad redirect"))?;
                target.query_pairs_mut().append_pair("code", &code);
                if let Some(s) = &auth.state {
                    target.query_pairs_mut().append_pair("state", s);
                }
                target.query_pairs_mut().append_pair("iss", &origin);
                Ok(Response::json(200, &serde_json::json!({ "status": "allowed", "redirect": target.to_string() })))
            }
            ("/oauth/token", Method::Post) => {
                self.limit(svc, &format!("mcp-token:{ip}"), 30, 600).await?;
                let f = form(&req.body);
                let issue = |user_id: String, client_id: String, mut session: SessionRecord, old_refresh_hash: Option<String>| async move {
                    let (access, refresh) = (self.random_hex(32), self.random_hex(32));
                    let (access_hash, refresh_hash) = (hash(&access), hash(&refresh));
                    if session.scopes.is_empty() {
                        session.scopes.push("mcp".into());
                    }
                    let scope = session.scopes.join(" ");
                    if let Some(old_r) = old_refresh_hash {
                        session.refresh_hashes.retain(|h| h != &old_r);
                    }
                    session.token_hashes.push(access_hash.clone());
                    if session.token_hashes.len() > 6 {
                        for dropped in session.token_hashes.drain(..session.token_hashes.len() - 6) {
                            let _ = self.store.mcp_delete(TOKENS, &dropped).await;
                        }
                    }
                    session.refresh_hashes.push(refresh_hash.clone());
                    if session.refresh_hashes.len() > 6 {
                        for dropped in session.refresh_hashes.drain(..session.refresh_hashes.len() - 6) {
                            let _ = self.store.mcp_delete(REFRESH, &dropped).await;
                        }
                    }
                    session.last_used_at = Some(now);
                    self.store
                        .mcp_put(&session_scope(&user_id), &session.id, &serde_json::to_string(&session).unwrap_or_default(), now + REFRESH_TTL_MCP)
                        .await
                        .map_err(store_err)?;
                    let tok_val = serde_json::to_string(&TokenRecord {
                        user_id: user_id.clone(),
                        session_id: Some(session.id.clone()),
                        scopes: session.scopes.clone(),
                        client_id: client_id.clone(),
                    })
                    .unwrap_or_default();
                    self.store.mcp_put(TOKENS, &access_hash, &tok_val, now + ACCESS_TTL_MCP).await.map_err(store_err)?;
                    let r = serde_json::json!({ "user_id": user_id, "client_id": client_id, "session_id": session.id, "scopes": session.scopes }).to_string();
                    self.store.mcp_put(REFRESH, &refresh_hash, &r, now + REFRESH_TTL_MCP).await.map_err(store_err)?;
                    Ok::<_, ApiErr>(cors(Response::json(
                        200,
                        &serde_json::json!({ "access_token": access, "token_type": "Bearer", "expires_in": ACCESS_TTL_MCP / 1000, "refresh_token": refresh, "scope": scope }),
                    )))
                };
                match f.get("grant_type").map(String::as_str) {
                    Some("authorization_code") => {
                        let code = f.get("code").cloned().unwrap_or_default();
                        let key = hash(&code);
                        let taken = self.store.mcp_take(CODES, &key, now).await.map_err(store_err)?;
                        let Some(g) = taken.into_iter().find(|(k, _)| k == &key).and_then(|(_, v)| serde_json::from_str::<Grant>(&v).ok()) else {
                            return Ok(oauth_err(400, "invalid_grant", "code expired or unknown"));
                        };
                        let verifier = f.get("code_verifier").cloned().unwrap_or_default();
                        let challenge = b64(&Sha256::digest(verifier.as_bytes()));
                        if f.get("redirect_uri") != Some(&g.redirect_uri) || f.get("client_id") != Some(&g.client_id) || challenge != g.code_challenge {
                            return Ok(oauth_err(400, "invalid_grant", "redirect_uri, client_id or code_verifier does not match"));
                        }
                        self.enforce_session_cap(&g.user_id, now).await;
                        let client_name = if g.client_name.is_empty() {
                            self.store
                                .mcp_get(CLIENTS, &g.client_id, now)
                                .await
                                .map_err(store_err)?
                                .and_then(|c| serde_json::from_str::<Client>(&c).ok())
                                .map(|c| c.name)
                                .unwrap_or_else(|| "AI assistant".into())
                        } else {
                            g.client_name.clone()
                        };
                        let label = clean_session_label(&client_name, "AI assistant");
                        let session = SessionRecord {
                            id: format!("ms_{}", self.random_hex(12)),
                            name: label.clone(),
                            client_name: label,
                            client_id: Some(g.client_id.clone()),
                            site: site_from_uri(&g.redirect_uri),
                            kind: "oauth".into(),
                            created_at: now,
                            last_used_at: Some(now),
                            token_hashes: Vec::new(),
                            refresh_hashes: Vec::new(),
                            scopes: g.scopes,
                            service: g.service,
                        };
                        issue(g.user_id, g.client_id, session, None).await
                    }
                    Some("refresh_token") => {
                        let key = hash(f.get("refresh_token").map(String::as_str).unwrap_or(""));
                        let taken = self.store.mcp_take(REFRESH, &key, now).await.map_err(store_err)?;
                        let Some(r) = taken.into_iter().find(|(k, _)| k == &key).and_then(|(_, v)| serde_json::from_str::<serde_json::Value>(&v).ok()) else {
                            return Ok(oauth_err(400, "invalid_grant", "refresh token expired or unknown"));
                        };
                        let user_id = r["user_id"].as_str().unwrap_or("").to_string();
                        if self.store.user(&user_id).await.map_err(store_err)?.is_none() {
                            return Ok(oauth_err(400, "invalid_grant", "account deleted"));
                        }
                        let client_id = r["client_id"].as_str().unwrap_or("").to_string();
                        if let Some(sent_cid) = f.get("client_id").filter(|s| !s.is_empty()) {
                            if !client_id.is_empty() && sent_cid != &client_id {
                                return Ok(oauth_err(400, "invalid_grant", "client_id mismatch"));
                            }
                        }
                        let session = if let Some(sid) = r["session_id"].as_str() {
                            let Some(s) = self
                                .store
                                .mcp_get(&session_scope(&user_id), sid, now)
                                .await
                                .map_err(store_err)?
                                .and_then(|v| serde_json::from_str::<SessionRecord>(&v).ok())
                            else {
                                return Ok(oauth_err(400, "invalid_grant", "session revoked"));
                            };
                            s
                        } else {
                            let cname = self
                                .store
                                .mcp_get(CLIENTS, &client_id, now)
                                .await
                                .map_err(store_err)?
                                .and_then(|c| serde_json::from_str::<Client>(&c).ok())
                                .map(|c| clean_session_label(&c.name, "AI assistant"))
                                .unwrap_or_else(|| "AI assistant".into());
                            let scopes: Vec<String> = r["scopes"]
                                .as_array()
                                .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect())
                                .unwrap_or_default();
                            SessionRecord {
                                id: format!("ms_{}", self.random_hex(12)),
                                name: cname.clone(),
                                client_name: cname,
                                client_id: (!client_id.is_empty()).then(|| client_id.clone()),
                                site: None,
                                kind: "oauth".into(),
                                created_at: now,
                                last_used_at: Some(now),
                                token_hashes: Vec::new(),
                                refresh_hashes: Vec::new(),
                                scopes,
                                service: None,
                            }
                        };
                        issue(user_id, client_id, session, Some(key)).await
                    }
                    _ => Ok(oauth_err(400, "unsupported_grant_type", "authorization_code or refresh_token")),
                }
            }
            (p, Method::Get | Method::Post) if p == "/oauth/userinfo" => {
                let invalid = || {
                    let mut r = oauth_err(401, "invalid_token", "the access token is expired, revoked or lacks the identity scope");
                    r.headers.push(("www-authenticate".into(), "Bearer realm=\"Glyph ID\"".into()));
                    r
                };
                let Some(grant) = self.oauth_user(svc, req, "identity").await else { return Ok(invalid()) };
                let Some(user) = self.store.user(&grant.user_id).await.map_err(store_err)? else { return Ok(invalid()) };
                let avatar = self.store.profile(&grant.user_id).await.map_err(store_err)?.and_then(|p| p.avatar);
                // A stable, per-client subject: two apps cannot correlate their
                // users, and the handle can change without breaking the login.
                let pair = if grant.client_id.is_empty() { grant.user_id.clone() } else { format!("{}:{}", grant.client_id, grant.user_id) };
                let sub = format!("{:x}", Sha256::digest(format!("glyph-sub-v1:{pair}").as_bytes()));
                let picture = avatar.map(|sha| format!("{origin}/v1/profiles/{}/images/{sha}", user.handle));
                let mut r = Response::json(
                    200,
                    &serde_json::json!({
                        "sub": sub,
                        "preferred_username": user.handle,
                        "name": format!("@{}", user.handle),
                        "picture": picture,
                        "created_at": user.created_at,
                        "scope": grant.scopes.join(" "),
                    }),
                );
                r.headers.push(("cache-control".into(), "no-store".into()));
                Ok(cors(r))
            }
            ("/oauth/revoke", Method::Post) => {
                // RFC 7009: always answer 200, so a caller cannot probe tokens.
                let f = form(&req.body);
                let Some(token) = f.get("token").filter(|t| !t.is_empty()) else {
                    return Ok(cors(Response { status: 200, headers: Vec::new(), body: Body::Bytes(Vec::new()) }));
                };
                let key = hash(token);
                let mut found: Option<(String, Option<String>)> = None;
                if let Some(raw) = self.store.mcp_get(TOKENS, &key, now).await.map_err(store_err)? {
                    if let Ok(rec) = serde_json::from_str::<TokenRecord>(&raw) {
                        found = Some((rec.user_id, rec.session_id));
                    }
                }
                if found.is_none() {
                    if let Some(raw) = self.store.mcp_get(REFRESH, &key, now).await.map_err(store_err)? {
                        if let Ok(r) = serde_json::from_str::<serde_json::Value>(&raw) {
                            found = Some((
                                r["user_id"].as_str().unwrap_or("").to_string(),
                                r["session_id"].as_str().map(str::to_string),
                            ));
                        }
                    }
                }
                if let Some((user_id, Some(sid))) = found {
                    let scope = session_scope(&user_id);
                    if let Some(raw) = self.store.mcp_get(&scope, &sid, now).await.map_err(store_err)? {
                        if let Ok(s) = serde_json::from_str::<SessionRecord>(&raw) {
                            for th in &s.token_hashes {
                                let _ = self.store.mcp_delete(TOKENS, th).await;
                            }
                            for rh in &s.refresh_hashes {
                                let _ = self.store.mcp_delete(REFRESH, rh).await;
                            }
                        }
                    }
                    let _ = self.store.mcp_delete(&scope, &sid).await;
                }
                let _ = self.store.mcp_delete(TOKENS, &key).await;
                let _ = self.store.mcp_delete(REFRESH, &key).await;
                Ok(cors(Response { status: 200, headers: Vec::new(), body: Body::Bytes(Vec::new()) }))
            }
            ("/mcp", Method::Post) => {
                let Some(user_id) = self.oauth_user(svc, req, "mcp").await.map(|u| u.user_id) else { return Ok(self.unauth_mcp()) };
                let msg: serde_json::Value = match serde_json::from_slice(&req.body) {
                    Ok(v) => v,
                    Err(_) => {
                        return Ok(cors(Response::json(
                            400,
                            &serde_json::json!({ "jsonrpc": "2.0", "id": serde_json::Value::Null, "error": { "code": -32700, "message": "parse error: the body is not valid JSON" } }),
                        )));
                    }
                };
                let batch = msg.is_array();
                let msgs: Vec<serde_json::Value> = match msg {
                    serde_json::Value::Array(a) => a.into_iter().take(20).collect(),
                    m => vec![m],
                };
                // Execute JSON-RPC batch items concurrently so multi-tool turns stay fast.
                let results = join_all(msgs.iter().map(|m| self.mcp_answer(svc, &user_id, m))).await;
                let mut answers = Vec::with_capacity(results.len());
                for r in results {
                    if let Some(a) = r? {
                        answers.push(a);
                    }
                }
                if answers.is_empty() {
                    return Ok(cors(Response { status: 202, headers: Vec::new(), body: Body::Bytes(Vec::new()) }));
                }
                let out = if batch { serde_json::Value::Array(answers) } else { answers.into_iter().next().unwrap_or_default() };
                Ok(cors(Response::json(200, &out)))
            }
            ("/mcp", _) => {
                let mut r = cors(Response { status: 405, headers: Vec::new(), body: Body::Bytes(Vec::new()) });
                r.headers.push(("allow".into(), "POST, OPTIONS".into()));
                Ok(r)
            }
            ("/v1/mcp/token", Method::Post) => {
                let a = self.auth(svc, req).await?;
                let opt: glyph_protocol::mcp::TokenRequest = if req.body.is_empty() {
                    Default::default()
                } else {
                    json_body(req, 4096)?
                };
                self.enforce_session_cap(&a.user.id, now).await;
                let label = clean_session_label(opt.name.as_deref().unwrap_or(""), "Manual token");
                let origin_site = req
                    .header("origin")
                    .or_else(|| req.header("referer"))
                    .and_then(site_from_uri)
                    .or_else(|| site_from_uri(&origin));
                let token = self.random_hex(32);
                let tok_hash = hash(&token);
                let sid = format!("ms_{}", self.random_hex(12));
                let session = SessionRecord {
                    id: sid.clone(),
                    name: label,
                    client_name: "Manual token".into(),
                    client_id: None,
                    site: origin_site,
                    kind: "token".into(),
                    created_at: now,
                    last_used_at: None,
                    token_hashes: vec![tok_hash.clone()],
                    refresh_hashes: Vec::new(),
                    scopes: vec!["mcp".into()],
                    service: None,
                };
                self.store
                    .mcp_put(&session_scope(&a.user.id), &sid, &serde_json::to_string(&session).unwrap_or_default(), now + REFRESH_TTL_MCP)
                    .await
                    .map_err(store_err)?;
                let tok_val = serde_json::to_string(&TokenRecord {
                    user_id: a.user.id.clone(),
                    session_id: Some(sid.clone()),
                    scopes: vec!["mcp".into()],
                    client_id: String::new(),
                })
                .unwrap_or_default();
                self.store.mcp_put(TOKENS, &tok_hash, &tok_val, now + REFRESH_TTL_MCP).await.map_err(store_err)?;
                Ok(Response::json(200, &glyph_protocol::mcp::TokenResponse { token, url: format!("{origin}/mcp"), session_id: Some(sid) }))
            }
            ("/v1/mcp/access", Method::Get) => {
                let a = self.auth(svc, req).await?;
                let state = self.saved_access_state(&a.user.id, now).await?;
                Ok(Response::json(200, &state))
            }
            ("/v1/mcp/access", Method::Put) => {
                let a = self.auth(svc, req).await?;
                let body: serde_json::Value = json_body(req, 4096)?;
                if !body.is_object() {
                    return Err(ApiErr::bad_request("expected an object of areas"));
                }
                let prev = self.saved_access_raw(&a.user.id, now).await?;
                let mut access = prev.as_ref().map(|s| s.access).unwrap_or_default();
                // Support both top-level area keys and nested `access` object.
                access.merge_json(&body);
                if let Some(inner) = body.get("access").filter(|v| v.is_object()) {
                    access.merge_json(inner);
                }
                let enabled = body.get("enabled").and_then(serde_json::Value::as_bool).or_else(|| prev.and_then(|s| s.enabled));
                let stored = StoredAccess { access, enabled, updated_at: Some(now) };
                self.store
                    .mcp_put(ACCESS, &a.user.id, &serde_json::to_string(&stored).unwrap_or_default(), now + ACCESS_TTL)
                    .await
                    .map_err(store_err)?;
                Ok(Response::json(
                    200,
                    &glyph_protocol::mcp::AccessState {
                        access: Some(stored.access),
                        enabled: stored.enabled,
                        updated_at: stored.updated_at,
                    },
                ))
            }
            ("/v1/mcp/sessions", Method::Get) => {
                let a = self.auth(svc, req).await?;
                let scope = session_scope(&a.user.id);
                let mut rows: Vec<SessionRecord> = self
                    .store
                    .mcp_list(&scope, "ms_", now)
                    .await
                    .map_err(store_err)?
                    .into_iter()
                    .filter_map(|(_, v)| serde_json::from_str::<SessionRecord>(&v).ok())
                    .collect();
                rows.sort_by(|x, y| y.last_used_at.unwrap_or(y.created_at).cmp(&x.last_used_at.unwrap_or(x.created_at)));
                let wire: Vec<glyph_protocol::mcp::Session> = rows.iter().map(SessionRecord::to_wire).collect();
                Ok(Response::json(200, &wire))
            }
            (p, m) if p.starts_with("/v1/mcp/sessions/") => {
                let a = self.auth(svc, req).await?;
                let sid = p.trim_start_matches("/v1/mcp/sessions/");
                if sid.is_empty() || sid.contains('/') {
                    return Err(ApiErr::not_found("no such session"));
                }
                let scope = session_scope(&a.user.id);
                let Some(mut rec) = self.store.mcp_get(&scope, sid, now).await.map_err(store_err)?.and_then(|v| serde_json::from_str::<SessionRecord>(&v).ok()) else {
                    return Err(ApiErr::not_found("no such session"));
                };
                match m {
                    Method::Patch => {
                        let patch: glyph_protocol::mcp::SessionPatch = json_body(req, 4096)?;
                        rec.name = clean_session_label(&patch.name, &rec.client_name);
                        self.store
                            .mcp_put(&scope, sid, &serde_json::to_string(&rec).unwrap_or_default(), now + REFRESH_TTL_MCP)
                            .await
                            .map_err(store_err)?;
                        Ok(Response::json(200, &rec.to_wire()))
                    }
                    Method::Delete => {
                        for th in &rec.token_hashes {
                            let _ = self.store.mcp_delete(TOKENS, th).await;
                        }
                        for rh in &rec.refresh_hashes {
                            let _ = self.store.mcp_delete(REFRESH, rh).await;
                        }
                        self.store.mcp_delete(&scope, sid).await.map_err(store_err)?;
                        Ok(Response::json(200, &serde_json::json!({})))
                    }
                    _ => Err(method()),
                }
            }
            ("/v1/mcp/oauth/claim", Method::Post) => {
                let a = self.auth(svc, req).await?;
                let req_claim: glyph_protocol::mcp::ClaimRequest = json_body(req, 4096)?;
                let Some(mut auth) = self.store.mcp_get(AUTHS, &req_claim.id, now).await.map_err(store_err)?.and_then(|x| serde_json::from_str::<Auth>(&x).ok()) else {
                    return Err(ApiErr::not_found("this request expired"));
                };
                if auth.status != "pending" || (auth.user_id.is_some() && auth.user_id.as_deref() != Some(a.user.id.as_str())) {
                    return Err(ApiErr::not_found("this request expired"));
                }
                auth.user_id = Some(a.user.id.clone());
                self.store.mcp_put(AUTHS, &req_claim.id, &serde_json::to_string(&auth).unwrap_or_default(), now + AUTH_TTL).await.map_err(store_err)?;
                Ok(Response::json(
                    200,
                    &serde_json::json!({
                        "id": req_claim.id,
                        "client": auth.client_name,
                        "code": auth.code,
                        "scopes": if auth.scopes.is_empty() { vec!["mcp".to_string()] } else { auth.scopes },
                    }),
                ))
            }
            ("/v1/mcp/pull", Method::Get) => {
                let a = self.auth(svc, req).await?;
                let platform = req.query.get("platform").unwrap_or(&a.device.platform);
                let supports_plugins = req
                    .query
                    .get("plugins")
                    .map(|v| v != "0" && v != "false")
                    .unwrap_or_else(|| platform != "web" && platform != "wearos");
                let online_key = format!("mcp_online:{}", a.device.id);
                // Refresh online presence lazily (at most once per ONLINE_REFRESH) to save D1 writes.
                let prev_online = self
                    .store
                    .mcp_get(&a.user.id, &online_key, now)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|v| serde_json::from_str::<OnlineDevice>(&v).ok());
                if prev_online.is_none_or(|o| now.saturating_sub(o.at) >= ONLINE_REFRESH || o.plugins != supports_plugins) {
                    let rec = OnlineDevice {
                        device_id: a.device.id.clone(),
                        name: a.device.name.clone(),
                        platform: platform.to_string(),
                        plugins: supports_plugins,
                        at: now,
                    };
                    let _ = self.store.mcp_put(&a.user.id, &online_key, &serde_json::to_string(&rec).unwrap_or_default(), now + ONLINE_TTL).await;
                }
                let psync_key = format!("psync:{}", a.device.id);
                let wait = if req.query.get("wait").is_some_and(|w| w == "0") { 0 } else { glyph_protocol::mcp::PULL_WAIT_MS };
                let deadline = now + wait;
                let mut seen_approvals: Vec<String> = req
                    .query
                    .get("seen")
                    .map(|s| s.split(',').filter(|x| !x.is_empty()).map(String::from).collect())
                    .unwrap_or_default();
                let wants_pending = req.query.get("pending").is_some_and(|v| v == "1");
                loop {
                    let t = svc.rt.now_ms();
                    let mut calls: Vec<glyph_protocol::mcp::Call> = self
                        .store
                        .mcp_take(&a.user.id, "call:", t)
                        .await
                        .map_err(store_err)?
                        .into_iter()
                        .filter_map(|(_, v)| serde_json::from_str(&v).ok())
                        .collect();
                    if supports_plugins {
                        let pcalls = self.store.mcp_take(&a.user.id, "pcall:", t).await.map_err(store_err)?;
                        calls.extend(pcalls.into_iter().filter_map(|(_, v)| serde_json::from_str::<glyph_protocol::mcp::Call>(&v).ok()));
                    }
                    // Device-targeted calls for this specific device.
                    let dcalls = self.store.mcp_take(&a.user.id, &format!("dcall:{}:", a.device.id), t).await.map_err(store_err)?;
                    calls.extend(dcalls.into_iter().filter_map(|(_, v)| serde_json::from_str::<glyph_protocol::mcp::Call>(&v).ok()));

                    // Non-destructive read of pending OAuth approvals so a background phone
                    // never steals the prompt from the user's open desktop/web window.
                    let open: Vec<glyph_protocol::mcp::Approval> = self
                        .store
                        .mcp_list(&a.user.id, "approve:", t)
                        .await
                        .map_err(store_err)?
                        .into_iter()
                        .filter_map(|(_, v)| serde_json::from_str::<glyph_protocol::mcp::Approval>(&v).ok())
                        .collect();
                    let pending: Vec<String> = open.iter().map(|ap| ap.id.clone()).collect();
                    // A prompt the app shows was answered elsewhere or expired:
                    // answer now so it closes on every device. Only for apps that
                    // read `pending` (older ones would ask again right away).
                    let closed = wants_pending && seen_approvals.iter().any(|s| !pending.contains(s));
                    let approvals: Vec<glyph_protocol::mcp::Approval> =
                        open.into_iter().filter(|ap| !seen_approvals.iter().any(|s| s == &ap.id)).collect();
                    let psync = !self.store.mcp_take(&a.user.id, &psync_key, t).await.map_err(store_err)?.is_empty();
                    if !calls.is_empty() || !approvals.is_empty() || closed || psync || t >= deadline {
                        let access_state = if psync || !calls.is_empty() || t >= deadline {
                            self.saved_access_state(&a.user.id, t).await.ok().filter(|s| s.access.is_some() || s.enabled.is_some())
                        } else {
                            None
                        };
                        return Ok(Response::json(
                            200,
                            &glyph_protocol::mcp::PullResponse {
                                calls,
                                approvals,
                                pending: Some(pending),
                                plugin_sync: psync,
                                access_state,
                            },
                        ));
                    }
                    // Avoid tight spinning on unchanged approvals if client didn't pass `seen`.
                    if seen_approvals.is_empty() {
                        seen_approvals.clear();
                    }
                    svc.rt.sleep(PULL_POLL_MS).await;
                }
            }
            ("/v1/mcp/result", Method::Post) => {
                let a = self.auth(svc, req).await?;
                let r: glyph_protocol::mcp::ResultRequest = json_body(req, 2 * 1024 * 1024)?;
                if r.id.is_empty() || r.id.len() > 64 || !r.id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
                    return Err(ApiErr::bad_request("bad call id"));
                }
                self.store
                    .mcp_put(&a.user.id, &format!("result:{}", r.id), &r.result.to_string(), now + CALL_TTL)
                    .await
                    .map_err(store_err)?;
                Ok(Response::json(200, &serde_json::json!({})))
            }
            ("/v1/mcp/approve", Method::Post) => {
                let a = self.auth(svc, req).await?;
                let d: glyph_protocol::mcp::Decision = json_body(req, 4096)?;
                let Some(mut auth) = self.store.mcp_get(AUTHS, &d.id, now).await.map_err(store_err)?.and_then(|x| serde_json::from_str::<Auth>(&x).ok()) else {
                    return Err(ApiErr::not_found("this request expired"));
                };
                if auth.user_id.as_deref() != Some(a.user.id.as_str()) {
                    return Err(ApiErr::not_found("this request expired"));
                }
                auth.status = if d.allow { "allowed" } else { "denied" }.into();
                self.store.mcp_put(AUTHS, &d.id, &serde_json::to_string(&auth).unwrap_or_default(), now + AUTH_TTL).await.map_err(store_err)?;
                // Remove broadcast approval from all devices now that it was decided.
                let _ = self.store.mcp_delete(&a.user.id, &format!("approve:{}", d.id)).await;
                Ok(Response::json(200, &serde_json::json!({})))
            }
            _ => Err(ApiErr::not_found("unknown endpoint")),
        }
    }

    async fn saved_access_raw(&self, user_id: &str, now: u64) -> Result<Option<StoredAccess>, ApiErr> {
        Ok(self.store.mcp_get(ACCESS, user_id, now).await.map_err(store_err)?.and_then(|v| parse_stored_access(&v)))
    }

    async fn saved_access_state(&self, user_id: &str, now: u64) -> Result<glyph_protocol::mcp::AccessState, ApiErr> {
        Ok(match self.saved_access_raw(user_id, now).await? {
            Some(s) => glyph_protocol::mcp::AccessState {
                access: Some(s.access),
                enabled: s.enabled,
                updated_at: s.updated_at,
            },
            None => glyph_protocol::mcp::AccessState::default(),
        })
    }

    /// One JSON-RPC message from an assistant (`None` for notifications).
    async fn mcp_answer(&self, svc: &Services, user_id: &str, m: &serde_json::Value) -> Result<Option<serde_json::Value>, ApiErr> {
        let Some(id) = m.get("id").filter(|v| !v.is_null()).cloned() else { return Ok(None) };
        let method = m["method"].as_str().unwrap_or("");
        if method.starts_with("notifications/") {
            return Ok(None);
        }
        let params = m.get("params").cloned().unwrap_or_else(|| serde_json::json!({}));
        let ok = |result: serde_json::Value| serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result });
        let err = |code: i64, message: String| serde_json::json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } });

        let now = svc.rt.now_ms();
        let stored = if matches!(method, "tools/list" | "tools/call") { self.saved_access_raw(user_id, now).await? } else { None };
        let perms = stored.as_ref().map(|s| s.access).unwrap_or_default();

        // Instant `tools/list`: answered directly from the user's saved account
        // permissions (never stalling 3s on relay, never leaking default-off tools).
        if method == "tools/list" {
            let tools = if stored.as_ref().and_then(|s| s.enabled) == Some(false) {
                // Only always-allowed docs tools when MCP is turned off across devices.
                glyph_protocol::mcp::tools()
                    .into_iter()
                    .filter(|t| t["name"].as_str().is_some_and(glyph_protocol::mcp::always_allowed))
                    .collect()
            } else {
                perms.tools()
            };
            return Ok(Some(ok(serde_json::json!({ "tools": tools }))));
        }

        if let Some(r) = glyph_protocol::mcp::handle_meta_with_params(method, &params, "glyph-server", &svc.config.server_version) {
            return Ok(Some(match r {
                Ok(v) => ok(v),
                Err((c, msg)) => err(c, msg),
            }));
        }
        if method != "tools/call" {
            return Ok(None);
        }

        let name = params["name"].as_str().unwrap_or("").to_string();
        if !glyph_protocol::mcp::tools().iter().any(|t| t["name"] == name.as_str()) {
            return Ok(Some(err(-32602, format!("unknown tool: {name}"))));
        }
        if !glyph_protocol::mcp::always_allowed(&name) && stored.as_ref().and_then(|s| s.enabled) == Some(false) {
            return Ok(Some(ok(glyph_protocol::mcp::text_result(
                &"AI assistant access (MCP) is turned off in Glyph: Settings › Integrations › AI assistants.".into(),
                true,
            ))));
        }
        if !perms.allows(&name) {
            return Ok(Some(ok(glyph_protocol::mcp::text_result(
                &format!("The user does not allow AI assistants to use `{name}` (Glyph: Settings › Integrations › AI assistants).").into(),
                true,
            ))));
        }

        let arguments = params.get("arguments").cloned().unwrap_or_else(|| serde_json::json!({}));

        // 1) Docs & error-code tools: answer directly in-process (10x faster, zero relay hop, works offline).
        if matches!(name.as_str(), "error_lookup" | "error_search") {
            let errors_origin = crate::site::errors_url();
            if let Some(res) = crate::site::errors::mcp_call_tool(&errors_origin, &name, &arguments) {
                return Ok(Some(ok(res)));
            }
        }
        if matches!(name.as_str(), "docs_search" | "docs_read") {
            let docs_tool = if name == "docs_search" { "search_docs" } else { "read_doc" };
            let docs_origin = svc
                .config
                .share_origin
                .as_deref()
                .map(|s| format!("{}/docs", s.trim_end_matches('/')))
                .unwrap_or_else(crate::site::docs_url);
            let res = crate::site::docs::mcp::call_tool(svc, &docs_origin, docs_tool, &arguments).await;
            return Ok(Some(ok(res)));
        }

        // 2) Server-capable plugin tools (work even when ZERO devices are online!).
        let local_only = arguments["local_only"].as_bool().unwrap_or(false);
        let has_inline_pkg = arguments["zip_base64"].as_str().is_some_and(|s| !s.trim().is_empty())
            || arguments["files"].as_object().is_some_and(|m| !m.is_empty());

        if name == "check_own_plugin" && has_inline_pkg {
            return Ok(Some(ok(self.mcp_check_own_plugin(&arguments))));
        }

        if name == "install_own_plugin" && !local_only && has_inline_pkg {
            let online = self.online_mcp_devices(user_id, now).await;
            let online_ids: Vec<String> = online.iter().map(|d| d.device_id.clone()).collect();
            let res = self.mcp_install_own_plugin(svc, user_id, &arguments, &online_ids).await?;
            return Ok(Some(ok(res)));
        }

        if name == "install_plugin" && !local_only {
            let online = self.online_mcp_devices(user_id, now).await;
            let online_ids: Vec<String> = online.iter().map(|d| d.device_id.clone()).collect();
            let res = self.mcp_install_marketplace_plugin(svc, user_id, &arguments, &online_ids).await?;
            return Ok(Some(ok(res)));
        }

        if name == "uninstall_plugin" && !local_only {
            if let Some(pid) = arguments["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if let Some(res) = self.mcp_uninstall_synced_plugin(svc, user_id, pid).await? {
                    return Ok(Some(ok(res)));
                }
            }
        }

        if name == "enable_plugin" {
            if let (Some(pid), Some(on)) = (arguments["id"].as_str().map(str::trim).filter(|s| !s.is_empty()), arguments["on"].as_bool()) {
                if let Some(res) = self.mcp_enable_synced_plugin(svc, user_id, pid, on).await? {
                    return Ok(Some(ok(res)));
                }
            }
        }

        // 3) Check online MCP devices for smart routing & offline fallbacks.
        let online = self.online_mcp_devices(user_id, now).await;
        let needs_plugins = matches!(glyph_protocol::mcp::tool_area(&name), Some((glyph_protocol::mcp::Area::Plugins, _)));

        if name == "list_plugins" && !online.iter().any(|d| d.plugins) {
            let res = self.mcp_list_synced_plugins(user_id, now).await?;
            return Ok(Some(ok(res)));
        }

        if name == "list_devices" && online.is_empty() {
            let all = self.store.devices(user_id).await.unwrap_or_default();
            let devs: Vec<serde_json::Value> = all
                .into_iter()
                .map(|d| {
                    serde_json::json!({
                        "id": d.id,
                        "name": d.name,
                        "platform": d.platform,
                        "online": false,
                        "mcp_online": false,
                        "last_seen": d.last_seen,
                    })
                })
                .collect();
            return Ok(Some(ok(glyph_protocol::mcp::text_result(
                &serde_json::json!({
                    "account_devices": devs,
                    "network_devices": [],
                    "note": "No device is currently online. You can still install plugins to any registered device (or all devices). The server will deliver them as soon as each device reconnects."
                }),
                false,
            ))));
        }

        // Route plugin calls only to plugin-capable devices so web players never steal them.
        let prefix = if needs_plugins { "pcall:" } else { "call:" };
        Ok(Some(ok(match self.relay_with_prefix(svc, user_id, prefix, &name, arguments, glyph_protocol::mcp::CALL_TIMEOUT_MS).await? {
            Some(v) => v,
            None => {
                if needs_plugins && !online.is_empty() && !online.iter().any(|d| d.plugins) {
                    glyph_protocol::mcp::text_result(
                        &"Only Glyph Web is online right now, which does not support local-only plugin actions. Omit `local_only` (and send `files` or `zip_base64`) to sync the plugin to your desktop/mobile devices automatically, or open Glyph on desktop/mobile.".into(),
                        true,
                    )
                } else {
                    glyph_protocol::mcp::text_result(
                        &"Glyph did not answer. Open the app on a device signed in to this account and turn on Settings › Integrations › AI assistants (MCP) › Through the server.".into(),
                        true,
                    )
                }
            }
        })))
    }

    /// Queues one call for the user's app and waits up to `timeout_ms` for its answer.
    async fn relay_with_prefix(
        &self,
        svc: &Services,
        user_id: &str,
        prefix: &str,
        name: &str,
        arguments: serde_json::Value,
        timeout_ms: u64,
    ) -> Result<Option<serde_json::Value>, ApiErr> {
        let call_id = self.random_hex(12);
        let call = glyph_protocol::mcp::Call { id: call_id.clone(), name: name.to_string(), arguments };
        let now = svc.rt.now_ms();
        let call_key = format!("{prefix}{call_id}");
        self.store
            .mcp_put(user_id, &call_key, &serde_json::to_string(&call).unwrap_or_default(), now + CALL_TTL)
            .await
            .map_err(store_err)?;
        // Wake connected apps over their live WebSocket so they pull immediately.
        if let Some(push) = &self.push {
            push.send(&format!("playback:{user_id}"), jam::To::All, Some(r#"{"t":"mcp_wake"}"#), None).await;
        }
        let deadline = now + timeout_ms;
        let result_key = format!("result:{call_id}");
        let mut wait_ms = 50u64;
        loop {
            svc.rt.sleep(wait_ms).await;
            wait_ms = POLL_MS;
            let t = svc.rt.now_ms();
            if let Some(r) = self.store.mcp_get(user_id, &result_key, t).await.map_err(store_err)? {
                let _ = self.store.mcp_delete(user_id, &result_key).await;
                return Ok(Some(serde_json::from_str(&r).unwrap_or_else(|_| glyph_protocol::mcp::text_result(&"bad answer from the app".into(), true))));
            }
            if t >= deadline {
                let _ = self.store.mcp_delete(user_id, &call_key).await;
                return Ok(None);
            }
        }
    }
}

/// The sign-in page an app or AI assistant opens: one-click confirm in
/// Glyph ID (`id.glyph.my/#oauth=...`), backwards-compatible Glyph Web link,
/// or confirm via `@handle` on any signed-in device.
fn authorize_page(auth: Option<(&str, &str, &str, &[String])>, error: &str, id_origin: &str, web_origin: &str) -> Response {
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    let id_base = id_origin.trim_end_matches('/');
    let id_host = esc(id_base.split_once("://").map_or(id_base, |(_, h)| h));
    let web_base = web_origin.trim_end_matches('/');
    let id_href = if id_base.ends_with("/id") {
        format!("{id_base}#oauth=")
    } else {
        format!("{id_base}/#oauth=")
    };
    let body = match auth {
        Some((id, client, code, scopes)) => {
            let perms: String = services::titles(scopes)
                .into_iter()
                .map(|(title, desc)| format!("<li><b>{}</b><span>{}</span></li>", esc(title), esc(desc)))
                .collect();
            format!(
                r#"<h1>Connect {client}</h1>
<p class="sub">{client} wants to use your Glyph ID.</p>
<ul class="perms">{perms}</ul>
<a id="id-btn" class="web-btn" href="{id_href}{id_esc}" target="_blank" rel="noopener">Approve in Glyph ID</a>
<a id="web-btn" class="alt-btn" href="{web_base}/web/#mcp-connect={id_esc}" target="_blank" rel="noopener">Or approve in Glyph Web</a>
<div class="div"><span>or confirm on a signed-in device</span></div>
<form id="f"><label for="h">Your Glyph handle</label><input id="h" placeholder="@handle" autocomplete="username" required><div class="row"><button id="go" type="submit">Send confirmation</button></div></form>
<div id="wait" hidden>
  <p class="sub">Approve the request in Glyph ID or any signed-in Glyph app. Match this code:</p>
  <div class="code-row"><div class="code" id="code">{code}</div><button type="button" class="copy" id="copy">Copy</button></div>
  <p class="muted" id="hint">Waiting for confirmation... You can review and revoke access later at {id_host}.</p>
</div>
<p id="msg" class="muted"></p>
<script>
const id={id:?};const msg=document.getElementById('msg');const h=document.getElementById('h');const go=document.getElementById('go');let polling=false;let fails=0;
try{{const saved=localStorage.getItem('glyph:mcp-handle');if(saved&&h)h.value=saved}}catch{{}}
document.getElementById('copy')?.addEventListener('click',async()=>{{try{{await navigator.clipboard.writeText(document.getElementById('code').textContent);document.getElementById('copy').textContent='Copied';setTimeout(()=>document.getElementById('copy').textContent='Copy',1500)}}catch{{}}}});
function startPoll(){{if(polling)return;polling=true;poll()}}
document.getElementById('id-btn').addEventListener('click',()=>{{document.getElementById('wait').hidden=false;startPoll()}});
document.getElementById('web-btn').addEventListener('click',()=>{{document.getElementById('wait').hidden=false;startPoll()}});
document.getElementById('f').onsubmit=async e=>{{e.preventDefault();msg.textContent='';go.disabled=true;
 const handle=h.value.trim();try{{localStorage.setItem('glyph:mcp-handle',handle)}}catch{{}}
 try{{
  const r=await fetch('/oauth/authorize/start',{{method:'POST',headers:{{'content-type':'application/json'}},body:JSON.stringify({{id,handle}})}});
  if(!r.ok){{msg.textContent=(await r.json().catch(()=>({{}}))).message||'Something went wrong.';go.disabled=false;return}}
  document.getElementById('f').hidden=true;document.getElementById('wait').hidden=false;startPoll();
 }}catch{{msg.textContent='Network error. Check your connection and try again.';go.disabled=false}}}};
async function poll(){{
 try{{
  const r=await fetch('/oauth/authorize/poll?id='+encodeURIComponent(id));
  if(!r.ok)throw new Error('http '+r.status);
  const j=await r.json();fails=0;
  if(j.status==='allowed'){{msg.textContent='Connected. Returning to the app...';location.href=j.redirect;return}}
  if(j.status==='denied'){{msg.textContent='Declined in Glyph.';polling=false;return}}
  if(j.status==='expired'){{msg.textContent='This sign-in expired. Start again in the app.';polling=false;return}}
 }}catch{{
  fails++;if(fails>=20){{msg.textContent='Connection lost. Reload or start again in the app.';polling=false;return}}
  msg.textContent='Connection hiccup, retrying...';
 }}
 setTimeout(poll,fails?Math.min(4000,1000*fails):1000)}}
</script>"#,
                client = esc(client),
                code = esc(code),
                id_esc = esc(id),
                id = id,
                id_href = esc(&id_href),
                web_base = esc(web_base),
                perms = perms,
            )
        }
        None => format!("<h1>Something went wrong</h1><p class=\"sub\">{}</p>", esc(error)),
    };
    let html = format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Glyph ID · Connect an app</title><link rel="icon" type="image/svg+xml" href="/favicon-id.svg">
<style>*{{box-sizing:border-box}}@keyframes fadein{{from{{opacity:0;transform:translateY(4px)}}to{{opacity:1;transform:none}}}}body{{background:#050505;color:#f2f2f2;font:14px/1.5 Inter,system-ui,-apple-system,"Segoe UI",sans-serif;display:grid;place-items:center;min-height:100vh;margin:0;padding:16px}}main{{width:100%;max-width:460px;padding:26px;border-radius:14px;background:#111113;display:flex;flex-direction:column;gap:14px;animation:fadein .22s cubic-bezier(.22,1,.36,1) both}}.logo{{display:inline-flex;align-items:center;gap:6px;font:700 16px/1 Inter,system-ui,sans-serif;letter-spacing:-.03em;color:#fff}}.logo .mark{{width:22px;height:22px;flex:none;color:#fff}}.logo .mark .g{{fill:#ff5fd2}}.logo-sub{{margin-left:4px;padding-left:8px;border-left:1px solid rgba(255,255,255,.16);font:500 13px/1 Inter,system-ui,sans-serif;letter-spacing:-.01em;color:rgba(255,255,255,.64)}}h1{{margin:2px 0 0;font-size:20px;font-weight:600;letter-spacing:-.015em;color:#fff}}p{{margin:0}}.sub{{color:rgba(255,255,255,.68)}}.web-btn,.alt-btn{{height:40px;border-radius:8px;font-weight:600;font-size:13.5px;text-decoration:none;display:flex;align-items:center;justify-content:center;cursor:pointer;transition:opacity .14s ease-out,background-color .14s ease-out,transform .18s cubic-bezier(.22,1,.36,1)}}.web-btn{{background:#fff;color:#000}}.web-btn:hover{{opacity:.88}}.web-btn:active,.alt-btn:active,button:active{{transform:scale(.98)}}.alt-btn{{background:rgba(255,255,255,.07);color:rgba(255,255,255,.88);height:36px;font-size:13px;font-weight:500}}.alt-btn:hover{{background:rgba(255,255,255,.12)}}.div{{display:flex;align-items:center;gap:10px;color:rgba(255,255,255,.4);font-size:12px;margin:2px 0}}.div::before,.div::after{{content:'';flex:1;height:1px;background:rgba(255,255,255,.08)}}form,#wait{{display:flex;flex-direction:column;gap:8px}}[hidden]{{display:none!important}}label{{font-size:12.5px;color:rgba(255,255,255,.55)}}input{{width:100%;height:38px;padding:0 12px;border-radius:8px;border:0;background:rgba(255,255,255,.07);color:#fff;font:inherit;font-size:13.5px;outline:none;transition:background-color .14s,box-shadow .14s}}input:focus{{background:rgba(255,255,255,.11);box-shadow:inset 0 0 0 1px rgba(255,95,210,.45)}}input::placeholder{{color:rgba(255,255,255,.35)}}.row{{display:flex;justify-content:flex-end;margin-top:6px}}button{{height:38px;padding:0 18px;border-radius:8px;border:0;background:rgba(255,255,255,.1);color:#fff;font:inherit;font-size:13px;font-weight:600;cursor:pointer;transition:background-color .14s,transform .18s cubic-bezier(.22,1,.36,1)}}button:hover{{background:rgba(255,255,255,.16)}}button:disabled{{opacity:.45;cursor:default}}.code-row{{display:flex;gap:8px;align-items:stretch}}.perms{{list-style:none;margin:0;padding:0;display:flex;flex-direction:column;gap:6px}}.perms li{{display:flex;flex-direction:column;gap:2px;padding:10px 12px;border-radius:9px;background:rgba(255,255,255,.045)}}.perms b{{font-size:13px;font-weight:600;color:#fff}}.perms span{{font-size:12px;color:rgba(255,255,255,.58)}}.code{{flex:1;height:52px;display:flex;align-items:center;justify-content:center;border-radius:9px;background:rgba(255,255,255,.06);font:700 22px "JetBrains Mono",ui-monospace,monospace;letter-spacing:2px;color:#ff5fd2}}.copy{{height:52px;padding:0 16px}}.muted{{color:rgba(255,255,255,.5);font-size:12.5px}}#msg:empty{{display:none}}</style></head><body><main><div class="logo">{mark}<span>glyph</span><span class="logo-sub">ID</span></div>{body}</main></body></html>"#,
        mark = crate::site::LOCK_SM_SVG,
        body = body,
    );
    Response {
        status: 200,
        headers: vec![
            ("content-type".into(), "text/html; charset=utf-8".into()),
            ("cache-control".into(), "no-store".into()),
            ("x-frame-options".into(), "DENY".into()),
            ("referrer-policy".into(), "no-referrer".into()),
            ("content-security-policy".into(), "default-src 'none'; img-src 'self' data:; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'".into()),
        ],
        body: Body::Bytes(html.into_bytes()),
    }
}

#[cfg(test)]
mod tests {
    use super::{clean_session_label, redirect_ok, site_from_uri};

    #[test]
    fn redirects_and_session_metadata() {
        assert!(redirect_ok("https://claude.ai/api/mcp/auth_callback"));
        assert!(redirect_ok("http://127.0.0.1:33418/callback"));
        assert!(redirect_ok("http://localhost:6274/oauth/callback"));
        assert!(redirect_ok("http://[::1]:6274/oauth/callback"));
        assert!(redirect_ok("cursor://anysphere.cursor-retrieval/oauth/callback"));
        assert!(!redirect_ok("http://evil.example/cb"));
        assert!(!redirect_ok("http://localhost:80@evil.com/cb"));
        assert!(!redirect_ok("http://127.0.0.1:1@evil.com/cb"));
        assert!(!redirect_ok("javascript://alert(1)"));
        assert!(!redirect_ok("https://x.example/#frag"));

        assert_eq!(site_from_uri("https://claude.ai/api/mcp/auth_callback").as_deref(), Some("claude.ai"));
        assert_eq!(site_from_uri("http://127.0.0.1:33418/callback").as_deref(), Some("127.0.0.1:33418"));
        assert_eq!(site_from_uri("cursor://anysphere.cursor-retrieval/oauth/callback").as_deref(), Some("cursor"));
        assert_eq!(clean_session_label("  Claude\nDesktop  ", "AI assistant"), "ClaudeDesktop");
        assert_eq!(clean_session_label("   ", "Manual token"), "Manual token");
    }
}
