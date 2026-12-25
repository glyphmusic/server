//! Request routing. Host adapters (Worker, axum) convert their native request
//! into [`Request`], call [`Server::handle`], and stream the [`Response`] back.

mod covers;
mod discovery;
mod playback;
mod routes;

pub use covers::{find_cover, find_cover_meta};
use routes::{dispatch, route, Route};

use crate::admin::host::{AdminHost, NoHost};
use crate::config::Config;
use crate::error::ApiErr;
use crate::params::Query;
use crate::traits::{boxed_stream, BoxStream, Method, RateDecision, Services};
use futures::StreamExt;
use glyph_protocol::{INSTALL_ID_HEADER, PROTOCOL_VERSION};
use serde::Serialize;
use std::sync::{Arc, RwLock};

pub const MAX_BODY_BYTES: usize = 64 * 1024;

/// Largest request body accepted for `path` (sync pushes and cover uploads are bigger).
pub fn max_body_bytes(path: &str) -> usize {
    crate::accounts::max_body_bytes(path).unwrap_or(MAX_BODY_BYTES)
}

#[derive(Debug, Clone)]
pub struct Request {
    pub method: Method,
    pub path: String,
    pub query: Query,
    /// Header names lower-case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Peer address (or a trusted proxy header) as determined by the host.
    pub client_ip: Option<String>,
    /// Trusted host-derived region/country, never parsed from client headers.
    pub approximate_location: Option<String>,
    /// The connection reached us over HTTPS (directly or via a trusted proxy).
    pub secure: bool,
    /// The caller is on this machine (loopback, no proxy headers).
    pub local: bool,
    /// Account whose short link this audio is played through
    /// (`/p/<id>/audio/<n>`, see [`Server::share_audio`]). Set by the server
    /// itself, never from anything the client sends.
    pub share_owner: Option<String>,
}

impl Request {
    /// Mark transport properties decided by the host adapter.
    pub fn with_transport(mut self, secure: bool, local: bool) -> Self {
        self.secure = secure;
        self.local = local;
        self
    }

    /// Build from a request target like `/v1/search?q=abc`.
    pub fn new(method: Method, target: &str, headers: Vec<(String, String)>, body: Vec<u8>, client_ip: Option<String>) -> Self {
        let (path, q) = target.split_once('?').unwrap_or((target, ""));
        Self {
            method,
            path: path.to_string(),
            query: Query::parse(q),
            headers: headers.into_iter().map(|(k, v)| (k.to_ascii_lowercase(), v)).collect(),
            body,
            client_ip,
            approximate_location: None,
            secure: false,
            local: false,
            share_owner: None,
        }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    /// The client address for rate limits and vote counting. One IPv6
    /// customer usually gets a whole /64, so all of it counts as one client;
    /// otherwise rotating addresses would skip every per-IP limit.
    pub fn limit_ip(&self) -> Option<String> {
        self.client_ip.as_deref().map(limit_key_ip)
    }
}

/// See [`Request::limit_ip`].
pub fn limit_key_ip(ip: &str) -> String {
    match ip.trim().parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V6(v6)) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let s = v6.segments();
                format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
            }
        },
        Ok(v4) => v4.to_string(),
        Err(_) => ip.to_string(),
    }
}

pub enum Body {
    Bytes(Vec<u8>),
    /// NDJSON stream; each item is one complete line including `\n`.
    Stream(BoxStream<Vec<u8>>),
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Body,
}

impl Response {
    pub(crate) fn json<T: Serialize>(status: u16, value: &T) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            status,
            headers: base_headers("application/json; charset=utf-8"),
            body: Body::Bytes(body),
        }
    }

    pub fn error(e: ApiErr) -> Self {
        let mut r = Self::json(e.status, &e.body);
        if let Some(s) = e.body.retry_after_s {
            r.headers.push(("retry-after".into(), s.to_string()));
        }
        r
    }

    /// Body bytes for non-streaming responses (tests, simple hosts).
    pub fn bytes(&self) -> Option<&[u8]> {
        match &self.body {
            Body::Bytes(b) => Some(b),
            Body::Stream(_) => None,
        }
    }
}

