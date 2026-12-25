use super::auth::cheap_hash;
use super::host::{AdminHost, AdminRefreshResult, AdminSession, HostError};
use super::*;
use crate::cache::MemoryCache;
use crate::testutil::*;
use futures::executor::block_on;
use std::sync::Mutex;

const PW: &str = "correct horse battery";

#[derive(Default)]
struct TestHost {
    keys: Mutex<Vec<BTreeMap<String, Option<String>>>>,
    sessions: Mutex<BTreeMap<String, AdminSession>>,
    fail: bool,
}

#[async_trait::async_trait]
impl AdminHost for TestHost {
    fn platform(&self) -> &'static str {
        "native"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities { set_keys: true, set_limits: true, logs: true, ..Default::default() }
    }
    async fn create_admin_session(&self, sid: &str, session: &AdminSession, now_s: u64) -> Result<(), HostError> {
        let mut sessions = self.sessions.lock().unwrap();
        sessions.retain(|_, s| s.active(now_s));
        sessions.insert(sid.to_string(), session.clone());
        Ok(())
    }
    async fn admin_session_active(&self, sid: &str, now_s: u64) -> Result<bool, HostError> {
        Ok(self.sessions.lock().unwrap().get(sid).is_some_and(|s| s.active(now_s)))
    }
    async fn rotate_admin_session(
        &self,
        sid: &str,
        generation: u64,
        expires_at: u64,
        now_s: u64,
    ) -> Result<AdminRefreshResult, HostError> {
        Ok(self
            .sessions
            .lock()
            .unwrap()
            .get_mut(sid)
            .map(|s| s.rotate(generation, expires_at, now_s))
            .unwrap_or(AdminRefreshResult::Invalid))
    }
    async fn revoke_admin_session(&self, sid: &str) -> Result<(), HostError> {
        if let Some(session) = self.sessions.lock().unwrap().get_mut(sid) {
            session.revoked = true;
        }
        Ok(())
    }
    async fn persist_keys(&self, v: &BTreeMap<String, Option<String>>) -> Result<Vec<String>, HostError> {
        if self.fail {
            return Err(HostError::Unsupported("worker: use wrangler secret put".into()));
        }
        self.keys.lock().unwrap().push(v.clone());
        Ok(vec!["environment variable overrides the file".into()])
    }
    async fn persist_limits(&self, _: &Limits) -> Result<(), HostError> {
        Ok(())
    }
    async fn persist_bans(&self, _: &crate::bans::BanList) -> Result<(), HostError> {
        Ok(())
    }
    async fn companion_status(&self) -> Result<CompanionStatus,HostError> {
        let tool=ToolStatus{available:true,version:Some("0.1.1".into()),configured:true};
        Ok(CompanionStatus{version:"0.3.0".into(),target:"test".into(),enabled:true,ready:true,r_dlp:tool.clone(),yt_dlp:tool.clone(),ffmpeg:tool})
    }
    async fn companion_update(&self, rdlp:bool, apply:bool) -> Result<MaintenanceResponse,HostError> {
        Ok(MaintenanceResponse{info:UpdateInfo{current:"0.1.0".into(),latest:Some("0.1.1".into()),update_available:true,message:"test".into()},
            applied:apply,restart_required:false,message:if rdlp{"r-dlp"}else{"companion"}.into()})
    }
    async fn logs(&self, _: usize, after: Option<u64>) -> Result<LogsResponse, HostError> {
        if self.fail {
            return Err(HostError::Unsupported("logs unavailable".into()));
        }
        Ok(LogsResponse { lines: vec!["line".into()], next: after.unwrap_or(0) + 1 })
    }
}

#[test]
fn companion_management_routes_require_admin_auth_and_fixed_methods() {
    let t=setup(true,TestHost::default());
    let pair=login(&t);let token=Some(pair.access_token.as_str());
    let (status,value,_)=call(&t,req(Method::Get,"/admin/v1/companion/status","",token));
    assert_eq!(status,200);assert_eq!(value["r_dlp"]["version"],"0.1.1");
    for (path,rdlp,apply) in [("companion/update/check",false,false),("companion/update/apply",false,true),
        ("companion/r-dlp/check",true,false),("companion/r-dlp/apply",true,true)] {
        let path=format!("/admin/v1/{path}");
        assert_eq!(call(&t,req(Method::Post,&path,"{}",None)).0,401);
        assert_eq!(call(&t,req(Method::Get,&path,"",token)).0,405);
        let (status,value,_)=call(&t,req(Method::Post,&path,"{}",token));
        assert_eq!(status,200);assert_eq!(value["applied"],apply);
        assert_eq!(value["message"],if rdlp{"r-dlp"}else{"companion"});
    }
}

