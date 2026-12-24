use super::store::{MemBlobs, MemStore};
use super::webauthn::testkit::Authenticator;
use super::*;
use crate::server::Server;
use crate::testutil::*;
use crate::traits::Runtime;
use futures::executor::block_on;
use glyph_protocol::HealthResponse;
use std::sync::atomic::{AtomicU64, Ordering};

const ORIGIN: &str = "https://glyph.example";
const RP: &str = "glyph.example";

#[test]
fn github_sponsorship_requires_signed_event_and_matching_gist_owner() {
    use hmac::{Hmac, Mac};
    use serde_json::json;
    let mut h = harness(Default::default());
    let cfg = &mut Arc::get_mut(&mut h.svc).unwrap().config.supporter;
    cfg.github_sponsors_webhook_secret = Some("hook".into());
    cfg.github_sponsors_eur_cents_per_usd = Some(90);
    let t = setup_services(None, h);
    let (a, _, _) = sign_up(&t, "sponsor");
    let event = |action, valid: bool| {
        let body = json!({"action":action,"sponsorship":{"sponsorable":{"id":301073583},"node_id":"abc",
            "sponsor":{"type":"User","id":123},"tier":{"monthly_price_in_cents":500,"is_one_time":false}}}).to_string();
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(b"hook").unwrap();
        mac.update(body.as_bytes());
        let sig = if valid { format!("sha256={}", hex(&mac.finalize().into_bytes())) } else { "sha256=00".into() };
        block_on(t.s.handle(Request::new(Method::Post, "/v1/webhooks/github-sponsors",
            vec![("x-github-event".into(),"sponsorship".into()),("x-hub-signature-256".into(),sig)], body.into_bytes(),None))).status
    };
    let stats = || call(&t, Method::Get, "/v1/supporters/stats", json!(null), None).1;
    assert_eq!(event("created",false),401);
    assert_eq!(stats()["total_cents"],0);
    assert_eq!(event("created",true),200);
    assert_eq!(event("created",true),200);
    assert_eq!(stats()["mrr_cents"],450);
    let path = "/v1/supporters/github";
    let start = block_on(t.s.handle(Request::new(Method::Get,path,vec![],vec![],None)));
    let form = std::str::from_utf8(start.bytes().unwrap()).unwrap();
    let proof = form.split_once(r#"name="proof" value=""#).unwrap().1.split('"').next().unwrap();
    let content = format!("glyph-verify-{}",hash(proof));
    assert!(form.contains(&content));
    let claim = |id: u64, nonce: &str| {
        let gist = format!("{id:032x}");
        t.h.http.on(&gist,200,&json!({"public":false,"owner":{"id":id},"files":{"file":{"content":content}}}).to_string());
        let body = format!("proof={nonce}&gist=https://gist.github.com/user/{gist}");
        let r = block_on(t.s.handle(Request::new(Method::Post,path,vec![("content-type".into(),
            "application/x-www-form-urlencoded".into())],body.into_bytes(),None)));
        assert_eq!(r.status,200);
        String::from_utf8(r.bytes().unwrap().to_vec()).unwrap()
    };
    assert!(!claim(456,proof).contains("GLYPH-"));
    assert!(!claim(123,&"x".repeat(43)).contains("GLYPH-"));
    let html = claim(123,proof);
    let code = html.split_once("<code>").unwrap().1.split('<').next().unwrap();
    let redeem = || call(&t, Method::Post, "/v1/account/redeem", json!({"code":code}), Some(&a.access_token));
    let (status, data) = redeem();
    assert_eq!(status, 200);
    assert_eq!(data["tier"], 4);
    assert_eq!(data["total_cents"], 450);
    assert!(!claim(123,proof).contains(code));
    assert_eq!(redeem().0, 404);
    assert_eq!(event("cancelled",false),401);
    assert_eq!(stats()["mrr_cents"], 450);
    assert_eq!(event("cancelled",true),200);
    assert_eq!(stats()["mrr_cents"], 0);
    assert_eq!(stats()["total_cents"], 450);
}

#[test]
fn plugin_downloads_count_accounts_without_exposing_sync_data() {
    let t = setup();
    let (a, _, _) = sign_up(&t, "plugin_one");
    let (b, _, _) = sign_up(&t, "plugin_two");
    let put = |token: &str, id: &str, source: &str, deleted: bool| {
        let body = serde_json::json!({"id": id, "source": source, "repo": "GlyphMusic/plugins", "deleted": deleted});
        let (status, data) = call(&t, Method::Put, &format!("/v1/plugins/sync/{id}"), body, Some(token));
        assert_eq!(status, 200, "{data}");
    };
    for token in [&a.access_token, &a.access_token, &b.access_token] {
        put(token, "sakura", "marketplace", false);
    }
    put(&a.access_token, "private", "own", false);
    put(&a.access_token, "removed", "marketplace", true);
    let empty = serde_json::Value::Null;
    assert_eq!(call(&t, Method::Delete, "/v1/plugins/sync/sakura", empty.clone(), Some(&a.access_token)).0, 200);
    // Both the fresh counts and the cached response must be readable by the app.
    for _ in 0..2 {
        let headers = vec![("origin".into(), "http://tauri.localhost".into())];
        let r = block_on(t.s.handle(Request::new(Method::Get, "/v1/plugins/downloads", headers, vec![], None)));
        assert_eq!(r.status, 200);
        assert!(r.headers.iter().any(|(k, v)| k == "access-control-allow-origin" && v == "*"));
        let counts: serde_json::Value = serde_json::from_slice(r.bytes().unwrap()).unwrap();
        assert_eq!(counts, serde_json::json!({"glyphmusic/plugins/sakura": 2}));
    }
}

#[test]
fn account_playback_requires_target_ack_and_uses_push_room() {
    {
        let relay = Arc::new(RecPush::default());
        let t = setup_with(Some(relay.clone()));
        let (owner, _, _) = sign_up(&t, "ack_owner");
        let (outsider, _, _) = sign_up(&t, "ack_other");
        let login = start(&t, "Phone");
        call(&t, Method::Post, "/v1/account/login/approve", serde_json::json!({"user_code":login.user_code}), Some(&owner.access_token));
        let LoginPollResponse::Done { session: phone } = poll(&t, &login) else { panic!() };
        let state = serde_json::json!({"track":null,"playing":false,"position_ms":0,"duration_ms":null,"volume":0.5,"available":true,"acknowledgements":true});
        let poll_path = "/v1/devices/playback/poll";
        call(&t, Method::Post, poll_path, state.clone(), Some(&phone.access_token));
        let command = serde_json::json!({"target":phone.device_id,"command":{"action":"pause"}});
        let (status, response) = call(&t, Method::Post, "/v1/devices/playback/command?confirm=1", command, Some(&owner.access_token));
        assert_eq!(status, 200, "{response}");
        assert_eq!(relay.take()[0].1, jam::To::Member(phone.device_id.clone()));
        let id = response["id"].as_str().unwrap();
        let receipt = serde_json::json!({"id":id,"done":false,"error":null});
        for _ in 0..2 {
            let (_, response) = call(&t, Method::Post, poll_path, state.clone(), Some(&phone.access_token));
            assert_eq!(response["deliveries"].as_array().unwrap().len(), 1);
        }
        assert_eq!(call(&t, Method::Post, "/v1/devices/playback/ack", receipt.clone(), Some(&owner.access_token)).0, 404);
        assert_eq!(call(&t, Method::Post, "/v1/devices/playback/receipt", receipt.clone(), Some(&outsider.access_token)).0, 404);
        let (_, pending) = call(&t, Method::Post, "/v1/devices/playback/receipt", receipt.clone(), Some(&owner.access_token));
        assert_eq!(pending["done"], false);
        assert_eq!(call(&t, Method::Post, "/v1/devices/playback/ack", receipt.clone(), Some(&phone.access_token)).0, 200);
        assert_eq!(call(&t, Method::Post, "/v1/devices/playback/receipt", receipt, Some(&owner.access_token)).1["done"], true);
        assert!(call(&t, Method::Post, poll_path, state, Some(&phone.access_token)).1["deliveries"].as_array().unwrap().is_empty());
    }
    {
        let room = Arc::new(StatePush::default());
        let t = setup_with(Some(room.clone()));
        let (owner, _, _) = sign_up(&t, "room_owner");
        let state = serde_json::json!({"track":null,"playing":true,"position_ms":1000,"duration_ms":null,"volume":0.5,"available":true});
        let poll_path = "/v1/devices/playback/poll";
        // Single device on the account: poll does not touch the push/jam room.
        assert_eq!(call(&t, Method::Post, poll_path, state.clone(), Some(&owner.access_token)).0, 200);
        assert!(room.states.lock().unwrap().is_empty());

        let login = start(&t, "Phone");
        call(&t, Method::Post, "/v1/account/login/approve", serde_json::json!({"user_code":login.user_code}), Some(&owner.access_token));
        let LoginPollResponse::Done { session: phone } = poll(&t, &login) else { panic!() };
        assert_eq!(call(&t, Method::Post, poll_path, state.clone(), Some(&phone.access_token)).0, 200);
        assert!(room.states.lock().unwrap().contains_key(&phone.device_id));
        // The room answers for presence: the phone is online without a store entry.
        let (_, own) = call(&t, Method::Post, poll_path, state, Some(&owner.access_token));
        let phone_row = own["devices"].as_array().unwrap().iter().find(|d| d["device"]["id"] == phone.device_id).unwrap().clone();
        assert_eq!((phone_row["online"].as_bool(), phone_row["state"]["playing"].as_bool()), (Some(true), Some(true)));
        let command = serde_json::json!({"target":phone.device_id,"command":{"action":"pause"}});
        assert_eq!(call(&t, Method::Post, "/v1/devices/playback/command", command.clone(), Some(&owner.access_token)).0, 200);
        // Older client (live_commands=false): command waits in mailbox for poll.
        let (_, polled) = call(&t, Method::Post, poll_path, serde_json::json!({"track":null,"playing":true,"position_ms":1000,"duration_ms":null,"volume":0.5,"available":true,"live_commands":true}), Some(&phone.access_token));
        assert_eq!(polled["commands"].as_array().unwrap().len(), 1);
        assert!(room.delivered.lock().unwrap().is_empty());

        // Live-capable client (live_commands=true): pushed directly over WS, skipping mailbox write.
        assert_eq!(call(&t, Method::Post, "/v1/devices/playback/command", command, Some(&owner.access_token)).0, 200);
        assert_eq!(room.delivered.lock().unwrap().len(), 1);
        let (_, polled2) = call(&t, Method::Post, poll_path, serde_json::json!({"track":null,"playing":true,"position_ms":1000,"duration_ms":null,"volume":0.5,"available":true,"live_commands":true}), Some(&phone.access_token));
        assert!(polled2["commands"].as_array().unwrap().is_empty());
    }
}

#[test]
fn playlist_cas_checks_plain_and_encrypted_versions() {
    let t = setup();
    let (owner, _, _) = sign_up(&t, "playlist_cas");
    let push = |rev, at, name: &str| call(&t, Method::Post, "/v1/sync/push", serde_json::json!({"items":[{"kind":"playlist","key":"shared","value":{"name":name,"tracks":[]},"deleted":false,"updated_at":at,"rev":rev}]}), Some(&owner.access_token));
    assert_eq!(push(0, 1, "Original").1["accepted"], 1);
    let stale = push(0, 2, "Stale");
    assert_eq!(stale.1["accepted"], 0);
    let rev = stale.1["stale"][0]["rev"].as_u64().unwrap();
    assert_eq!(push(rev, 3, "Merged").1["accepted"], 1);

    let value = serde_json::json!({"v": 1, "kid": "k1", "n": "AAAA", "ct": "BBBB"});
    let push_e2e = |rev, at| call(&t, Method::Post, "/v1/sync/push", serde_json::json!({"items":[{"kind":"sealed_playlist","key":"ab12","value":value,"deleted":false,"updated_at":at,"rev":rev}]}), Some(&owner.access_token));
    assert_eq!(push_e2e(0, 1).1["accepted"], 1);
    let stale_e2e = push_e2e(0, 2);
    assert_eq!(stale_e2e.1["accepted"], 0);
    let rev = stale_e2e.1["stale"][0]["rev"].as_u64().unwrap();
    assert_eq!(push_e2e(rev, 3).1["accepted"], 1);
    // Other encrypted items: last writer wins, as before.
    let item = |at| serde_json::json!({"items":[{"kind":"sealed","key":"cd34","value":value,"deleted":false,"updated_at":at,"rev":0}]});
    assert_eq!(call(&t, Method::Post, "/v1/sync/push", item(1), Some(&owner.access_token)).1["accepted"], 1);
    assert_eq!(call(&t, Method::Post, "/v1/sync/push", item(2), Some(&owner.access_token)).1["accepted"], 1);
}

#[test]
fn account_playback_is_private_expires_and_delivers_controls_once() {
    let t = setup();
    let (owner, _, _) = sign_up(&t, "playback_owner");
    let (other, _, _) = sign_up(&t, "playback_other");
    let login = start(&t, "Phone");
    assert_eq!(call(&t, Method::Post, "/v1/account/login/approve", serde_json::json!({"user_code":login.user_code}), Some(&owner.access_token)).0, 200);
    let LoginPollResponse::Done { session: phone } = poll(&t, &login) else { panic!("phone login failed") };
    let state = serde_json::json!({"track":null,"playing":false,"position_ms":0,"duration_ms":null,"volume":0.5,"available":true});
    let poll = "/v1/devices/playback/poll";
    let send = "/v1/devices/playback/command";
    assert_eq!(call(&t, Method::Post, poll, state.clone(), None).0, 401);
    let (status, own) = call(&t, Method::Post, poll, state.clone(), Some(&owner.access_token));
    assert_eq!(status, 200, "{own}");
    assert_eq!(own["devices"].as_array().unwrap().len(), 2);
    assert!(own["devices"].as_array().unwrap().iter().any(|d| d["device"]["id"] == phone.device_id && d["online"] == false));
    let (_, outsiders) = call(&t, Method::Post, poll, state.clone(), Some(&other.access_token));
    assert!(outsiders["devices"].as_array().unwrap().iter().all(|d| d["device"]["id"] != owner.device_id));
    assert_eq!(call(&t, Method::Post, poll, state.clone(), Some(&phone.access_token)).0, 200);
    let command = serde_json::json!({"target":phone.device_id,"command":{"action":"pause"}});
    assert_eq!(call(&t, Method::Post, send, command.clone(), Some(&other.access_token)).0, 404);
    assert_eq!(call(&t, Method::Post, send, command.clone(), Some(&owner.access_token)).0, 200);
    let (_, own_commands) = call(&t, Method::Post, poll, state.clone(), Some(&owner.access_token));
    assert!(own_commands["commands"].as_array().unwrap().is_empty());
    let (_, received) = call(&t, Method::Post, poll, state.clone(), Some(&phone.access_token));
    assert_eq!(received["commands"].as_array().unwrap().len(), 1);
    let (_, again) = call(&t, Method::Post, poll, state.clone(), Some(&phone.access_token));
    assert!(again["commands"].as_array().unwrap().is_empty());
    let bad = serde_json::json!({"target":phone.device_id,"command":{"action":"volume","volume":2.0}});
    assert_eq!(call(&t, Method::Post, send, bad, Some(&owner.access_token)).0, 400);
    assert_eq!(call(&t, Method::Post, send, command.clone(), Some(&owner.access_token)).0, 200);
    t.h.rt.advance(31_000);
    let (_, expired) = call(&t, Method::Post, poll, state, Some(&phone.access_token));
    assert!(expired["commands"].as_array().unwrap().is_empty());
    t.h.rt.advance(46_000);
    assert_eq!(call(&t, Method::Post, send, command, Some(&owner.access_token)).0, 409);
}

#[test]
fn optional_account_gate_covers_api_and_media_and_tracks_session_lifecycle() {
    let t = setup();
    t.s.update_config(|c| { c.require_account = true; c.rate_limit_per_min = 1000; });
    let (status, health) = call(&t,Method::Get,"/v1/health",serde_json::Value::Null,None);
    assert_eq!(status,200);
    assert_eq!(health["account_required"],true);
    // Sign-up and login must work even when guests cannot call the API.
    let (session,_,_) = sign_up(&t,"members_only");
    let req = |path: &str, token: Option<&str>| Request::new(Method::Get,path,
        token.map(|v| vec![("authorization".into(),format!("Bearer {v}"))]).unwrap_or_default(),vec![],Some("gate-test".into()));
    block_on(async {
        for path in ["/v1/search?q=test","/v1/resolve","/v1/lyrics","/v1/audio/youtube/abcdefghijk",
            "/v1/download/youtube/abcdefghijk","/v1/upstream?url=https://example.com","/v1/access","/v1/profiles/someone"] {
            for token in [None,Some("forged"),Some(session.refresh_token.as_str())] {
                let error = t.s.admit(&req(path,token),path.contains("audio")).await.unwrap_err();
                assert_eq!(error.status,401,"{path}");
                assert_eq!(error.body.code,"account_required");
            }
            assert!(t.s.admit(&req(path,Some(&session.access_token)),false).await.unwrap());
        }
        let mut duplicate = req("/v1/access",Some(&session.access_token));
        duplicate.headers.push(("authorization".into(),"Bearer forged".into()));
        assert_eq!(t.s.admit(&duplicate,false).await.unwrap_err().status,401);
        assert_eq!(t.s.handle(req("/v1/access",None)).await.status,401);
        assert_eq!(t.s.handle(req("/v1/access",Some(&session.access_token))).await.status,200);
    });
    t.h.rt.advance(ACCESS_TTL);
    assert_eq!(block_on(t.s.admit(&req("/v1/access",Some(&session.access_token)),false)).unwrap_err().status,401);
    let (status,value) = call(&t,Method::Post,"/v1/account/token/refresh",serde_json::json!({"refresh_token":session.refresh_token}),None);
    assert_eq!(status,200,"{value}");
    let fresh: Session = serde_json::from_value(value).unwrap();
    block_on(async {
        let request = req("/v1/access",Some(&fresh.access_token));
        assert!(t.s.admit(&request,false).await.unwrap());
        let accounts = t.s.accounts.as_ref().unwrap();
        let (user,device) = accounts.abuse_identity(&t.s.services(),&request).await.unwrap();
        accounts.store.delete_device(&user,&device.id).await.unwrap();
        assert_eq!(t.s.admit(&request,false).await.unwrap_err().status,401);
        t.s.update_config(|c| c.require_account = false);
        assert_eq!(t.s.handle(req("/v1/access",None)).await.status,200);
    });

    // Without an account backend, gated endpoints fail closed while /v1/health stays open.
    let h = harness(Default::default());
    let plain = Server::from_arc(h.svc.clone());
    let r = block_on(plain.handle(Request::new(Method::Post, "/v1/account/login/start", vec![], b"{}".to_vec(), None)));
    assert_eq!(r.status, 404);
    let hr: HealthResponse = serde_json::from_slice(block_on(plain.handle(Request::new(Method::Get, "/v1/health", vec![], vec![], None))).bytes().unwrap()).unwrap();
    assert!(!hr.accounts);
    plain.update_config(|c| c.require_account = true);
    for path in ["/v1/access", "/v1/audio/youtube/abcdefghijk"] {
        let request = Request::new(Method::Get, path, vec![], vec![], None);
        assert_eq!(block_on(plain.admit(&request, true)).unwrap_err().status, 503);
    }
    assert_eq!(block_on(plain.handle(Request::new(Method::Get, "/v1/health", vec![], vec![], None))).status, 200);
}

#[test]
fn youtube_account_gate_and_shared_links() {
    use glyph_protocol::ProviderId;
    let t = setup_services(None, crate::testutil::harness_with_ytdlp(Default::default()));
    t.s.update_config(|c| { c.rate_limit_per_min = 1000; c.proxy_audio = true; });
    let (_, health) = call(&t,Method::Get,"/v1/health",serde_json::Value::Null,None);
    let caps: Vec<&str> = health["capabilities"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
    assert!(caps.contains(&"accounts") && caps.contains(&"jam") && caps.contains(&"youtube_hints"), "{caps:?}");
    let (session,_,_) = sign_up(&t,"yt_member");
    let req = |path: &str, token: Option<&str>| Request::new(Method::Get,path,
        token.map(|v| vec![("authorization".into(),format!("Bearer {v}"))]).unwrap_or_default(),vec![],Some("yt-gate".into()));
    block_on(async {
        for path in [
            "/v1/audio/youtube/abcdefghijk", "/v1/download/youtube/abcdefghijk",
            "/v1/download", "/v1/download/", "/v1/download/jamendo/42",
            "/v1/video/resolve?id=abcdefghijk", "/v1/video/youtube/abcdefghijk?hd=1",
        ] {
            for token in [None,Some("forged")] {
                let error = t.s.admit(&req(path,token),true).await.unwrap_err();
                assert_eq!((error.status,error.body.code.as_str()),(401,"account_required"),"{path}");
            }
            assert!(t.s.admit(&req(path,Some(&session.access_token)),true).await.unwrap());
        }
        // Other sources and the metadata API stay open to guests.
        for path in ["/v1/audio/audius/abc123","/v1/search?q=x","/v1/resolve"] {
            assert!(!t.s.admit(&req(path,None),path.contains("audio")).await.unwrap(),"{path}");
        }
        // A public link does not confer the owner's media permissions.
        let mut guest = Request::new(Method::Get,"/v1/audio/youtube/abcdefghijk",vec![],vec![],Some("link-listener".into()));
        assert_eq!(t.s.admit(&guest,true).await.unwrap_err().status,401);
        guest.share_owner = Some("u_sharer".into());
        assert_eq!(t.s.admit(&guest,true).await.unwrap_err().status,401);
    });
    let (status, video) = call(&t,Method::Get,"/v1/video/resolve?id=abcdefghijk&player=1",serde_json::Value::Null,Some(&session.access_token));
    assert_eq!(status, 200);
    let url = video["url"].as_str().unwrap();
    let audio = video["audio_url"].as_str().unwrap();
    assert!(!url.contains(&session.access_token));
    for path in [url, audio] {
        assert!(block_on(t.s.admit(&req(path,None),true)).unwrap());
    }
    for path in [audio.replace("abcdefghijk","12345678901"), audio.replace("/audio/","/download/")] {
        assert_eq!(block_on(t.s.admit(&req(&path,None),true)).unwrap_err().status,401);
    }
    t.h.rt.advance(601_000);
    assert_eq!(block_on(t.s.admit(&req(url,None),true)).unwrap_err().status,401);
    let probe = Request::new(Method::Get,"/p/AbCd1234/audio/0.m4a",vec![],vec![],Some("link-listener".into()));
    assert_eq!(block_on(t.s.share_audio(&probe)).unwrap_err().status, 404);
    let mut track = crate::testutil::track("abcdefghijk", ProviderId::YouTube, "Get Lucky", "Daft Punk", 369);
    track.external_ids.insert(ProviderId::YouTube, track.id.clone());
    let body = serde_json::json!({"track": track, "priority": ["youtube"], "youtube_only": true});
    track.external_ids.insert(ProviderId::Audius, "track123".into());
    let both = serde_json::json!({"track": track, "priority": ["youtube", "audius"]});
    let (_, preferred) = call(&t,Method::Post,"/v1/resolve",both,None);
    assert_eq!(preferred["source"]["url"], "/v1/audio/audius/track123", "{preferred}");
    let (status, response) = call(&t,Method::Post,"/v1/resolve",body.clone(),None);
    assert_eq!(status, 200);
    assert_eq!(response["source"]["embed_id"], "abcdefghijk", "{response}");
    for (path, field) in [("/v1/resolve", "source"), ("/v1/download", "")] {
        let (status, response) = call(&t,Method::Post,path,body.clone(),Some(&session.access_token));
        assert_eq!(status, 200);
        let source = if field.is_empty() { &response } else { &response[field] };
        assert!(source["url"].as_str().unwrap().ends_with("/youtube/abcdefghijk"), "{response}");
    }
}

#[test]
fn companion_block_stops_youtube_streams_of_one_account() {
    let t = setup();
    t.s.update_config(|c| { c.rate_limit_per_min = 1000; c.proxy_audio = true; });
    let (session, _, _) = sign_up(&t, "yt_blocked");
    let accounts = t.s.accounts.as_ref().unwrap();
    let set = |blocked| block_on(accounts.admin_set_companion("yt_blocked", blocked, &Default::default(), t.h.rt.now_ms())).unwrap();
    let admit = |path: &str| block_on(t.s.admit(&Request::new(Method::Get, path,
        vec![("authorization".into(), format!("Bearer {}", session.access_token))], vec![], Some("yt-block".into())), true));
    assert!(set(true).companion_blocked);
    for path in ["/v1/audio/youtube/abcdefghijk", "/v1/download/youtube/abcdefghijk", "/v1/video/youtube/abcdefghijk"] {
        assert_eq!(admit(path).unwrap_err().body.code, "companion_blocked", "{path}");
    }
    assert!(admit("/v1/audio/audius/abc123").is_ok());
    assert!(!set(false).companion_blocked);
    assert!(admit("/v1/audio/youtube/abcdefghijk").is_ok());
}

#[test]
fn abuse_privileges_require_live_sessions_and_revoke_immediately() {
    let t = setup();
    let (session, _, _) = sign_up(&t, "abuse_test");
    let (s2, _, _) = sign_up(&t, "abuse_exp");
    t.s.update_config(|c| c.rate_limit_per_min = 2);
    t.h.rt.advance(61_000);
    let req = |token: &str, ip: &str| Request::new(Method::Get, "/v1/lyrics",
        vec![("authorization".into(), format!("Bearer {token}")), (glyph_protocol::INSTALL_ID_HEADER.into(), "fake-device".into())],
        vec![], Some(ip.into()));
    block_on(async {
        // Unverified bearer and device headers grant no privileges.
        assert!(!t.s.admit(&req("forged", "guest"), false).await.unwrap());
        assert!(!t.s.admit(&req("forged", "guest"), false).await.unwrap());
        assert_eq!(t.s.admit(&req("forged", "guest"), false).await.unwrap_err().status, 429);
        for i in 0..8 {
            assert!(t.s.admit(&req(&session.access_token, &format!("member-{i}")), false).await.unwrap());
        }
        assert_eq!(t.s.admit(&req(&session.access_token, "another-ip"), false).await.unwrap_err().status, 429);
        let accounts = t.s.accounts.as_ref().unwrap();
        let (user, device) = accounts.abuse_identity(&t.s.services(), &req(&session.access_token, "ip")).await.unwrap();
        // A grace follows the account to any address, past the address limit too,
        // and helps nobody who only claims to be it.
        let now = t.h.rt.now_ms();
        let grace = crate::bans::Grace { id: "g".into(), kind: crate::bans::GraceKind::Account, value: user.clone(), label: None, note: None, created_at: now, expires_at: now + 60_000 };
        t.s.update_config(|c| c.bans = Arc::new(crate::bans::BanList { salt: "s".into(), graces: vec![grace], ..Default::default() }));
        for _ in 0..40 { assert!(t.s.admit(&req(&session.access_token, "graced"), false).await.unwrap()); }
        assert_eq!(t.s.admit(&req("forged", "guest"), false).await.unwrap_err().status, 429);
        t.s.update_config(|c| c.bans = Arc::default());
        accounts.store.delete_device(&user, &device.id).await.unwrap();
        assert!(accounts.abuse_identity(&t.s.services(), &req(&session.access_token, "ip")).await.is_none());

        assert!(accounts.abuse_identity(&t.s.services(), &req(&s2.access_token, "ip")).await.is_some());
        t.h.rt.advance(ACCESS_TTL);
        assert!(accounts.abuse_identity(&t.s.services(), &req(&s2.access_token, "ip")).await.is_none());
    });
}

#[test]
fn bans_block_accounts_their_addresses_and_hardware() {
    use crate::bans::{hardware_hash, ip_hash, Ban, BanKind, BanList};
    let t = setup();
    let (session, _, _) = sign_up(&t, "ban_test");
    let req = |ip: &str, hw: Option<&str>, ua: Option<&str>, web_ver: Option<&str>| {
        let mut h = vec![("authorization".to_string(), format!("Bearer {}", session.access_token))];
        if let Some(hw) = hw {
            h.push((glyph_protocol::HARDWARE_ID_HEADER.to_string(), hw.to_string()));
        }
        if let Some(ua) = ua {
            h.push(("user-agent".to_string(), ua.to_string()));
        }
        if let Some(v) = web_ver {
            h.push(("x-glyph-app-version".to_string(), v.to_string()));
        }
        Request::new(Method::Get, "/v1/lyrics", h, vec![], Some(ip.into()))
    };
    let guest = |ip: &str| Request::new(Method::Get, "/v1/lyrics", vec![], vec![], Some(ip.into()));
    let ban = |kind, value: String| Ban { id: "b".into(), kind, value, label: None, reason: None, created_at: 0, expires_at: None, origin: None };
    let set = |bans: Vec<Ban>| t.s.update_config(|c| c.bans = Arc::new(BanList { salt: "s".into(), bans, ..Default::default() }));
    block_on(async {
        set(vec![]);
        // The device remembers hashes of what it used (never the address) and its app version.
        assert!(t.s.admit(&req("198.51.100.1", Some("hw-0123456789"), Some("Glyph/0.12.13"), None), false).await.is_ok());
        let accounts = t.s.accounts.as_ref().unwrap();
        let (user, device) = accounts.abuse_identity(&t.s.services(), &req("198.51.100.1", None, None, None)).await.unwrap();
        assert_eq!(device.ip_hash, ip_hash("s", "198.51.100.1"));
        assert_eq!(device.hw_hash, hardware_hash("hw-0123456789"));
        assert_eq!(device.app_version.as_deref(), Some("0.12.13"));

        // Web player reports its version via X-Glyph-App-Version.
        assert!(t.s.admit(&req("198.51.100.1", None, Some("Mozilla/5.0"), Some("0.12.14")), false).await.is_ok());
        let (_, device) = accounts.abuse_identity(&t.s.services(), &req("198.51.100.1", None, None, None)).await.unwrap();
        assert_eq!(device.app_version.as_deref(), Some("0.12.14"));

        set(vec![ban(BanKind::Account, user.clone())]);
        let e = t.s.admit(&req("203.0.113.9", None, None, None), false).await.unwrap_err();
        assert_eq!((e.status, e.body.code.as_str()), (403, "banned"));
        assert!(t.s.admit(&guest("203.0.113.9"), false).await.is_ok(), "only the account is banned");

        // Its address and hardware, without the account.
        set(vec![ban(BanKind::IpHash, device.ip_hash.clone().unwrap()), ban(BanKind::Hardware, device.hw_hash.clone().unwrap())]);
        assert_eq!(t.s.admit(&guest("198.51.100.1"), false).await.unwrap_err().status, 403);
        assert!(t.s.admit(&guest("198.51.100.2"), false).await.is_ok());
        let reinstalled = Request::new(Method::Get, "/v1/lyrics", vec![(glyph_protocol::HARDWARE_ID_HEADER.into(), "hw-0123456789".into())], vec![], Some("192.0.2.5".into()));
        assert_eq!(t.s.admit(&reinstalled, false).await.unwrap_err().status, 403);

        set(vec![ban(BanKind::Ip, "192.0.2.0/24".into())]);
        assert_eq!(t.s.admit(&guest("192.0.2.77"), false).await.unwrap_err().status, 403);
        assert!(t.s.handle(guest("192.0.2.77")).await.status == 403, "site pages too");
    });
}

/// Deterministic "randomness" for tests.
#[derive(Default)]
struct Counter(AtomicU64);

impl Entropy for Counter {
    fn fill(&self, buf: &mut [u8]) {
        for b in buf.iter_mut() {
            let n = self.0.fetch_add(1, Ordering::SeqCst);
            *b = (n.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as u8;
        }
    }
}

struct T {
    h: Harness,
    s: Server,
    blobs: Arc<MemBlobs>,
}

fn setup() -> T {
    setup_with(None)
}

fn setup_with(push: Option<Arc<dyn jam::JamPush>>) -> T {
    setup_services(push, harness(Default::default()))
}

fn setup_services(push: Option<Arc<dyn jam::JamPush>>, h: Harness) -> T {
    h.rt.advance(1_760_000_000_000);
    let blobs = Arc::new(MemBlobs::default());
    let s = Server::from_arc(h.svc.clone()).with_accounts(Accounts {
        store: Arc::new(MemStore::default()),
        blobs: Some(blobs.clone()),
        cache_blobs: None,
        entropy: Arc::new(Counter::default()),
        origin: ORIGIN.into(),
        extra_origins: vec![],
        rp_id: None,
        push,
    });
    T { h, s, blobs }
}

fn call(t: &T, m: Method, path: &str, body: serde_json::Value, token: Option<&str>) -> (u16, serde_json::Value) {
    let mut headers = vec![];
    if let Some(tok) = token {
        headers.push(("authorization".to_string(), format!("Bearer {tok}")));
    }
    let body = if body.is_null() { vec![] } else { body.to_string().into_bytes() };
    let r = block_on(t.s.handle(Request::new(m, path, headers, body, Some("1.2.3.4".into()))));
    let v = serde_json::from_slice(r.bytes().unwrap_or_default()).unwrap_or(serde_json::Value::Null);
    (r.status, v)
}

fn start(t: &T, name: &str) -> LoginStartResponse {
    let (s, v) = call(t, Method::Post, "/v1/account/login/start", serde_json::json!({"device_name": name, "platform": "windows"}), None);
    assert_eq!(s, 200, "{v}");
    serde_json::from_value(v).unwrap()
}

fn poll(t: &T, l: &LoginStartResponse) -> LoginPollResponse {
    let (s, v) = call(t, Method::Post, "/v1/account/login/poll", serde_json::json!({"login_id": l.login_id, "poll_secret": l.poll_secret}), None);
    assert_eq!(s, 200, "{v}");
    serde_json::from_value(v).unwrap()
}

/// Full sign-up through the passkey page; returns the session and the authenticator.
fn sign_up(t: &T, handle: &str) -> (Session, Authenticator, String) {
    let l = start(t, "Desk");
    let (s, opts) = call(t, Method::Post, "/v1/account/passkey/register/options", serde_json::json!({"login_id": l.login_id, "handle": handle}), None);
    assert_eq!(s, 200, "{opts}");
    assert_eq!(opts["publicKey"]["rp"]["id"], RP);
    let ch = opts["publicKey"]["challenge"].as_str().unwrap().to_string();
    let a = Authenticator::new(handle.bytes().fold(7u8, |x, y| x.wrapping_mul(31).wrapping_add(y)), RP, ORIGIN);
    let (cd, att) = a.create(&ch);
    let (s, v) = call(t, Method::Post, "/v1/account/passkey/register/verify", serde_json::json!({"login_id": l.login_id, "client_data_json": b64(&cd), "attestation_object": b64(&att)}), None);
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["user_code"], l.user_code);
    let rc = v["recovery_code"].as_str().unwrap().to_string();
    assert!(rc.starts_with("glyph-rc-"));
    let LoginPollResponse::Done { session } = poll(t, &l) else { panic!("not done") };
    assert_eq!(session.account.handle, handle.trim_start_matches('@').to_lowercase());
    (session, a, rc)
}

#[test]
fn signup_signin_handles_and_login_expiry() {
    let t = setup();
    let (s1, mut a, _) = sign_up(&t, "@Kasto");
    assert_eq!(s1.account.device_limit, 5);

    // Taken, reserved and invalid handles.
    let (_, v) = call(&t, Method::Get, "/v1/account/handle/kasto", serde_json::Value::Null, None);
    assert_eq!(v["available"], false);
    assert_eq!(v["reason"], "taken");
    let (_, v) = call(&t, Method::Get, "/v1/account/handle/admin", serde_json::Value::Null, None);
    assert_eq!(v["reason"], "reserved");
    let (_, v) = call(&t, Method::Get, "/v1/account/handle/a-b", serde_json::Value::Null, None);
    assert_eq!(v["reason"], "invalid");
    let l = start(&t, "x");
    let (s, v) = call(&t, Method::Post, "/v1/account/passkey/register/options", serde_json::json!({"login_id": l.login_id, "handle": "kasto"}), None);
    assert_eq!((s, v["code"].as_str()), (409, Some("handle_taken")));

    // Sign in on a second device with the same passkey.
    let l = start(&t, "Laptop");
    assert_eq!(poll(&t, &l), LoginPollResponse::Pending);
    let (_, opts) = call(&t, Method::Post, "/v1/account/passkey/login/options", serde_json::json!({"login_id": l.login_id}), None);
    let ch = opts["publicKey"]["challenge"].as_str().unwrap().to_string();
    let (cd, ad, sig) = a.get(&ch);
    let body = serde_json::json!({"login_id": l.login_id, "id": b64(&a.cred_id), "client_data_json": b64(&cd), "authenticator_data": b64(&ad), "signature": b64(&sig), "user_handle": b64(s1.account.id.as_bytes())});
    let (s, v) = call(&t, Method::Post, "/v1/account/passkey/login/verify", body.clone(), None);
    assert_eq!(s, 200, "{v}");
    assert!(v.get("recovery_code").is_none());
    // The challenge is single use.
    let (s, _) = call(&t, Method::Post, "/v1/account/passkey/login/verify", body, None);
    assert_eq!(s, 400);
    let LoginPollResponse::Done { session: s2 } = poll(&t, &l) else { panic!() };
    assert_eq!(s2.account.id, s1.account.id);
    // The answer got lost: asking again gives the same session, not a second device.
    let LoginPollResponse::Done { session: again } = poll(&t, &l) else { panic!() };
    assert_eq!((&again.device_id, &again.access_token, &again.refresh_token), (&s2.device_id, &s2.access_token, &s2.refresh_token));
    // Only for the device that knows the secret, and the page is finished.
    let (s, _) = call(&t, Method::Post, "/v1/account/login/poll", serde_json::json!({"login_id": l.login_id, "poll_secret": "nope"}), None);
    assert_eq!(s, 401);
    let (s, _) = call(&t, Method::Post, "/v1/account/passkey/login/options", serde_json::json!({"login_id": l.login_id}), None);
    assert_eq!(s, 404);

    let (_, v) = call(&t, Method::Get, "/v1/devices", serde_json::Value::Null, Some(&s2.access_token));
    let d: DevicesResponse = serde_json::from_value(v).unwrap();
    assert_eq!(d.devices.len(), 2);
    assert!(d.devices.iter().any(|d| d.current && d.name == "Laptop"));

    // Poll needs secret and logins expire.
    let exp = start(&t, "x");
    let (s, _) = call(&t, Method::Post, "/v1/account/login/poll", serde_json::json!({"login_id": exp.login_id, "poll_secret": "nope"}), None);
    assert_eq!(s, 401);
    t.h.rt.advance(LOGIN_TTL + 1);
    assert_eq!(poll(&t, &exp), LoginPollResponse::Expired);
    let (s, v) = call(&t, Method::Post, "/v1/account/passkey/login/options", serde_json::json!({"login_id": exp.login_id}), None);
    assert_eq!((s, v["code"].as_str()), (404, Some("login_expired")));

    // Passkey domain must contain the origin.
    let make = |origin: &str, rp: Option<&str>| Accounts {
        store: Arc::new(MemStore::default()),
        blobs: None,
        cache_blobs: None,
        entropy: Arc::new(Counter::default()),
        origin: origin.into(),
        extra_origins: vec![],
        rp_id: rp.map(Into::into),
        push: None,
    };
    assert_eq!(make("https://api.glyph.my", Some("glyph.my")).rp_id(), "glyph.my");
    assert_eq!(make("https://api.glyph.my", None).rp_id(), "api.glyph.my");
    assert_eq!(make("https://api.glyph.my", Some("evil.com")).rp_id(), "api.glyph.my");
    assert_eq!(make("https://api.glyph.my", Some("ph.my")).rp_id(), "api.glyph.my");
}

#[test]
fn pairing_code_pake_and_device_limit() {
    {
        let t = setup();
        let (owner, _, _) = sign_up(&t, "pair_keys");
        let msg = "U".repeat(44);
        let (s, v) = call(&t, Method::Post, "/v1/account/login/start", serde_json::json!({"device_name": "Phone", "platform": "android", "pake": msg}), None);
        assert_eq!(s, 200, "{v}");
        let l: LoginStartResponse = serde_json::from_value(v).unwrap();
        let shown = format!("{}-H4XA", l.user_code);
        let (s, v) = call(&t, Method::Post, "/v1/account/login/approve", serde_json::json!({"user_code": shown}), Some(&owner.access_token));
        assert_eq!((s, v["pake"].as_str()), (200, Some(msg.as_str())));
        assert!(matches!(poll(&t, &l), LoginPollResponse::Done { .. }));
        let l = start(&t, "Old");
        assert!(call(&t, Method::Post, "/v1/account/login/approve", serde_json::json!({"user_code": l.user_code}), Some(&owner.access_token)).1.get("pake").is_none());
        let (_, v) = call(&t, Method::Post, "/v1/account/login/start", serde_json::json!({"device_name": "X", "platform": "linux", "pake": "<script>"}), None);
        let l: LoginStartResponse = serde_json::from_value(v).unwrap();
        assert!(call(&t, Method::Post, "/v1/account/login/approve", serde_json::json!({"user_code": l.user_code}), Some(&owner.access_token)).1.get("pake").is_none());
        let (_, h) = call(&t, Method::Get, "/v1/health", serde_json::Value::Null, None);
        let h: HealthResponse = serde_json::from_value(h).unwrap();
        assert!(h.supports(glyph_protocol::capability::PAIR_KEYS) && h.supports(glyph_protocol::capability::E2E_SYNC));
    }
    {
        let t = setup();
        let (s1, _, _) = sign_up(&t, "pair");
        for i in 0..4 {
            let l = start(&t, &format!("Dev {i}"));
            let (s, v) = call(&t, Method::Post, "/v1/account/login/approve", serde_json::json!({"user_code": l.user_code.to_lowercase().replace('-', " ")}), Some(&s1.access_token));
            assert_eq!(s, 200, "{v}");
            assert_eq!(v["device_limit_reached"], false);
            assert!(matches!(poll(&t, &l), LoginPollResponse::Done { .. }));
        }
        let l = start(&t, "Sixth");
        let (_, v) = call(&t, Method::Post, "/v1/account/login/approve", serde_json::json!({"user_code": l.user_code}), Some(&s1.access_token));
        assert_eq!(v["device_limit_reached"], true);
        assert_eq!(poll(&t, &l), LoginPollResponse::DeviceLimit);
        // Display names cannot grant additional capacity.
        for name in ["Glyph Browser (Windows)", "Glyph ID (Firefox)"] {
            let b = start(&t, name);
            let (_, v) = call(&t, Method::Post, "/v1/account/login/approve", serde_json::json!({"user_code": b.user_code}), Some(&s1.access_token));
            assert_eq!(v["device_limit_reached"], true, "{name}");
            assert_eq!(poll(&t, &b), LoginPollResponse::DeviceLimit, "{name}");
        }
        // The client cannot raise its own limit.
        let (s, v) = call(&t, Method::Patch, "/v1/account", serde_json::json!({"device_limit": 10}), Some(&s1.access_token));
        assert_eq!((s, v["code"].as_str()), (403, Some("server_setting")));
        // Remove one device, then the waiting login completes.
        let (_, v) = call(&t, Method::Get, "/v1/devices", serde_json::Value::Null, Some(&s1.access_token));
        let d: DevicesResponse = serde_json::from_value(v).unwrap();
        let victim = d.devices.iter().find(|d| !d.current && d.name.starts_with("Dev")).unwrap().id.clone();
        let (s, _) = call(&t, Method::Delete, &format!("/v1/devices/{victim}"), serde_json::Value::Null, Some(&s1.access_token));
        assert_eq!(s, 200);
        let LoginPollResponse::Done { session: s6 } = poll(&t, &l) else { panic!() };
        // A removed device's token stops working at once.
        let (s, _) = call(&t, Method::Delete, &format!("/v1/devices/{}", s6.device_id), serde_json::Value::Null, Some(&s1.access_token));
        assert_eq!(s, 200);
        let (s, _) = call(&t, Method::Get, "/v1/account", serde_json::Value::Null, Some(&s6.access_token));
        assert_eq!(s, 401);
        let (s, _) = call(&t, Method::Post, "/v1/account/login/approve", serde_json::json!({"user_code": l.user_code}), Some(&s1.access_token));
        assert_eq!(s, 404);
    }
    {
        let t = setup();
        let (s1, mut a, _) = sign_up(&t, "fullpage");
        for i in 0..4 {
            let l = start(&t, &format!("D{i}"));
            call(&t, Method::Post, "/v1/account/login/approve", serde_json::json!({"user_code": l.user_code}), Some(&s1.access_token));
            poll(&t, &l);
        }
        let l = start(&t, "New");
        let (_, opts) = call(&t, Method::Post, "/v1/account/passkey/login/options", serde_json::json!({"login_id": l.login_id}), None);
        let (cd, ad, sig) = a.get(opts["publicKey"]["challenge"].as_str().unwrap());
        let (_, v) = call(&t, Method::Post, "/v1/account/passkey/login/verify", serde_json::json!({"login_id": l.login_id, "id": b64(&a.cred_id), "client_data_json": b64(&cd), "authenticator_data": b64(&ad), "signature": b64(&sig)}), None);
        assert_eq!(v["devices"].as_array().unwrap().len(), 5);
        let secret = v["page_secret"].as_str().unwrap().to_string();
        let victim = v["devices"][1]["id"].as_str().unwrap().to_string();
        let (s, _) = call(&t, Method::Post, "/v1/account/login/remove_device", serde_json::json!({"login_id": l.login_id, "page_secret": "wrong", "device_id": victim}), None);
        assert_eq!(s, 401);
        let (s, v) = call(&t, Method::Post, "/v1/account/login/remove_device", serde_json::json!({"login_id": l.login_id, "page_secret": secret, "device_id": victim}), None);
        assert_eq!(s, 200);
        assert_eq!(v["devices"].as_array().unwrap().len(), 4);
        assert!(matches!(poll(&t, &l), LoginPollResponse::Done { .. }));
    }
    {
        let t = setup();
        let acc = t.s.accounts.clone().unwrap();
        let (s1, _, _) = sign_up(&t, "limited");
        block_on(acc.admin_set_defaults(&crate::admin::types::AccountDefaults { device_limit: 2 })).unwrap();
        assert!(block_on(acc.admin_set_defaults(&crate::admin::types::AccountDefaults { device_limit: 0 })).is_err());
        let (_, v) = call(&t, Method::Get, "/v1/account", serde_json::Value::Null, Some(&s1.access_token));
        assert_eq!(v["device_limit"], 2);
        let pair = |name: &str| {
            let l = start(&t, name);
            call(&t, Method::Post, "/v1/account/login/approve", serde_json::json!({"user_code": l.user_code}), Some(&s1.access_token));
            poll(&t, &l)
        };
        assert!(matches!(pair("two"), LoginPollResponse::Done { .. }));
        assert_eq!(pair("three"), LoginPollResponse::DeviceLimit);
        let bans = crate::bans::BanList::default();
        let a = block_on(acc.admin_set_limit("@Limited", Some(3), &bans, 0)).unwrap();
        assert_eq!((a.device_limit, a.device_limit_set, a.devices.len()), (3, Some(3), 2));
        assert!(matches!(pair("three"), LoginPollResponse::Done { .. }));
        let a = block_on(acc.admin_set_limit("limited", None, &bans, 0)).unwrap();
        assert_eq!((a.device_limit, a.device_limit_set), (2, None));
        assert!(block_on(acc.admin_set_limit("nobody", Some(3), &bans, 0)).is_err());
    }
}

#[test]
fn repeated_poll_never_revives_a_session() {
    let t = setup();
    let (s1, _, _) = sign_up(&t, "revive");
    let pair = || {
        let l = start(&t, "Phone");
        call(&t, Method::Post, "/v1/account/login/approve", serde_json::json!({"user_code": l.user_code}), Some(&s1.access_token));
        let LoginPollResponse::Done { session } = poll(&t, &l) else { panic!("not done") };
        (l, session)
    };
    // Signed out: stays signed out.
    let (l, s) = pair();
    assert_eq!(call(&t, Method::Post, "/v1/devices/self/signout", serde_json::Value::Null, Some(&s.access_token)).0, 200);
    assert_eq!(poll(&t, &l), LoginPollResponse::Expired);
    // Refreshed: the first tokens are not handed out again.
    let (l, s) = pair();
    assert_eq!(call(&t, Method::Post, "/v1/account/token/refresh", serde_json::json!({"refresh_token": s.refresh_token}), None).0, 200);
    assert_eq!(poll(&t, &l), LoginPollResponse::Expired);
    // Only for a short time.
    let (l, _) = pair();
    t.h.rt.advance(DELIVERED_TTL + 1);
    assert_eq!(poll(&t, &l), LoginPollResponse::Expired);
}

#[test]
fn browsing_never_uses_up_or_blocks_sign_in() {
    let t = setup();
    t.s.update_config(|c| c.rate_limit_per_min = 2);
    // Enough refused requests for the automatic address block.
    let mut blocked = false;
    for _ in 0..20 {
        blocked |= call(&t, Method::Get, "/v1/lyrics", serde_json::Value::Null, None).1["code"] == "temporarily_blocked";
    }
    assert!(blocked);
    let l = start(&t, "Phone");
    assert_eq!(poll(&t, &l), LoginPollResponse::Pending);
    // Sign-in has a limit of its own, which never turns into a block.
    let body = serde_json::json!({"login_id": l.login_id, "poll_secret": l.poll_secret});
    let codes: Vec<_> = (0..30).map(|_| call(&t, Method::Post, "/v1/account/login/poll", body.clone(), None).1["code"].clone()).collect();
    assert!(codes.iter().any(|c| c == "rate_limited") && codes.iter().all(|c| c != "temporarily_blocked"));
    // An operator ban still counts.
    let ban: crate::bans::Ban = serde_json::from_value(serde_json::json!({"id": "b", "kind": "ip", "value": "1.2.3.4", "created_at": 0})).unwrap();
    t.s.update_config(|c| c.bans = Arc::new(crate::bans::BanList { salt: "s".into(), bans: vec![ban], ..Default::default() }));
    assert_eq!(call(&t, Method::Post, "/v1/account/login/start", serde_json::json!({"device_name": "x", "platform": "windows"}), None).0, 403);
}

#[test]
fn refresh_rotates_and_access_expires() {
    let t = setup();
    let (s1, _, _) = sign_up(&t, "fresh");
    t.h.rt.advance(ACCESS_TTL + 1);
    let (s, v) = call(&t, Method::Get, "/v1/account", serde_json::Value::Null, Some(&s1.access_token));
    assert_eq!((s, v["code"].as_str()), (401, Some("token_expired")));
    let (s, v) = call(&t, Method::Post, "/v1/account/token/refresh", serde_json::json!({"refresh_token": s1.refresh_token}), None);
    assert_eq!(s, 200);
    let s2: Session = serde_json::from_value(v).unwrap();
    assert_eq!(s2.device_id, s1.device_id);
    // An in-flight request still carrying the just-rotated access token succeeds
    // during the short grace overlap instead of stranding the client.
    let (s, _) = call(&t, Method::Get, "/v1/account", serde_json::Value::Null, Some(&s1.access_token));
    assert_eq!(s, 200);
    // A lost refresh response can be retried once during the short grace window.
    let (s, v) = call(&t, Method::Post, "/v1/account/token/refresh", serde_json::json!({"refresh_token": s1.refresh_token}), None);
    assert_eq!(s, 200);
    let s3: Session = serde_json::from_value(v).unwrap();
    assert_eq!(s3.device_id, s1.device_id);
    // Once consumed, the old refresh token is rejected immediately.
    let (s, _) = call(&t, Method::Post, "/v1/account/token/refresh", serde_json::json!({"refresh_token": s1.refresh_token}), None);
    assert_eq!(s, 401);
    // After the grace windows expire, rotated tokens are rejected while the current one works.
    t.h.rt.advance(PREV_ACCESS_TTL.max(PREV_REFRESH_TTL) + 1);
    let (s, _) = call(&t, Method::Get, "/v1/account", serde_json::Value::Null, Some(&s1.access_token));
    assert_eq!(s, 401);
    let (s, _) = call(&t, Method::Post, "/v1/account/token/refresh", serde_json::json!({"refresh_token": s2.refresh_token}), None);
    assert_eq!(s, 401);
    let (s, _) = call(&t, Method::Get, "/v1/account", serde_json::Value::Null, Some(&s3.access_token));
    assert_eq!(s, 200);
    // Signing out immediately revokes both the current token and any grace tokens.
    let (s, v) = call(&t, Method::Post, "/v1/account/token/refresh", serde_json::json!({"refresh_token": s3.refresh_token}), None);
    assert_eq!(s, 200);
    let s4: Session = serde_json::from_value(v).unwrap();
    let (s, _) = call(&t, Method::Post, "/v1/devices/self/signout", serde_json::Value::Null, Some(&s4.access_token));
    assert_eq!(s, 200);
    assert_eq!(call(&t, Method::Get, "/v1/account", serde_json::Value::Null, Some(&s3.access_token)).0, 401);
    assert_eq!(call(&t, Method::Get, "/v1/account", serde_json::Value::Null, Some(&s4.access_token)).0, 401);
    assert_eq!(call(&t, Method::Post, "/v1/account/token/refresh", serde_json::json!({"refresh_token": s3.refresh_token}), None).0, 401);
    assert_eq!(call(&t, Method::Post, "/v1/account/token/refresh", serde_json::json!({"refresh_token": s4.refresh_token}), None).0, 401);
}

#[test]
fn recovery_rename_app_data_and_account_delete() {
    {
        let t = setup();
        let (owner, _, _) = sign_up(&t, "data_owner");
        let items = serde_json::json!({"items":[
            {"kind":"playlist","key":"p1","value":{"name":"Mix","tracks":[]},"deleted":false,"updated_at":1,"rev":0},
            {"kind":"liked","key":"s1","value":{"title":"Song"},"deleted":false,"updated_at":1,"rev":0},
            {"kind":"browser_bookmark","key":"https://example.com","value":{"url":"https://example.com","title":"Ex"},"deleted":false,"updated_at":1,"rev":0},
            {"kind":"keyring","key":"k","value":{"x":1},"deleted":false,"updated_at":1,"rev":0}
        ]});
        assert_eq!(call(&t, Method::Post, "/v1/sync/push", items, Some(&owner.access_token)).1["accepted"], 4);
        t.blobs.objects.lock().unwrap().insert(format!("users/{}/covers/x", owner.account.id), (vec![1], "image/png".into()));
        let live = |t: &T| -> Vec<String> {
            let (_, v) = call(t, Method::Get, "/v1/sync/export", serde_json::Value::Null, Some(&owner.access_token));
            let mut k: Vec<String> = v["items"].as_array().unwrap().iter().map(|i| i["kind"].as_str().unwrap().to_string()).collect();
            k.sort();
            k
        };
        assert_eq!(call(&t, Method::Delete, "/v1/account/data", serde_json::json!({"app":"music","confirm_handle":"someone"}), Some(&owner.access_token)).0, 400);
        let (s, v) = call(&t, Method::Delete, "/v1/account/data", serde_json::json!({"app":"music","confirm_handle":"@data_owner"}), Some(&owner.access_token));
        assert_eq!((s, v["deleted"].as_u64()), (200, Some(2)));
        assert_eq!(live(&t), vec!["browser_bookmark", "keyring"]);
        assert!(!t.blobs.objects.lock().unwrap().keys().any(|k| k.starts_with(&format!("users/{}/covers/", owner.account.id))));
        assert_eq!(call(&t, Method::Delete, "/v1/account/data", serde_json::json!({"app":"browser","confirm_handle":"data_owner"}), Some(&owner.access_token)).0, 200);
        assert_eq!(live(&t), vec!["keyring"]);
        assert_eq!(call(&t, Method::Get, "/v1/account", serde_json::Value::Null, Some(&owner.access_token)).0, 200);
    }
    {
        let t = setup();
        let (_, _, rc) = sign_up(&t, "lost");
        let l = start(&t, "Phone");
        let (s, _) = call(&t, Method::Post, "/v1/account/recover", serde_json::json!({"login_id": l.login_id, "handle": "lost", "recovery_code": "glyph-rc-wrong"}), None);
        assert_eq!(s, 401);
        let (s, v) = call(&t, Method::Post, "/v1/account/recover", serde_json::json!({"login_id": l.login_id, "handle": "@LOST", "recovery_code": rc}), None);
        assert_eq!(s, 200, "{v}");
        let fresh = v["recovery_code"].as_str().unwrap();
        assert_ne!(fresh, rc);
        assert!(matches!(poll(&t, &l), LoginPollResponse::Done { .. }));
        let l = start(&t, "Again");
        let (s, _) = call(&t, Method::Post, "/v1/account/recover", serde_json::json!({"login_id": l.login_id, "handle": "lost", "recovery_code": rc}), None);
        assert_eq!(s, 401);
    }
    {
        let t = setup();
        let (s1, _, _) = sign_up(&t, "oldname");
        let (s, v) = call(&t, Method::Patch, "/v1/account", serde_json::json!({"handle": "newname"}), Some(&s1.access_token));
        assert_eq!((s, v["handle"].as_str()), (200, Some("newname")));
        let (s, v) = call(&t, Method::Patch, "/v1/account", serde_json::json!({"handle": "third"}), Some(&s1.access_token));
        assert_eq!((s, v["code"].as_str()), (409, Some("handle_cooldown")));
        // The old handle is held for 30 days.
        let (_, v) = call(&t, Method::Get, "/v1/account/handle/oldname", serde_json::Value::Null, None);
        assert_eq!(v["available"], false);

        let (s, _) = call(&t, Method::Delete, "/v1/account", serde_json::json!({"confirm_handle": "oldname"}), Some(&s1.access_token));
        assert_eq!(s, 400);
        t.blobs.objects.lock().unwrap().insert(format!("users/{}/covers/x", s1.account.id), (vec![1], "image/png".into()));
        let (s, _) = call(&t, Method::Delete, "/v1/account", serde_json::json!({"confirm_handle": "@newname"}), Some(&s1.access_token));
        assert_eq!(s, 200);
        assert!(t.blobs.objects.lock().unwrap().is_empty());
        let (s, _) = call(&t, Method::Get, "/v1/account", serde_json::Value::Null, Some(&s1.access_token));
        assert_eq!(s, 401);
        let (_, v) = call(&t, Method::Get, "/v1/account/handle/newname", serde_json::Value::Null, None);
        assert_eq!(v["available"], false);
        t.h.rt.advance(HANDLE_HOLD + 1);
        let (_, v) = call(&t, Method::Get, "/v1/account/handle/newname", serde_json::Value::Null, None);
        assert_eq!(v["available"], true);
    }
}

fn item(kind: &str, key: &str, value: Option<serde_json::Value>, at: u64) -> serde_json::Value {
    let mut v = serde_json::json!({"kind": kind, "key": key, "updated_at": at});
    match value {
        Some(x) => v["value"] = x,
        None => v["deleted"] = true.into(),
    }
    v
}

#[test]
fn sync_last_writer_wins_with_tombstones() {
    let t = setup();
    let (a, _, _) = sign_up(&t, "syncer");
    let l = start(&t, "B");
    call(&t, Method::Post, "/v1/account/login/approve", serde_json::json!({"user_code": l.user_code}), Some(&a.access_token));
    let LoginPollResponse::Done { session: b } = poll(&t, &l) else { panic!() };
    let now = t.h.rt.now_ms();

    let push = |s: &Session, items: Vec<serde_json::Value>| call(&t, Method::Post, "/v1/sync/push", serde_json::json!({"items": items}), Some(&s.access_token));
    let pull = |s: &Session, since: u64| -> SyncPullResponse {
        let (st, v) = call(&t, Method::Get, &format!("/v1/sync/pull?since={since}&limit=2"), serde_json::Value::Null, Some(&s.access_token));
        assert_eq!(st, 200, "{v}");
        serde_json::from_value(v).unwrap()
    };

    let (s, v) = push(&a, vec![
        item("liked", "audius:1", Some(serde_json::json!({"title": "One"})), now),
        item("liked", "audius:2", Some(serde_json::json!({"title": "Two"})), now),
        item("followed", "daft punk", Some(serde_json::json!({"name": "Daft Punk"})), now),
    ]);
    assert_eq!((s, v["accepted"].as_u64(), v["rev"].as_u64()), (200, Some(3), Some(3)));

    // B pulls in pages of 2.
    let p1 = pull(&b, 0);
    assert_eq!((p1.items.len(), p1.more, p1.rev), (2, true, 2));
    let p2 = pull(&b, p1.rev);
    assert_eq!((p2.items.len(), p2.more, p2.rev), (1, false, 3));

    // B unlikes song 1 later; A edits it with an older clock -> A loses.
    let (_, v) = push(&b, vec![item("liked", "audius:1", None, now + 10)]);
    assert_eq!(v["accepted"], 1);
    let (_, v) = push(&a, vec![item("liked", "audius:1", Some(serde_json::json!({"title": "One!"})), now + 5)]);
    assert_eq!(v["accepted"], 0);
    assert_eq!(v["stale"][0]["deleted"], true);
    let p = pull(&a, 3);
    assert_eq!(p.items.len(), 1);
    assert!(p.items[0].deleted && p.items[0].value.is_none());

    // Clocks far in the future are clamped, so they cannot pin an item forever.
    let (_, _) = push(&a, vec![item("liked", "audius:9", Some(serde_json::json!({})), now + 365 * DAY)]);
    // Not in the same millisecond: a tie goes to the higher device id.
    t.h.rt.advance(1);
    let (_, v) = push(&b, vec![item("liked", "audius:9", None, now + 10 * MIN)]);
    assert_eq!(v["accepted"], 1);

    let (s, _) = push(&a, vec![item("playlist", "oversized", Some(serde_json::json!({"tracks": vec![serde_json::json!({}); 5001]})), now)]);
    assert_eq!(s, 400);
    let (s, _) = push(&a, vec![item("playlist", "invalid", Some(serde_json::json!({"tracks": "untrusted"})), now)]);
    assert_eq!(s, 400);

    // Validation.
    let (s, _) = push(&a, vec![item("Bad Kind", "k", Some(serde_json::json!(1)), now)]);
    assert_eq!(s, 400);
    let (s, _) = push(&a, vec![serde_json::json!({"kind": "liked", "key": "k", "updated_at": now})]);
    assert_eq!(s, 400);

    // Old tombstones get purged; devices that slept through it must reset.
    let renew = |s: &Session| -> Session {
        let (_, v) = call(&t, Method::Post, "/v1/account/token/refresh", serde_json::json!({"refresh_token": s.refresh_token}), None);
        serde_json::from_value(v).unwrap()
    };
    let (mut a, mut b) = (a, b);
    // Devices that stay in use keep their tokens alive across the horizon.
    for _ in 0..3 {
        t.h.rt.advance(61 * DAY);
        (a, b) = (renew(&a), renew(&b));
    }
    let (_, v) = push(&a, vec![item("hidden", "x", Some(serde_json::json!({"name": "X"})), t.h.rt.now_ms())]);
    assert_eq!(v["accepted"], 1);
    let p = pull(&b, 1);
    assert!(p.reset);
    // Export has only live items.
    let (_, v) = call(&t, Method::Get, "/v1/sync/export", serde_json::Value::Null, Some(&a.access_token));
    let kinds: Vec<&str> = v["items"].as_array().unwrap().iter().map(|i| i["key"].as_str().unwrap()).collect();
    assert_eq!(kinds, vec!["audius:2", "daft punk", "x"]);

    // Auth and user isolation.
    let (c, _, _) = sign_up(&t, "isolated");
    assert_eq!(call(&t, Method::Get, "/v1/sync/pull", serde_json::Value::Null, None).0, 401);
    assert_eq!(call(&t, Method::Get, "/v1/sync/pull", serde_json::Value::Null, Some("ga_forged")).0, 401);
    let (_, v) = call(&t, Method::Get, "/v1/sync/pull", serde_json::Value::Null, Some(&c.access_token));
    assert!(v["items"].as_array().unwrap().is_empty());
    assert_eq!(call(&t, Method::Delete, &format!("/v1/devices/{}", a.device_id), serde_json::Value::Null, Some(&c.access_token)).0, 404);
}

#[test]
fn covers_cache_and_own_uploads() {
    let t = setup();
    let gif = "GIF89a-fake-image-bytes";
    t.h.http.on("i.ytimg.com", 200, gif);
    let url = "https://i.ytimg.com/vi/abc/hq.jpg";
    let name = hash(url);
    let path = format!("/v1/covers/{name}?u={}", url::form_urlencoded::byte_serialize(url.as_bytes()).collect::<String>());
    for _ in 0..2 {
        let r = block_on(t.s.handle(Request::new(Method::Get, &path, vec![], vec![], None)));
        assert_eq!(r.status, 200);
        assert_eq!(r.bytes().unwrap(), gif.as_bytes());
        assert!(r.headers.iter().any(|(k, v)| k == "content-type" && v == "image/gif"));
    }
    assert_eq!(t.h.http.call_count("i.ytimg.com"), 1);
    // Hash must match, host must be allowed, body must be an image.
    let (s, _) = call(&t, Method::Get, &format!("/v1/covers/{}?u=https://evil.example/x.jpg", hash("https://evil.example/x.jpg")), serde_json::Value::Null, None);
    assert_eq!(s, 400);
    let (s, _) = call(&t, Method::Get, &format!("/v1/covers/{name}?u=https://i.ytimg.com/other.jpg"), serde_json::Value::Null, None);
    assert_eq!(s, 400);
    t.h.http.on("archive.org", 200, "<html>not an image</html>");
    let u2 = "https://archive.org/services/img/x";
    let (s, _) = call(&t, Method::Get, &format!("/v1/covers/{}?u={u2}", hash(u2)), serde_json::Value::Null, None);
    assert_eq!(s, 502);

    let (s1, _, _) = sign_up(&t, "covers");
    let img = {
        let pic = ::image::DynamicImage::ImageRgba8(::image::RgbaImage::from_pixel(8, 8, ::image::Rgba([20, 40, 80, 255])));
        let mut out = std::io::Cursor::new(Vec::new());
        pic.write_to(&mut out, ::image::ImageFormat::Png).unwrap();
        out.into_inner()
    };
    let name = hex(&Sha256::digest(&img));
    let put = |body: Vec<u8>, n: &str| {
        let r = block_on(t.s.handle(Request::new(Method::Put, &format!("/v1/sync/covers/{n}"), vec![("authorization".into(), format!("Bearer {}", s1.access_token))], body, None)));
        r.status
    };
    assert_eq!(put(img.clone(), &hash("x")), 400);
    assert_eq!(put(b"plain text".to_vec(), &hex(&Sha256::digest(b"plain text"))), 400);
    assert_eq!(put(img.clone(), &name), 200);
    let r = block_on(t.s.handle(Request::new(Method::Get, &format!("/v1/sync/covers/{name}"), vec![("authorization".into(), format!("Bearer {}", s1.access_token))], vec![], None)));
    assert_eq!(r.status, 200);
    let stored = r.bytes().unwrap();
    assert_eq!(&stored[..4], b"RIFF");
    assert_eq!(&stored[8..12], b"WEBP");
    assert!(r.headers.iter().any(|(k, v)| k == "content-type" && v == "image/webp"));
    let r = block_on(t.s.handle(Request::new(Method::Get, &format!("/v1/sync/covers/{name}"), vec![], vec![], None)));
    assert_eq!(r.status, 401);
}

fn pw_register(t: &T, handle: &str, key: &[u8; 32]) -> (u16, serde_json::Value) {
    call(t, Method::Post, "/v1/account/password/register", serde_json::json!({"handle": handle, "salt": b64(&[9u8; 16]), "key": b64(key), "device_name": "PC", "platform": "windows"}), None)
}

fn pw_login(t: &T, handle: &str, key: &[u8; 32]) -> (u16, serde_json::Value) {
    call(t, Method::Post, "/v1/account/password/login", serde_json::json!({"handle": handle, "key": b64(key), "device_name": "Laptop", "platform": "linux"}), None)
}

#[test]
fn password_signup_signin_limits_and_web_login() {
    {
        let t = setup();
        let (s, v) = pw_register(&t, "@Pw_User", &[1; 32]);
        assert_eq!(s, 200, "{v}");
        let su: glyph_protocol::SignupResponse = serde_json::from_value(v).unwrap();
        assert_eq!(su.session.account.handle, "pw_user");
        assert!(su.session.account.has_password);
        assert!(su.recovery_code.starts_with("glyph-rc-"));
        assert_eq!(pw_register(&t, "pw_user", &[2; 32]).0, 409);
        let (s, v) = call(&t, Method::Get, "/v1/account/password/salt/PW_USER", serde_json::Value::Null, None);
        assert_eq!((s, v["salt"].as_str()), (200, Some(b64(&[9u8; 16]).as_str())));
        assert_eq!(call(&t, Method::Get, "/v1/account/password/salt/nobody_here", serde_json::Value::Null, None).0, 404);
        let (s, v) = pw_login(&t, "pw_user", &[7; 32]);
        assert_eq!((s, v["code"].as_str()), (401, Some("login_failed")));
        let (s, v) = pw_login(&t, "pw_user", &[1; 32]);
        assert_eq!(s, 200, "{v}");
        let s2: Session = serde_json::from_value(v).unwrap();
        assert_ne!(s2.device_id, su.session.device_id);
        let (s, _) = call(&t, Method::Post, "/v1/account/password/login", serde_json::json!({"handle": "pw_user", "key": "short", "device_name": "x", "platform": "x"}), None);
        assert_eq!(s, 400);
        let (s, v) = call(&t, Method::Get, "/v1/sync/export", serde_json::Value::Null, Some(&s2.access_token));
        assert_eq!(s, 200);
        assert!(!v.to_string().contains(&b64(&[1; 32])));
    }
    {
        let t = setup();
        let (_, v) = pw_register(&t, "limited", &[3; 32]);
        let su: glyph_protocol::SignupResponse = serde_json::from_value(v).unwrap();
        for _ in 0..4 {
            assert_eq!(pw_login(&t, "limited", &[3; 32]).0, 200);
        }
        let (s, v) = pw_login(&t, "limited", &[3; 32]);
        assert_eq!((s, v["code"].as_str()), (409, Some("device_limit")));
        let (s, v) = call(&t, Method::Put, "/v1/account/password", serde_json::json!({"salt": b64(&[5u8; 16]), "key": b64(&[4u8; 32])}), Some(&su.session.access_token));
        assert_eq!((s, v["has_password"].as_bool()), (200, Some(true)));
        assert_eq!(call(&t, Method::Delete, &format!("/v1/devices/{}", su.session.device_id), serde_json::Value::Null, Some(&su.session.access_token)).0, 200);
        assert_eq!(pw_login(&t, "limited", &[3; 32]).0, 401);
        assert_eq!(pw_login(&t, "limited", &[4; 32]).0, 200);
    }
    {
        let t = setup();
        let l = start(&t, "Desk");
        let (s, v) = call(&t, Method::Post, "/v1/account/login/password_register", serde_json::json!({"login_id": l.login_id, "handle": "webpw", "salt": b64(&[2u8; 16]), "key": b64(&[3u8; 32])}), None);
        assert_eq!(s, 200, "{v}");
        assert!(v["recovery_code"].as_str().unwrap().starts_with("glyph-rc-"));
        let LoginPollResponse::Done { session } = poll(&t, &l) else { panic!() };
        assert!(session.account.has_password);
        let l = start(&t, "Laptop");
        assert_eq!(call(&t, Method::Post, "/v1/account/login/password", serde_json::json!({"login_id": l.login_id, "handle": "webpw", "key": b64(&[9u8; 32])}), None).0, 401);
        let (s, v) = call(&t, Method::Post, "/v1/account/login/password", serde_json::json!({"login_id": l.login_id, "handle": "@WebPw", "key": b64(&[3u8; 32])}), None);
        assert_eq!((s, v["handle"].as_str()), (200, Some("webpw")));
        assert!(matches!(poll(&t, &l), LoginPollResponse::Done { .. }));
    }
}

#[test]
fn browser_session_only_continues_the_displayed_account_after_confirmation() {
    let t = setup();
    let (owner, _, _) = sign_up(&t, "webowner");
    let l = start(&t, "Phone");
    let post = |path, handle: &str, token| call(&t, Method::Post, path,
        serde_json::json!({"login_id": l.login_id, "handle": handle}), Some(token));
    let token = owner.access_token.as_str();
    let info = post("/v1/account/login/info", "", token).1;
    assert_eq!(info["remembered"], "webowner");
    let path = "/v1/account/login/continue";
    assert_eq!(post(path, "webowner", "invalid").0, 401);
    assert_eq!(post(path, "another", token).0, 401);
    let (status, page) = post(path, "webowner", token);
    assert_eq!(status, 200, "{page}");
    assert!(page["page_secret"].is_string());
    let LoginPollResponse::Done { session } = poll(&t, &l) else { panic!() };
    assert_eq!(session.account.id, owner.account.id);
}

#[test]
fn passkey_password_linking_and_browser_security_routes() {
    {
        let t = setup();
        let (s1, _, _) = sign_up(&t, "keyfirst");
        assert!(!s1.account.has_password);
        let (_, v) = call(&t, Method::Get, "/v1/account/password/salt/keyfirst", serde_json::Value::Null, None);
        assert_eq!(v["code"], "no_password");
        call(&t, Method::Put, "/v1/account/password", serde_json::json!({"salt": b64(&[1u8; 16]), "key": b64(&[8u8; 32])}), Some(&s1.access_token));
        assert_eq!(pw_login(&t, "keyfirst", &[8; 32]).0, 200);

        let (_, v) = pw_register(&t, "pwfirst", &[6; 32]);
        let su: glyph_protocol::SignupResponse = serde_json::from_value(v).unwrap();
        let (s, v) = call(&t, Method::Post, "/v1/account/passkey/link", serde_json::Value::Null, Some(&su.session.access_token));
        assert_eq!(s, 200, "{v}");
        let login_id = v["url"].as_str().unwrap().rsplit('/').next().unwrap().to_string();
        let (_, info) = call(&t, Method::Post, "/v1/account/login/info", serde_json::json!({"login_id": login_id}), None);
        assert_eq!((info["link"].as_bool(), info["handle"].as_str()), (Some(true), Some("pwfirst")));
        let (_, opts) = call(&t, Method::Post, "/v1/account/passkey/register/options", serde_json::json!({"login_id": login_id}), None);
        assert_eq!(opts["publicKey"]["user"]["id"], b64(su.session.account.id.as_bytes()));
        let mut a = Authenticator::new(201, RP, ORIGIN);
        let (cd, att) = a.create(opts["publicKey"]["challenge"].as_str().unwrap());
        let (s, v) = call(&t, Method::Post, "/v1/account/passkey/register/verify", serde_json::json!({"login_id": login_id, "client_data_json": b64(&cd), "attestation_object": b64(&att)}), None);
        assert_eq!((s, v["linked"].as_bool()), (200, Some(true)), "{v}");
        let (_, d) = call(&t, Method::Get, "/v1/devices", serde_json::Value::Null, Some(&su.session.access_token));
        assert_eq!(d["devices"].as_array().unwrap().len(), 1);
        let l = start(&t, "Phone");
        let (_, opts) = call(&t, Method::Post, "/v1/account/passkey/login/options", serde_json::json!({"login_id": l.login_id}), None);
        let (cd, ad, sig) = a.get(opts["publicKey"]["challenge"].as_str().unwrap());
        let (s, v) = call(&t, Method::Post, "/v1/account/passkey/login/verify", serde_json::json!({"login_id": l.login_id, "id": b64(&a.cred_id), "client_data_json": b64(&cd), "authenticator_data": b64(&ad), "signature": b64(&sig)}), None);
        assert_eq!((s, v["handle"].as_str()), (200, Some("pwfirst")));
        let LoginPollResponse::Done { session } = poll(&t, &l) else { panic!() };
        assert_eq!(session.account.id, su.session.account.id);
    }
    {
        let t = setup();
        let (s, _, old_rc) = sign_up(&t, "secweb");
        let (st, v) = call(&t, Method::Post, "/v1/account/passkey/link", serde_json::Value::Null, Some(&s.access_token));
        assert_eq!(st, 200, "{v}");
        let link_id = v["url"].as_str().unwrap().rsplit('/').next().unwrap().to_string();
        let (_, info) = call(&t, Method::Post, "/v1/account/login/info", serde_json::json!({"login_id": link_id}), None);
        assert_eq!((info["link"].as_bool(), info["has_password"].as_bool()), (Some(true), Some(false)));
        let (st, v) = call(&t, Method::Post, "/v1/account/link/password", serde_json::json!({"login_id": link_id, "salt": b64(&[7u8; 16]), "key": b64(&[3u8; 32])}), None);
        assert_eq!((st, v["password_saved"].as_bool()), (200, Some(true)));
        assert_eq!(pw_login(&t, "secweb", &[3; 32]).0, 200);
        assert_ne!(call(&t, Method::Post, "/v1/account/link/recovery_code", serde_json::json!({"login_id": link_id}), None).0, 200);

        let (_, v) = call(&t, Method::Post, "/v1/account/passkey/link", serde_json::Value::Null, Some(&s.access_token));
        let link_id = v["url"].as_str().unwrap().rsplit('/').next().unwrap().to_string();
        let (_, info) = call(&t, Method::Post, "/v1/account/login/info", serde_json::json!({"login_id": link_id}), None);
        assert_eq!(info["has_password"].as_bool(), Some(true));
        let (st, v) = call(&t, Method::Post, "/v1/account/link/recovery_code", serde_json::json!({"login_id": link_id}), None);
        let new_rc = v["recovery_code"].as_str().unwrap().to_string();
        assert_eq!(st, 200);
        assert!(new_rc.starts_with("glyph-rc-") && new_rc != old_rc);

        let (_, v) = call(&t, Method::Post, "/v1/account/passkey/link", serde_json::Value::Null, Some(&s.access_token));
        let link_id = v["url"].as_str().unwrap().rsplit('/').next().unwrap().to_string();
        assert_eq!(call(&t, Method::Post, "/v1/account/link/delete", serde_json::json!({"login_id": link_id, "confirm_handle": "wrong"}), None).0, 400);
        let (st, v) = call(&t, Method::Post, "/v1/account/link/delete", serde_json::json!({"login_id": link_id, "confirm_handle": "@SecWeb"}), None);
        assert_eq!((st, v["deleted"].as_bool()), (200, Some(true)));
        assert_eq!(call(&t, Method::Get, "/v1/account", serde_json::Value::Null, Some(&s.access_token)).0, 401);
    }
}

#[test]
fn share_links_need_an_account_and_die_with_it() {
    let t = setup();
    let code = "glyph:playlist:q1YqU7Iy1FHKU7JSCshJrMzJLC5RMFTSUSpRsoquBpFKESHOQH4i";
    let body = serde_json::json!({"code": code, "name": "Road <trip>", "songs": 2});
    let (s, _) = call(&t, Method::Post, "/v1/share", body.clone(), None);
    assert_eq!(s, 401);
    let (s1, _, _) = sign_up(&t, "gisela");
    let (s, v) = call(&t, Method::Post, "/v1/share", body.clone(), Some(&s1.access_token));
    assert_eq!(s, 200, "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["url"], format!("{ORIGIN}/p/{id}"));
    // Sharing the same playlist again keeps the link.
    assert_eq!(call(&t, Method::Post, "/v1/share", body, Some(&s1.access_token)).1["id"], id.as_str());

    let (s, v) = call(&t, Method::Get, &format!("/v1/share/{id}"), serde_json::Value::Null, None);
    assert_eq!((s, v["code"].as_str(), v["author"].as_str()), (200, Some(code), Some("gisela")));
    let page = block_on(t.s.handle(Request::new(Method::Get, &format!("/p/{id}"), vec![], vec![], None)));
    assert_eq!(page.status, 200);
    assert!(String::from_utf8_lossy(page.bytes().unwrap()).contains("@gisela"));
    // Link cards, the embed player and oEmbed.
    let get = |p: &str| block_on(t.s.handle(Request::new(Method::Get, p, vec![], vec![], None)));
    assert_eq!(get(&format!("/p/{id}/cover")).status, 302);
    assert_eq!(get(&format!("/p/{id}/cover/0")).status, 302);
    assert_eq!(get(&format!("/p/{id}/listen/999")).status, 404);
    assert_eq!(get(&format!("/p/{id}/nope")).status, 404);
    assert_eq!(get(&format!("/embed/p/{id}")).status, 200);
    let o = get(&format!("/oembed?format=json&url={ORIGIN}/p/{id}"));
    assert_eq!(o.status, 200);
    let o: serde_json::Value = serde_json::from_slice(o.bytes().unwrap()).unwrap();
    assert_eq!((o["type"].as_str(), o["author_name"].as_str()), (Some("rich"), Some("@gisela")));
    assert_eq!(get("/oembed?url=https://example.com/x").status, 404);
    // Without a picture or colour: the first song's cover, Glyph pink, a big card.
    let html = String::from_utf8_lossy(get(&format!("/p/{id}")).bytes().unwrap()).to_string();
    assert!(html.contains(r##"name="theme-color" content="#ff5fd2""##) && html.contains("summary_large_image"));

    // The playlist's own picture and the sharer's theme colour on the card.
    let pic = {
        let image = ::image::DynamicImage::ImageRgba8(::image::RgbaImage::from_pixel(8, 8, ::image::Rgba([20, 90, 200, 255])));
        let mut bytes = std::io::Cursor::new(Vec::new());
        image.write_to(&mut bytes, ::image::ImageFormat::Png).unwrap();
        bytes.into_inner()
    };
    let sha = hex(&Sha256::digest(&pic));
    let auth = vec![("authorization".to_string(), format!("Bearer {}", s1.access_token))];
    assert_eq!(block_on(t.s.handle(Request::new(Method::Put, &format!("/v1/sync/covers/{sha}"), auth, pic, None))).status, 200);
    let styled = serde_json::json!({"code": code, "name": "Road <trip>", "songs": 2, "cover": sha, "color": "#4DA3FF"});
    let (s, v) = call(&t, Method::Post, "/v1/share", styled, Some(&s1.access_token));
    assert_eq!((s, v["id"].as_str()), (200, Some(id.as_str())), "{v}");
    let c = get(&format!("/p/{id}/cover"));
    assert_eq!(c.status, 200);
    assert!(c.headers.iter().any(|(k, v)| k == "content-type" && v == "image/webp"));
    // Song rows keep the songs' own covers.
    assert_eq!(get(&format!("/p/{id}/cover/0")).status, 302);
    let html = String::from_utf8_lossy(get(&format!("/p/{id}")).bytes().unwrap()).to_string();
    assert!(html.contains(r##"name="theme-color" content="#4da3ff""##), "{html}");
    let (_, v) = call(&t, Method::Get, &format!("/v1/share/{id}"), serde_json::Value::Null, None);
    assert_eq!((v["has_cover"].as_bool(), v["color"].as_str()), (Some(true), Some("#4da3ff")));
    // A picture this account never uploaded and a bad colour are dropped.
    let other = serde_json::json!({"code": code, "name": "Road <trip>", "songs": 2, "cover": "a".repeat(64), "color": "red"});
    let (_, v) = call(&t, Method::Post, "/v1/share", other, Some(&s1.access_token));
    assert_eq!(v["id"].as_str(), Some(id.as_str()));
    assert_eq!(get(&format!("/p/{id}/cover")).status, 302);
    let (_, v) = call(&t, Method::Get, &format!("/v1/share/{id}"), serde_json::Value::Null, None);
    assert!(v["has_cover"].is_null() && v["color"].is_null(), "{v}");

    // Albums carry no author.
    let (_, v) = call(&t, Method::Post, "/v1/share", serde_json::json!({"code": "glyph:playlist:abc", "kind": "album"}), Some(&s1.access_token));
    let album = v["id"].as_str().unwrap().to_string();
    assert!(call(&t, Method::Get, &format!("/v1/share/{album}"), serde_json::Value::Null, None).1["author"].is_null());

    let (s, _) = call(&t, Method::Delete, "/v1/account", serde_json::json!({"confirm_handle": "gisela"}), Some(&s1.access_token));
    assert_eq!(s, 200);
    for gone in [&id, &album] {
        assert_eq!(call(&t, Method::Get, &format!("/v1/share/{gone}"), serde_json::Value::Null, None).0, 404);
    }
    let page = block_on(t.s.handle(Request::new(Method::Get, &format!("/p/{id}"), vec![], vec![], None)));
    assert_eq!(page.status, 404);
}

#[test]
fn follow_requests_wait_for_the_owner_and_mutual_friends_show() {
    use serde_json::{json, Value::Null};
    let t = setup();
    let users: Vec<_> = ["alice", "bobby", "carla"].iter().map(|h| sign_up(&t, h).0.access_token).collect();
    let as_ = |i: usize, m, path: &str, body| call(&t, m, path, body, Some(&users[i]));
    for i in 0..3 {
        assert_eq!(as_(i, Method::Patch, "/v1/profile", json!({"public":true})).0, 200);
    }
    assert_eq!(as_(0, Method::Patch, "/v1/profile", json!({"follow_requests":true})).1["follow_requests"], true);
    // Bob only asks; nothing changes until Alice answers.
    let r = as_(1, Method::Put, "/v1/profiles/alice/follow", Null).1;
    assert_eq!((r["follows"].clone(), r["requested"].clone(), r["followers"].clone()), (json!(false), json!(true), json!(0)));
    assert_eq!(as_(1, Method::Get, "/v1/profile/requests", Null).1["sent"][0]["handle"], "alice");
    assert_eq!(as_(0, Method::Get, "/v1/profile/requests", Null).1["incoming"][0]["handle"], "bobby");
    // Taking it back, then declining, leaves no request.
    assert_eq!(as_(1, Method::Delete, "/v1/profiles/alice/follow", Null).1["requested"], false);
    as_(1, Method::Put, "/v1/profiles/alice/follow", Null);
    assert_eq!(as_(0, Method::Delete, "/v1/profile/requests/bobby", Null).0, 200);
    assert_eq!(as_(0, Method::Delete, "/v1/profile/requests/bobby", Null).0, 404);
    assert_eq!(as_(1, Method::Get, "/v1/profiles/alice", Null).1["requested"], false);
    // Accepting makes it a follow.
    as_(1, Method::Put, "/v1/profiles/alice/follow", Null);
    assert_eq!(as_(0, Method::Put, "/v1/profile/requests/bobby", Null).0, 200);
    assert_eq!(as_(1, Method::Get, "/v1/profiles/alice", Null).1["follows"], true);
    // Turning requests off accepts the rest.
    as_(2, Method::Put, "/v1/profiles/alice/follow", Null);
    as_(0, Method::Patch, "/v1/profile", json!({"follow_requests":false}));
    assert_eq!(as_(0, Method::Get, "/v1/profile/requests", Null).1["incoming"], json!([]));
    // Alice is friends with both; Bob sees her as a mutual friend on Carla's profile.
    as_(0, Method::Put, "/v1/profiles/bobby/follow", Null);
    as_(0, Method::Put, "/v1/profiles/carla/follow", Null);
    as_(2, Method::Put, "/v1/profiles/bobby/follow", Null);
    let carla = as_(1, Method::Get, "/v1/profiles/carla", Null).1;
    assert_eq!((carla["mutual_count"].clone(), carla["mutual_friends"][0]["handle"].clone()), (json!(1), json!("alice")));
}

#[test]
fn profile_audience_and_blocks_follow_the_signed_in_viewer() {
    use serde_json::{json, Value::Null};
    let t = setup();
    let (a, _, _) = sign_up(&t, "alice");
    let (b, _, _) = sign_up(&t, "bobby");
    let alice = |m, path: &str, body| call(&t, m, path, body, Some(&a.access_token));
    let bob = |m, path: &str| call(&t, m, path, Null, Some(&b.access_token));
    let view = || bob(Method::Get, "/v1/profiles/alice").1;
    let follow = "/v1/profiles/alice/follow";
    let block = "/v1/profiles/bobby/block";
    assert_eq!(alice(Method::Patch, "/v1/profile", json!({"public":true, "show_top":true})).1["taste_match"], "mutual");
    assert_eq!(call(&t, Method::Patch, "/v1/profile", json!({"public":true}), Some(&b.access_token)).0, 200);
    assert_eq!(call(&t, Method::Patch, "/v1/profile", json!({"show_top":true}), Some(&b.access_token)).0, 200);
    let summary = json!({"genres":[["Indie",80]],"moods":[["Chill",80]],"eras":[]});
    let top = json!({"tracks":[{"title":"Test","artist":"Aster"}],"match_summary":summary});
    let other = json!({"tracks":[{"title":"Else","artist":"Fern"}],"match_summary":{
        "genres":[["indie",75],["Pop",25]],"moods":[["Chill",100]],"eras":[["2010s",100]]}});
    assert_eq!(call(&t, Method::Put, "/v1/profile/top", other, Some(&b.access_token)).0, 200);
    assert_eq!(alice(Method::Put, "/v1/profile/top", top.clone()).0, 200);
    let mut invalid = top.clone();
    invalid["match_summary"]["history"] = json!(["private"]);
    assert_eq!(alice(Method::Put, "/v1/profile/top", invalid).0, 400);
    assert_eq!(bob(Method::Put, follow).1["match_summary"], Null);
    assert_eq!(view()["top"], top["tracks"]);
    assert_eq!(view()["match_summary"], Null);
    assert_eq!(view()["match_percent"], Null);
    let activity = "/v1/profile/activity";
    let incoming = alice(Method::Get, activity, Null).1;
    assert_eq!(incoming["rows"][0]["handle"], "bobby");
    assert_eq!(incoming["rows"][0]["mutual_at"], Null);
    assert_eq!(bob(Method::Get, activity).1["rows"], json!([]));
    assert_eq!(alice(Method::Put, "/v1/profiles/bobby/follow", Null).0, 200);
    for feed in [alice(Method::Get, activity, Null).1, bob(Method::Get, activity).1] {
        assert!(feed["rows"][0]["mutual_at"].is_number());
    }
    // Decades are missing on one side, so (45 * .75 + 25) / 70 rounds to 84%.
    assert_eq!(view()["match_percent"], 84);
    assert_eq!(view()["match_summary"], Null);
    assert_eq!(alice(Method::Get, "/v1/profiles/bobby", Null).1["match_percent"], 84);
    for token in [&a.access_token, &b.access_token] {
        assert_eq!(call(&t, Method::Patch, "/v1/profile", json!({"show_top":false}), Some(token)).0, 200);
        assert_eq!(view()["match_percent"], 84);
    }
    assert_eq!(alice(Method::Put, "/v1/profile/top", top.clone()).1["stored"], true);
    assert_eq!(view()["top"], json!([]));
    assert_eq!(view()["match_summary"], Null);
    assert_eq!(view()["match_percent"], 84);
    let only_taste = json!({"tracks":[], "match_summary":summary});
    assert_eq!(alice(Method::Put, "/v1/profile/top", only_taste).1["stored"], true);
    let people = alice(Method::Post, "/v1/profile/discover", json!([{"artist":"Fern","title":"Else"}])).1;
    assert_eq!(people[0]["match_percent"], 84);
    assert_eq!(people[0]["fans"], json!([]));
    assert_eq!(people[0]["song_fans"], json!([]));
    assert_eq!(alice(Method::Patch, "/v1/profile", json!({"show_top":true})).0, 200);
    assert_eq!(view()["top"], json!([]));
    assert_eq!(alice(Method::Put, "/v1/profile/top", top.clone()).0, 200);
    assert_eq!(bob(Method::Delete, follow).1["match_percent"], Null);
    assert_eq!(view()["match_summary"], Null);
    assert_eq!(view()["match_percent"], Null);
    assert_eq!(bob(Method::Put, follow).1["match_percent"], 84);
    assert_eq!(alice(Method::Patch, "/v1/profile", json!({"taste_match":"everyone"})).0, 200);
    assert_eq!(view()["can_match"], true);
    assert_eq!(alice(Method::Patch, "/v1/profile", json!({"taste_match":"nobody"})).0, 200);
    assert_eq!(bob(Method::Put, follow).1["can_match"], false);
    assert_eq!(view()["can_match"], false);
    assert_eq!(view()["match_summary"], Null);
    assert_eq!(view()["match_percent"], Null);
    assert_eq!(alice(Method::Patch, "/v1/profile", json!({"taste_match":"everyone"})).0, 200);
    assert_eq!(view()["match_summary"], Null);
    assert_eq!(view()["match_percent"], Null);
    assert_eq!(view()["top"], top["tracks"]);
    assert_eq!(alice(Method::Patch, "/v1/profile", json!({"taste_match":"bad"})).0, 400);
    assert_eq!(alice(Method::Put, "/v1/profiles/alice/block", Null).0, 400);
    assert_eq!(alice(Method::Put, block, Null).0, 200);
    assert_eq!(bob(Method::Get, activity).1["rows"], json!([]));
    assert_eq!(alice(Method::Get, activity, Null).1["rows"], json!([]));
    assert_eq!(alice(Method::Get, "/v1/profile", Null).1["blocked"], json!(["bobby"]));
    assert_eq!(bob(Method::Get, "/v1/profiles/@Alice").0, 404);
    assert_eq!(bob(Method::Put, follow).0, 404);
    assert_eq!(alice(Method::Get, "/v1/profiles/bobby", Null).0, 404);
    assert_eq!(bob(Method::Delete, "/v1/profiles/alice/block").0, 200);
    assert_eq!(bob(Method::Get, "/v1/profiles/alice").0, 404);
    assert_eq!(alice(Method::Delete, block, Null).0, 200);
    let restored = view();
    assert_eq!(restored["followers"], 0);
    assert_eq!(restored["following"], 0);
}

#[test]
fn profiles_are_private_until_opened_and_show_only_what_was_picked() {
    let t = setup();
    let (owner, _, _) = sign_up(&t, "owner");
    let (viewer, _, _) = sign_up(&t, "viewer");
    let now = t.h.rt.now_ms();
    let bearer = |s: &Session| vec![("authorization".to_string(), format!("Bearer {}", s.access_token))];
    let make_pic = |color| {
        let image = ::image::DynamicImage::ImageRgba8(::image::RgbaImage::from_pixel(8, 8, ::image::Rgba(color)));
        let mut bytes = std::io::Cursor::new(Vec::new());
        image.write_to(&mut bytes, ::image::ImageFormat::Png).unwrap();
        bytes.into_inner()
    };
    let cover = make_pic([90, 40, 20, 255]);
    let cover_sha = hex(&Sha256::digest(&cover));
    let r = block_on(t.s.handle(Request::new(Method::Put, &format!("/v1/sync/covers/{cover_sha}"), bearer(&owner), cover.clone(), None)));
    assert_eq!(r.status, 200);
    let track = serde_json::json!({"title": "Song", "artist": "Band"});
    let items = vec![
        item("playlist", "p1", Some(serde_json::json!({"name": "Shown", "tracks": [track, track], "cover": cover_sha})), now),
        item("playlist", "p2", Some(serde_json::json!({"name": "Hidden", "tracks": [track]})), now),
    ];
    let (s, _) = call(&t, Method::Post, "/v1/sync/push", serde_json::json!({"items": items}), Some(&owner.access_token));
    assert_eq!(s, 200);

    let guest = |path| call(&t, Method::Get, path, serde_json::Value::Null, None);
    assert_eq!(guest("/v1/profiles/owner").0, 404);
    assert_eq!(guest("/v1/profile").0, 401);
    assert_eq!(call(&t, Method::Put, "/v1/profiles/owner/follow", serde_json::Value::Null, None).0, 401);
    // Private by default: handle only.
    let (s, v) = call(&t, Method::Get, "/v1/profiles/@Owner", serde_json::Value::Null, Some(&viewer.access_token));
    assert_eq!(s, 200, "{v}");
    assert_eq!((v["private"].as_bool(), v["own"].as_bool(), v["playlists"].as_array().map(|a| a.len())), (Some(true), Some(false), Some(0)));
    let (s, _) = call(&t, Method::Get, "/v1/profiles/nobody", serde_json::Value::Null, Some(&viewer.access_token));
    assert_eq!(s, 404);

    // Picture: stored, served by its hash, the old one removed when replaced.
    let pic = make_pic([10,20,30,255]);
    let r = block_on(t.s.handle(Request::new(Method::Put, "/v1/profile/avatar", bearer(&owner), pic.clone(), None)));
    assert_eq!(r.status, 200);
    let settings: serde_json::Value = serde_json::from_slice(r.bytes().unwrap()).unwrap();
    let pic_sha = settings["avatar"].as_str().unwrap().to_string();
    let r = block_on(t.s.handle(Request::new(Method::Put, "/v1/profile/avatar", bearer(&owner), b"text".to_vec(), None)));
    assert_eq!(r.status, 400);
    let r = block_on(t.s.handle(Request::new(Method::Get, &format!("/v1/profiles/owner/images/{pic_sha}"), vec![], vec![], None)));
    assert_eq!(r.status, 200);
    let r = block_on(t.s.handle(Request::new(Method::Get, &format!("/v1/profiles/owner/images/{pic_sha}"), bearer(&viewer), vec![], None)));
    assert_eq!(r.status, 200);
    assert_eq!(&r.bytes().unwrap()[8..12], b"WEBP");
    assert_eq!(::image::load_from_memory(r.bytes().unwrap()).unwrap().to_rgba8().get_pixel(0,0).0, [10,20,30,255]);
    let block = "/v1/profiles/viewer/block";
    assert_eq!(call(&t, Method::Put, block, serde_json::Value::Null, Some(&owner.access_token)).0, 200);
    for headers in [vec![], bearer(&viewer)] {
        let r = block_on(t.s.handle(Request::new(Method::Get, &format!("/v1/profiles/owner/images/{pic_sha}"), headers, vec![], None)));
        assert_eq!(r.status, 404);
    }
    assert_eq!(call(&t, Method::Delete, block, serde_json::Value::Null, Some(&owner.access_token)).0, 200);
    let pic2 = make_pic([30,20,10,255]);
    block_on(t.s.handle(Request::new(Method::Put, "/v1/profile/avatar", bearer(&owner), pic2, None)));
    assert!(!t.blobs.objects.lock().unwrap().contains_key(&format!("users/{}/profile/{pic_sha}", owner.account.id)));

    // Open the profile, show one playlist and the recent songs.
    let (s, v) = call(&t, Method::Patch, "/v1/profile", serde_json::json!({"public": true, "show_recent": true, "playlists": ["p1", "p1", "gone"]}), Some(&owner.access_token));
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["playlists"], serde_json::json!(["p1", "gone"]));
    let (s, v) = call(&t, Method::Put, "/v1/profile/recent", serde_json::json!({"tracks": [track]}), Some(&owner.access_token));
    assert_eq!((s, v["stored"].as_bool()), (200, Some(true)));
    let (_, v) = call(&t, Method::Get, "/v1/profiles/owner", serde_json::Value::Null, Some(&viewer.access_token));
    assert_eq!(v["private"], false);
    let (status, public) = guest("/v1/profiles/owner");
    assert_eq!(status, 200);
    assert_eq!(public["own"], false);
    assert_eq!(public["can_match"], false);
    assert_eq!(public["playlists"], v["playlists"]);
    assert_eq!(public["recent"], v["recent"]);
    assert_eq!(guest("/v1/profiles/owner/playlists/p1").0, 200);
    assert_eq!(guest("/v1/profiles/owner/playlists/p2").0, 404);
    assert_eq!(call(&t, Method::Get, "/v1/profiles/owner", serde_json::Value::Null, Some("invalid")).0, 401);
    let pl = &v["playlists"][0];
    assert_eq!(v["playlists"].as_array().map(|a| a.len()), Some(1));
    assert_eq!((&pl["id"], &pl["name"], &pl["songs"], &pl["cover"]), (&serde_json::json!("p1"), &serde_json::json!("Shown"), &serde_json::json!(2), &serde_json::json!(cover_sha)));
    // The first songs ride along for the app's cover mosaic.
    assert_eq!(pl["preview"].as_array().map(|a| a.len()), Some(2));
    assert_eq!(v["recent"], serde_json::json!([track]));
    let (s, v) = call(&t, Method::Get, "/v1/profiles/owner/playlists/p1", serde_json::Value::Null, Some(&viewer.access_token));
    assert_eq!((s, v["tracks"].as_array().map(|a| a.len())), (200, Some(2)));
    let (s, _) = call(&t, Method::Get, "/v1/profiles/owner/playlists/p2", serde_json::Value::Null, Some(&viewer.access_token));
    assert_eq!(s, 404);
    let r = block_on(t.s.handle(Request::new(Method::Get, &format!("/v1/profiles/owner/images/{cover_sha}"), bearer(&viewer), vec![], None)));
    assert_eq!(r.status, 200);

    // Most played songs: kept only while shown, and cleared when turned off.
    let (s, v) = call(&t, Method::Put, "/v1/profile/top", serde_json::json!({"tracks": [track]}), Some(&owner.access_token));
    assert_eq!((s, v["stored"].as_bool()), (200, Some(false)));
    let (s, v) = call(&t, Method::Patch, "/v1/profile", serde_json::json!({"show_top": true}), Some(&owner.access_token));
    assert_eq!((s, v["show_top"].as_bool()), (200, Some(true)));
    let (s, v) = call(&t, Method::Put, "/v1/profile/top", serde_json::json!({"tracks": [track]}), Some(&owner.access_token));
    assert_eq!((s, v["stored"].as_bool()), (200, Some(true)));
    let (_, v) = call(&t, Method::Get, "/v1/profiles/owner", serde_json::Value::Null, Some(&viewer.access_token));
    assert_eq!(v["top"], serde_json::json!([track]));
    call(&t, Method::Patch, "/v1/profile", serde_json::json!({"show_top": false}), Some(&owner.access_token));
    let (_, v) = call(&t, Method::Get, "/v1/profiles/owner", serde_json::Value::Null, Some(&viewer.access_token));
    assert_eq!(v["top"].as_array().map(|a| a.len()), Some(0));

    // A name is visible on the public profile. Setup progress stays owner-only.
    let (_, own) = call(&t, Method::Patch, "/v1/profile", serde_json::json!({"display_name": " Mika ", "setup_done": true}), Some(&owner.access_token));
    assert_eq!(own["setup_done"], true);
    let (_, v) = call(&t, Method::Get, "/v1/profiles/owner", serde_json::Value::Null, Some(&viewer.access_token));
    assert_eq!(v["display_name"], "Mika");
    assert!(v.get("setup_done").is_none());

    // Recent songs off: cleared. Private again: nothing, except for the owner.
    call(&t, Method::Patch, "/v1/profile", serde_json::json!({"show_recent": false, "public": false}), Some(&owner.access_token));
    let (_, v) = call(&t, Method::Get, "/v1/profiles/owner", serde_json::Value::Null, Some(&owner.access_token));
    assert_eq!((v["own"].as_bool(), v["recent"].as_array().map(|a| a.len()), v["playlists"].as_array().map(|a| a.len())), (Some(true), Some(0), Some(1)));
    assert_eq!(v["display_name"], "Mika");
    let (_, v) = call(&t, Method::Get, "/v1/profiles/owner", serde_json::Value::Null, Some(&viewer.access_token));
    assert!(v.get("display_name").is_none());
    let (s, _) = call(&t, Method::Get, "/v1/profiles/owner/playlists/p1", serde_json::Value::Null, Some(&viewer.access_token));
    assert_eq!(s, 404);
    let r = block_on(t.s.handle(Request::new(Method::Get, &format!("/v1/profiles/owner/images/{cover_sha}"), bearer(&viewer), vec![], None)));
    assert_eq!(r.status, 404);

    // Deleting the account removes the profile and its pictures.
    let (s, _) = call(&t, Method::Delete, "/v1/account", serde_json::json!({"confirm_handle": "owner"}), Some(&owner.access_token));
    assert_eq!(s, 200);
    assert!(!t.blobs.objects.lock().unwrap().keys().any(|k| k.starts_with(&format!("users/{}/", owner.account.id))));
    let (s, _) = call(&t, Method::Get, "/v1/profiles/owner", serde_json::Value::Null, Some(&viewer.access_token));
    assert_eq!(s, 404);

    // Follows, badges, now-playing, top artists, section order, links and colour.
    {
        let t = setup();
        let (owner, _, _) = sign_up(&t, "owner");
        let (viewer, _, _) = sign_up(&t, "viewer");
        let track = serde_json::json!({"title": "Song", "artist": "Band"});

        assert_eq!(call(&t, Method::Put, "/v1/profiles/owner/follow", serde_json::Value::Null, Some(&viewer.access_token)).0, 404);
        assert_eq!(call(&t, Method::Patch, "/v1/profile", serde_json::json!({"public": true, "show_recent": true, "show_now": true}), Some(&owner.access_token)).0, 200);
        assert_eq!(call(&t, Method::Put, "/v1/profiles/owner/follow", serde_json::Value::Null, Some(&owner.access_token)).0, 400);

        let (s, v) = call(&t, Method::Put, "/v1/profiles/@Owner/follow", serde_json::Value::Null, Some(&viewer.access_token));
        assert_eq!((s, v["followers"].as_u64(), v["follows"].as_bool()), (200, Some(1), Some(true)), "{v}");
        call(&t, Method::Put, "/v1/profiles/owner/follow", serde_json::Value::Null, Some(&viewer.access_token));
        let (_, v) = call(&t, Method::Get, "/v1/profiles/owner", serde_json::Value::Null, Some(&viewer.access_token));
        assert_eq!((v["followers"].as_u64(), v["following"].as_u64(), v["follows"].as_bool()), (Some(1), Some(0), Some(true)));
        assert_eq!(v["badges"], serde_json::json!(["early"]));
        let (_, v) = call(&t, Method::Get, "/v1/profiles/viewer", serde_json::Value::Null, Some(&owner.access_token));
        assert_eq!((v["followers"].as_u64(), v["following"].as_u64(), v["follows"].as_bool()), (Some(0), Some(1), Some(false)));

        let (s, v) = call(&t, Method::Put, "/v1/profile/now", serde_json::json!({"track": track}), Some(&owner.access_token));
        assert_eq!((s, v["stored"].as_bool()), (200, Some(true)));
        assert_eq!(call(&t, Method::Get, "/v1/profiles/owner", serde_json::Value::Null, Some(&viewer.access_token)).1["now"]["track"], track);
        assert_eq!(call(&t, Method::Put, "/v1/profile/now", serde_json::json!({"track": "x"}), Some(&owner.access_token)).0, 400);
        call(&t, Method::Put, "/v1/profile/now", serde_json::json!({"track": null}), Some(&owner.access_token));
        assert!(call(&t, Method::Get, "/v1/profiles/owner", serde_json::Value::Null, Some(&viewer.access_token)).1.get("now").is_none());
        call(&t, Method::Put, "/v1/profile/now", serde_json::json!({"track": track}), Some(&owner.access_token));
        call(&t, Method::Patch, "/v1/profile", serde_json::json!({"show_now": false}), Some(&owner.access_token));
        assert!(call(&t, Method::Get, "/v1/profiles/owner", serde_json::Value::Null, Some(&viewer.access_token)).1.get("now").is_none());

        assert_eq!(call(&t, Method::Put, "/v1/profile/artists", serde_json::json!({"names": ["Band"]}), Some(&owner.access_token)).1["stored"], false);
        let (s, v) = call(&t, Method::Patch, "/v1/profile", serde_json::json!({"show_artists": true, "sections": ["artists", "bogus", "top", "artists"]}), Some(&owner.access_token));
        assert_eq!(s, 200, "{v}");
        assert_eq!(v["sections"], serde_json::json!(["artists", "top", "now", "playlists", "recent"]));
        call(&t, Method::Put, "/v1/profile/artists", serde_json::json!({"names": ["Band", " ", "Other"]}), Some(&owner.access_token));
        let (_, v) = call(&t, Method::Get, "/v1/profiles/owner", serde_json::Value::Null, Some(&viewer.access_token));
        assert_eq!((v["artists"].clone(), v["sections"][0].clone()), (serde_json::json!(["Band", "Other"]), serde_json::json!("artists")));
        call(&t, Method::Patch, "/v1/profile", serde_json::json!({"show_artists": false}), Some(&owner.access_token));
        assert_eq!(call(&t, Method::Get, "/v1/profiles/owner", serde_json::Value::Null, Some(&viewer.access_token)).1["artists"], serde_json::json!([]));

        let links = serde_json::json!([
            {"kind": "discord", "value": "@v0rt1s"},
            {"kind": "website", "value": "example.com/me", "plate": true},
            {"kind": "discord", "value": "second"},
            {"kind": "github", "value": ""},
        ]);
        let (s, v) = call(&t, Method::Patch, "/v1/profile", serde_json::json!({"links": links, "color": "#FF4FA3"}), Some(&owner.access_token));
        assert_eq!(s, 200, "{v}");
        assert_eq!(v["links"], serde_json::json!([{"kind": "discord", "value": "v0rt1s"}, {"kind": "website", "value": "https://example.com/me", "plate": true}]));
        assert_eq!(v["color"], "#ff4fa3");
        let (_, v) = call(&t, Method::Get, "/v1/profiles/owner", serde_json::Value::Null, Some(&viewer.access_token));
        assert_eq!((v["links"].as_array().map(|a| a.len()), v["color"].as_str()), (Some(2), Some("#ff4fa3")));
        for bad in [serde_json::json!({"links": [{"kind": "myspace", "value": "x"}]}), serde_json::json!({"links": [{"kind": "x", "value": "a b"}]}), serde_json::json!({"links": [{"kind": "website", "value": "javascript:alert(1)"}]}), serde_json::json!({"color": "red"})] {
            assert_eq!(call(&t, Method::Patch, "/v1/profile", bad, Some(&owner.access_token)).0, 400);
        }

        let (s, v) = call(&t, Method::Delete, "/v1/profiles/owner/follow", serde_json::Value::Null, Some(&viewer.access_token));
        assert_eq!((s, v["followers"].as_u64(), v["follows"].as_bool()), (200, Some(0), Some(false)));
    }
}

#[test]
fn device_location_and_signout_revocation() {
    {
        let t=setup();
        let (alice,_,_)=sign_up(&t,"alice_location");
        let (bob,_,_)=sign_up(&t,"bob_location");
        let headers=vec![("authorization".into(),format!("Bearer {}",alice.access_token)),("x-device-location".into(),"Forged city".into()),("cf-region".into(),"Forged region".into())];
        let request=Request::new(Method::Get,"/v1/devices",headers.clone(),vec![],None);
        let response=block_on(t.s.handle(request));
        let devices:DevicesResponse=serde_json::from_slice(response.bytes().unwrap()).unwrap();
        assert_eq!(devices.devices[0].approximate_location,None,"client headers cannot supply location");
        let mut request=Request::new(Method::Get,"/v1/devices",headers,vec![],None);
        request.approximate_location=Some("Berlin, DE".into());
        let response=block_on(t.s.handle(request));
        let devices:DevicesResponse=serde_json::from_slice(response.bytes().unwrap()).unwrap();
        assert_eq!(devices.devices[0].approximate_location.as_deref(),Some("Berlin, DE"));
        assert_eq!(call(&t,Method::Delete,&format!("/v1/devices/{}",bob.device_id),serde_json::Value::Null,Some(&alice.access_token)).0,404);
        assert_eq!(call(&t,Method::Get,"/v1/devices",serde_json::Value::Null,Some(&bob.access_token)).0,200);
        assert_eq!(call(&t,Method::Delete,&format!("/v1/devices/{}",alice.device_id),serde_json::Value::Null,Some(&alice.access_token)).0,200);
        assert_eq!(call(&t,Method::Get,"/v1/devices",serde_json::Value::Null,Some(&alice.access_token)).0,401);
        assert_eq!(call(&t,Method::Post,"/v1/account/token/refresh",serde_json::json!({"refresh_token":alice.refresh_token}),None).0,401);
    }
    {
        let t = setup();
        let (alice, _, _) = sign_up(&t, "alice_all");
        let (bob, _, _) = sign_up(&t, "bob_all");
        let login = start(&t, "Phone");
        assert_eq!(call(&t, Method::Post, "/v1/account/login/approve", serde_json::json!({"user_code": login.user_code}), Some(&alice.access_token)).0, 200);
        let LoginPollResponse::Done { session: phone } = poll(&t, &login) else { panic!() };
        assert_eq!(call(&t, Method::Get, "/v1/devices", serde_json::Value::Null, Some(&alice.access_token)).1["devices"].as_array().unwrap().len(), 2);
        assert_eq!(call(&t, Method::Get, "/v1/devices/all/signout", serde_json::Value::Null, Some(&alice.access_token)).0, 405);
        assert_eq!(call(&t, Method::Post, "/v1/devices/all/signout", serde_json::Value::Null, Some(&alice.access_token)).0, 200);
        assert_eq!(call(&t, Method::Get, "/v1/devices", serde_json::Value::Null, Some(&alice.access_token)).0, 401);
        assert_eq!(call(&t, Method::Get, "/v1/devices", serde_json::Value::Null, Some(&phone.access_token)).0, 401);
        assert_eq!(call(&t, Method::Post, "/v1/account/token/refresh", serde_json::json!({"refresh_token": phone.refresh_token}), None).0, 401);
        assert_eq!(call(&t, Method::Get, "/v1/devices", serde_json::Value::Null, Some(&bob.access_token)).0, 200);
    }
}

#[test]
fn jam_relays_between_host_and_members() {
    let t = setup();
    t.s.update_config(|c| c.rate_limit_per_min = 1000);
    let none = serde_json::Value::Null;
    let song = serde_json::json!({"id": "7", "source": "audius", "title": "Song", "artist": "Band", "duration_ms": 200000});
    assert_eq!(call(&t, Method::Post, "/v1/jam", none.clone(), None).0, 401);
    let (host, _, _) = sign_up(&t, "jam_host");
    let (ana, _, _) = sign_up(&t, "jam_ana");
    let (ben, _, _) = sign_up(&t, "jam_ben");

    let (s, v) = call(&t, Method::Post, "/v1/jam", none.clone(), Some(&host.access_token));
    assert_eq!(s, 200, "{v}");
    let code = v["code"].as_str().unwrap().to_string();
    assert!(glyph_protocol::jam::normalize_code(&code).is_some());
    assert_eq!((v["rev"].as_u64(), v["host"].as_str(), v["host_online"].as_bool()), (Some(1), Some("jam_host"), Some(true)));
    assert_eq!(v["link"].as_str().map(String::from), Some(format!("{ORIGIN}/jam/{code}")));
    // The invite page needs no sign-in and opens the app.
    let page = block_on(t.s.handle(Request::new(Method::Get, &format!("/jam/{}", code.to_lowercase()), vec![], vec![], None)));
    assert_eq!(page.status, 200);
    let html = String::from_utf8_lossy(page.bytes().unwrap()).to_string();
    assert!(html.contains(&format!("glyph://jam/{code}")) && html.contains("@jam_host"));
    assert_eq!(block_on(t.s.handle(Request::new(Method::Get, "/jam/AAAAAA", vec![], vec![], None))).status, 404);
    let at = |p: &str| format!("/v1/jam/{code}{p}");

    // Clock sync.
    let (s, v) = call(&t, Method::Get, &at("/time"), none.clone(), Some(&ana.access_token));
    assert_eq!((s, v["server_ms"].as_u64()), (200, Some(t.h.rt.now_ms())));

    // Only members read the state; joining tells the host.
    assert_eq!(call(&t, Method::Get, &at("?rev=0"), none.clone(), Some(&ana.access_token)).0, 403);
    assert_eq!(call(&t, Method::Post, "/v1/jam/AAAAAA/join", none.clone(), Some(&ana.access_token)).0, 404);
    let (s, v) = call(&t, Method::Post, &at("/join"), none.clone(), Some(&ana.access_token));
    assert_eq!((s, v["state"]["code"].as_str(), v["waiting"].as_bool()), (200, Some(code.as_str()), None), "{v}");
    assert_eq!(call(&t, Method::Get, &at("?rev=0"), none.clone(), Some(&ana.access_token)).1["rev"], 1);
    // A guest asks for a song; only the host picks requests up and publishes.
    let (s, _) = call(&t, Method::Post, &at("/op"), serde_json::json!({"op": "add", "track": song}), Some(&ana.access_token));
    assert_eq!(s, 200);
    assert_eq!(call(&t, Method::Post, &at("/op"), serde_json::json!({"op": "react", "reaction": "fire"}), Some(&ana.access_token)).0, 200);
    for fake in ["join", "knock", "leave"] {
        assert_eq!(call(&t, Method::Post, &at("/op"), serde_json::json!({"op": fake}), Some(&ana.access_token)).0, 400);
    }
    assert_eq!(call(&t, Method::Post, &at("/op"), serde_json::json!({"op": "vote", "item": "x", "up": true}), Some(&ben.access_token)).0, 403);
    assert_eq!(call(&t, Method::Get, &at("/ops"), none.clone(), Some(&ana.access_token)).0, 403);
    let (s, v) = call(&t, Method::Get, &at("/ops"), none.clone(), Some(&host.access_token));
    assert_eq!(s, 200, "{v}");
    let ops = v["ops"].as_array().unwrap();
    assert_eq!(ops.len(), 3);
    assert_eq!((ops[0]["from"].as_str(), ops[0]["op"]["op"].as_str()), (Some("jam_ana"), Some("join")));
    assert_eq!(ops[1]["op"]["track"]["id"], "7");
    assert_eq!(ops[2]["op"]["reaction"], "fire");

    let now_ms = t.h.rt.now_ms();
    let state = serde_json::json!({
        "code": "IGNORED", "rev": 99, "host": "someone_else", "host_online": false,
        "members": [{"handle": "jam_ana", "host": true}],
        "now": {"track": song, "position_ms": 5000, "playing": true, "at_ms": now_ms - 300},
        "queue": [{"id": "audius:7", "track": song, "by": "jam_ana"}],
        "feed": [{"at_ms": 1, "who": "jam_ana", "what": {"kind": "joined"}}],
    });
    assert_eq!(call(&t, Method::Post, &at("/state"), state.clone(), Some(&ana.access_token)).0, 403);
    let (s, v) = call(&t, Method::Post, &at("/state"), state.clone(), Some(&host.access_token));
    assert_eq!((s, v["rev"].as_u64()), (200, Some(2)), "{v}");
    let (_, v) = call(&t, Method::Get, &at("?rev=1"), none.clone(), Some(&ana.access_token));
    assert_eq!((v["rev"].as_u64(), v["code"].as_str(), v["host"].as_str()), (Some(2), Some(code.as_str()), Some("jam_host")));
    assert_eq!(v["members"][0], serde_json::json!({"handle": "jam_host", "host": true}));
    assert_eq!(v["members"][1], serde_json::json!({"handle": "jam_ana"}));
    // The host's clock estimate stays when it is close to the server's.
    assert_eq!(v["now"]["at_ms"].as_u64(), Some(now_ms - 300));
    assert_eq!((v["host_online"].as_bool(), v["feed"][0]["what"]["kind"].as_str()), (Some(true), Some("joined")));
    // A far-off estimate is replaced.
    let mut skewed = state.clone();
    skewed["now"]["at_ms"] = serde_json::json!(1);
    call(&t, Method::Post, &at("/state"), skewed, Some(&host.access_token));
    assert_eq!(call(&t, Method::Get, &at("?rev=2"), none.clone(), Some(&ana.access_token)).1["now"]["at_ms"].as_u64(), Some(now_ms));

    // Removed members cannot come back, not even under another handle.
    assert_eq!(call(&t, Method::Post, &at("/kick"), serde_json::json!({"handle": "@jam_ana"}), Some(&ana.access_token)).0, 403);
    assert_eq!(call(&t, Method::Post, &at("/kick"), serde_json::json!({"handle": "@jam_ana"}), Some(&host.access_token)).0, 200);
    assert_eq!(call(&t, Method::Get, &at("?rev=0"), none.clone(), Some(&ana.access_token)).0, 403);
    assert_eq!(call(&t, Method::Post, &at("/join"), none.clone(), Some(&ana.access_token)).0, 403);
    let (s, _) = call(&t, Method::Patch, "/v1/account", serde_json::json!({"handle": "jam_ana2"}), Some(&ana.access_token));
    assert_eq!(s, 200);
    let (s, v) = call(&t, Method::Post, &at("/join"), none.clone(), Some(&ana.access_token));
    assert_eq!((s, v["code"].as_str()), (403, Some("jam_removed")));
    // Leaving tells the host too.
    assert_eq!(call(&t, Method::Post, &at("/join"), none.clone(), Some(&ben.access_token)).0, 200);
    assert_eq!(call(&t, Method::Post, &at("/leave"), none.clone(), Some(&ben.access_token)).0, 200);
    let (_, v) = call(&t, Method::Get, &at("/ops"), none.clone(), Some(&host.access_token));
    let kinds: Vec<&str> = v["ops"].as_array().unwrap().iter().filter_map(|o| o["op"]["op"].as_str()).collect();
    assert_eq!(kinds, ["join", "leave"]);

    // A new jam ends the old one; ending it is for the host only.
    let (_, v) = call(&t, Method::Post, "/v1/jam", none.clone(), Some(&host.access_token));
    let code2 = v["code"].as_str().unwrap().to_string();
    assert_ne!(code2, code);
    assert_eq!(call(&t, Method::Post, &at("/join"), none.clone(), Some(&ben.access_token)).0, 404);
    assert_eq!(call(&t, Method::Post, &format!("/v1/jam/{code2}/join"), none.clone(), Some(&ben.access_token)).0, 200);
    assert_eq!(call(&t, Method::Delete, &format!("/v1/jam/{code2}"), none.clone(), Some(&ben.access_token)).0, 403);
    assert_eq!(call(&t, Method::Delete, &format!("/v1/jam/{code2}"), none.clone(), Some(&host.access_token)).0, 200);
    let (s, v) = call(&t, Method::Get, &format!("/v1/jam/{code2}?rev=0"), none.clone(), Some(&ben.access_token));
    assert_eq!((s, v["code"].as_str()), (404, Some("jam_ended")));

    // Jams end by themselves.
    let (_, v) = call(&t, Method::Post, "/v1/jam", none.clone(), Some(&host.access_token));
    let code3 = v["code"].as_str().unwrap().to_string();
    t.h.rt.advance(glyph_protocol::jam::MAX_AGE_MS + 1);
    let fresh = call(&t, Method::Post, "/v1/account/token/refresh", serde_json::json!({"refresh_token": host.refresh_token}), None).1;
    let tok = fresh["access_token"].as_str().unwrap().to_string();
    assert_eq!(call(&t, Method::Get, &format!("/v1/jam/{code3}?rev=0"), none, Some(&tok)).0, 404);
}

#[test]
fn jam_host_lets_people_in_and_hands_over_when_gone() {
    let t = setup();
    t.s.update_config(|c| c.rate_limit_per_min = 1000);
    let none = serde_json::Value::Null;
    let (host, _, _) = sign_up(&t, "jam_h2");
    let (ana, _, _) = sign_up(&t, "jam_a2");
    let (ben, _, _) = sign_up(&t, "jam_b2");
    let (_, v) = call(&t, Method::Post, "/v1/jam", none.clone(), Some(&host.access_token));
    let code = v["code"].as_str().unwrap().to_string();
    let at = |p: &str| format!("/v1/jam/{code}{p}");
    let publish = |extra: serde_json::Value| {
        let mut s = serde_json::json!({"code": code, "host": "jam_h2", "members": [{"handle": "jam_a2"}]});
        if let (Some(s), Some(e)) = (s.as_object_mut(), extra.as_object()) {
            s.extend(e.clone());
        }
        call(&t, Method::Post, &at("/state"), s, Some(&host.access_token))
    };
    assert_eq!(publish(serde_json::json!({"approve_joins": true})).0, 200);

    // Knocking waits for the host; asking again does not knock twice.
    let (s, v) = call(&t, Method::Post, &at("/join"), none.clone(), Some(&ana.access_token));
    assert_eq!((s, v["waiting"].as_bool()), (202, Some(true)), "{v}");
    assert_eq!(call(&t, Method::Post, &at("/join"), none.clone(), Some(&ana.access_token)).0, 202);
    assert_eq!(call(&t, Method::Post, &at("/join"), none.clone(), Some(&ben.access_token)).0, 202);
    assert_eq!(call(&t, Method::Get, &at("?rev=0"), none.clone(), Some(&ana.access_token)).0, 403);
    let (_, v) = call(&t, Method::Get, &at("/ops"), none.clone(), Some(&host.access_token));
    let knocks: Vec<&str> = v["ops"].as_array().unwrap().iter().filter(|o| o["op"]["op"] == "knock").filter_map(|o| o["from"].as_str()).collect();
    assert_eq!(knocks, ["jam_a2", "jam_b2"]);
    assert_eq!(call(&t, Method::Post, &at("/admit"), serde_json::json!({"handle": "jam_a2", "allow": true}), Some(&ana.access_token)).0, 403);
    assert_eq!(call(&t, Method::Post, &at("/admit"), serde_json::json!({"handle": "jam_a2", "allow": true}), Some(&host.access_token)).0, 200);
    assert_eq!(call(&t, Method::Post, &at("/admit"), serde_json::json!({"handle": "jam_b2", "allow": false}), Some(&host.access_token)).0, 200);
    assert_eq!(call(&t, Method::Post, &at("/admit"), serde_json::json!({"handle": "nobody", "allow": true}), Some(&host.access_token)).0, 404);
    let (s, v) = call(&t, Method::Post, &at("/join"), none.clone(), Some(&ana.access_token));
    assert_eq!((s, v["state"]["code"].as_str()), (200, Some(code.as_str())));
    let (s, v) = call(&t, Method::Post, &at("/join"), none.clone(), Some(&ben.access_token));
    assert_eq!((s, v["code"].as_str()), (403, Some("jam_denied")));
    let (_, v) = call(&t, Method::Get, &at("/ops"), none.clone(), Some(&host.access_token));
    assert_eq!(v["ops"][0]["op"]["op"], "join");

    // The host is around: no takeover.
    assert_eq!(call(&t, Method::Post, &at("/claim"), none.clone(), Some(&ana.access_token)).1["code"], "host_online");
    // The host's app is gone for a while.
    t.h.rt.advance(glyph_protocol::jam::HOST_TIMEOUT_MS + 1);
    assert_eq!(call(&t, Method::Get, &at("?rev=0"), none.clone(), Some(&ana.access_token)).1["host_online"], false);
    assert_eq!(call(&t, Method::Post, &at("/claim"), none.clone(), Some(&ben.access_token)).0, 403);
    t.h.rt.advance(glyph_protocol::jam::HANDOVER_MS);
    let (s, v) = call(&t, Method::Post, &at("/claim"), none.clone(), Some(&ana.access_token));
    assert_eq!((s, v["host"].as_str(), v["host_online"].as_bool()), (200, Some("jam_a2"), Some(true)), "{v}");
    assert_eq!(v["members"][0], serde_json::json!({"handle": "jam_a2", "host": true}));
    // The old host is a guest now; the new one runs the jam.
    let (s, v) = call(&t, Method::Get, &at("/ops"), none.clone(), Some(&host.access_token));
    assert_eq!((s, v["code"].as_str()), (403, Some("not_jam_host")));
    assert_eq!(call(&t, Method::Get, &at("?rev=0"), none.clone(), Some(&host.access_token)).0, 200);
    assert_eq!(call(&t, Method::Post, &at("/state"), serde_json::json!({"code": code, "host": "x"}), Some(&ana.access_token)).0, 200);
}

/// Records what the server pushes.
#[derive(Default)]
struct RecPush(std::sync::Mutex<Vec<(String, jam::To, Option<String>, Option<u16>)>>);

#[async_trait::async_trait]
impl jam::JamPush for RecPush {
    async fn send(&self, code: &str, to: jam::To, msg: Option<&str>, close: Option<u16>) {
        self.0.lock().unwrap().push((code.to_string(), to, msg.map(String::from), close));
    }
}

impl RecPush {
    fn take(&self) -> Vec<(String, jam::To, Option<String>, Option<u16>)> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

/// A push room that also keeps the devices' playback states.
#[derive(Default)]
struct StatePush {
    states: std::sync::Mutex<std::collections::HashMap<String, glyph_protocol::playback::State>>,
    delivered: std::sync::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl jam::JamPush for StatePush {
    async fn send(&self, _code: &str, _to: jam::To, _msg: Option<&str>, _close: Option<u16>) {}

    async fn send_delivered(&self, _code: &str, _to: jam::To, msg: &str) -> bool {
        self.delivered.lock().unwrap().push(msg.to_string());
        true
    }

    async fn playback_states(&self, _scope: &str, device: &str, report: Option<&glyph_protocol::playback::State>) -> Option<Vec<(String, glyph_protocol::playback::State)>> {
        let mut states = self.states.lock().unwrap();
        if let Some(state) = report {
            states.insert(device.to_string(), state.clone());
        }
        Some(states.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    }
}

/// `GET /live` as a WebSocket upgrade: (status, relay header, error code).
fn live(t: &T, code: &str, token: &str, upgrade: bool) -> (u16, Option<String>, Option<String>) {
    let mut headers = vec![("authorization".to_string(), format!("Bearer {token}"))];
    if upgrade {
        headers.push(("upgrade".to_string(), "websocket".to_string()));
    }
    let r = block_on(t.s.handle(Request::new(Method::Get, &format!("/v1/jam/{code}/live"), headers, vec![], Some("1.2.3.4".into()))));
    let relay = r.headers.iter().find(|(k, _)| k == jam::LIVE_HEADER).map(|(_, v)| v.clone());
    let v: serde_json::Value = serde_json::from_slice(r.bytes().unwrap_or_default()).unwrap_or_default();
    (r.status, relay, v["code"].as_str().map(String::from))
}

#[test]
fn jam_pushes_once_someone_listens() {
    use glyph_protocol::jam::{Live, LIVE_CLOSE_AGAIN, LIVE_CLOSE_ENDED, LIVE_CLOSE_REMOVED};
    let none = serde_json::Value::Null;
    // Without a relay there is no /live: the apps long poll.
    let t = setup();
    t.s.update_config(|c| c.rate_limit_per_min = 1000);
    let (host, _, _) = sign_up(&t, "live_h0");
    let (_, v) = call(&t, Method::Post, "/v1/jam", none.clone(), Some(&host.access_token));
    let code = v["code"].as_str().unwrap().to_string();
    assert_eq!(live(&t, &code, &host.access_token, true), (404, None, Some("jam_push_off".into())));

    let push = Arc::new(RecPush::default());
    let t = setup_with(Some(push.clone()));
    t.s.update_config(|c| c.rate_limit_per_min = 1000);
    let (host, _, _) = sign_up(&t, "live_h");
    let (ana, _, _) = sign_up(&t, "live_a");
    let (ben, _, _) = sign_up(&t, "live_b");
    let (_, v) = call(&t, Method::Post, "/v1/jam", none.clone(), Some(&host.access_token));
    let code = v["code"].as_str().unwrap().to_string();
    let at = |p: &str| format!("/v1/jam/{code}{p}");
    assert_eq!(call(&t, Method::Post, &at("/join"), none.clone(), Some(&ana.access_token)).0, 200);
    // Nobody connected yet: no push spent.
    assert!(push.take().is_empty());

    // Only members, and only as a WebSocket.
    assert_eq!(live(&t, &code, &ben.access_token, true).0, 403);
    assert_eq!(live(&t, &code, &ana.access_token, false).0, 426);
    assert_eq!(live(&t, &code, &ana.access_token, true), (200, Some("guest live_a".into()), None));
    assert_eq!(live(&t, &code, &host.access_token, true), (200, Some("host live_h".into()), None));

    // A publish reaches the guests, as GET would answer it.
    let state = serde_json::json!({"code": code, "host": "live_h", "members": [{"handle": "live_a"}]});
    assert_eq!(call(&t, Method::Post, &at("/state"), state, Some(&host.access_token)).0, 200);
    let sent = push.take();
    assert_eq!(sent.len(), 1);
    assert_eq!((sent[0].0.as_str(), &sent[0].1, sent[0].3), (code.as_str(), &jam::To::Guests, None));
    match serde_json::from_str::<Live>(sent[0].2.as_deref().unwrap()).unwrap() {
        Live::State { state } => {
            assert_eq!((state.rev, state.host.as_str(), state.host_online), (2, "live_h", true));
            assert_eq!(state.link, Some(format!("{ORIGIN}/jam/{code}")));
            assert_eq!(state.server_ms, t.h.rt.now_ms());
        }
        other => panic!("{other:?}"),
    }

    // Requests ring the host, who picks them up without waiting.
    assert_eq!(call(&t, Method::Post, &at("/op"), serde_json::json!({"op": "react", "reaction": "fire"}), Some(&ana.access_token)).0, 200);
    let sent = push.take();
    assert_eq!((&sent[0].1, sent[0].2.as_deref()), (&jam::To::Host, Some(r#"{"t":"ops"}"#)));
    // Ana's join from the start is still waiting too.
    let (s, v) = call(&t, Method::Get, &at("/ops?wait=0"), none.clone(), Some(&host.access_token));
    assert_eq!((s, v["ops"].as_array().map(Vec::len)), (200, Some(2)));
    let (_, v) = call(&t, Method::Get, &at("/ops?wait=0"), none.clone(), Some(&host.access_token));
    assert_eq!(v["ops"].as_array().map(Vec::len), Some(0));

    // Removed members are cut off.
    assert_eq!(call(&t, Method::Post, &at("/kick"), serde_json::json!({"handle": "live_a"}), Some(&host.access_token)).0, 200);
    let sent = push.take();
    assert_eq!((&sent[0].1, sent[0].3), (&jam::To::Member("live_a".into()), Some(LIVE_CLOSE_REMOVED)));

    // A takeover sends everyone to connect again.
    assert_eq!(call(&t, Method::Post, &at("/join"), none.clone(), Some(&ben.access_token)).0, 200);
    push.take();
    t.h.rt.advance(glyph_protocol::jam::HANDOVER_MS + 1);
    let fresh = call(&t, Method::Post, "/v1/account/token/refresh", serde_json::json!({"refresh_token": ben.refresh_token}), None).1;
    let ben_tok = fresh["access_token"].as_str().unwrap().to_string();
    assert_eq!(call(&t, Method::Post, &at("/claim"), none.clone(), Some(&ben_tok)).0, 200);
    let sent = push.take();
    assert_eq!((&sent[0].1, sent[0].3), (&jam::To::All, Some(LIVE_CLOSE_AGAIN)));
    assert_eq!(live(&t, &code, &ben_tok, true).1, Some("host live_b".into()));

    // Ending closes every socket.
    assert_eq!(call(&t, Method::Delete, &at(""), none, Some(&ben_tok)).0, 200);
    let sent = push.take();
    assert_eq!((&sent[0].1, sent[0].3), (&jam::To::All, Some(LIVE_CLOSE_ENDED)));

    // Push budget exhaustion sends one Fallback then stops pushing.
    let push_b = Arc::new(RecPush::default());
    let tb = setup_with(Some(push_b.clone()));
    tb.s.update_config(|c| c.rate_limit_per_min = 1000);
    let (host_b, _, _) = sign_up(&tb, "budget_h");
    let (_, vb) = call(&tb, Method::Post, "/v1/jam", serde_json::Value::Null, Some(&host_b.access_token));
    let code_b = vb["code"].as_str().unwrap().to_string();
    assert_eq!(live(&tb, &code_b, &host_b.access_token, true).0, 200);
    let key = format!("jamdo:{}", tb.h.rt.now_ms() / (24 * 3600 * 1000));
    block_on(async {
        for _ in 1..jam::PUSH_BUDGET {
            tb.h.svc.limiter.check(&key, jam::PUSH_BUDGET, 86_400).await;
        }
    });
    assert_eq!(live(&tb, &code_b, &host_b.access_token, true).2, Some("jam_push_busy".into()));
    let state = serde_json::json!({"code": code_b, "host": "budget_h"});
    for _ in 0..3 {
        assert_eq!(call(&tb, Method::Post, &format!("/v1/jam/{code_b}/state"), state.clone(), Some(&host_b.access_token)).0, 200);
    }
    let sent_b = push_b.take();
    assert_eq!(sent_b.len(), 1);
    assert_eq!(serde_json::from_str::<Live>(sent_b[0].2.as_deref().unwrap()).unwrap(), Live::Fallback);

    // Position updates (/now) are host-only and emit small Live::Now pushes.
    let push_n = Arc::new(RecPush::default());
    let tn = setup_with(Some(push_n.clone()));
    tn.s.update_config(|c| c.rate_limit_per_min = 1000);
    let (nh, _, _) = sign_up(&tn, "now_h");
    let (na, _, _) = sign_up(&tn, "now_a");
    let (_, vn) = call(&tn, Method::Post, "/v1/jam", serde_json::Value::Null, Some(&nh.access_token));
    let nc = vn["code"].as_str().unwrap().to_string();
    let nat = |p: &str| format!("/v1/jam/{nc}{p}");
    assert_eq!(call(&tn, Method::Post, &nat("/join"), serde_json::Value::Null, Some(&na.access_token)).0, 200);
    assert_eq!(live(&tn, &nc, &na.access_token, true).0, 200);
    let song = serde_json::json!({"id": "7", "source": "audius", "title": "Song", "artist": "Band", "duration_ms": 200000});
    let nstate = serde_json::json!({"code": nc, "host": "now_h", "members": [{"handle": "now_a"}], "queue": [{"id": "audius:7", "track": song, "by": "now_a"}],
        "now": {"track": song, "position_ms": 1000, "playing": true, "at_ms": tn.h.rt.now_ms()}});
    assert_eq!(call(&tn, Method::Post, &nat("/state"), nstate.clone(), Some(&nh.access_token)).1["rev"], 2);
    push_n.take();
    let moved = serde_json::json!({"track": song, "position_ms": 90000, "playing": true, "at_ms": tn.h.rt.now_ms()});
    assert_eq!(call(&tn, Method::Post, &nat("/now"), moved.clone(), Some(&na.access_token)).0, 403);
    let (s, v) = call(&tn, Method::Post, &nat("/now"), moved, Some(&nh.access_token));
    assert_eq!((s, v["rev"].as_u64()), (200, Some(3)), "{v}");
    let sent_n = push_n.take();
    assert_eq!(&sent_n[0].1, &jam::To::Guests);
    match serde_json::from_str::<Live>(sent_n[0].2.as_deref().unwrap()).unwrap() {
        Live::Now { rev, now, .. } => assert_eq!((rev, now.position_ms), (3, 90000)),
        other => panic!("{other:?}"),
    }
    let (_, v) = call(&tn, Method::Get, &nat("?rev=2"), serde_json::Value::Null, Some(&na.access_token));
    assert_eq!((v["rev"].as_u64(), v["now"]["position_ms"].as_u64(), v["queue"][0]["id"].as_str()), (Some(3), Some(90000), Some("audius:7")));
    assert_eq!(call(&tn, Method::Post, &nat("/state"), nstate, Some(&nh.access_token)).1["rev"], 4);
    let (_, v) = call(&tn, Method::Get, &nat("?rev=3"), serde_json::Value::Null, Some(&na.access_token));
    assert_eq!((v["rev"].as_u64(), v["now"]["position_ms"].as_u64()), (Some(4), Some(1000)));
}

#[test]
fn jam_idle_host_and_guest_timeouts() {
    use glyph_protocol::jam::{HANDOVER_MS, IDLE_TIMEOUT_MS, LIVE_CLOSE_ENDED, LIVE_CLOSE_REMOVED};
    let song = serde_json::json!({"id": "7", "source": "audius", "title": "Song", "artist": "Band", "duration_ms": 200000});
    let playing = serde_json::json!({"track": song, "position_ms": 0, "playing": true});
    {
        let t = setup();
        let (host, _, _) = sign_up(&t, "timer_host");
        let (guest, _, _) = sign_up(&t, "timer_guest");
        let none = serde_json::Value::Null;
        let host_token = Some(host.access_token.as_str());
        let guest_token = Some(guest.access_token.as_str());
        let start = || call(&t, Method::Post, "/v1/jam", none.clone(), host_token).1["code"].as_str().unwrap().to_owned();
        let code = start();
        let at = |p: &str| format!("/v1/jam/{code}{p}");
        let half = 15 * MIN / 2;
        t.h.rt.advance(half);
        assert_eq!(call(&t, Method::Post, &at("/now"), playing.clone(), host_token).0, 200);
        t.h.rt.advance(half - 1);
        assert_eq!(call(&t, Method::Get, &at("/ops?wait=0"), none.clone(), host_token).0, 200);
        t.h.rt.advance(1);
        assert_eq!(call(&t, Method::Post, &at("/join"), none.clone(), guest_token).1["code"], "jam_ended");

        let code = start();
        let at = |p: &str| format!("/v1/jam/{code}{p}");
        t.h.rt.advance(half);
        assert_eq!(call(&t, Method::Post, &at("/join"), none.clone(), guest_token).0, 200);
        assert_eq!(call(&t, Method::Get, &at("/ops?wait=0"), none.clone(), host_token).0, 200);
        t.h.rt.advance(half);
        assert_eq!(call(&t, Method::Post, &at("/now"), playing.clone(), host_token).0, 200);
        let paused = serde_json::json!({"track": song, "position_ms": 1000, "playing": false});
        for _ in 0..2 {
            assert_eq!(call(&t, Method::Get, &at("/time"), none.clone(), guest_token).0, 200);
            t.h.rt.advance(half);
            assert_eq!(call(&t, Method::Post, &at("/now"), paused.clone(), host_token).0, 200);
        }
        assert_eq!(call(&t, Method::Get, &at("/time"), none.clone(), guest_token).0, 200);
        t.h.rt.advance(half);
        assert_eq!(call(&t, Method::Post, &at("/now"), playing.clone(), host_token).1["code"], "jam_ended");
    }
    {
        let none = serde_json::Value::Null;
        let push = Arc::new(RecPush::default());
        let t = setup_with(Some(push.clone()));
        t.s.update_config(|c| c.rate_limit_per_min = 1000);
        let (host, _, _) = sign_up(&t, "idle_h");
        let (ana, _, _) = sign_up(&t, "idle_a");
        let (_, v) = call(&t, Method::Post, "/v1/jam", none.clone(), Some(&host.access_token));
        let code = v["code"].as_str().unwrap().to_string();
        let at = |p: &str| format!("/v1/jam/{code}{p}");
        assert_eq!(live(&t, &code, &host.access_token, true).0, 200);
        assert_eq!(call(&t, Method::Post, &at("/join"), none.clone(), Some(&ana.access_token)).0, 200);
        push.take();
        t.h.rt.advance(IDLE_TIMEOUT_MS - 1);
        assert_eq!(call(&t, Method::Get, &at("?rev=0"), none.clone(), Some(&ana.access_token)).0, 200);
        t.h.rt.advance(1);
        let (s, v) = call(&t, Method::Get, &at("?rev=0"), none, Some(&host.access_token));
        assert_eq!((s, v["code"].as_str()), (404, Some("jam_ended")));
        let sent = push.take();
        assert!(sent.iter().any(|(_, to, _, close)| to == &jam::To::All && *close == Some(LIVE_CLOSE_ENDED)));
        assert_eq!(block_on(t.s.handle(Request::new(Method::Get, &format!("/jam/{code}"), vec![], vec![], None))).status, 404);
        let admin = block_on(t.s.accounts.as_ref().unwrap().admin_jams(t.h.rt.now_ms())).unwrap();
        assert!(admin.jams.is_empty());
    }
    {
        let none = serde_json::Value::Null;
        let push = Arc::new(RecPush::default());
        let t = setup_with(Some(push.clone()));
        t.s.update_config(|c| c.rate_limit_per_min = 1000);
        let (host, _, _) = sign_up(&t, "idle_h2");
        let (ana, _, _) = sign_up(&t, "idle_a2");
        let (ben, _, _) = sign_up(&t, "idle_b2");
        let (_, v) = call(&t, Method::Post, "/v1/jam", none.clone(), Some(&host.access_token));
        let code = v["code"].as_str().unwrap().to_string();
        let at = |p: &str| format!("/v1/jam/{code}{p}");
        assert_eq!(live(&t, &code, &host.access_token, true).0, 200);
        assert_eq!(call(&t, Method::Post, &at("/join"), none.clone(), Some(&ana.access_token)).0, 200);
        assert_eq!(call(&t, Method::Post, &at("/join"), none.clone(), Some(&ben.access_token)).0, 200);
        assert_eq!(call(&t, Method::Get, &at("/ops?wait=0"), none.clone(), Some(&host.access_token)).0, 200);
        push.take();

        let step = 3 * 60 * 1000;
        for _ in 0..3 {
            t.h.rt.advance(step);
            assert_eq!(call(&t, Method::Get, &at("/ops?wait=0"), none.clone(), Some(&host.access_token)).0, 200);
            assert_eq!(call(&t, Method::Get, &at("/time"), none.clone(), Some(&ana.access_token)).0, 200);
        }
        assert_eq!(call(&t, Method::Get, &at("/ops?wait=0"), none.clone(), Some(&host.access_token)).1["ops"].as_array().unwrap().len(), 0);
        push.take();

        t.h.rt.advance(60 * 1000 + 1);
        let (s, v) = call(&t, Method::Get, &at("/ops?wait=0"), none.clone(), Some(&host.access_token));
        assert_eq!(s, 200);
        let ops = v["ops"].as_array().unwrap();
        assert_eq!(ops.len(), 1, "{v}");
        assert_eq!((ops[0]["from"].as_str(), ops[0]["op"]["op"].as_str()), (Some("idle_b2"), Some("leave")));
        let sent = push.take();
        assert!(sent.iter().any(|(_, to, _, close)| to == &jam::To::Member("idle_b2".into()) && *close == Some(LIVE_CLOSE_REMOVED)));

        let (s, v) = call(&t, Method::Get, &at("?rev=0"), none.clone(), Some(&ben.access_token));
        assert_eq!((s, v["code"].as_str()), (403, Some("not_in_jam")));
        assert_eq!(call(&t, Method::Get, &at("?rev=0"), none.clone(), Some(&ana.access_token)).0, 200);
        assert_eq!(call(&t, Method::Post, &at("/join"), none.clone(), Some(&ben.access_token)).0, 200);

        assert_eq!(call(&t, Method::Post, &at("/now"), playing, Some(&host.access_token)).0, 200);
        t.h.rt.advance(HANDOVER_MS + 1);
        let fresh = call(&t, Method::Post, "/v1/account/token/refresh", serde_json::json!({"refresh_token": ana.refresh_token}), None).1;
        let ana_tok = fresh["access_token"].as_str().unwrap().to_string();
        assert_eq!(call(&t, Method::Post, &at("/claim"), none.clone(), Some(&ana_tok)).0, 200);
        t.h.rt.advance(IDLE_TIMEOUT_MS - HANDOVER_MS);
        let fresh_h = call(&t, Method::Post, "/v1/account/token/refresh", serde_json::json!({"refresh_token": host.refresh_token}), None).1;
        let host_tok = fresh_h["access_token"].as_str().unwrap().to_string();
        let (s, v) = call(&t, Method::Get, &at("?rev=0"), none, Some(&host_tok));
        assert_eq!((s, v["code"].as_str()), (403, Some("not_in_jam")));
    }
}

#[test]
fn mcp_sessions_claim_rename_and_revoke() {
    let t = setup();
    let (s, _, _) = sign_up(&t, "mcpuser");

    // 1. Named manual MCP token creates a tracked session.
    let (st, tok) = call(&t, Method::Post, "/v1/mcp/token", serde_json::json!({"name": "Cursor Work"}), Some(&s.access_token));
    assert_eq!(st, 200, "{tok}");
    let manual_token = tok["token"].as_str().unwrap().to_string();
    let manual_sid = tok["session_id"].as_str().unwrap().to_string();

    // 2. OAuth register + authorize + /v1/mcp/oauth/claim + approve + token exchange.
    let (st, reg) = call(
        &t,
        Method::Post,
        "/oauth/register",
        serde_json::json!({"client_name": "Claude", "redirect_uris": ["https://claude.ai/api/mcp/auth_callback"]}),
        None,
    );
    assert_eq!(st, 201, "{reg}");
    let client_id = reg["client_id"].as_str().unwrap().to_string();
    let verifier = "test-verifier-1234567890-abcdef";
    let challenge = b64(&Sha256::digest(verifier.as_bytes()));
    let auth_url = format!(
        "/oauth/authorize?client_id={}&redirect_uri={}&response_type=code&code_challenge={}&code_challenge_method=S256",
        client_id,
        url::form_urlencoded::byte_serialize(b"https://claude.ai/api/mcp/auth_callback").collect::<String>(),
        challenge
    );
    let auth_res = block_on(t.s.handle(Request::new(Method::Get, &auth_url, vec![], vec![], Some("1.2.3.4".into()))));
    assert_eq!(auth_res.status, 200);
    let html = String::from_utf8(auth_res.bytes().unwrap_or_default().to_vec()).unwrap();
    let marker = "#mcp-connect=";
    let start = html.find(marker).expect("missing #mcp-connect link") + marker.len();
    let auth_id: String = html[start..].chars().take_while(|c| c.is_ascii_hexdigit()).collect();

    let (st, approval) = call(&t, Method::Post, "/v1/mcp/oauth/claim", serde_json::json!({"id": auth_id}), Some(&s.access_token));
    assert_eq!((st, approval["client"].as_str()), (200, Some("Claude")));
    let (st, _) = call(&t, Method::Post, "/v1/mcp/approve", serde_json::json!({"id": auth_id, "allow": true}), Some(&s.access_token));
    assert_eq!(st, 200);
    // An approved request cannot be moved to another account afterwards.
    let (victim, _, _) = sign_up(&t, "mcpvictim");
    let _ = victim;
    let (st, _) = call(&t, Method::Post, "/oauth/authorize/start", serde_json::json!({"id": auth_id, "handle": "mcpvictim"}), None);
    assert_eq!(st, 404);
    let (st, polled) = call(&t, Method::Get, &format!("/oauth/authorize/poll?id={auth_id}"), serde_json::Value::Null, None);
    assert_eq!((st, polled["status"].as_str()), (200, Some("allowed")));
    let redir = url::Url::parse(polled["redirect"].as_str().unwrap()).unwrap();
    let code = redir.query_pairs().find(|(k, _)| k == "code").unwrap().1.into_owned();

    let form_body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("code", &code)
        .append_pair("redirect_uri", "https://claude.ai/api/mcp/auth_callback")
        .append_pair("client_id", &client_id)
        .append_pair("code_verifier", verifier)
        .finish()
        .into_bytes();
    let tok_res = block_on(t.s.handle(Request::new(Method::Post, "/oauth/token", vec![], form_body, Some("1.2.3.4".into()))));
    assert_eq!(tok_res.status, 200);
    let tok_json: serde_json::Value = serde_json::from_slice(tok_res.bytes().unwrap_or_default()).unwrap();
    let oauth_access = tok_json["access_token"].as_str().unwrap().to_string();
    let oauth_refresh = tok_json["refresh_token"].as_str().unwrap().to_string();

    // 3. Using an MCP token updates last_used_at and list returns both sessions with site.
    let (st, ping) = call(&t, Method::Post, "/mcp", serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}), Some(&manual_token));
    assert_eq!((st, ping["jsonrpc"].as_str()), (200, Some("2.0")));
    let (st, list) = call(&t, Method::Get, "/v1/mcp/sessions", serde_json::Value::Null, Some(&s.access_token));
    assert_eq!(st, 200);
    let sessions = list.as_array().unwrap();
    assert_eq!(sessions.len(), 2, "{list}");
    let oauth_row = sessions.iter().find(|x| x["kind"] == "oauth").unwrap();
    let oauth_sid = oauth_row["id"].as_str().unwrap().to_string();
    assert_eq!(oauth_row["site"].as_str(), Some("claude.ai"));

    // 4. Rename session.
    let (st, renamed) = call(&t, Method::Patch, &format!("/v1/mcp/sessions/{oauth_sid}"), serde_json::json!({"name": "Claude Desktop"}), Some(&s.access_token));
    assert_eq!((st, renamed["name"].as_str()), (200, Some("Claude Desktop")));

    // 5. Revoke OAuth session -> invalidates bearer token and refresh token immediately.
    let (st, _) = call(&t, Method::Delete, &format!("/v1/mcp/sessions/{oauth_sid}"), serde_json::Value::Null, Some(&s.access_token));
    assert_eq!(st, 200);
    let (st, _) = call(&t, Method::Post, "/mcp", serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}), Some(&oauth_access));
    assert_eq!(st, 401);
    let refresh_body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "refresh_token")
        .append_pair("refresh_token", &oauth_refresh)
        .finish()
        .into_bytes();
    let ref_res = block_on(t.s.handle(Request::new(Method::Post, "/oauth/token", vec![], refresh_body, Some("1.2.3.4".into()))));
    assert_eq!(ref_res.status, 400);

    // 6. Revoke manual token session as well.
    let (st, _) = call(&t, Method::Delete, &format!("/v1/mcp/sessions/{manual_sid}"), serde_json::Value::Null, Some(&s.access_token));
    assert_eq!(st, 200);
    let (st, _) = call(&t, Method::Post, "/mcp", serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}), Some(&manual_token));
    assert_eq!(st, 401);
}

#[test]
fn glyph_id_identity_scope_and_service_list() {
    crate::site::set_browser_public(true); // the catalog lists Glyph Browser only while it is shown
    let t = setup();
    let (s, _, _) = sign_up(&t, "glyphid");

    // The public catalog names the first-party products and services.
    let (st, catalog) = call(&t, Method::Get, "/v1/services", serde_json::Value::Null, None);
    assert_eq!(st, 200, "{catalog}");
    let names: Vec<&str> = catalog["services"].as_array().unwrap().iter().filter_map(|s| s["id"].as_str()).collect();
    assert!(names.contains(&"music") && names.contains(&"browser") && names.contains(&"web") && names.contains(&"id") && names.contains(&"ai"), "{catalog}");
    assert!(catalog["services"].as_array().unwrap().iter().any(|s| s["id"] == "browser" && s["kind"] == "product"));
    assert!(catalog["scopes"].as_array().unwrap().iter().any(|s| s["id"] == "identity"));

    // A third-party app registers for the identity scope only.
    let (st, reg) = call(
        &t,
        Method::Post,
        "/oauth/register",
        serde_json::json!({"client_name": "Example App", "redirect_uris": ["https://example.app/cb"], "scope": "identity"}),
        None,
    );
    assert_eq!((st, reg["scope"].as_str()), (201, Some("identity")), "{reg}");
    let client_id = reg["client_id"].as_str().unwrap().to_string();
    let verifier = "glyph-id-verifier-1234567890-abcdef";
    let challenge = b64(&Sha256::digest(verifier.as_bytes()));
    let auth_url = format!(
        "/oauth/authorize?client_id={client_id}&redirect_uri=https%3A%2F%2Fexample.app%2Fcb&response_type=code&code_challenge={challenge}&code_challenge_method=S256&scope=identity"
    );
    let auth_res = block_on(t.s.handle(Request::new(Method::Get, &auth_url, vec![("host".into(), "api.glyph.my".into())], vec![], Some("1.2.3.4".into()))));
    assert_eq!(auth_res.status, 200);
    let html = String::from_utf8(auth_res.bytes().unwrap_or_default().to_vec()).unwrap();
    assert!(html.contains("Your Glyph ID"), "permission page must explain the scope");
    assert!(html.contains("https://id.glyph.my/#oauth="), "authorize page must offer Approve in Glyph ID");
    assert!(html.contains("#mcp-connect="), "authorize page must keep backwards-compatible Glyph Web link");
    let (st_oidc, oidc) = call(&t, Method::Get, "/.well-known/openid-configuration", serde_json::Value::Null, None);
    assert_eq!(st_oidc, 200, "{oidc}");
    assert!(oidc["authorization_endpoint"].as_str().unwrap_or("").ends_with("/oauth/authorize"));
    assert!(oidc["userinfo_endpoint"].as_str().unwrap_or("").ends_with("/oauth/userinfo"));
    let docs_oauth = block_on(t.s.handle(Request::new(Method::Get, "/.well-known/oauth-protected-resource", vec![("host".into(), "docs.glyph.my".into())], vec![], Some("1.2.3.4".into()))));
    assert_ne!(docs_oauth.status, 200, "public docs MCP host must not advertise account OAuth");
    let marker = "#oauth=";
    let at = html.find(marker).expect("missing approval link") + marker.len();
    let auth_id: String = html[at..].chars().take_while(|c| c.is_ascii_hexdigit()).collect();
    let (st, approval) = call(&t, Method::Post, "/v1/mcp/oauth/claim", serde_json::json!({"id": auth_id}), Some(&s.access_token));
    assert_eq!((st, approval["client"].as_str()), (200, Some("Example App")));
    assert_eq!(approval["scopes"], serde_json::json!(["identity"]));
    assert_eq!(call(&t, Method::Post, "/v1/mcp/approve", serde_json::json!({"id": auth_id, "allow": true}), Some(&s.access_token)).0, 200);
    let (_, polled) = call(&t, Method::Get, &format!("/oauth/authorize/poll?id={auth_id}"), serde_json::Value::Null, None);
    let redir = url::Url::parse(polled["redirect"].as_str().unwrap()).unwrap();
    let code = redir.query_pairs().find(|(k, _)| k == "code").unwrap().1.into_owned();
    let form_body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("code", &code)
        .append_pair("redirect_uri", "https://example.app/cb")
        .append_pair("client_id", &client_id)
        .append_pair("code_verifier", verifier)
        .finish()
        .into_bytes();
    let tok_res = block_on(t.s.handle(Request::new(Method::Post, "/oauth/token", vec![], form_body, Some("1.2.3.4".into()))));
    assert_eq!(tok_res.status, 200);
    let tok: serde_json::Value = serde_json::from_slice(tok_res.bytes().unwrap_or_default()).unwrap();
    assert_eq!(tok["scope"].as_str(), Some("identity"));
    let access = tok["access_token"].as_str().unwrap().to_string();

    // userinfo identifies the account without revealing the account id.
    let (st, me) = call(&t, Method::Get, "/oauth/userinfo", serde_json::Value::Null, Some(&access));
    assert_eq!(st, 200, "{me}");
    assert_eq!(me["preferred_username"].as_str(), Some("glyphid"));
    assert_eq!(me["scope"].as_str(), Some("identity"));
    let sub = me["sub"].as_str().unwrap();
    assert_eq!(sub.len(), 64);
    assert!(!sub.contains(&s.account.id), "the subject must not expose the account id");

    // identity alone cannot drive the AI relay.
    assert_eq!(call(&t, Method::Post, "/mcp", serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}), Some(&access)).0, 401);

    // The account page lists the grant with its scope.
    let (st, list) = call(&t, Method::Get, "/v1/account/services", serde_json::Value::Null, Some(&s.access_token));
    assert_eq!(st, 200, "{list}");
    let row = list.as_array().unwrap().iter().find(|x| x["client_id"] == client_id).expect("grant missing");
    assert_eq!(row["scopes"][0], "identity");
    let sid = row["id"].as_str().unwrap().to_string();

    // Revoking the grant kills the token and clears the row.
    let revoke = url::form_urlencoded::Serializer::new(String::new()).append_pair("token", &access).finish().into_bytes();
    let rev = block_on(t.s.handle(Request::new(Method::Post, "/oauth/revoke", vec![], revoke, Some("1.2.3.4".into()))));
    assert_eq!(rev.status, 200);
    assert_eq!(call(&t, Method::Get, "/oauth/userinfo", serde_json::Value::Null, Some(&access)).0, 401);
    let (_, list) = call(&t, Method::Get, "/v1/account/services", serde_json::Value::Null, Some(&s.access_token));
    assert!(!list.as_array().unwrap().iter().any(|x| x["id"] == sid.as_str()), "{list}");
}

#[test]
fn mcp_access_is_saved_merged_and_checked() {
    let t = setup();
    let (s, _, _) = sign_up(&t, "mcpaccess");

    // Nothing saved yet.
    let (st, v) = call(&t, Method::Get, "/v1/mcp/access", serde_json::Value::Null, Some(&s.access_token));
    assert_eq!((st, v["access"].is_null()), (200, true), "{v}");

    // A full save, then one that names only one area keeps the others.
    let (st, v) = call(&t, Method::Put, "/v1/mcp/access", serde_json::json!({"playback": "read", "library": "write", "plugins": "write"}), Some(&s.access_token));
    assert_eq!(st, 200, "{v}");
    let (st, v) = call(&t, Method::Put, "/v1/mcp/access", serde_json::json!({"library": "none", "stats": "write"}), Some(&s.access_token));
    assert_eq!(st, 200, "{v}");
    let (_, v) = call(&t, Method::Get, "/v1/mcp/access", serde_json::Value::Null, Some(&s.access_token));
    assert_eq!(v["access"]["library"], "none");
    assert_eq!(v["access"]["plugins"], "write");
    assert_eq!(v["access"]["playback"], "read");
    // Stats has nothing to change: write counts as read.
    assert_eq!(v["access"]["stats"], "read");
    let (st, _) = call(&t, Method::Put, "/v1/mcp/access", serde_json::json!(["library"]), Some(&s.access_token));
    assert_eq!(st, 400);

    // The server refuses what the saved access does not allow, without asking an app.
    let (_, tok) = call(&t, Method::Post, "/v1/mcp/token", serde_json::Value::Null, Some(&s.access_token));
    let token = tok["token"].as_str().unwrap().to_string();
    let call_tool = |name: &str| {
        call(&t, Method::Post, "/mcp", serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": {}}}), Some(&token))
    };
    for tool in ["like", "pause"] {
        let (st, v) = call_tool(tool);
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["result"]["isError"], true, "{v}");
        assert!(v["result"]["content"][0]["text"].as_str().unwrap().contains("does not allow"), "{v}");
    }
}

#[test]
fn sync_quota_and_account_storage_limits() {
    {
        let t = setup();
        let (session, _, _) = sign_up(&t, "sync_quota");
        t.s.update_config(|c| c.rate_limit_per_min = 1);
        t.h.rt.advance(61_000);

        for _ in 0..40 {
            assert_eq!(call(&t, Method::Get, "/v1/sync/pull?since=0", serde_json::Value::Null, Some(&session.access_token)).0, 200);
        }
        for _ in 0..20 {
            let (st, body) = call(&t, Method::Get, "/v1/sync/pull?since=0", serde_json::Value::Null, Some(&session.access_token));
            assert_eq!((st, body["code"].as_str()), (429, Some("rate_limited")));
        }
        assert_eq!(call(&t, Method::Get, "/v1/account", serde_json::Value::Null, Some(&session.access_token)).0, 200);
        assert_ne!(call(&t, Method::Get, "/v1/sync/pull?since=0", serde_json::Value::Null, Some("forged")).0, 429);
        let (st, body) = call(&t, Method::Get, "/v1/sync/pull?since=0", serde_json::Value::Null, Some("forged"));
        assert_eq!((st, body["code"].as_str()), (429, Some("rate_limited")));
        t.h.rt.advance(61_000);
        assert_eq!(call(&t, Method::Get, "/v1/sync/pull?since=0", serde_json::Value::Null, Some(&session.access_token)).0, 200);
    }
    {
        let t = setup();
        t.s.update_config(|c| c.account_max_mb = 1);
        let (s, _, _) = sign_up(&t, "quota_user");
        let now = t.h.rt.now_ms();

        let (st, v) = call(&t, Method::Get, "/v1/account/storage", serde_json::Value::Null, Some(&s.access_token));
        assert_eq!((st, v["used_bytes"].as_u64(), v["limit_bytes"].as_u64()), (200, Some(0), Some(1_000_000)));

        let big = "x".repeat(300_000);
        for k in ["a", "b", "c"] {
            let it = item("note", k, Some(serde_json::json!({ "d": big })), now);
            assert_eq!(call(&t, Method::Post, "/v1/sync/push", serde_json::json!({ "items": [it] }), Some(&s.access_token)).0, 200);
        }
        let (_, v) = call(&t, Method::Get, "/v1/account/storage", serde_json::Value::Null, Some(&s.access_token));
        let used = v["used_bytes"].as_u64().unwrap();
        assert!(used > 900_000 && used < 1_000_000, "used={used}");

        let over = item("note", "d", Some(serde_json::json!({ "d": "y".repeat(200_000) })), now);
        let (st, v) = call(&t, Method::Post, "/v1/sync/push", serde_json::json!({ "items": [over.clone()] }), Some(&s.access_token));
        assert_eq!((st, v["code"].as_str()), (413, Some("account_full")));

        let del = SyncItem { kind: "note".into(), key: "c".into(), value: None, updated_at: now + 1, deleted: true, rev: 0 };
        assert_eq!(call(&t, Method::Post, "/v1/sync/push", serde_json::json!({ "items": [del] }), Some(&s.access_token)).0, 200);
        assert_eq!(call(&t, Method::Post, "/v1/sync/push", serde_json::json!({ "items": [over] }), Some(&s.access_token)).0, 200);

        let pic = {
            let img = ::image::DynamicImage::ImageRgba8(::image::RgbaImage::from_pixel(32, 32, ::image::Rgba([12, 34, 56, 255])));
            let mut out = std::io::Cursor::new(Vec::new());
            img.write_to(&mut out, ::image::ImageFormat::Png).unwrap();
            out.into_inner()
        };
        let sha = hex(&Sha256::digest(&pic));
        let bearer = vec![("authorization".to_string(), format!("Bearer {}", s.access_token))];
        assert_eq!(block_on(t.s.handle(Request::new(Method::Put, &format!("/v1/sync/covers/{sha}"), bearer, pic, None))).status, 200);
        let (_, after_cover) = call(&t, Method::Get, "/v1/account/storage", serde_json::Value::Null, Some(&s.access_token));
        assert!(after_cover["used_bytes"].as_u64().unwrap() > 800_000);
    }
}

fn collab_song(id: &str, title: &str) -> serde_json::Value {
    serde_json::json!({"id": id, "source": "audius", "title": title, "artist": "Band"})
}

/// The owner's synced playlist value and its revision.
fn synced_playlist(t: &T, token: &str, key: &str) -> (serde_json::Value, u64) {
    let (s, v) = call(t, Method::Get, "/v1/sync/pull?since=0", serde_json::Value::Null, Some(token));
    assert_eq!(s, 200, "{v}");
    let it = v["items"].as_array().unwrap().iter().find(|i| i["kind"] == "playlist" && i["key"] == key).expect("playlist item").clone();
    (it["value"].clone(), it["rev"].as_u64().unwrap())
}

#[test]
fn collab_invite_link_accept_edit_and_leave() {
    let t = setup();
    let (owner, _, _) = sign_up(&t, "cowner");
    let (friend, _, _) = sign_up(&t, "cfriend");
    let (stranger, _, _) = sign_up(&t, "cstranger");
    let now = t.h.rt.now_ms();
    let items = vec![item("playlist", "p1", Some(serde_json::json!({"name": "Road trip", "tracks": [collab_song("a1", "Alpha")], "public": true})), now)];
    assert_eq!(call(&t, Method::Post, "/v1/sync/push", serde_json::json!({"items": items}), Some(&owner.access_token)).0, 200);
    let (_, rev0) = synced_playlist(&t, &owner.access_token, "p1");

    // Nobody but the owner sees it before they are in.
    let (s, _) = call(&t, Method::Get, "/v1/collab/cowner/p1", serde_json::Value::Null, Some(&friend.access_token));
    assert_eq!(s, 404);
    // Only the owner makes the link; it is the same link every time.
    let (s, v) = call(&t, Method::Post, "/v1/collab/cowner/p1/invite", serde_json::json!({}), Some(&owner.access_token));
    assert_eq!(s, 200, "{v}");
    let code = v["code"].as_str().unwrap().to_string();
    assert!(code.len() >= 10);
    assert_eq!(v["url"], format!("{ORIGIN}/i/{code}"));
    let (_, again) = call(&t, Method::Post, "/v1/collab/cowner/p1/invite", serde_json::Value::Null, Some(&owner.access_token));
    assert_eq!(again["code"], code.as_str());
    let (_, own) = call(&t, Method::Get, "/v1/collab/cowner/p1", serde_json::Value::Null, Some(&owner.access_token));
    assert_eq!((own["role"].as_str(), own["link"].as_str().map(|l| l.ends_with(&code))), (Some("owner"), Some(true)));
    let (_, profile) = call(&t, Method::Get, "/v1/profile", serde_json::Value::Null, Some(&owner.access_token));
    assert_eq!(profile["collab"], serde_json::json!(["p1"]));

    // The page needs no sign-in.
    let page = block_on(t.s.handle(Request::new(Method::Get, &format!("/i/{code}"), vec![], vec![], None)));
    assert_eq!(page.status, 200);
    let html = String::from_utf8_lossy(page.bytes().unwrap()).to_string();
    assert!(html.contains("Road trip") && html.contains("cowner") && html.contains(&format!("glyph://invite/{code}")));
    let gone = block_on(t.s.handle(Request::new(Method::Get, "/i/nothingthere1", vec![], vec![], None)));
    assert_eq!(gone.status, 404);

    // Accept the link.
    let (s, v) = call(&t, Method::Get, &format!("/v1/collab/invites/{code}"), serde_json::Value::Null, Some(&friend.access_token));
    assert_eq!((s, v["name"].as_str(), v["songs"].as_u64(), v["direct"].as_bool()), (200, Some("Road trip"), Some(1), Some(false)));
    let (s, v) = call(&t, Method::Post, &format!("/v1/collab/invites/{code}"), serde_json::Value::Null, Some(&friend.access_token));
    assert_eq!((s, v["role"].as_str(), v["members"].as_u64()), (200, Some("member"), Some(1)), "{v}");
    let (s, _) = call(&t, Method::Post, &format!("/v1/collab/invites/{code}"), serde_json::Value::Null, Some(&owner.access_token));
    assert_eq!(s, 400);
    let (_, list) = call(&t, Method::Get, "/v1/collab", serde_json::Value::Null, Some(&friend.access_token));
    assert_eq!((list["playlists"].as_array().map(|a| a.len()), list["playlists"][0]["owner"]["handle"].as_str(), list["owned"].as_array().map(|a| a.len())), (Some(1), Some("cowner"), Some(0)));
    // A block suspends access even for an existing member with a known link.
    let block = "/v1/profiles/cfriend/block";
    assert_eq!(call(&t, Method::Put, block, serde_json::Value::Null, Some(&owner.access_token)).0, 200);
    assert_eq!(call(&t, Method::Get, "/v1/collab/cowner/p1", serde_json::Value::Null, Some(&friend.access_token)).0, 404);
    assert_eq!(call(&t, Method::Post, &format!("/v1/collab/invites/{code}"), serde_json::Value::Null, Some(&friend.access_token)).0, 404);
    assert_eq!(call(&t, Method::Get, "/v1/collab", serde_json::Value::Null, Some(&friend.access_token)).1["playlists"], serde_json::json!([]));
    assert_eq!(call(&t, Method::Delete, block, serde_json::Value::Null, Some(&owner.access_token)).0, 200);
    // The link stays open for others.
    let (s, _) = call(&t, Method::Get, &format!("/v1/collab/invites/{code}"), serde_json::Value::Null, Some(&stranger.access_token));
    assert_eq!(s, 200);

    // A member adds a song: written into the owner's synced copy.
    let friend_id = friend.account.id.clone();
    let (s, v) = call(&t, Method::Post, "/v1/collab/cowner/p1/edit", serde_json::json!({"add": [collab_song("b1", "Beta")]}), Some(&friend.access_token));
    assert_eq!(s, 200, "{v}");
    assert_eq!((v["tracks"].as_array().map(|a| a.len()), v["role"].as_str()), (Some(2), Some("member")));
    assert_eq!(v["added_by"]["audius:b1"], friend_id.as_str());
    assert_eq!(v["people"].as_array().map(|a| a.len()), Some(2));
    assert!(v["link"].is_null());
    let (synced, rev1) = synced_playlist(&t, &owner.access_token, "p1");
    assert!(rev1 > rev0);
    assert_eq!(synced["track_added_by"]["audius:b1"], friend_id.as_str());
    assert_eq!(synced["membership"]["audius:b1"]["present"], true);
    assert_eq!(synced["membership"]["audius:b1"]["device"], format!("u:{friend_id}").as_str());
    assert_eq!(synced["base"], serde_json::json!(["audius:a1"]));
    assert_eq!(synced["public"], true);
    assert!(synced["track_added_at"]["audius:b1"].as_u64().is_some());
    // Adding the same song again changes nothing.
    call(&t, Method::Post, "/v1/collab/cowner/p1/edit", serde_json::json!({"add": [collab_song("b1", "Beta")]}), Some(&friend.access_token));
    assert_eq!(synced_playlist(&t, &owner.access_token, "p1").1, rev1);

    // Removing it again.
    let (s, v) = call(&t, Method::Post, "/v1/collab/cowner/p1/edit", serde_json::json!({"remove": ["audius:b1"]}), Some(&friend.access_token));
    assert_eq!((s, v["tracks"].as_array().map(|a| a.len())), (200, Some(1)), "{v}");
    let (synced, _) = synced_playlist(&t, &owner.access_token, "p1");
    assert_eq!(synced["membership"]["audius:b1"]["present"], false);
    assert!(synced["track_added_by"].get("audius:b1").is_none());
    assert_eq!(synced["base"], serde_json::json!(["audius:a1", "audius:b1"]));

    // Shown on the owner's profile, the playlist names who edits it.
    assert_eq!(call(&t, Method::Patch, "/v1/profile", serde_json::json!({"public": true, "playlists": ["p1"]}), Some(&owner.access_token)).0, 200);
    let (s, v) = call(&t, Method::Get, "/v1/profiles/cowner/playlists/p1", serde_json::Value::Null, Some(&stranger.access_token));
    assert_eq!((s, v["members"][0]["handle"].as_str(), v["members"].as_array().map(|a| a.len())), (200, Some("cfriend"), Some(1)), "{v}");
    call(&t, Method::Post, "/v1/collab/cowner/p1/edit", serde_json::json!({"add": [collab_song("b3", "Beta 3")]}), Some(&friend.access_token));
    let (_, v) = call(&t, Method::Get, "/v1/profiles/cowner/playlists/p1", serde_json::Value::Null, Some(&stranger.access_token));
    assert_eq!((v["added_by"]["audius:b3"].as_str(), v["added_by"].get("audius:a1")), (Some("cfriend"), None), "{v}");
    let (status, guest) = call(&t, Method::Get, "/v1/profiles/cowner/playlists/p1", serde_json::Value::Null, None);
    assert_eq!(status, 200);
    assert_eq!(guest["tracks"], v["tracks"]);
    assert_eq!(guest["members"], serde_json::json!([]));
    assert_eq!(guest["added_by"], serde_json::json!({}));
    call(&t, Method::Post, "/v1/collab/cowner/p1/edit", serde_json::json!({"remove": ["audius:b3"]}), Some(&friend.access_token));

    // A member renames and reorders it too; a wrong order is ignored.
    call(&t, Method::Post, "/v1/collab/cowner/p1/edit", serde_json::json!({"add": [collab_song("b2", "Beta 2")]}), Some(&friend.access_token));
    let (s, v) = call(&t, Method::Post, "/v1/collab/cowner/p1/edit", serde_json::json!({"name": "  Road trip 2 ", "order": ["audius:b2", "audius:a1"]}), Some(&friend.access_token));
    assert_eq!((s, v["name"].as_str(), v["tracks"][0]["id"].as_str()), (200, Some("Road trip 2"), Some("b2")), "{v}");
    let (synced, _) = synced_playlist(&t, &owner.access_token, "p1");
    assert_eq!((synced["name"].as_str(), synced["base"].clone()), (Some("Road trip 2"), serde_json::json!(["audius:a1", "audius:b2"])));
    let (_, v) = call(&t, Method::Post, "/v1/collab/cowner/p1/edit", serde_json::json!({"name": " ", "order": ["audius:a1"]}), Some(&friend.access_token));
    assert_eq!((v["name"].as_str(), v["tracks"][0]["id"].as_str()), (Some("Road trip 2"), Some("b2")));
    call(&t, Method::Post, "/v1/collab/cowner/p1/edit", serde_json::json!({"remove": ["audius:b2"]}), Some(&friend.access_token));

    // Not a member: not found. A member does not invite.
    let (s, _) = call(&t, Method::Post, "/v1/collab/cowner/p1/edit", serde_json::json!({"add": [collab_song("c1", "Gamma")]}), Some(&stranger.access_token));
    assert_eq!(s, 404);
    let (s, _) = call(&t, Method::Post, "/v1/collab/cowner/p1/invite", serde_json::json!({}), Some(&friend.access_token));
    assert_eq!(s, 403);
    let (s, _) = call(&t, Method::Post, "/v1/collab/cowner/p1/edit", serde_json::json!({"add": [{"nope": 1}]}), Some(&friend.access_token));
    assert_eq!(s, 400);

    // Leaving; the link keeps the playlist shared until the owner revokes it.
    let (s, _) = call(&t, Method::Delete, "/v1/collab/cowner/p1/members/cfriend", serde_json::Value::Null, Some(&friend.access_token));
    assert_eq!(s, 200);
    let (s, _) = call(&t, Method::Get, "/v1/collab/cowner/p1", serde_json::Value::Null, Some(&friend.access_token));
    assert_eq!(s, 404);
    let (_, profile) = call(&t, Method::Get, "/v1/profile", serde_json::Value::Null, Some(&owner.access_token));
    assert_eq!(profile["collab"], serde_json::json!(["p1"]));
    let (s, _) = call(&t, Method::Delete, "/v1/collab/cowner/p1/invite", serde_json::Value::Null, Some(&owner.access_token));
    assert_eq!(s, 200);
    let (_, profile) = call(&t, Method::Get, "/v1/profile", serde_json::Value::Null, Some(&owner.access_token));
    assert_eq!(profile["collab"], serde_json::json!([]));
    let (s, _) = call(&t, Method::Get, &format!("/v1/collab/invites/{code}"), serde_json::Value::Null, Some(&stranger.access_token));
    assert_eq!(s, 404);

    // Direct invite: decline, accept, not-ready gate, owner removal, and account deletion cleanup.
    let td = setup();
    let (downer, _, _) = sign_up(&td, "downer");
    let (dfriend, _, _) = sign_up(&td, "dfriend");
    let (dother, _, _) = sign_up(&td, "dother");
    let dnow = td.h.rt.now_ms();
    let invite = |who: &str| call(&td, Method::Post, "/v1/collab/downer/p9/invite", serde_json::json!({"handle": who, "name": "Draft"}), Some(&downer.access_token));
    assert_eq!(invite("nobody_here").0, 404);
    assert_eq!(invite("downer").0, 400);
    assert_eq!(invite("dfriend").0, 200);
    assert_eq!(invite("dfriend").0, 200);
    let (_, list) = call(&td, Method::Get, "/v1/collab", serde_json::Value::Null, Some(&dfriend.access_token));
    assert_eq!(list["invites"].as_array().map(|a| a.len()), Some(1));
    assert_eq!((list["invites"][0]["direct"].as_bool(), list["invites"][0]["name"].as_str()), (Some(true), Some("Draft")));
    let dcode = list["invites"][0]["code"].as_str().unwrap().to_string();
    assert_eq!(call(&td, Method::Get, &format!("/v1/collab/invites/{dcode}"), serde_json::Value::Null, Some(&dother.access_token)).0, 404);
    assert_eq!(call(&td, Method::Delete, &format!("/v1/collab/invites/{dcode}"), serde_json::Value::Null, Some(&dother.access_token)).0, 404);
    assert_eq!(call(&td, Method::Delete, &format!("/v1/collab/invites/{dcode}"), serde_json::Value::Null, Some(&dfriend.access_token)).0, 200);
    assert_eq!(call(&td, Method::Get, "/v1/collab", serde_json::Value::Null, Some(&dfriend.access_token)).1["invites"].as_array().map(|a| a.len()), Some(0));

    assert_eq!(invite("dfriend").0, 200);
    let dcode = call(&td, Method::Get, "/v1/collab", serde_json::Value::Null, Some(&dfriend.access_token)).1["invites"][0]["code"].as_str().unwrap().to_string();
    let (s, v) = call(&td, Method::Post, &format!("/v1/collab/invites/{dcode}"), serde_json::Value::Null, Some(&dfriend.access_token));
    assert_eq!((s, v["name"].as_str(), v["role"].as_str()), (200, Some("Draft"), Some("member")), "{v}");
    assert_eq!(call(&td, Method::Get, &format!("/v1/collab/invites/{dcode}"), serde_json::Value::Null, Some(&dfriend.access_token)).0, 404);
    assert_eq!(invite("dfriend").0, 400);

    let (s, v) = call(&td, Method::Get, "/v1/collab/downer/p9", serde_json::Value::Null, Some(&dfriend.access_token));
    assert_eq!((s, v["ready"].as_bool(), v["tracks"].as_array().map(|a| a.len())), (200, Some(false), Some(0)), "{v}");
    let (s, v) = call(&td, Method::Post, "/v1/collab/downer/p9/edit", serde_json::json!({"add": [collab_song("a1", "Alpha")]}), Some(&dfriend.access_token));
    assert_eq!((s, v["code"].as_str()), (409, Some("not_ready")), "{v}");
    let items = vec![item("playlist", "p9", Some(serde_json::json!({"name": "Real name", "tracks": []})), dnow)];
    call(&td, Method::Post, "/v1/sync/push", serde_json::json!({"items": items}), Some(&downer.access_token));
    let (s, v) = call(&td, Method::Post, "/v1/collab/downer/p9/edit", serde_json::json!({"add": [collab_song("a1", "Alpha")]}), Some(&dfriend.access_token));
    assert_eq!((s, v["ready"].as_bool(), v["name"].as_str()), (200, Some(true), Some("Real name")), "{v}");

    assert_eq!(call(&td, Method::Delete, "/v1/collab/downer/p9/members/dother", serde_json::Value::Null, Some(&dfriend.access_token)).0, 403);
    assert_eq!(call(&td, Method::Delete, "/v1/collab/downer/p9/members/dfriend", serde_json::Value::Null, Some(&downer.access_token)).0, 200);
    assert_eq!(call(&td, Method::Delete, "/v1/collab/downer/p9/members/dfriend", serde_json::Value::Null, Some(&downer.access_token)).0, 404);
    assert_eq!(call(&td, Method::Get, "/v1/collab/downer/p9", serde_json::Value::Null, Some(&dfriend.access_token)).0, 404);

    assert_eq!(invite("dother").0, 200);
    call(&td, Method::Post, "/v1/collab/downer/p9/invite", serde_json::json!({"handle": "dfriend"}), Some(&downer.access_token));
    assert_eq!(call(&td, Method::Delete, "/v1/account", serde_json::json!({"confirm_handle": "downer"}), Some(&downer.access_token)).0, 200);
    let (_, list) = call(&td, Method::Get, "/v1/collab", serde_json::Value::Null, Some(&dother.access_token));
    assert_eq!((list["invites"].as_array().map(|a| a.len()), list["playlists"].as_array().map(|a| a.len())), (Some(0), Some(0)));
}

#[test]
fn playlist_search_finds_only_playlists_shown_on_public_profiles() {
    let t = setup();
    let (owner, _, _) = sign_up(&t, "sowner");
    let (viewer, _, _) = sign_up(&t, "sviewer");
    let now = t.h.rt.now_ms();
    let shown = |name: &str, public: bool| {
        let mut v = serde_json::json!({"name": name, "created_at": 1700000000000u64, "tracks": [collab_song("a1", "Alpha"), collab_song("b1", "Beta")]});
        if public {
            v["public"] = true.into();
        }
        v
    };
    let items = vec![
        item("playlist", "p1", Some(shown("Summer Mix", true)), now),
        item("playlist", "p2", Some(shown("Summer Hidden", true)), now),
        item("playlist", "p3", Some(shown("Summer Plain", false)), now),
    ];
    assert_eq!(call(&t, Method::Post, "/v1/sync/push", serde_json::json!({"items": items}), Some(&owner.access_token)).0, 200);
    let search = |q: &str| call(&t, Method::Get, &format!("/v1/playlists/search?q={q}"), serde_json::Value::Null, Some(&viewer.access_token));
    let ids = |v: &serde_json::Value| -> Vec<String> { v["playlists"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap().to_string()).collect() };

    let guest = |path| call(&t, Method::Get, path, serde_json::Value::Null, None);
    assert_eq!(guest("/v1/playlists/search?q=sowner").1["profiles"], serde_json::json!([]));
    assert_eq!(search("").0, 400);
    assert_eq!(search(&"a".repeat(101)).0, 400);
    // Private profile: nothing.
    assert!(ids(&search("summer").1).is_empty());
    assert_eq!(search("sowenr").1["profiles"], serde_json::json!([]));
    // Public, and only p1 and p3 shown: p3 has no readable copy, p2 is not shown.
    let (s, _) = call(&t, Method::Patch, "/v1/profile", serde_json::json!({"public": true, "playlists": ["p1", "p3"]}), Some(&owner.access_token));
    assert_eq!(s, 200);
    assert_eq!(guest("/v1/playlists/search?q=@swon").1["profiles"][0]["handle"], "sowner");
    assert_eq!(guest("/v1/playlists/search?q=summer").1["playlists"], serde_json::json!([]));
    assert_eq!(search("@swon").1["profiles"][0]["handle"], "sowner");
    assert_eq!(search("@sowenr").1["profiles"][0]["handle"], "sowner");
    assert_eq!(ids(&search("sumer").1), vec!["p1"]);
    assert_eq!(ids(&search("mxi%20sumemr").1), vec!["p1"]);
    let (s, v) = search("SUMMER");
    assert_eq!(s, 200, "{v}");
    assert_eq!(ids(&v), vec!["p1"]);
    assert_eq!(v["playlists"][0]["created_at"], 1700000000000u64);
    assert_eq!((v["playlists"][0]["owner"]["handle"].as_str(), v["playlists"][0]["name"].as_str(), v["playlists"][0]["songs"].as_u64()), (Some("sowner"), Some("Summer Mix"), Some(2)));
    assert!(ids(&search("mix").1).contains(&"p1".to_string()));
    assert!(ids(&search("winter").1).is_empty());

    let key = format!("glyph:{}:p1", v["playlists"][0]["owner"]["id"].as_str().unwrap());
    let save = |token: &str, on| call(&t, Method::Post, "/v1/playlists/saves",
        serde_json::json!({"keys": [&key], "on": on}), Some(token)).1;
    assert_eq!(save(&owner.access_token, true)[&key], 0);
    assert_eq!(save(&viewer.access_token, true)[&key], 1);
    assert_eq!(save(&viewer.access_token, true)[&key], 1);
    assert_eq!(search("summer").1["playlists"][0]["saves"], 1);
    assert_eq!(save(&viewer.access_token, false)[&key], 0);

    // A block also hides indexed results and direct access to a shown playlist.
    let block = "/v1/profiles/sviewer/block";
    assert_eq!(call(&t, Method::Put, block, serde_json::Value::Null, Some(&owner.access_token)).0, 200);
    assert!(ids(&search("summer").1).is_empty());
    assert_eq!(search("sowner").1["profiles"], serde_json::json!([]));
    assert_eq!(guest("/v1/playlists/search?q=sowner").1["profiles"], serde_json::json!([]));
    assert_eq!(guest("/v1/profiles/sowner").0, 404);
    assert_eq!(guest("/v1/profiles/sowner/playlists/p1").0, 404);
    assert_eq!(call(&t, Method::Get, "/v1/profiles/sowner/playlists/p1", serde_json::Value::Null, Some(&viewer.access_token)).0, 404);
    assert_eq!(call(&t, Method::Delete, block, serde_json::Value::Null, Some(&owner.access_token)).0, 200);

    // A newer push of a shown playlist updates the row.
    let (_, rev) = synced_playlist(&t, &owner.access_token, "p1");
    let mut renamed = item("playlist", "p1", Some(shown("Winter Mix", true)), now + 10);
    renamed["rev"] = rev.into();
    call(&t, Method::Post, "/v1/sync/push", serde_json::json!({"items": [renamed]}), Some(&owner.access_token));
    assert!(ids(&search("summer").1).is_empty());
    assert_eq!(ids(&search("winter").1), vec!["p1"]);
    // Showing p2 as well adds it.
    call(&t, Method::Patch, "/v1/profile", serde_json::json!({"playlists": ["p1", "p2"]}), Some(&owner.access_token));
    assert_eq!(ids(&search("hidden").1), vec!["p2"]);
    let second = key.replace(":p1", ":p2");
    assert_eq!(call(&t, Method::Post, "/v1/playlists/saves",
        serde_json::json!({"keys": [&second], "on": true}), Some(&viewer.access_token)).1[&second], 1);
    assert_eq!(ids(&search("er").1), vec!["p2", "p1"]);
    assert_eq!(call(&t, Method::Post, "/v1/playlists/saves",
        serde_json::json!({"keys": ["deezer:42"], "on": true}), None).0, 401);
    assert_eq!(call(&t, Method::Post, "/v1/playlists/saves",
        serde_json::json!({"keys": ["mix:42"], "on": true}), Some(&viewer.access_token)).0, 400);
    // Private again: gone from the search.
    call(&t, Method::Patch, "/v1/profile", serde_json::json!({"public": false}), Some(&owner.access_token));
    assert!(ids(&search("winter").1).is_empty());
}

#[test]
fn discovery_never_attributes_hidden_sections_or_blocked_profiles() {
    use serde_json::{json, Value::Null};
    let t = setup();
    let (a, _, _) = sign_up(&t, "alice");
    let (b, _, _) = sign_up(&t, "bobby");
    let alice = |m, path: &str, body| call(&t, m, path, body, Some(&a.access_token));
    let path = "/v1/profile/discover";
    let query = json!([{"artist":"Band"}, {"artist":"Band","title":"Hit"}, {"artist":"Other","title":"Hit"}]);
    let discover = || call(&t, Method::Post, path, query.clone(), Some(&b.access_token)).1;
    assert_ne!(call(&t, Method::Post, path, query.clone(), None).0, 200);
    alice(Method::Patch, "/v1/profile", json!({"public":true, "show_top":true}));
    alice(Method::Put, "/v1/profile/top", json!({"tracks":[{"title":"Hit","artist":"Band"}],
        "match_summary":{"genres":[["Jazz",100]],"moods":[],"eras":[]}}));
    assert_eq!(discover()[0]["fans"], json!([1]));
    assert_eq!(discover()[0]["artists"], json!([]));
    assert_eq!(discover()[0]["match_percent"], Null);
    assert!(!discover().to_string().contains("Jazz"));
    alice(Method::Patch, "/v1/profile", json!({"show_artists":true}));
    alice(Method::Put, "/v1/profile/artists", json!({"names":["Band"]}));
    assert_eq!(discover()[0]["fans"], json!([0,1]));
    assert_eq!(discover()[0]["song_fans"], json!([1]));
    alice(Method::Patch, "/v1/profile", json!({"show_top":false}));
    // Still a fan of the song's artist, but the hidden song itself is never attributed.
    assert_eq!(discover()[0]["fans"], json!([0,1]));
    assert_eq!(discover()[0]["song_fans"], json!([]));
    alice(Method::Patch, "/v1/profile", json!({"public":false}));
    assert_eq!(discover(), json!([]));

    // Participation is independent of profile visibility. Neither public chart
    // should expose the account that contributed the play and save.
    let song = track("123", glyph_protocol::ProviderId::Deezer, "Hit", "Band", 180);
    assert_eq!(alice(Method::Post, "/v1/community/play", json!({"track":song})).0, 200);
    assert_eq!(alice(Method::Post, "/v1/community/like", json!({"track":song,"on":true})).0, 200);
    let charts = call(&t, Method::Get, "/v1/community/charts", Null, None).1;
    for kind in ["artists", "played", "liked"] {
        assert_eq!(charts["stats"][kind][0]["count"], 1, "{charts}");
    }
    assert!(!charts.to_string().contains("alice"));
    assert_eq!(discover(), json!([]));
    alice(Method::Patch, "/v1/profile", json!({"public":true}));
    alice(Method::Put, "/v1/profiles/bobby/block", Null);
    assert_eq!(discover(), json!([]));
    assert_eq!(alice(Method::Post, path, query.clone()).1, json!([]));
}