fn base_headers(content_type: &str) -> Vec<(String, String)> {
    vec![
        ("content-type".into(), content_type.into()),
        ("cache-control".into(), "no-store".into()),
        ("x-content-type-options".into(), "nosniff".into()),
        ("x-glyph-protocol".into(), PROTOCOL_VERSION.to_string()),
    ]
}

#[derive(Clone)]
pub struct Server {
    queue: Arc<crate::admission::Queue>,
    /// Current services; replaced (not mutated) when admin changes the config.
    svc: Arc<RwLock<Arc<Services>>>,
    pub(crate) host: Arc<dyn AdminHost>,
    /// Accounts and sync; `None` = those routes are 404.
    pub(crate) accounts: Option<Arc<crate::accounts::Accounts>>,
    /// In-process active automatic blocks (fallback when the host has no shared storage).
    blocks: Arc<std::sync::Mutex<Vec<crate::admin::types::TrackedBlock>>>,
}

impl Server {
    pub fn new(svc: Services) -> Self {
        Self::from_arc(Arc::new(svc))
    }

    pub fn from_arc(svc: Arc<Services>) -> Self {
        if !svc.config.service_domain.is_empty() {
            crate::site::set_service_domain(&svc.config.service_domain);
        }
        Self {
            svc: Arc::new(RwLock::new(svc)),
            host: Arc::new(NoHost),
            accounts: None,
            queue: crate::admission::new_queue(),
            blocks: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    pub fn with_host(mut self, host: Arc<dyn AdminHost>) -> Self {
        self.host = host;
        self
    }

    pub fn with_accounts(mut self, accounts: crate::accounts::Accounts) -> Self {
        self.accounts = Some(Arc::new(accounts));
        self
    }

    /// Snapshot of the current services.
    pub fn services(&self) -> Arc<Services> {
        self.svc.read().unwrap().clone()
    }

    /// `GET /p/<id>/audio/<n>`: song `n` of a short link as a plain audio
    /// file (players, `yt-dlp`, `curl`). Hosts stream the returned
    /// `/v1/audio/...` request like any other (from this server's cache, else
    /// fetched now) and add `content-disposition` with the returned value.
    /// `Err` is the finished response (not found, or a redirect where this
    /// server does not stream audio itself).
    pub async fn share_audio(&self, req: &Request) -> Result<(Request, String), Response> {
        let Some(acc) = &self.accounts else {
            return Err(Response::error(ApiErr::not_found("no such playlist link")));
        };
        acc.share_audio(&self.services(), req).await
    }

    /// Swap in a modified config (other services are shared).
    pub fn update_config(&self, f: impl FnOnce(&mut Config)) {
        let mut guard = self.svc.write().unwrap();
        let old = guard.clone();
        let mut config = old.config.clone();
        f(&mut config);
        if config.service_domain != old.config.service_domain {
            crate::site::set_service_domain(&config.service_domain);
        }
        *guard = Arc::new(Services {
            http: old.http.clone(),
            cache: old.cache.clone(),
            limiter: old.limiter.clone(),
            rt: old.rt.clone(),
            cmds: old.cmds.clone(),
            config,
        });
    }

    /// Answers one request. Browsers opening a page that fails get the
    /// site's special page (404, busy, ...) instead of the JSON error.
    pub async fn handle(&self, req: Request) -> Response {
        let page = crate::site::page_lang(&req);
        // WebViews read these two public lists directly, including cached replies
        // and errors. Keep account and plugin sync routes same-origin.
        let public_plugins = req.method == Method::Get
            && matches!(req.path.as_str(), "/v1/plugins/campaigns" | "/v1/plugins/downloads");
        let mut response = crate::site::as_page(page, self.respond(req).await);
        if public_plugins {
            response.headers.push(("access-control-allow-origin".into(), "*".into()));
        }
        response
    }

    async fn respond(&self, req: Request) -> Response {
        if req.path.starts_with("/admin/v1") {
            if let Err(response) = self.check_access(&req) { return response; }
            let svc = self.services();
            let ip = req.limit_ip().unwrap_or_else(|| "unknown".into());
            if let RateDecision::Limited { retry_after_s } = svc.limiter.check_admin(&format!("admin-request:{ip}"), 120, 60).await {
                return Response::error(ApiErr::rate_limited(retry_after_s));
            }
            // handle_admin still validates the admin password/session. Its
            // limiter avoids D1 so administrators can raise a full DB's cap.
            return self.handle_admin(&svc, req).await;
        }
        // Includes unknown routes and account endpoints, before authentication
        // storage lookups. Health remains available for liveness probes.
        let member = if req.path != "/v1/health" && req.method != Method::Options {
            // Pictures count like other media (many per page), not like API calls.
            let is_cover = req.path.trim_end_matches('/') == "/v1/cover/img" || req.path.starts_with("/v1/covers/");
            match self.admit(&req, is_cover).await {
                Ok(member) => member,
                Err(e) => return Response::error(e),
            }
        } else { false };
        if let Err(response) = self.check_access(&req) { return response; }
        let svc = self.services();
        if let Some(e) = outdated_app(&svc.config, &req) {
            return Response::error(e);
        }
        if req.path == "/v1/access" && req.method == Method::Get {
            return Response::json(200, &serde_json::json!({"ok": true}));
        }
        // Before the accounts: `/mcp` on the docs/errors host is its own public
        // MCP server, not the relay to a user's app.
        if crate::site::errors::owns_mcp(&req) {
            return crate::site::errors::handle_mcp(&req);
        }
        if crate::site::docs::mcp::owns(&req) {
            return crate::site::docs::mcp::handle(&svc, &req).await;
        }
        if !crate::site::docs::is_docs_host(&req) && !crate::site::errors::is_errors_host(&req) {
            if let Some(acc) = self.accounts.as_ref().filter(|_| crate::accounts::owns(req.path.trim_end_matches('/'))) {
                return acc.handle(&svc, req).await;
            }
        }
        if crate::site::errors::owns(&req, req.path.trim_end_matches('/')) {
            return crate::site::errors::handle(&req);
        }
        if crate::site::docs::owns(&req, req.path.trim_end_matches('/')) {
            return crate::site::docs::handle(&svc, &req).await;
        }
        if crate::site::owns(req.path.trim_end_matches('/')) {
            // Pages live only on the share origin (glyph.my), not on the API host.
            if let Some(to) = crate::site::moved_page(&req, svc.config.share_origin.as_deref()) {
                return Response { status: 301, headers: vec![("location".into(), to), ("cache-control".into(), "public, max-age=3600".into())], body: Body::Bytes(Vec::new()) };
            }
            if let Some(r) = self.link(&svc, &req).await {
                return r;
            }
            return crate::site::handle(&req).unwrap_or_else(Response::error);
        }
        let Some((route, method)) = route(&req.path) else {
            // A short link added while the server runs.
            if let Some(r) = self.link(&svc, &req).await {
                return r;
            }
            return Response::error(ApiErr::not_found("unknown endpoint"));
        };
        if req.method == Method::Options {
            return Response { status: 204, headers: vec![("allow".into(), "GET, POST, OPTIONS".into())], body: Body::Bytes(vec![]) };
        }
        if req.method != method {
            let mut r = Response::error(ApiErr::new(405, "method_not_allowed", "wrong HTTP method for this endpoint"));
            r.headers.push(("allow".into(), if method == Method::Get { "GET" } else { "POST" }.into()));
            return r;
        }
        let permit = if route != Route::Health {
            match crate::traits::with_timeout(&*svc.rt, 15_000, self.queue.enter(member)).await {
                Some(Ok(p)) => Some(p),
                Some(Err(e)) => return Response::error(e),
                None => {
                    let mut e = ApiErr::with_gx(503, "provider_unavailable", glyph_errors::codes::GX_SRV_008, "queue wait timed out; retry later");
                    e.body.retry_after_s = Some(2);
                    return Response::error(e);
                }
            }
        } else { None };
        let features = (self.accounts.is_some(), self.accounts.as_ref().is_some_and(|a| a.cache_blobs.is_some() || a.blobs.is_some()));
        let guest = if member || matches!(route, Route::Health | Route::CoverImg) {
            None
        } else {
            req.header(INSTALL_ID_HEADER)
                .filter(|id| !id.is_empty() && id.len() <= 64 && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'))
                .and_then(|id| u16::from_str_radix(&crate::access::token_hash(id)[..4], 16).ok())
        };
        match dispatch(self, &svc, route, req, features, member).await {
            Ok(mut r) => {
                if let Some(slot) = guest.filter(|_| (200..300).contains(&r.status)) {
                    let host = self.host.clone();
                    let now = svc.rt.now_ms();
                    svc.rt.defer(Box::pin(async move { host.mark_guest(slot, now).await })).await;
                }
                if let Body::Stream(stream) = r.body {
                    r.body = Body::Stream(boxed_stream(futures::stream::unfold((stream, permit), |(mut stream, permit)| async move {
                        stream.next().await.map(|chunk| (chunk, (stream, permit)))
                    })));
                }
                r
            },
            Err(e) => Response::error(e),
        }
    }

    /// Short links and the app's link list with the owner's runtime changes.
    /// `None` = not a short link (or no storage: the built-in ones apply).
    async fn link(&self, svc: &Services, req: &Request) -> Option<Response> {
        let path = req.path.trim_end_matches('/');
        if req.method != Method::Get || (path != "/links.json" && crate::site::go::name(path).is_none()) {
            return None;
        }
        self.accounts.as_ref()?.link(path, svc.rt.now_ms()).await
    }

    /// Shared by metadata and host-owned media routes. No client trust flags.
    pub async fn admit(&self, req: &Request, media: bool) -> Result<bool, ApiErr> {
        let svc = self.services();
        let ip = req.limit_ip().unwrap_or_else(|| "unknown".into());
        let ip_key = format!("ip:{ip}");
        let namespace = if media { "media" } else { "api" };
        let base = svc.config.rate_limit_per_min.max(1).saturating_mul(if media { 20 } else { 1 });
        let has_credential = req.header("authorization").is_some_and(|h| h.starts_with("Bearer "))
            || (media && req.query.get("play").is_some());
        let now = svc.rt.now_ms();
        let who = crate::bans::Subject {
            ip: req.client_ip.as_deref(),
            install: req.header(INSTALL_ID_HEADER),
            hardware: req.header(glyph_protocol::HARDWARE_ID_HEADER),
            account: None,
        };
        if let Some(ban) = svc.config.bans.find(&who, now) {
            return Err(banned(ban, now));
        }
        // Signing in has its own budget. Browsing as a guest (or someone else
        // behind the same address) must not use it up, and an automatic block
        // for too much browsing must not lock people out of their account.
        // Operator bans were checked above; guessing is limited per action.
        if !media && self.accounts.is_some() && crate::accounts::is_sign_in(&req.path)
            && (!has_credential || crate::accounts::session_optional(&req.path))
        {
            let key = format!("ip:{ip}|sign-in");
            self.admit_rules_or_track(&svc, req, "auth", &[(format!("auth:{ip_key}"), key, base.saturating_mul(4))], false, None).await?;
            return self.check_account_access(req, false);
        }
        // A public link may authorize ordinary audio, never account-only media.
        if let Some(owner) = req.share_owner.as_deref() {
            let who = crate::bans::Subject { account: Some(owner), ..who };
            if let Some(ban) = svc.config.bans.find(&who, now) {
                return Err(banned(ban, now));
            }
            self.admit_rules_or_track(&svc, req, namespace, &[
                (format!("{namespace}:{ip_key}"), ip_key.clone(), base.saturating_mul(8)),
                (format!("{namespace}:guest:{ip}"), ip_key, base),
            ], true, None).await?;
            return self.check_account_access(req, false);
        }
        let is_sync = !media && is_sync_route(&req.path);
        if self.accounts.is_some() && has_credential {
            if !media && req.path.trim_end_matches('/') == "/mcp" {
                if let Some(a) = &self.accounts {
                    if let Some(user) = a.abuse_mcp_user(&svc, req).await {
                        let who = crate::bans::Subject { account: Some(user.as_str()), ..who };
                        if let Some(ban) = svc.config.bans.find(&who, now) {
                            return Err(banned(ban, now));
                        }
                        let u_key = format!("user:{user}");
                        let lim = base.saturating_mul(4).max(120);
                        self.admit_rules_or_track(&svc, req, "mcp", &[
                            (format!("mcp:{u_key}"), u_key, lim),
                        ], false, Some((&user, None))).await?;
                        return self.check_account_access(req, true);
                    }
                }
            }
            if is_sync {
                if let Some(a) = &self.accounts {
                    if let Some((user, device)) = a.abuse_identity(&svc, req).await {
                        let who = crate::bans::Subject { account: Some(user.as_str()), ..who };
                        if let Some(ban) = svc.config.bans.find(&who, now) {
                            return Err(banned(ban, now));
                        }
                        crate::accounts::check_session_ban(&svc, &device, now)?;
                        a.mark(&svc, &device, req).await;
                        let sync_base = svc.config.rate_limit_per_min.max(1).saturating_mul(10);
                        let sync_lim = sync_base.saturating_mul(4);
                        let u_key = format!("user:{user}");
                        let d_key = format!("device:{}", device.id);
                        self.admit_rules_or_track(&svc, req, "sync", &[
                            (format!("sync:{ip_key}"), ip_key, sync_base.saturating_mul(8)),
                            (format!("sync:{u_key}"), u_key, sync_lim),
                            (format!("sync:{d_key}"), d_key, sync_lim),
                        ], false, Some((&user, Some(&device.name)))).await?;
                        return self.check_account_access(req, true);
                    }
                }
            } else {
                // Fixed IP ceiling: adding or rotating an install ID never raises it.
                // While an account has a grace, its requests must not get the
                // address (and everyone else behind it) blocked.
                let penalize = !svc.config.bans.has_account_grace(now);
                self.admit_rules_or_track(&svc, req, namespace, &[(format!("{namespace}:{ip_key}"), ip_key.clone(), base.saturating_mul(8))], penalize, None).await?;
                if let Some(a) = &self.accounts {
                    if let Some((user, device)) = a.abuse_identity(&svc, req).await {
                        let who = crate::bans::Subject { account: Some(user.as_str()), ..who };
                        if let Some(ban) = svc.config.bans.find(&who, now) {
                            return Err(banned(ban, now));
                        }
                        crate::accounts::check_session_ban(&svc, &device, now)?;
                        a.mark(&svc, &device, req).await;
                        if media {
                            self.check_companion(req, &user).await?;
                            self.check_youtube_quota(&svc, req, &format!("user:{user}"), Some(&user), Some(&device.name)).await?;
                        }
                        let u_key = format!("user:{user}");
                        let d_key = format!("device:{}", device.id);
                        let lim = base.saturating_mul(4);
                        self.admit_rules_or_track(&svc, req, namespace, &[
                            (format!("{namespace}:{u_key}"), u_key, lim),
                            (format!("{namespace}:{d_key}"), d_key, lim),
                        ], false, Some((&user, Some(&device.name)))).await?;
                        return self.check_account_access(req, true);
                    }
                }
            }
            let mut rules = vec![(format!("{namespace}:guest:{ip}"), ip_key, base)];
            if let Some(id) = req.header(INSTALL_ID_HEADER).filter(|id| !id.is_empty() && id.len() <= 64 && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')) {
                let key = format!("install:{id}");
                rules.push((format!("{namespace}:{key}"), key, base));
            }
            self.admit_rules_or_track(&svc, req, namespace, &rules, true, None).await?;
            self.check_account_access(req, false)
        } else {
            let mut rules = vec![
                (format!("{namespace}:{ip_key}"), ip_key.clone(), base.saturating_mul(8)),
                (format!("{namespace}:guest:{ip}"), ip_key, base),
            ];
            if let Some(id) = req.header(INSTALL_ID_HEADER).filter(|id| !id.is_empty() && id.len() <= 64 && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')) {
                let key = format!("install:{id}");
                rules.push((format!("{namespace}:{key}"), key, base));
            }
            self.admit_rules_or_track(&svc, req, namespace, &rules, true, None).await?;
            self.check_account_access(req, false)
        }
    }

    pub(crate) async fn record_block(&self, entry: crate::admin::types::TrackedBlock, now: u64) {
        {
            let mut list = self.blocks.lock().unwrap();
            crate::admin::types::upsert_block(&mut list, entry.clone(), now);
        }
        let _ = self.host.record_block(&entry, now).await;
    }

    pub(crate) async fn list_blocks(&self, now: u64) -> Vec<crate::admin::types::TrackedBlock> {
        if let Some(mut hosted) = self.host.active_blocks(now).await {
            hosted.retain(|x| x.block.expires_at > now);
            hosted.sort_by(|a, b| {
                b.block
                    .reason
                    .severity()
                    .cmp(&a.block.reason.severity())
                    .then_with(|| b.block.expires_at.cmp(&a.block.expires_at))
            });
            return hosted;
        }
        let mut list = self.blocks.lock().unwrap();
        list.retain(|x| x.block.expires_at > now);
        list.clone()
    }

    pub(crate) async fn clear_block(&self, svc: &Services, id: &str, now: u64) -> Result<Vec<crate::admin::types::ActiveBlock>, ApiErr> {
        let local = {
            let mut list = self.blocks.lock().unwrap();
            list.retain(|x| x.block.expires_at > now);
            list.iter().position(|x| x.block.id == id).map(|i| list.remove(i))
        };
        let hosted = self.host.remove_block(id, now).await;
        let found = hosted.or(local).ok_or_else(|| ApiErr::not_found("no active block matches"))?;
        if !found.block.clearable {
            return Err(ApiErr::bad_request("this temporary limit expires on its own"));
        }
        svc.limiter.unblock_hashes(&found.clear_hashes).await;
        Ok(self.list_blocks(now).await.into_iter().map(|t| t.block).collect())
    }

    async fn admit_rules_or_track(
        &self,
        svc: &Services,
        req: &Request,
        scope: &str,
        rules: &[(String, String, u32)],
        penalize: bool,
        known_user: Option<(&str, Option<&str>)>,
    ) -> Result<(), ApiErr> {
        let bans = &svc.config.bans;
        if bans.graced(req.client_ip.as_deref(), known_user.map(|(u, _)| u), svc.rt.now_ms()) {
            return Ok(());
        }
        if let Err((is_abuse_block, retry, principal)) = svc.limiter.admit_rules_checked(rules, 60, penalize).await {
            let now = svc.rt.now_ms();
            let (uid, dev_name) = match known_user {
                Some((u, d)) => (Some(u.to_string()), d.map(str::to_string)),
                None => match &self.accounts {
                    Some(a) if req.header("authorization").is_some_and(|h| h.starts_with("Bearer ")) => {
                        match a.abuse_identity(svc, req).await {
                            Some((u, d)) => (Some(u), Some(d.name)),
                            None => (None, None),
                        }
                    }
                    _ => (None, None),
                },
            };
            if uid.is_some() && bans.graced(None, uid.as_deref(), now) {
                return Ok(());
            }
            let handle = match (&self.accounts, uid.as_deref()) {
                (Some(a), Some(u)) => a.store.user(u).await.ok().flatten().map(|x| x.handle),
                _ => None,
            };
            let (kind, label) = block_identity(svc, &principal, handle.as_deref(), dev_name.as_deref());
            let reason = if is_abuse_block {
                crate::admin::types::BlockReason::AbuseBlock
            } else {
                crate::admin::types::BlockReason::RateLimited
            };
            let clear_hashes = if is_abuse_block {
                vec![
                    crate::access::token_hash(&format!("ban:{principal}")),
                    crate::access::token_hash(&format!("strikes:{principal}")),
                ]
            } else {
                Vec::new()
            };
            let id = crate::access::token_hash(&format!("abuse|{principal}"))[..12].to_string();
            let entry = crate::admin::types::TrackedBlock {
                block: crate::admin::types::ActiveBlock {
                    id,
                    reason,
                    kind,
                    label,
                    handle,
                    user_id: uid,
                    scope: Some(scope.to_string()),
                    created_at: now,
                    expires_at: now.saturating_add(retry.saturating_mul(1000)),
                    hits: 1,
                    clearable: is_abuse_block,
                },
                clear_hashes,
            };
            self.record_block(entry, now).await;
            let mut e = ApiErr::rate_limited(retry);
            if is_abuse_block {
                e.body.code = "temporarily_blocked".into();
                e.body.message = "temporary abuse protection; retry later".into();
            }
            return Err(e);
        }
        Ok(())
    }

    /// 403 for companion streams of an account an admin blocked from it.
    async fn check_companion(&self, req: &Request, user: &str) -> Result<(), ApiErr> {
        let companion = youtube_media(&req.path) || req.path.starts_with("/v1/video/youtube/");
        match &self.accounts {
            Some(a) if companion && a.companion_blocked(user, self.services().rt.now_ms()).await? => {
                Err(ApiErr::new(403, "companion_blocked", "YouTube playback is turned off for your account on this server"))
            }
            _ => Ok(()),
        }
    }

    async fn check_youtube_quota(
        &self,
        svc: &Services,
        req: &Request,
        who: &str,
        uid: Option<&str>,
        dev_name: Option<&str>,
    ) -> Result<(), ApiErr> {
        if svc.config.bans.graced(req.client_ip.as_deref(), uid, svc.rt.now_ms()) {
            return Ok(());
        }
        if let Err(e) = youtube_quota(svc, req, who).await {
            let now = svc.rt.now_ms();
            let retry = e.body.retry_after_s.unwrap_or(3600);
            let handle = match (&self.accounts, uid) {
                (Some(a), Some(u)) => a.store.user(u).await.ok().flatten().map(|x| x.handle),
                _ => None,
            };
            let (kind, label) = block_identity(svc, who, handle.as_deref(), dev_name);
            let id = crate::access::token_hash(&format!("youtube|{who}"))[..12].to_string();
            let entry = crate::admin::types::TrackedBlock {
                block: crate::admin::types::ActiveBlock {
                    id,
                    reason: crate::admin::types::BlockReason::YoutubeLimit,
                    kind,
                    label,
                    handle,
                    user_id: uid.map(str::to_string),
                    scope: Some("youtube".into()),
                    created_at: now,
                    expires_at: now.saturating_add(retry.saturating_mul(1000)),
                    hits: 1,
                    clearable: false,
                },
                clear_hashes: Vec::new(),
            };
            self.record_block(entry, now).await;
            return Err(e);
        }
        Ok(())
    }

    fn check_account_access(&self, req: &Request, member: bool) -> Result<bool, ApiErr> {
        let path = req.path.trim_end_matches('/');
        // Bootstrap and refresh keep their own authentication rules. All other
        // API paths, including host-owned media/cache routes, require a session.
        let protected = path.starts_with("/v1/")
            && !(path == "/v1/health" && req.method == Method::Get)
            && path != "/v1/account" && !path.starts_with("/v1/account/")
            && req.method != Method::Options;
        if self.services().config.require_account && protected && !member && req.share_owner.is_none() {
            if self.accounts.is_none() {
                return Err(ApiErr::with_gx(503, "provider_unavailable", glyph_errors::codes::GX_SYNC_010, "this server requires accounts, but its account backend is unavailable"));
            }
            return Err(ApiErr::new(401, "account_required", "sign in to a Glyph account to use this server"));
        }
        if protected && !member && (path == "/v1/download" || path.starts_with("/v1/download/")
            || youtube_media(path) || path == "/v1/video/resolve" || path.starts_with("/v1/video/youtube/"))
        {
            return Err(ApiErr::new(401, "account_required", "sign in to download music or stream YouTube media through this server"));
        }
        Ok(member)
    }

}

/// 403 for a banned client. The operator's reason stays private.
pub(crate) fn banned(ban: &crate::bans::Ban, now: u64) -> ApiErr {
    let mut e = ApiErr::new(403, "banned", "this server has blocked access for this device or account");
    e.body.retry_after_s = ban.expires_at.map(|t| t.saturating_sub(now).div_ceil(1000));
    e
}

/// YouTube audio or download streams (companion work).
fn youtube_media(path: &str) -> bool {
    path.starts_with("/v1/audio/youtube/") || path.starts_with("/v1/download/youtube/")
}

/// `youtube_per_day`: YouTube songs per account or address and day.
async fn youtube_quota(svc: &Services, req: &Request, who: &str) -> Result<(), ApiErr> {
    let n = svc.config.youtube_per_day;
    let path = req.path.as_str();
    if n == 0 || !youtube_media(path) {
        return Ok(());
    }
    // Range requests of one song reuse its key, so a song counts once.
    let song = path.rsplit('/').next().unwrap_or("");
    if svc.limiter.check_often(&format!("yt-song:{who}:{song}"), 1, 86_400).await == RateDecision::Allowed {
        if let RateDecision::Limited { retry_after_s } = svc.limiter.check_often(&format!("yt-day:{who}"), n, 86_400).await {
            let mut e = ApiErr::rate_limited(retry_after_s);
            e.body.code = "youtube_daily_limit".into();
            e.body.message = format!("this server allows {n} YouTube songs per day; try again later");
            return Err(e);
        }
    }
    Ok(())
}

/// Sync routes for signed-in devices (`/v1/sync/*`).
fn is_sync_route(path: &str) -> bool {
    let p = path.trim_end_matches('/');
    p == "/v1/sync"
        || p.starts_with("/v1/sync/")
        || p == "/v1/plugins/sync"
        || p.starts_with("/v1/plugins/sync/")
        || p.starts_with("/v1/mcp/")
}

/// Privacy-preserving `(kind, label)` for an automatic block: never exposes a raw IP.
pub(crate) fn block_identity(svc: &Services, principal: &str, handle: Option<&str>, device: Option<&str>) -> (String, String) {
    if let Some(h) = handle {
        return if principal.starts_with("device:") {
            let lbl = match device {
                Some(d) => format!("@{h} / {d}"),
                None => format!("@{h}"),
            };
            ("device".into(), lbl)
        } else if principal.starts_with("ip:") {
            ("account".into(), format!("@{h} (IP)"))
        } else {
            ("account".into(), format!("@{h}"))
        };
    }
    if let Some(id) = principal.strip_prefix("install:") {
        return ("install".into(), format!("install {}", &id[..id.len().min(8)]));
    }
    if let Some(ip) = principal.strip_prefix("ip:") {
        let h = crate::bans::ip_hash(&svc.config.bans.salt, ip)
            .unwrap_or_else(|| crate::access::token_hash(principal));
        return ("ip".into(), format!("IP {}", &h[..h.len().min(8)]));
    }
    let h = crate::access::token_hash(principal);
    ("ip".into(), format!("client {}", &h[..h.len().min(8)]))
}

/// 426 for API calls of a Glyph app older than `min_app_version` (its
/// `User-Agent` is `Glyph/<version>`). `/v1/health` stays open: it is where
/// the app learns that it has to update. Browsers and other clients pass.
fn outdated_app(config: &crate::config::Config, req: &Request) -> Option<ApiErr> {
    let min = config.min_app_version.as_deref().map(str::trim).filter(|m| !m.is_empty())?;
    if !req.path.starts_with("/v1/") || req.path == "/v1/health" || req.method == Method::Options {
        return None;
    }
    let app = req.header("user-agent").and_then(glyph_protocol::app_version_from_user_agent)?;
    glyph_protocol::app_older_than(app, min).then(|| {
        ApiErr::new(426, glyph_protocol::APP_OUTDATED, format!("This Glyph version ({app}) is too old for this server. Update Glyph to {min} or newer."))
    })
}

pub(crate) fn parse_body<T: serde::de::DeserializeOwned>(req: &Request) -> Result<T, ApiErr> {
    if req.body.len() > MAX_BODY_BYTES {
        return Err(ApiErr::new(413, "payload_too_large", "request body too large"));
    }
    serde_json::from_slice(&req.body).map_err(|_| ApiErr::bad_request("request body is not valid JSON for this endpoint"))
}

#[cfg(test)]
mod tests;