#[test]
fn bans_need_admin_auth_preview_block_and_lift() {
    let t = setup(true, TestHost::default());
    t.server.update_config(|c| c.bans = Arc::new(crate::bans::BanList { salt: "s".into(), bans: vec![], ..Default::default() }));
    let pair = login(&t);
    let token = Some(pair.access_token.as_str());
    let body = r#"{"target":"ip","value":"203.0.113.7/24","days":2,"reason":"spam"}"#;
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/bans", body, None)).0, 401);
    let (s, v, _) = call(&t, req(Method::Post, "/admin/v1/bans", r#"{"target":"ip","value":"203.0.113.7/24","dry_run":true}"#, token));
    assert_eq!((s, v["changed"][0]["value"].as_str()), (200, Some("203.0.113.0/24")));
    assert!(t.server.services().config.bans.bans.is_empty(), "a dry run saves nothing");
    let (s, v, _) = call(&t, req(Method::Post, "/admin/v1/bans", body, token));
    assert_eq!((s, v["bans"].as_array().map(Vec::len)), (200, Some(1)));
    assert_eq!(v["bans"][0]["reason"], "spam");
    let client = |ip: &str| Request::new(Method::Get, "/v1/lyrics", vec![], vec![], Some(ip.into())).with_transport(true, false);
    let (s, v, _) = call(&t, client("203.0.113.50"));
    assert_eq!((s, v["code"].as_str()), (403, Some("banned")));
    assert!(v["retry_after_s"].as_u64().is_some_and(|s| s > 86_000), "a ban with --days says when it ends");
    assert_ne!(call(&t, client("198.51.100.1")).0, 403);
    // The admin API itself is never banned, so an operator cannot lock themselves out.
    assert_eq!(call(&t, req(Method::Get, "/admin/v1/stats", "", token)).1["bans"], 1);
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/bans", r#"{"target":"ip","value":"nope"}"#, token)).0, 400);
    let (s, v, _) = call(&t, req(Method::Post, "/admin/v1/bans/remove", r#"{"target":"203.0.113.9/24"}"#, token));
    assert_eq!((s, v["changed"].as_array().map(Vec::len)), (200, Some(1)));
    assert!(t.server.services().config.bans.bans.is_empty());
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/bans/remove", r#"{"target":"203.0.113.0/24"}"#, token)).0, 404);
}

#[test]
fn a_grace_lifts_limits_until_it_ends_but_never_a_ban() {
    let t = setup(true, TestHost::default());
    t.server.update_config(|c| {
        c.bans = Arc::new(crate::bans::BanList { salt: "s".into(), ..Default::default() });
        c.rate_limit_per_min = 1;
    });
    let pair = login(&t);
    let token = Some(pair.access_token.as_str());
    let post = |path: &str, body: &str, token| call(&t, req(Method::Post, path, body, token));
    let from = |ip: &str| {
        let r = Request::new(Method::Get, "/v1/lyrics", vec![], vec![], Some(ip.into()));
        (0..30).filter(|_| block_on(t.server.admit(&r, false)).is_ok()).count()
    };
    let body = r#"{"target":"ip","value":"203.0.113.7","minutes":60,"note":"agent"}"#;
    assert_eq!(post("/admin/v1/grace", body, None).0, 401);
    assert_eq!(from("203.0.113.7"), 1, "limited and blocked without a grace");
    assert_eq!(post("/admin/v1/grace", r#"{"target":"ip","value":"203.0.113.7","minutes":60,"dry_run":true}"#, token).0, 200);
    assert_eq!(from("203.0.113.7"), 0, "a dry run saves nothing");
    let (s, v, _) = post("/admin/v1/grace", body, token);
    assert_eq!((s, v["graces"][0]["note"].as_str()), (200, Some("agent")));
    assert_eq!(from("203.0.113.7"), 30, "also lifts a block that is already running");
    assert_eq!(from("203.0.113.8"), 1);
    // Again: extends the same entry. Ranges that cover everyone are refused.
    assert_eq!(post("/admin/v1/grace", body, token).1["graces"].as_array().map(Vec::len), Some(1));
    for bad in [r#"{"target":"ip","value":"0.0.0.0/0","minutes":5}"#, r#"{"target":"ip","value":"x","minutes":5}"#, r#"{"target":"ip","value":"203.0.113.7","minutes":0}"#] {
        assert_eq!(post("/admin/v1/grace", bad, token).0, 400, "{bad}");
    }
    assert_eq!(post("/admin/v1/bans", r#"{"target":"ip","value":"203.0.113.7"}"#, token).0, 200);
    assert_eq!(from("203.0.113.7"), 0, "a ban wins, and banning keeps the grace list");
    assert_eq!(post("/admin/v1/bans/remove", r#"{"target":"203.0.113.7"}"#, token).0, 200);
    assert_eq!(from("203.0.113.7"), 30);
    assert_eq!(post("/admin/v1/grace/remove", r#"{"target":"203.0.113.7"}"#, token).0, 200);
    assert!(from("203.0.113.7") <= 1);
    assert_eq!(post("/admin/v1/grace/remove", r#"{"target":"203.0.113.7"}"#, token).0, 404);

    // Ends on its own; an IPv6 address stands for its /64.
    let mut list = (*t.server.services().config.bans).clone();
    let now = t.server.services().rt.now_ms();
    let grace = |expires_at| crate::bans::Grace { id: "g".into(), kind: crate::bans::GraceKind::Ip, value: crate::bans::grace_net("2001:db8:1:2::9").unwrap(), label: None, note: None, created_at: now, expires_at };
    list.graces = vec![grace(now + 1000)];
    assert!(list.graced(Some("2001:db8:1:2:aaaa::1"), None, now) && !list.graced(Some("2001:db8:1:3::1"), None, now));
    assert!(!list.graced(Some("2001:db8:1:2:aaaa::1"), None, now + 1000));
}

struct T {
    h: Harness,
    server: Server,
}

fn setup(with_admin: bool, host: TestHost) -> T {
    let mut h = harness(all_secrets());
    // Mutate config before wrapping (Arc is unique here).
    Arc::get_mut(&mut h.svc).unwrap().config.admin_password_hash = with_admin.then(|| cheap_hash(PW));
    Arc::get_mut(&mut h.svc).unwrap().config.rate_limit_per_min = 1000;
    let server = Server::from_arc(h.svc.clone()).with_host(Arc::new(host));
    T { h, server }
}

fn req(method: Method, path: &str, body: &str, token: Option<&str>) -> Request {
    let mut headers = vec![];
    if let Some(t) = token {
        headers.push(("authorization".to_string(), format!("Bearer {t}")));
    }
    Request::new(method, path, headers, body.as_bytes().to_vec(), Some("1.2.3.4".into())).with_transport(true, false)
}

fn call(t: &T, r: Request) -> (u16, serde_json::Value, String) {
    let resp = block_on(t.server.handle(r));
    let text = String::from_utf8_lossy(resp.bytes().unwrap_or(b"")).to_string();
    (resp.status, serde_json::from_str(&text).unwrap_or(serde_json::Value::Null), text)
}

fn login(t: &T) -> TokenPair {
    let (s, v, _) = call(t, req(Method::Post, "/admin/v1/login", &format!(r#"{{"password":"{PW}"}}"#), None));
    assert_eq!(s, 200, "{v}");
    serde_json::from_value(v).unwrap()
}

#[test]
fn disabled_without_password_and_requires_https_unless_local() {
    let t_off = setup(false, TestHost::default());
    let (s, v, _) = call(&t_off, req(Method::Post, "/admin/v1/login", "{}", None));
    assert_eq!((s, v["code"].as_str()), (404, Some("admin_disabled")));
    assert_eq!(call(&t_off, req(Method::Get, "/admin/v1/status", "", None)).0, 404);

    let t = setup(true, TestHost::default());
    let body = format!(r#"{{"password":"{PW}"}}"#);
    let plain = Request::new(Method::Post, "/admin/v1/login", vec![], body.into_bytes(), Some("8.8.8.8".into()));
    let (s, v, _) = call(&t, plain.clone());
    assert_eq!((s, v["code"].as_str()), (403, Some("https_required")));
    assert_eq!(call(&t, plain.clone().with_transport(false, true)).0, 200);
    assert_eq!(call(&t, plain.with_transport(true, false)).0, 200);
}

#[test]
fn login_wrong_password_then_lockout_and_reset() {
    let t = setup(true, TestHost::default());
    let bad = || req(Method::Post, "/admin/v1/login", r#"{"password":"nope nope nope"}"#, None);
    for _ in 0..3 {
        let (s, v, _) = call(&t, bad());
        assert_eq!((s, v["code"].as_str()), (401, Some("invalid_credentials")));
    }
    // Successful login resets the failure counter before lockout.
    login(&t);
    for _ in 0..(MAX_LOGIN_FAILURES - 1) {
        let (s, v, _) = call(&t, bad());
        assert_eq!((s, v["code"].as_str()), (401, Some("invalid_credentials")));
    }
    // 5th failure triggers the lockout; from now on even the right password is refused.
    assert_eq!(call(&t, bad()).0, 401);
    let (s, v, _) = call(&t, req(Method::Post, "/admin/v1/login", &format!(r#"{{"password":"{PW}"}}"#), None));
    assert_eq!((s, v["code"].as_str()), (429, Some("locked_out")));
    assert!(v["retry_after_s"].as_u64().unwrap() > 800);
    // another client is not affected
    let other = Request::new(
        Method::Post,
        "/admin/v1/login",
        vec![],
        format!(r#"{{"password":"{PW}"}}"#).into_bytes(),
        Some("5.5.5.5".into()),
    )
    .with_transport(true, false);
    assert_eq!(call(&t, other).0, 200);
    // after the lockout period the right password works again
    t.h.rt.advance((LOCKOUT_S + 1) * 1000);
    let (s, _, _) = call(&t, req(Method::Post, "/admin/v1/login", &format!(r#"{{"password":"{PW}"}}"#), None));
    assert_eq!(s, 200);
}

#[test]
fn login_is_rate_limited_per_ip() {
    let t = setup(true, TestHost::default());
    for _ in 0..LOGIN_PER_MIN {
        login(&t);
    }
    let (s, v, _) = call(&t, req(Method::Post, "/admin/v1/login", &format!(r#"{{"password":"{PW}"}}"#), None));
    assert_eq!((s, v["code"].as_str()), (429, Some("rate_limited")));
}

#[test]
fn tokens_gate_everything_expire_and_revoke() {
    let t = setup(true, TestHost::default());
    assert_eq!(call(&t, req(Method::Get, "/admin/v1/status", "", None)).0, 401);
    assert_eq!(call(&t, req(Method::Get, "/admin/v1/status", "", Some("garbage"))).0, 401);
    let p = login(&t);
    assert_eq!(call(&t, req(Method::Get, "/admin/v1/status", "", Some(&p.access_token))).0, 200);
    assert_eq!(call(&t, req(Method::Get, "/admin/v1/status", "", Some(&p.refresh_token))).0, 401);
    t.h.rt.advance(16 * 60 * 1000);
    let (s, v, _) = call(&t, req(Method::Get, "/admin/v1/status", "", Some(&p.access_token)));
    assert_eq!((s, v["message"].as_str()), (401, Some("access token expired")));
    let (s, v, _) = call(
        &t,
        req(Method::Post, "/admin/v1/refresh", &format!(r#"{{"refresh_token":"{}"}}"#, p.refresh_token), None),
    );
    assert_eq!(s, 200);
    let p2: TokenPair = serde_json::from_value(v).unwrap();
    assert_eq!(p2.refresh_expires_in_s, REFRESH_TTL_S - 16 * 60);
    assert_eq!(call(&t, req(Method::Get, "/admin/v1/status", "", Some(&p2.access_token))).0, 200);
    assert_eq!(
        call(&t, req(Method::Post, "/admin/v1/refresh", &format!(r#"{{"refresh_token":"{}"}}"#, p2.access_token), None)).0,
        401
    );
    let (s, v, _) = call(
        &t,
        req(Method::Post, "/admin/v1/refresh", &format!(r#"{{"refresh_token":"{}"}}"#, p2.refresh_token), None),
    );
    assert_eq!(s, 200);
    let p3: TokenPair = serde_json::from_value(v).unwrap();
    assert_ne!(p3.refresh_token, p2.refresh_token, "the generation changes even within one second");
    assert_eq!(call(&t, req(Method::Get, "/admin/v1/status", "", Some(&p3.access_token))).0, 200);
    // Rotation consumes the old refresh generation. Reuse revokes the whole
    // family, including access and refresh tokens issued by later rotations.
    assert_eq!(
        call(&t, req(Method::Post, "/admin/v1/refresh", &format!(r#"{{"refresh_token":"{}"}}"#, p.refresh_token), None)).0,
        401
    );
    assert_eq!(call(&t, req(Method::Get, "/admin/v1/status", "", Some(&p3.access_token))).0, 401);

    let p4 = login(&t);
    // Logout revokes both access and refresh tokens.
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/logout", "", Some(&p4.access_token))).0, 200);
    assert_eq!(call(&t, req(Method::Get, "/admin/v1/status", "", Some(&p4.access_token))).0, 401);
    assert_eq!(
        call(&t, req(Method::Post, "/admin/v1/refresh", &format!(r#"{{"refresh_token":"{}"}}"#, p4.refresh_token), None)).0,
        401
    );
}

#[test]
fn keys_masking_set_validate_and_test() {
    let t = setup(true, TestHost::default());
    t.h.http.on("googleapis.com/youtube/v3/videos", 400, "{}");
    let p = login(&t);
    let tok = Some(p.access_token.as_str());
    let (s, v, text) = call(&t, req(Method::Get, "/admin/v1/keys", "", tok));
    assert_eq!(s, 200);
    let keys: KeysResponse = serde_json::from_value(v).unwrap();
    let yt = keys.keys.iter().find(|k| k.name == "youtube_api_key").unwrap();
    assert!(yt.set);
    assert_eq!(yt.masked.as_deref(), Some("****_KEY"), "only the last 4 chars");
    let mut all = text;
    for (m, path, body) in [
        (Method::Get, "/admin/v1/status", ""),
        (Method::Get, "/admin/v1/limits", ""),
        (Method::Post, "/admin/v1/keys/test", r#"{"provider":"youtube"}"#),
        (Method::Get, "/admin/v1/cache/stats", ""),
    ] {
        all.push_str(&call(&t, req(m, path, body, tok)).2);
    }
    for secret in ["YT_SECRET_KEY", "JAM_SECRET", "SC_SECRET", "SP_SECRET", "LF_SECRET", "SC_ID"] {
        assert!(!all.contains(secret), "{secret} leaked");
    }

    // Testing candidate values does not save them.
    let (s, v, _) = call(&t, req(Method::Post, "/admin/v1/keys/test", r#"{"provider":"youtube","values":{"youtube_api_key":"candidate-key-123"}}"#, tok));
    assert_eq!(s, 200);
    let tr: TestResult = serde_json::from_value(v).unwrap();
    assert!(!tr.ok && !tr.message.contains("candidate-key-123"));
    assert_eq!(t.server.services().config.secrets.youtube_api_key.as_deref(), Some("YT_SECRET_KEY"));
    assert!(t.h.http.calls.lock().unwrap().iter().any(|u| u.contains("candidate-key-123")));

    let long = "AIzaSyD-0123456789abcdefWXYZ";
    let (s, v, _) = call(&t, req(Method::Put, "/admin/v1/keys", &format!(r#"{{"values":{{"youtube_api_key":"{long}"}}}}"#), tok));
    assert_eq!(s, 200, "{v}");
    let r: SetKeysResponse = serde_json::from_value(v).unwrap();
    assert_eq!((r.updated, r.warnings.len()), (vec!["youtube_api_key".to_string()], 1));
    assert_eq!(t.server.services().config.secrets.youtube_api_key.as_deref(), Some(long));
    let (_, v, text) = call(&t, req(Method::Get, "/admin/v1/keys", "", tok));
    let keys: KeysResponse = serde_json::from_value(v).unwrap();
    assert_eq!(keys.keys[0].masked.as_deref(), Some("****WXYZ"));
    assert!(!text.contains(long));
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/keys", r#"{"values":{"youtube_api_key":""}}"#, tok)).0, 200);
    assert!(t.server.services().config.secrets.youtube_api_key.is_none());
    assert!(!t.server.services().config.provider_enabled(ProviderId::YouTube));
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/keys", r#"{"values":{"nope":"x"}}"#, tok)).0, 400);
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/keys", r#"{"values":{"lastfm_api_key":"a b"}}"#, tok)).0, 400);
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/keys", r#"{"values":{}}"#, tok)).0, 400);
}

#[test]
fn limits_channels_and_account_gate() {
    let mut t = setup(true, TestHost::default());
    let p = login(&t);
    let tok = Some(p.access_token.as_str());
    let (s, v, _) = call(&t, req(Method::Get, "/admin/v1/limits", "", tok));
    assert_eq!((s, v["rate_limit_per_min"].as_u64()), (200, Some(1000)));
    assert!(v["stable_app_version"].is_null());

    let ok = r#"{"rate_limit_per_min":30,"youtube_daily_budget_units":5000,"import_max_pages":3}"#;
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/limits", ok, tok)).0, 200);
    assert_eq!(t.server.services().config.rate_limit_per_min, 30);
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/limits", r#"{"rate_limit_per_min":0,"youtube_daily_budget_units":5000,"import_max_pages":3}"#, tok)).0, 400);
    assert_eq!(t.server.services().config.rate_limit_per_min, 30);

    assert!(t.server.services().config.companion_enabled);
    let off = r#"{"rate_limit_per_min":30,"youtube_daily_budget_units":5000,"import_max_pages":3,"companion_enabled":false}"#;
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/limits", off, tok)).0, 200);
    assert!(!t.server.services().config.companion_enabled);

    let separate = r#"{"rate_limit_per_min":30,"youtube_daily_budget_units":5000,"import_max_pages":3,"audio_cache_max_gb":20,"d1_max_mb":250}"#;
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/limits", separate, tok)).0, 200);
    assert_eq!((t.server.services().config.audio_cache_max_gb, t.server.services().config.d1_max_mb), (20, 250));
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/limits", &separate.replace("\"d1_max_mb\":250", "\"d1_max_mb\":0"), tok)).0, 400);

    let changed = separate.replace("\"import_max_pages\":3", "\"import_max_pages\":3,\"playlist_max_tracks\":8000,\"max_accounts\":250,\"min_app_version\":\"0.13.0\",\"stable_app_version\":\"v0.12.10\",\"latest_app_version\":\"0.12.12\"");
    let (s, v, _) = call(&t, req(Method::Put, "/admin/v1/limits", &changed, tok));
    assert_eq!((s, v["stable_app_version"].as_str()), (200, Some("0.12.10")), "{v}");
    let (_, h, _) = call(&t, req(Method::Get, "/v1/health", "", None));
    assert_eq!((h["stable_app_version"].as_str(), h["latest_app_version"].as_str()), (Some("0.12.10"), Some("0.12.12")));
    // Older clients preserve fields they omit.
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/limits", separate, tok)).0, 200);
    assert_eq!(t.server.services().config.playlist_max_tracks, 8000);
    assert_eq!(t.server.services().config.max_accounts, 250);
    assert_eq!(t.server.services().config.min_app_version.as_deref(), Some("0.13.0"));
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/limits", &separate.replace("\"import_max_pages\":3", "\"import_max_pages\":3,\"min_app_version\":\"not a version\""), tok)).0, 400);
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/limits", &separate.replace("\"import_max_pages\":3", "\"import_max_pages\":3,\"min_app_version\":null,\"latest_app_version\":\"\""), tok)).0, 200);
    assert_eq!(t.server.services().config.min_app_version, None);

    // Account gate requires an account backend and older admin clients preserve it.
    let required = r#"{"require_account":true,"rate_limit_per_min":30,"youtube_daily_budget_units":5000,"import_max_pages":3}"#;
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/limits", required, tok)).0, 400);
    struct Entropy;
    impl crate::accounts::Entropy for Entropy { fn fill(&self, bytes: &mut [u8]) { bytes.fill(1); } }
    t.server = t.server.with_accounts(crate::accounts::Accounts {
        store: Arc::new(crate::accounts::store::MemStore::default()),
        blobs: None, cache_blobs: None, entropy: Arc::new(Entropy),
        origin: "https://glyph.example".into(), extra_origins: vec![], rp_id: None, push: None,
    });
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/limits", required, tok)).0, 200);
    assert!(t.server.services().config.require_account);
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/limits", ok, tok)).0, 200);
    assert!(t.server.services().config.require_account, "old clients must not reopen the API");
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/limits", &required.replace("true", "false"), tok)).0, 200);
    assert!(!t.server.services().config.require_account);
}

#[test]
fn accounts_list_and_max_accounts_cap() {
    use crate::accounts::store::{AccountStore, Device, Item, MemStore, User};
    let mut t = setup(true, TestHost::default());
    let store = Arc::new(MemStore::default());
    struct Entropy;
    impl crate::accounts::Entropy for Entropy {
        fn fill(&self, bytes: &mut [u8]) { bytes.fill(7); }
    }
    t.server = t.server.with_accounts(crate::accounts::Accounts {
        store: store.clone(),
        blobs: None,
        cache_blobs: None,
        entropy: Arc::new(Entropy),
        origin: "https://glyph.example".into(),
        extra_origins: vec![],
        rp_id: None,
        push: None,
    });
    t.server.update_config(|c| c.bans = Arc::new(crate::bans::BanList { salt: "s".into(), bans: vec![], ..Default::default() }));
    let pair = login(&t);
    let tok = Some(pair.access_token.as_str());

    let mk_user = |id: &str, handle: &str, created_at: u64| User {
        id: id.into(),
        handle: handle.into(),
        created_at,
        device_limit: 5,
        device_limit_set: 0,
        rev: 0,
        purged_rev: 0,
        recovery_hash: "r".into(),
        handle_changed_at: 0,
        pw_salt: None,
        pw_hash: None,
    };
    assert!(block_on(store.create_user(&mk_user("u_1", "alice", 1000), None, 1000)).unwrap());
    assert!(block_on(store.create_user(&mk_user("u_2", "bob_music", 2000), None, 2000)).unwrap());
    assert!(block_on(store.create_user(&mk_user("u_3", "charlie", 3000), None, 3000)).unwrap());
    block_on(store.add_device(&Device {
        approximate_location: None,
        id: "d_1".into(),
        user_id: "u_2".into(),
        name: "Phone".into(),
        platform: "android".into(),
        created_at: 2000,
        last_seen: 9000,
        access_hash: "ah".into(),
        access_exp: 99_999,
        refresh_hash: "rh".into(),
        refresh_exp: 99_999,
        ip_hash: None,
        hw_hash: None,
        app_version: None,
        service: "music".into(),
    }, None))
    .unwrap();
    block_on(store.push_items("u_2", &[Item {
        kind: "playlist".into(),
        key: "p1".into(),
        value: Some(r#"{"tracks":[]}"#.into()),
        updated_at: 2500,
        device_id: "d_1".into(),
        deleted: false,
        rev: 0,
    }]))
    .unwrap();

    // Ban charlie to verify banned status surfaces in list and show.
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/bans", r#"{"target":"account","value":"charlie","no_ip":true,"no_hardware":true}"#, tok)).0, 200);

    let (s, v, _) = call(&t, req(Method::Get, "/admin/v1/accounts?limit=2&offset=0", "", tok));
    assert_eq!(s, 200, "{v}");
    let list: AdminAccountsResponse = serde_json::from_value(v).unwrap();
    assert_eq!((list.total, list.accounts.len()), (3, 2));
    assert_eq!(list.accounts[0].handle, "charlie");
    assert!(list.accounts[0].banned);
    assert_eq!(list.accounts[1].handle, "bob_music");
    assert_eq!((list.accounts[1].devices, list.accounts[1].last_seen, list.accounts[1].sync_bytes), (1, Some(9000), 13));

    let (s, v, _) = call(&t, req(Method::Get, "/admin/v1/accounts?q=bob", "", tok));
    assert_eq!(s, 200);
    let filtered: AdminAccountsResponse = serde_json::from_value(v).unwrap();
    assert_eq!((filtered.total, filtered.accounts.len()), (1, 1));
    assert_eq!(filtered.accounts[0].handle, "bob_music");

    let (s, v, _) = call(&t, req(Method::Get, "/admin/v1/accounts/bob_music", "", tok));
    assert_eq!(s, 200);
    let show: AdminAccount = serde_json::from_value(v).unwrap();
    assert_eq!((show.used_bytes, show.banned), (13, false));

    // Cap at 3 accounts -> registration refused with 403 account_limit_reached.
    t.server.update_config(|c| c.max_accounts = 3);
    let salt = "AAAAAAAAAAAAAAAAAAAAAA";
    let key = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    let signup_body = format!(r#"{{"handle":"dave","salt":"{salt}","key":"{key}","device_name":"PC","platform":"windows"}}"#);
    let (s, v, _) = call(&t, req(Method::Post, "/v1/account/password/register", &signup_body, None));
    assert_eq!((s, v["code"].as_str()), (403, Some("account_limit_reached")));
    // Raising the cap allows signup again.
    t.server.update_config(|c| c.max_accounts = 4);
    let (s, _, _) = call(&t, req(Method::Post, "/v1/account/password/register", &signup_body, None));
    assert_eq!(s, 200);
}

#[test]
fn status_logs_routing_and_501() {
    let t = setup(true, TestHost::default());
    let p = login(&t);
    let tok = Some(p.access_token.as_str());
    let (_, v, _) = call(&t, req(Method::Get, "/admin/v1/status", "", tok));
    let st: StatusResponse = serde_json::from_value(v).unwrap();
    assert_eq!(st.platform, "native");
    assert!(st.providers.iter().any(|p| p.id == ProviderId::YouTube && p.needs_key && !p.enabled));
    assert!(st.providers.iter().any(|p| p.id == ProviderId::Jamendo && p.enabled));
    assert!(st.providers.iter().any(|p| p.id == ProviderId::Audius && !p.needs_key));
    let (s, v, _) = call(&t, req(Method::Get, "/admin/v1/logs?n=5&after=41", "", tok));
    assert_eq!((s, v["next"].as_u64()), (200, Some(42)));
    assert_eq!(call(&t, req(Method::Get, "/admin/v1/nothing", "", tok)).0, 404);
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/status", "", tok)).0, 405);
    let (_, v, _) = call(&t, req(Method::Get, "/admin/v1/cache/stats", "", tok));
    assert_eq!(v["supported"], false);
    let _ = MemoryCache::new(t.h.rt.clone(), 1);

    // Unsupported host returns 501 and changes nothing.
    let tf = setup(true, TestHost { fail: true, ..Default::default() });
    let pf = login(&tf);
    let (s, v, _) = call(&tf, req(Method::Put, "/admin/v1/keys", r#"{"values":{"lastfm_api_key":"abcdefghijklmnop"}}"#, Some(&pf.access_token)));
    assert_eq!((s, v["code"].as_str()), (501, Some("not_supported")));
    assert_eq!(tf.server.services().config.secrets.lastfm_api_key.as_deref(), Some("LF_SECRET"));
    let td = {
        let mut h = harness(all_secrets());
        Arc::get_mut(&mut h.svc).unwrap().config.admin_password_hash = Some(cheap_hash(PW));
        T { h: harness(all_secrets()), server: Server::from_arc(h.svc.clone()) }
    };
    let (status, body, _) = call(&td, req(Method::Post, "/admin/v1/login", &format!(r#"{{"password":"{PW}"}}"#), None));
    assert_eq!((status, body["code"].as_str()), (503, Some("admin_session_unavailable")));
    assert_eq!(call(&tf, req(Method::Get, "/admin/v1/logs", "", Some(&pf.access_token))).0, 501);
    assert_eq!(call(&tf, req(Method::Post, "/admin/v1/update/check", "", Some(&pf.access_token))).0, 501);
}

fn dashboard_accounts() -> (T, Arc<crate::accounts::store::MemStore>) {
    use crate::accounts::store::{AccountStore, Device, MemStore};
    use sha2::{Digest, Sha256};
    let mut t = setup(true, TestHost::default());
    let store = Arc::new(MemStore::default());
    struct Entropy;
    impl crate::accounts::Entropy for Entropy {
        fn fill(&self, bytes: &mut [u8]) { bytes.fill(7); }
    }
    t.server = t.server.with_accounts(crate::accounts::Accounts {
        store: store.clone(),
        blobs: None,
        cache_blobs: None,
        entropy: Arc::new(Entropy),
        origin: "https://glyph.example".into(),
        extra_origins: vec![],
        rp_id: None,
        push: None,
    });
    t.server.update_config(|c| c.bans = Arc::new(crate::bans::BanList { salt: "s".into(), bans: vec![], ..Default::default() }));
    let hex = |s: &str| Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>();
    let device = |id: &str, user_id: &str, token: &str| Device {
        approximate_location: None,
        id: id.into(),
        user_id: user_id.into(),
        name: "Phone".into(),
        platform: "android".into(),
        created_at: 1,
        last_seen: 1,
        access_hash: hex(token),
        access_exp: u64::MAX / 2,
        refresh_hash: format!("r{id}"),
        refresh_exp: u64::MAX / 2,
        ip_hash: None,
        hw_hash: None,
        app_version: None,
        service: "music".into(),
    };
    for (id, handle) in [("u_1", "alice"), ("u_2", "bob"), ("u_3", "carol")] {
        assert!(block_on(store.create_user(&test_user(id, handle), None, 1)).unwrap());
    }
    block_on(store.add_device(&device("d_1", "u_1", "gat_alice"), None)).unwrap();
    block_on(store.add_device(&device("d_2", "u_2", "gat_bob"), None)).unwrap();
    block_on(store.add_device(&device("d_3", "u_3", "gat_carol"), None)).unwrap();
    (t, store)
}

#[test]
fn owner_deletes_only_the_confirmed_account_and_its_relationships() {
    use crate::accounts::store::{AccountStore, Login, Voter};
    let (t, store) = dashboard_accounts();
    let pair = login(&t);
    let owner = Some(pair.access_token.as_str());
    let target = "/admin/v1/accounts/bob";
    let body = r#"{"confirm_handle":"@Bob","expected_id":"u_2"}"#;
    let voter = Voter::new("acc:u_2");
    block_on(async {
        store.set_admins(&["u_1".into(), "u_2".into()]).await.unwrap();
        for (a, b) in [("u_1", "u_2"), ("u_2", "u_1"), ("u_1", "u_3")] {
            store.set_user_follow(a, b, true, 1).await.unwrap();
        }
        store.set_user_block("u_3", "u_2", true).await.unwrap();
        store.set_artist_follow("test", &voter, true, 1).await.unwrap();
        store.set_artist_follow("test", &Voter::new("id:guest"), true, 1).await.unwrap();
        store.set_community_like("song", "{}", &voter, true, 1).await.unwrap();
        store.record_community_play("song", "{}", &voter, 1, 1, 1).await.unwrap();
        store.collab_add_member("u_1", "playlist", "u_2", 1).await.unwrap();
        store.record_plugin_download("u_2", "example").await.unwrap();
        store.put_login(&Login { id: "link".into(), pending_user_id: Some("u_2".into()), link: true, ..Default::default() }).await.unwrap();
        store.mcp_put("_mcp_refresh", "bob", r#"{"user_id":"u_2"}"#, u64::MAX).await.unwrap();
        store.mcp_put("_remember", "alice", "u_1", u64::MAX).await.unwrap();
        store.mcp_put("_remember", "bob", "u_2", u64::MAX).await.unwrap();
    });

    assert_eq!(call(&t, req(Method::Delete, target, body, None)).0, 401);
    assert_eq!(call(&t, req(Method::Delete, target, body, Some("gat_alice"))).1["code"], "owner_only");
    assert_eq!(call(&t, req(Method::Delete, target, "{}", owner)).0, 400);
    assert_eq!(call(&t, req(Method::Delete, target, r#"{"confirm_handle":"alice"}"#, owner)).0, 400);
    assert_eq!(call(&t, req(Method::Delete, target, r#"{"confirm_handle":"bob","expected_id":"u_1"}"#, owner)).0, 409);
    assert_eq!(call(&t, req(Method::Delete, "/admin/v1/accounts/bob/revoke", body, owner)).0, 405);
    let (_, preview, _) = call(&t, req(Method::Get, target, "", owner));
    assert_eq!((preview["followers"].as_u64(), preview["following"].as_u64()), (Some(1), Some(1)));
    let (status, data, _) = call(&t, req(Method::Delete, target, body, owner));
    assert_eq!(status, 200, "{data}");
    assert_eq!(data, serde_json::json!({"deleted":true,"handle":"bob","id":"u_2"}));
    assert_eq!(call(&t, req(Method::Delete, target, body, owner)).0, 404);
    assert_eq!(call(&t, req(Method::Get, "/admin/v1/me", "", Some("gat_bob"))).0, 401);
    block_on(async {
        assert_eq!(store.admins().await.unwrap(), ["u_1"]);
        // An in-flight follow cannot recreate a link to the deleted account.
        store.set_user_follow("u_1", "u_2", true, 2).await.unwrap();
        assert_eq!(store.user_follow_stats("u_1", Some("u_3")).await.unwrap(), (0, 1, false, true));
        assert!(!store.has_blocks("u_3").await.unwrap());
        store.sync_artist_follows(&voter, &["test".into()], 2).await.unwrap();
        store.set_community_like("song", "{}", &voter, true, 2).await.unwrap();
        store.record_community_play("song", "{}", &voter, 1, 1, 2).await.unwrap();
        assert_eq!(store.artist_follow_count("test").await.unwrap(), 1);
        assert!(store.community_most_liked(10).await.unwrap().is_empty());
        assert!(store.community_most_played(0, 10).await.unwrap().is_empty());
        assert!(store.collab_members("u_1", "playlist").await.unwrap().is_empty());
        assert!(store.plugin_downloads().await.unwrap().is_empty());
        assert!(store.login("link").await.unwrap().is_none());
        assert!(store.mcp_get("_mcp_refresh", "bob", 1).await.unwrap().is_none());
        assert!(store.mcp_get("_remember", "bob", 1).await.unwrap().is_none());
        assert_eq!(store.mcp_get("_remember", "alice", 1).await.unwrap().as_deref(), Some("u_1"));
    });
}

#[test]
fn admin_accounts_use_the_dashboard_but_not_owner_routes() {
    let (t, _) = dashboard_accounts();
    let alice = Some("gat_alice");

    // Without the role an app sign-in is no admin sign-in (403, so the app
    // stays signed in); an unknown token is 401.
    assert_eq!(call(&t, req(Method::Get, "/admin/v1/me", "", alice)).1["code"], "not_admin");
    assert_eq!(call(&t, req(Method::Get, "/admin/v1/me", "", Some("gat_nobody"))).0, 401);

    // Only the owner hands out the role.
    let pair = login(&t);
    let owner = Some(pair.access_token.as_str());
    let (s, v, _) = call(&t, req(Method::Get, "/admin/v1/me", "", owner));
    assert_eq!((s, v["owner"].as_bool(), v["roles"].as_bool()), (200, Some(true), Some(true)));
    let (s, v, _) = call(&t, req(Method::Post, "/admin/v1/accounts/alice/admin", r#"{"admin":true}"#, owner));
    assert_eq!((s, v["admin"].as_bool()), (200, Some(true)), "{v}");
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/accounts/bob/admin", r#"{"admin":true}"#, owner)).0, 200);

    // Now alice gets in, with what an admin account may do.
    let (s, v, _) = call(&t, req(Method::Get, "/admin/v1/me", "", alice));
    assert_eq!((s, v["owner"].as_bool(), v["handle"].as_str(), v["keys"].as_bool()), (200, Some(false), Some("alice"), Some(false)));
    for path in ["/admin/v1/stats", "/admin/v1/history", "/admin/v1/accounts", "/admin/v1/limits", "/admin/v1/status"] {
        assert_eq!(call(&t, req(Method::Get, path, "", alice)).0, 200, "{path}");
    }
    let (_, v, _) = call(&t, req(Method::Get, "/admin/v1/accounts", "", alice));
    assert_eq!(v["accounts"].as_array().unwrap().iter().filter(|a| a["admin"] == true).count(), 2);
    // Owner-only routes stay closed.
    assert_eq!(call(&t, req(Method::Get, "/admin/v1/keys", "", alice)).1["code"], "owner_only");
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/update/apply", "{}", alice)).0, 403);
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/accounts/carol/admin", r#"{"admin":true}"#, alice)).0, 403);
    // Another admin is off limits; a normal account is not.
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/accounts/bob/revoke", "{}", alice)).0, 403);
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/bans", r#"{"target":"account","value":"bob"}"#, alice)).0, 403);
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/accounts/carol/revoke", "{}", alice)).0, 200);
    // Links on the main domain: only the owner changes them, and at once.
    let link = r#"{"name":"reddit","to":"https://example.com/r","label":"Reddit"}"#;
    let page = |path: &str| block_on(t.server.handle(req(Method::Get, path, "", None)));
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/links", link, None)).0, 401);
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/links", link, alice)).0, 403);
    assert_eq!(page("/reddit").status, 404);
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/links", link, owner)).0, 200);
    let moved = page("/reddit");
    assert!(moved.status == 302 && moved.headers.iter().any(|(k, v)| k == "location" && v == "https://example.com/r"));
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/links", r#"{"name":"tiktok","hidden":true}"#, owner)).0, 200);
    let (_, list, text) = call(&t, req(Method::Get, "/links.json", "", None));
    assert!(list["about"].is_array() && text.contains("/reddit") && !text.contains("tiktok"));
    for bad in [r#"{"name":"evil","to":"javascript:alert(1)"}"#, r#"{"name":"updates/music","to":"https://example.com"}"#, r#"{"name":"v1","to":"https://example.com"}"#, r#"{"name":"privacy","to":"https://example.com"}"#] {
        assert_eq!(call(&t, req(Method::Put, "/admin/v1/links", bad, owner)).0, 400, "{bad}");
    }
    assert_eq!(call(&t, req(Method::Put, "/admin/v1/links", r#"{"name":"reddit","reset":true}"#, owner)).0, 200);
    assert_eq!(page("/reddit").status, 404);

    // Logout of an account caller is a no-op that does not break the owner.
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/logout", "{}", alice)).0, 200);
    assert_eq!(call(&t, req(Method::Get, "/admin/v1/me", "", owner)).0, 200);

    // A ban or taking the role away closes the door again.
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/accounts/bob/admin", r#"{"admin":false}"#, owner)).0, 200);
    assert_eq!(call(&t, req(Method::Get, "/admin/v1/me", "", Some("gat_bob"))).0, 403);
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/bans", r#"{"target":"account","value":"alice"}"#, owner)).0, 200);
    // The ban removes the session, so its token is now unknown.
    assert_eq!(call(&t, req(Method::Get, "/admin/v1/me", "", alice)).0, 401);
    // A handle named "admin" is still a normal account path.
    assert_eq!(route("accounts/admin", Method::Get).unwrap(), R::AccountGet);
}

#[test]
fn admin_lists_profile_images_and_resets_avatar_and_banner() {
    use crate::accounts::store::{AccountStore, BlobStore, Device, MemBlobs, MemStore, Profile, User};
    use sha2::{Digest, Sha256};

    let mut t = setup(true, TestHost::default());
    let store = Arc::new(MemStore::default());
    let blobs = Arc::new(MemBlobs::default());
    struct Entropy;
    impl crate::accounts::Entropy for Entropy {
        fn fill(&self, bytes: &mut [u8]) { bytes.fill(3); }
    }
    t.server = t.server.with_accounts(crate::accounts::Accounts {
        store: store.clone(),
        blobs: Some(blobs.clone()),
        cache_blobs: None,
        entropy: Arc::new(Entropy),
        origin: "https://glyph.example".into(),
        extra_origins: vec![],
        rp_id: None,
        push: None,
    });
    t.server.update_config(|c| c.bans = Arc::new(crate::bans::BanList { salt: "s".into(), bans: vec![], ..Default::default() }));

    let mk_user = |id: &str, handle: &str| User {
        id: id.into(),
        handle: handle.into(),
        created_at: 1,
        device_limit: 5,
        device_limit_set: 0,
        rev: 0,
        purged_rev: 0,
        recovery_hash: "r".into(),
        handle_changed_at: 0,
        pw_salt: None,
        pw_hash: None,
    };
    let hex = |s: &str| Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>();
    let mk_dev = |id: &str, user_id: &str, tok: &str| Device {
        approximate_location: None,
        id: id.into(),
        user_id: user_id.into(),
        name: "Phone".into(),
        platform: "android".into(),
        created_at: 1,
        last_seen: 1,
        access_hash: hex(tok),
        access_exp: u64::MAX / 2,
        refresh_hash: format!("r{id}"),
        refresh_exp: u64::MAX / 2,
        ip_hash: None,
        hw_hash: None,
        app_version: None,
        service: "music".into(),
    };
    for (id, h) in [("u_1", "alice"), ("u_2", "bob"), ("u_3", "carol")] {
        assert!(block_on(store.create_user(&mk_user(id, h), None, 1)).unwrap());
    }
    block_on(store.add_device(&mk_dev("d_1", "u_1", "gat_alice"), None)).unwrap();
    block_on(store.add_device(&mk_dev("d_2", "u_2", "gat_bob"), None)).unwrap();

    let av_sha = hex("avatar-bytes");
    let bn_sha = hex("banner-bytes");
    let shared_sha = hex("shared-bytes");
    block_on(blobs.put(&format!("users/u_3/profile/{av_sha}"), vec![1, 2, 3], "image/webp")).unwrap();
    block_on(blobs.put(&format!("users/u_3/profile/{bn_sha}"), vec![4, 5, 6], "image/webp")).unwrap();
    block_on(blobs.put(&format!("users/u_2/profile/{shared_sha}"), vec![7, 8, 9], "image/webp")).unwrap();
    block_on(store.put_profile("u_3", &Profile { avatar: Some(av_sha.clone()), banner: Some(bn_sha.clone()), ..Default::default() })).unwrap();
    block_on(store.put_profile("u_2", &Profile { avatar: Some(shared_sha.clone()), banner: Some(shared_sha.clone()), ..Default::default() })).unwrap();

    let pair = login(&t);
    let owner = Some(pair.access_token.as_str());
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/accounts/alice/admin", r#"{"admin":true}"#, owner)).0, 200);
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/accounts/bob/admin", r#"{"admin":true}"#, owner)).0, 200);
    let alice = Some("gat_alice");

    // List and detail both expose avatar and banner.
    let (s, list, _) = call(&t, req(Method::Get, "/admin/v1/accounts", "", alice));
    assert_eq!(s, 200);
    let carol_row = list["accounts"].as_array().unwrap().iter().find(|a| a["handle"] == "carol").unwrap();
    assert_eq!(carol_row["avatar"].as_str(), Some(av_sha.as_str()));
    assert_eq!(carol_row["banner"].as_str(), Some(bn_sha.as_str()));

    let (s, det, _) = call(&t, req(Method::Get, "/admin/v1/accounts/carol", "", alice));
    assert_eq!((s, det["avatar"].as_str(), det["banner"].as_str()), (200, Some(av_sha.as_str()), Some(bn_sha.as_str())));

    // Empty reset body is rejected.
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/accounts/carol/profile/reset", "{}", alice)).0, 400);
    // Wrong method is 405.
    assert_eq!(call(&t, req(Method::Get, "/admin/v1/accounts/carol/profile/reset", "", alice)).0, 405);
    // Admin account cannot reset another admin's profile images.
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/accounts/bob/profile/reset", r#"{"avatar":true}"#, alice)).0, 403);

    // Admin account can reset a regular user's avatar, keeping their banner.
    let (s, v, _) = call(&t, req(Method::Post, "/admin/v1/accounts/carol/profile/reset", r#"{"avatar":true}"#, alice));
    assert_eq!((s, v["avatar"].is_null(), v["banner"].as_str()), (200, true, Some(bn_sha.as_str())));
    assert!(!blobs.objects.lock().unwrap().contains_key(&format!("users/u_3/profile/{av_sha}")));
    assert!(blobs.objects.lock().unwrap().contains_key(&format!("users/u_3/profile/{bn_sha}")));

    // Resetting carol's banner removes its blob too.
    let (s, v, _) = call(&t, req(Method::Post, "/admin/v1/accounts/carol/profile/reset", r#"{"banner":true}"#, alice));
    assert_eq!((s, v["avatar"].is_null(), v["banner"].is_null()), (200, true, true));
    assert!(!blobs.objects.lock().unwrap().contains_key(&format!("users/u_3/profile/{bn_sha}")));

    // When avatar and banner share a blob, resetting only avatar keeps the blob for banner.
    let (s, v, _) = call(&t, req(Method::Post, "/admin/v1/accounts/bob/profile/reset", r#"{"avatar":true}"#, owner));
    assert_eq!((s, v["avatar"].is_null(), v["banner"].as_str()), (200, true, Some(shared_sha.as_str())));
    assert!(blobs.objects.lock().unwrap().contains_key(&format!("users/u_2/profile/{shared_sha}")));

    // Resetting banner now removes the shared blob.
    let (s, v, _) = call(&t, req(Method::Post, "/admin/v1/accounts/bob/profile/reset", r#"{"banner":true}"#, owner));
    assert_eq!((s, v["avatar"].is_null(), v["banner"].is_null()), (200, true, true));
    assert!(!blobs.objects.lock().unwrap().contains_key(&format!("users/u_2/profile/{shared_sha}")));
}

#[test]
fn admin_blocks_lists_api_rate_limits_abuse_blocks_and_clears_them() {
    let t = setup(true, TestHost::default());
    t.server.update_config(|c| {
        c.rate_limit_per_min = 1;
        c.bans = Arc::new(crate::bans::BanList { salt: "s".into(), bans: vec![], ..Default::default() });
    });
    let pair = login(&t);
    let owner = Some(pair.access_token.as_str());

    // Initially no active API blocks.
    let (s, v, _) = call(&t, req(Method::Get, "/admin/v1/blocks", "", owner));
    assert_eq!((s, v["blocks"].as_array().map(Vec::len)), (200, Some(0)));

    // Trigger rate limit (1st allowed, 2nd rate-limited), then escalate to 15-min abuse block (12 strikes).
    let client_ip = "203.0.113.77";
    let hit = || call(&t, Request::new(Method::Get, "/v1/lyrics", vec![], vec![], Some(client_ip.into())).with_transport(true, false));
    assert_ne!(hit().0, 429);
    let (s, v, _) = hit();
    assert_eq!((s, v["code"].as_str()), (429, Some("rate_limited")));

    let (s, list, _) = call(&t, req(Method::Get, "/admin/v1/blocks", "", owner));
    assert_eq!(s, 200);
    let blocks = list["blocks"].as_array().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0]["reason"], "rate_limited");
    assert_eq!(blocks[0]["clearable"], false);
    assert!(!blocks[0]["label"].as_str().unwrap().contains(client_ip), "never expose raw client IP");

    // Hammer until escalated to temporary abuse block (11 more strikes -> 12 total).
    let mut last_code = String::new();
    for _ in 0..12 {
        let (_, v, _) = hit();
        last_code = v["code"].as_str().unwrap_or("").to_string();
    }
    assert_eq!(last_code, "temporarily_blocked");

    let (s, list, _) = call(&t, req(Method::Get, "/admin/v1/blocks", "", owner));
    assert_eq!(s, 200);
    let blocks = list["blocks"].as_array().unwrap();
    assert_eq!(blocks.len(), 1, "escalating updates the same entry instead of duplicating");
    assert_eq!(blocks[0]["reason"], "abuse_block");
    assert_eq!(blocks[0]["clearable"], true);
    let id = blocks[0]["id"].as_str().unwrap().to_string();

    // Advance past the 1-min window: client is STILL blocked by the 15-min abuse block.
    t.h.rt.advance(65_000);
    assert_eq!(hit().1["code"], "temporarily_blocked");

    // Admin lifts the block early -> client is admitted again!
    let (s, cleared, _) = call(&t, req(Method::Post, "/admin/v1/blocks/clear", &format!(r#"{{"id":"{id}"}}"#), owner));
    assert_eq!((s, cleared["blocks"].as_array().map(Vec::len)), (200, Some(0)));
    assert_ne!(hit().0, 429, "client should be unblocked immediately");
}

#[test]
fn admin_jams_lists_active_rooms_and_omits_ended_ones() {
    use crate::accounts::store::{AccountStore, Device, MemStore, User};
    use crate::traits::Runtime;
    use sha2::{Digest, Sha256};

    let mut t = setup(true, TestHost::default());
    let store = Arc::new(MemStore::default());
    struct Entropy(std::sync::atomic::AtomicU8);
    impl crate::accounts::Entropy for Entropy {
        fn fill(&self, out: &mut [u8]) {
            let v = self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            for (i, b) in out.iter_mut().enumerate() {
                *b = v.wrapping_add(i as u8);
            }
        }
    }
    t.server = t.server.with_accounts(crate::accounts::Accounts {
        store: store.clone(),
        blobs: None,
        cache_blobs: None,
        entropy: Arc::new(Entropy(std::sync::atomic::AtomicU8::new(1))),
        origin: "https://glyph.example".into(),
        extra_origins: vec![],
        rp_id: None,
        push: None,
    });
    let hex = |s: &str| Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>();
    for (id, h, tok) in [("u_1", "alice", "gat_alice"), ("u_2", "bob", "gat_bob")] {
        assert!(block_on(store.create_user(
            &User {
                id: id.into(),
                handle: h.into(),
                created_at: 1,
                device_limit: 5,
                device_limit_set: 0,
                rev: 0,
                purged_rev: 0,
                recovery_hash: "r".into(),
                handle_changed_at: 0,
                pw_salt: None,
                pw_hash: None,
            },
            None,
            1
        ))
        .unwrap());
        block_on(store.add_device(&Device {
            approximate_location: None,
            id: format!("d_{id}"),
            user_id: id.into(),
            name: "PC".into(),
            platform: "windows".into(),
            created_at: 1,
            last_seen: 1,
            access_hash: hex(tok),
            access_exp: u64::MAX / 2,
            refresh_hash: format!("r_{id}"),
            refresh_exp: u64::MAX / 2,
            ip_hash: None,
            hw_hash: None,
            app_version: None,
            service: "music".into(),
        }, None))
        .unwrap();
    }

    let pair = login(&t);
    let owner = Some(pair.access_token.as_str());
    assert_eq!(call(&t, req(Method::Post, "/admin/v1/accounts/alice/admin", r#"{"admin":true}"#, owner)).0, 200);

    // Non-admin account cannot list jams.
    assert_eq!(call(&t, req(Method::Get, "/admin/v1/jams", "", Some("gat_bob"))).0, 403);

    // Initially empty.
    let (s, v, _) = call(&t, req(Method::Get, "/admin/v1/jams", "", owner));
    assert_eq!((s, v["total"].as_u64(), v["jams"].as_array().map(Vec::len)), (200, Some(0), Some(0)));

    // Alice starts a jam, Bob joins, Alice publishes state with a playing track.
    let (s, started, _) = call(&t, req(Method::Post, "/v1/jam", "", Some("gat_alice")));
    assert_eq!(s, 200);
    let code = started["code"].as_str().unwrap().to_string();
    assert_eq!(call(&t, req(Method::Post, &format!("/v1/jam/{code}/join"), "", Some("gat_bob"))).0, 200);

    let mut st: glyph_protocol::jam::State = serde_json::from_value(started).unwrap();
    st.members.push(glyph_protocol::jam::Member { handle: "bob".into(), host: false, avatar: None });
    st.now = Some(glyph_protocol::jam::Now {
        track: glyph_protocol::Track {
            id: "t1".into(),
            source: glyph_protocol::ProviderId::Audius,
            title: "Nightcall".into(),
            artist: "Kavinsky".into(),
            album: None,
            duration_ms: Some(258_000),
            cover_url: None,
            permalink: None,
            isrc: None,
            external_ids: Default::default(),
            explicit: false,
            explicit_rating: None,
            popularity: None,
        },
        position_ms: 12_000,
        playing: true,
        at_ms: t.h.rt.now_ms(),
        resolved: None,
    });
    let (s, _, _) = call(&t, req(Method::Post, &format!("/v1/jam/{code}/state"), &serde_json::to_string(&st).unwrap(), Some("gat_alice")));
    assert_eq!(s, 200);

    // Both owner and admin account see the active room.
    for tok in [owner, Some("gat_alice")] {
        let (s, v, _) = call(&t, req(Method::Get, "/admin/v1/jams", "", tok));
        assert_eq!(s, 200);
        assert_eq!(v["total"], 1);
        // Only the age: no code, people or song.
        let room = v["jams"][0].as_object().unwrap();
        assert_eq!(room.keys().collect::<Vec<_>>(), ["created_at"]);
    }

    // Ending the jam removes it from active rooms.
    assert_eq!(call(&t, req(Method::Delete, &format!("/v1/jam/{code}"), "", Some("gat_alice"))).0, 200);
    let (s, v, _) = call(&t, req(Method::Get, "/admin/v1/jams", "", owner));
    assert_eq!((s, v["total"].as_u64(), v["jams"].as_array().map(Vec::len)), (200, Some(0), Some(0)));
}
