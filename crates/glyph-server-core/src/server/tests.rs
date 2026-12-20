use super::*;
use crate::testutil::*;
use futures::executor::block_on;
use glyph_protocol::{ApiError, HealthResponse, ProviderId, ResolveRequest, SearchEvent};

fn get(target: &str) -> Request {
    Request::new(Method::Get, target, vec![], vec![], Some("1.2.3.4".into()))
}

fn server(h: &Harness) -> Server {
    Server::from_arc(h.svc.clone())
}

fn json_of(r: &Response) -> serde_json::Value {
    serde_json::from_slice(r.bytes().unwrap()).unwrap()
}

#[test]
fn covers_and_album_lookups_stay_safe_and_shared() {
    let h = harness(Default::default());
    h.http.on("api.deezer.com/search", 200, r#"{"data":[{"id":1,"title":"Song","duration":200,"artist":{"name":"Artist"},"album":{"title":"A","cover_big":"https://e-cdns-images.dzcdn.net/images/cover/x/500x500.jpg"}}]}"#);
    let mut t = track("1", ProviderId::Audius, "Song", "Artist", 200);
    t.cover_url = Some("https://evil.example/landing".into());
    let (cover, album) = block_on(find_cover_meta(&h.svc, &t));
    assert_eq!(cover.as_deref(), Some("https://e-cdns-images.dzcdn.net/images/cover/x/1000x1000.jpg"));
    assert_eq!(album.as_deref(), Some("A"));
    // YouTube thumbnails are skipped when Deezer has a real cover, and cached across apps.
    t.cover_url = Some("https://i.ytimg.com/vi/x/hqdefault.jpg".into());
    assert_eq!(block_on(find_cover(&h.svc, &t)).as_deref(), Some("https://e-cdns-images.dzcdn.net/images/cover/x/1000x1000.jpg"));
    let asked = h.http.call_count("api.deezer.com");
    let mut other = track("2", ProviderId::YouTube, "Song", "Artist", 200);
    other.cover_url = Some("https://i.ytimg.com/vi/b/hqdefault.jpg".into());
    let (cover2, album2) = block_on(find_cover_meta(&h.svc, &other));
    assert_eq!((cover2.as_deref(), album2.as_deref()), (Some("https://e-cdns-images.dzcdn.net/images/cover/x/1000x1000.jpg"), Some("A")));
    assert_eq!(h.http.call_count("api.deezer.com"), asked);
    // When no metadata cover exists, YouTube stays the last-resort fallback.
    let mut yt_only = track("2", ProviderId::YouTube, "Unlisted Mix", "Unknown Creator", 200);
    yt_only.cover_url = Some("https://i.ytimg.com/vi/y/hqdefault.jpg".into());
    assert_eq!(block_on(find_cover(&h.svc, &yt_only)).as_deref(), Some("https://i.ytimg.com/vi/y/hqdefault.jpg"));

    // /v1/cover returns high/medium/low and respects Data Saver.
    let body = serde_json::to_vec(&track("1", ProviderId::YouTube, "Song", "Artist", 200)).unwrap();
    let srv = server(&h);
    let normal_v = json_of(&block_on(srv.handle(Request::new(Method::Post, "/v1/cover", vec![("content-type".into(), "application/json".into())], body.clone(), Some("1.2.3.4".into())))));
    assert_eq!(normal_v["url"], "https://e-cdns-images.dzcdn.net/images/cover/x/1000x1000.jpg");
    assert_eq!(normal_v["medium_url"], "https://e-cdns-images.dzcdn.net/images/cover/x/500x500.jpg");
    assert_eq!(normal_v["low_url"], "https://e-cdns-images.dzcdn.net/images/cover/x/250x250.jpg");
    let ds_v = json_of(&block_on(srv.handle(Request::new(
        Method::Post,
        "/v1/cover",
        vec![("content-type".into(), "application/json".into()), (glyph_protocol::DATA_SAVER_HEADER.into(), "1".into())],
        body,
        Some("1.2.3.4".into()),
    ))));
    assert_eq!((ds_v["url"].as_str(), ds_v["medium_url"].as_str(), ds_v["low_url"].as_str()), (
        Some("https://e-cdns-images.dzcdn.net/images/cover/x/250x250.jpg"),
        Some("https://e-cdns-images.dzcdn.net/images/cover/x/250x250.jpg"),
        Some("https://e-cdns-images.dzcdn.net/images/cover/x/250x250.jpg"),
    ));
}

#[test]
fn webviews_can_read_only_public_plugin_lists() {
    let h = harness(Default::default());
    let mut req = get("/v1/plugins/campaigns");
    req.headers.push(("origin".into(), "http://tauri.localhost".into()));
    let r = block_on(server(&h).handle(req));
    assert_eq!(r.status, 200);
    assert!(r.headers.iter().any(|(k, v)| k == "access-control-allow-origin" && v == "*"));
    assert!(json_of(&r)["campaigns"].is_array());
    for path in ["/v1/plugins/sync", "/v1/account"] {
        let mut req = get(path);
        req.headers.push(("origin".into(), "http://tauri.localhost".into()));
        let r = block_on(server(&h).handle(req));
        assert!(!r.headers.iter().any(|(k, _)| k == "access-control-allow-origin"));
    }
}

#[test]
fn health_lists_capabilities_and_configured_providers() {
    let h = harness(Default::default());
    let r = block_on(server(&h).handle(get("/v1/health")));
    assert_eq!(r.status, 200);
    let hr: HealthResponse = serde_json::from_slice(r.bytes().unwrap()).unwrap();
    assert!(hr.supports(glyph_protocol::capability::YOUTUBE_HINTS));
    assert!(!hr.supports(glyph_protocol::capability::ACCOUNTS));
    assert_eq!(hr.protocol_version, PROTOCOL_VERSION);
    assert!(hr.providers.contains(&ProviderId::Audius));
    assert!(!hr.providers.contains(&ProviderId::YouTube));

    let h = harness(all_secrets());
    let r = block_on(server(&h).handle(get("/v1/health/")));
    let hr: HealthResponse = serde_json::from_slice(r.bytes().unwrap()).unwrap();
    assert!(!hr.providers.contains(&ProviderId::YouTube) && hr.providers.contains(&ProviderId::LastFm));

    let h = harness_with_ytdlp(all_secrets());
    let r = block_on(server(&h).handle(get("/v1/health")));
    let hr: HealthResponse = serde_json::from_slice(r.bytes().unwrap()).unwrap();
    assert!(hr.providers.contains(&ProviderId::YouTube));
    let dump = String::from_utf8_lossy(r.bytes().unwrap()).to_string();
    assert!(!dump.contains("YT_SECRET_KEY"));
}

#[test]
fn apps_older_than_the_minimum_are_told_to_update() {
    let h = harness(Default::default());
    let s = server(&h);
    let as_app = |path: &str, version: &str| {
        Request::new(Method::Get, path, vec![("user-agent".into(), format!("Glyph/{version}"))], vec![], Some("1.2.3.4".into()))
    };
    // No minimum: every version works and health says nothing.
    assert_ne!(block_on(s.handle(as_app("/v1/search?q=x", "0.1.0"))).status, 426);
    assert!(json_of(&block_on(s.handle(get("/v1/health")))).get("min_app_version").is_none());

    s.update_config(|c| c.min_app_version = Some("0.13.0".into()));
    assert_eq!(json_of(&block_on(s.handle(get("/v1/health"))))["min_app_version"], "0.13.0");
    // Health stays open, so an old app can learn that it has to update.
    assert_eq!(block_on(s.handle(as_app("/v1/health", "0.12.11"))).status, 200);
    let r = block_on(s.handle(as_app("/v1/search?q=x", "0.12.11")));
    assert_eq!(r.status, 426);
    assert_eq!(json_of(&r)["code"], glyph_protocol::APP_OUTDATED);
    // New enough apps, browsers and other clients go on as before.
    assert_ne!(block_on(s.handle(as_app("/v1/search?q=x", "0.13.0"))).status, 426);
    assert_ne!(block_on(s.handle(as_app("/v1/search?q=x", "0.13.1-beta.1"))).status, 426);
    assert_ne!(block_on(s.handle(get("/v1/search?q=x"))).status, 426);
    // Pages (share links, the web player) are never blocked.
    assert_ne!(block_on(s.handle(as_app("/", "0.1.0"))).status, 426);
}

#[test]
fn import_limit_is_operator_owned_and_old_clients_cannot_save_partial_lists() {
    let h = harness(all_secrets());
    h.http.on("api/token", 200, r#"{"access_token":"T","expires_in":3600}"#);
    h.http.on("fields=name", 200, r#"{"name":"Large","tracks":{"total":6000}}"#);
    h.http.on("/items?", 200, r#"{"items":[{"track":{"id":"a","name":"A","artists":[{"name":"X"}]}}],"next":"yes"}"#);
    let s = server(&h);
    let request = |body: &str| Request::new(Method::Post, "/v1/import/spotify", vec![], body.as_bytes().to_vec(), Some("1.2.3.4".into()));
    let body = r#"{"url":"spotify:playlist:abc","offset":0,"max_tracks":50000}"#;
    assert_eq!(block_on(s.handle(request(body))).status, 400, "client cannot raise the operator's cap");
    assert_eq!(h.http.call_count("/items?"), 0);
    s.update_config(|c| c.playlist_max_tracks = 8000);
    assert_eq!(json_of(&block_on(s.handle(get("/v1/health"))))["playlist_max_tracks"], 8000);
    let response = block_on(s.handle(request(body)));
    assert_eq!(response.status, 200);
    assert_eq!(json_of(&response)["next_offset"], 100);
    assert_eq!(block_on(s.handle(request(r#"{"url":"spotify:playlist:abc"}"#))).status, 409);
}

#[test]
fn routing_errors() {
    let h = harness(Default::default());
    let s = server(&h);
    let r = block_on(s.handle(get("/v1/nope")));
    assert_eq!(r.status, 404);
    let r = block_on(s.handle(get("/v1/resolve")));
    assert_eq!(r.status, 405);
    assert!(r.headers.iter().any(|(k, v)| k == "allow" && v == "POST"));
    let r = block_on(s.handle(get("/v1/search")));
    assert_eq!(r.status, 400);
    let e: ApiError = serde_json::from_slice(r.bytes().unwrap()).unwrap();
    assert_eq!(e.code, "bad_request");
    let r = block_on(s.handle(Request::new(Method::Post, "/v1/resolve", vec![], b"{nope".to_vec(), None)));
    assert_eq!(r.status, 400);
    let r = block_on(s.handle(get("/v1/lyrics?title=x")));
    assert_eq!(r.status, 400);
    let r = block_on(s.handle(get("/v1/lyrics?title=x&artist=y&duration=abc")));
    assert_eq!(r.status, 400);
}

#[test]
fn search_returns_ndjson_stream() {
    let h = harness(Default::default());
    h.http.on("audius.co", 200, r#"{"data":[{"id":"a","title":"S","duration":10,"user":{"name":"A"}}]}"#);
    h.http.on("deezer.com", 200, r#"{"data":[]}"#);
    h.http.on("advancedsearch", 200, r#"{"response":{"docs":[]}}"#);
    let r = block_on(server(&h).handle(get("/v1/search?q=hello%20world")));
    assert_eq!(r.status, 200);
    assert!(r.headers.iter().any(|(k, v)| k == "content-type" && v.starts_with("application/x-ndjson")));
    let Body::Stream(s) = r.body else { panic!() };
    let lines: Vec<Vec<u8>> = block_on(s.collect());
    assert!(lines.iter().all(|l| l.ends_with(b"\n")));
    let evs: Vec<SearchEvent> = lines.iter().map(|l| serde_json::from_slice(l).unwrap()).collect();
    assert!(matches!(evs.last(), Some(SearchEvent::Done)));
    assert!(evs.iter().any(|e| matches!(e, SearchEvent::Results { provider: ProviderId::Audius, .. })));
}

#[test]
fn rate_limit_per_install_id_ip_and_v6() {
    let mut h = harness(Default::default());
    let svc = Arc::get_mut(&mut h.svc).unwrap();
    svc.config.rate_limit_per_min = 2;
    let s = server(&h);
    let with_id = |id: &str| {
        Request::new(Method::Get, "/v1/lyrics", vec![(INSTALL_ID_HEADER.into(), id.into())], vec![], Some("9.9.9.9".into()))
    };
    assert_eq!(block_on(s.handle(with_id("abc"))).status, 400);
    assert_eq!(block_on(s.handle(with_id("abc"))).status, 400);
    let r = block_on(s.handle(with_id("abc")));
    assert_eq!(r.status, 429);
    let v = json_of(&r);
    assert_eq!(v["code"], "rate_limited");
    assert!(v["retry_after_s"].as_u64().unwrap() >= 1);
    assert!(r.headers.iter().any(|(k, _)| k == "retry-after"));
    assert_eq!(block_on(s.handle(with_id("other"))).status, 429);
    for _ in 0..20 {
        assert_eq!(block_on(s.handle(get("/v1/health"))).status, 200);
    }
    h.rt.advance(61_000);
    assert_eq!(block_on(s.handle(with_id("abc"))).status, 400);

    // Plugin identity headers do not grant extra quota.
    s.update_config(|c| c.rate_limit_per_min = 1);
    let plugin_req = |plugin: &str| Request::new(Method::Get, "/v1/lyrics", vec![
        ("x-glyph-plugin".into(), plugin.into()),
        ("x-glyph-plugin-permissions".into(), "admin,unlimited".into()),
        (INSTALL_ID_HEADER.into(), plugin.into()),
    ], vec![], Some("9.8.7.6".into()));
    assert_eq!(block_on(s.handle(plugin_req("first"))).status, 400);
    assert_eq!(block_on(s.handle(plugin_req("second"))).status, 429);

    // IPv6 clients share a /64 bucket.
    assert_eq!(limit_key_ip("203.0.113.7"), "203.0.113.7");
    assert_eq!(limit_key_ip("::ffff:203.0.113.7"), "203.0.113.7");
    assert_eq!(limit_key_ip("2001:db8:1:2:aaaa::1"), "2001:db8:1:2::/64");
    assert_eq!(limit_key_ip("2001:db8:1:2:bbbb::9"), "2001:db8:1:2::/64");
    assert_ne!(limit_key_ip("2001:db8:1:3::1"), "2001:db8:1:2::/64");
}

#[test]
fn repeated_abuse_bans_ip_across_media_and_metadata_then_expires() {
    let h = harness(Default::default());
    let s = server(&h);
    s.update_config(|c| c.rate_limit_per_min = 1);
    let req = Request::new(Method::Get, "/v1/lyrics", vec![], vec![], Some("abusive".into()));
    block_on(async {
        assert!(!s.admit(&req, false).await.unwrap());
        for _ in 0..12 { assert!(s.admit(&req, false).await.is_err()); }
        let e = s.admit(&req, true).await.unwrap_err();
        assert_eq!(e.body.code, "temporarily_blocked");
        assert_eq!(e.body.retry_after_s, Some(900));
        let other = Request::new(Method::Get, "/v1/lyrics", vec![], vec![], Some("innocent".into()));
        assert!(!s.admit(&other, false).await.unwrap());
        h.rt.advance(900_000);
        assert!(!s.admit(&req, false).await.unwrap());
    });
}

#[test]
fn unconsumed_search_stream_holds_slot_until_disconnect() {
    use futures::FutureExt;
    let h = harness(Default::default());
    let s = server(&h);
    let mut responses: Vec<_> = (0..8).map(|_| block_on(s.handle(get("/v1/search?q=hello")))).collect();
    assert!(responses.iter().all(|r| r.status == 200));
    let mut waiting = Box::pin(s.handle(get("/v1/search?q=hello")));
    assert!(waiting.as_mut().now_or_never().is_none());
    drop(responses.pop());
    assert_eq!(waiting.as_mut().now_or_never().unwrap().status, 200);
}

#[test]
fn lyrics_endpoint_cache_companion_and_fallbacks() {
    let h = harness(Default::default());
    h.http.on("lrclib.net/api/get", 404, "{}");
    h.http.on("lrclib.net/api/search", 200, "[]");
    let s = server(&h);
    assert_eq!(block_on(s.handle(get("/v1/lyrics?title=T&artist=A&album=B&duration=200"))).status, 404);
    let n = h.http.calls.lock().unwrap().len();
    assert_eq!(block_on(s.handle(get("/v1/lyrics?title=T&artist=A&album=B&duration=200"))).status, 404);
    assert_eq!(h.http.calls.lock().unwrap().len(), n);

    // Upstream 429/5xx turns into 404 instead of 5xx, even when companion is absent.
    for status in [429u16, 500, 503] {
        let h = harness(Default::default());
        h.http.on("lrclib.net", status, "{}");
        let r = block_on(server(&h).handle(get("/v1/lyrics?title=T&artist=A&duration=200")));
        assert_eq!(r.status, 404, "upstream {status} must not surface as 5xx");
    }

    // Companion answer skips local LRCLIB lookup.
    let h = harness(Default::default());
    h.http.on("lrclib.net", 429, "{}");
    h.cmds.companion_lyrics(Some(glyph_protocol::LyricsResponse {
        provider: ProviderId::LrcLib,
        synced: vec![glyph_protocol::LyricLine { time_ms: 1_000, text: "from companion".into(), end_ms: None, words: Vec::new() }],
        plain: None,
        instrumental: false,
    }));
    let r = block_on(server(&h).handle(get("/v1/lyrics?title=T&artist=A&duration=200")));
    assert_eq!(r.status, 200);
    assert_eq!(json_of(&r)["synced"][0]["text"], "from companion");
    assert!(h.http.calls.lock().unwrap().is_empty());
}

#[test]
fn resolve_and_download_endpoints() {
    let h = crate::testutil::harness_with_ytdlp(Default::default());
    h.cmds.on("ytsearch", r#"{"id":"abcdefghijk","title":"Get Lucky","channel":"Daft Punk - Topic","duration":369}"#);
    let tr = track("dz1", ProviderId::Deezer, "Get Lucky", "Daft Punk", 369);
    for body in [serde_json::to_vec(&tr).unwrap(), serde_json::to_vec(&ResolveRequest {
        youtube_only: true, queue_check: false, track: tr.clone(), priority: vec![ProviderId::YouTube],
    }).unwrap()] {
        let response = block_on(server(&h).handle(Request::new(Method::Post, "/v1/download", vec![], body, None)));
        assert_eq!(response.status, 200);
        let value: serde_json::Value = serde_json::from_slice(response.bytes().unwrap()).unwrap();
        assert_eq!((value["provider"].as_str(), value["url"].as_str()), (Some("youtube"), Some("/v1/download/youtube/abcdefghijk")));
    }

    // Resolve proxy vs ?direct=1.
    let h = harness(Default::default());
    h.http.on("audius.co", 200, r#"{"data":[{"id":"au1","title":"Get Lucky","duration":369,"user":{"name":"Daft Punk"}}]}"#);
    let s = server(&h);
    s.update_config(|c| c.proxy_audio = true);
    let body = serde_json::to_vec(&ResolveRequest { youtube_only: false, queue_check: false, track: track("x", ProviderId::Deezer, "Get Lucky", "Daft Punk", 369), priority: vec![] }).unwrap();
    let resolve_url = |target: &str| {
        let r = block_on(s.handle(Request::new(Method::Post, target, vec![], body.clone(), None)));
        assert_eq!(r.status, 200);
        let rr: glyph_protocol::ResolveResponse = serde_json::from_slice(r.bytes().unwrap()).unwrap();
        assert_eq!(rr.matched.unwrap().source, ProviderId::Audius);
        match rr.source { Some(glyph_protocol::PlaybackSource::Stream { url, .. }) => url, other => panic!("{other:?}") }
    };
    assert!(resolve_url("/v1/resolve").starts_with("/v1/audio/audius/"));
    let direct = resolve_url("/v1/resolve?direct=1");
    assert!(direct.starts_with("https://") && !direct.contains("/v1/audio/"), "{direct}");
}

#[test]
fn track_artists_isolates_missing_rows_and_caches_complete_credits() {
    let h = harness(Default::default());
    h.http.on("api.deezer.com/track/12", 200, r#"{"id":12,"title":"Kisses","artist":{"name":"AGONY"},
        "contributors":[{"name":"Agony","role":"Main"},{"name":"hornja","role":"Main"},
        {"name":"4GET","role":"Main"},{"name":"Ily","role":"Main"}]}"#);
    let s = server(&h);
    let query = |ids: &str| block_on(s.handle(Request::new(
        Method::Post, "/v1/tracks/artists", vec![], ids.as_bytes().to_vec(), None,
    )));
    assert_eq!(query("[1,2,3,4,5,6,7,8,9]").status, 400);
    let expected = serde_json::json!({"12":"AGONY, hornja, 4GET, Ily"});
    assert_eq!(json_of(&query("[12,12,13]")), expected);
    assert_eq!(json_of(&query("[12]")), expected);
    assert_eq!(h.http.call_count("api.deezer.com/track/12"), 1);
}

#[test]
fn artist_and_follow_endpoints_update_live_artist_fans() {
    use crate::accounts::{store::MemStore, Accounts, Entropy};
    struct DummyRng;
    impl Entropy for DummyRng {
        fn fill(&self, dst: &mut [u8]) { dst.fill(3); }
    }
    let h = harness(Default::default());
    h.http.on("api.deezer.com/search/artist", 200, r#"{"data":[{"id":1,"name":"Muse","picture_xl":"https://dz/xl.jpg","nb_fan":5000000,"link":"https://deezer/muse"}]}"#);
    h.http.on("en.wikipedia.org/w/api.php", 200, r#"{"query":{"search":[{"title":"Muse"}]}}"#);
    h.http.on("en.wikipedia.org/api/rest_v1/page/summary/Muse", 200, r#"{"type":"standard","description":"English rock band","extract":"Muse are an English rock band.","content_urls":{"desktop":{"page":"https://en.wikipedia.org/wiki/Muse"}},"originalimage":{"source":"https://commons/muse.jpg","width":1920,"height":1080}}"#);
    let r = block_on(server(&h).handle(get("/v1/artist?name=Muse")));
    assert_eq!(r.status, 200);
    let v = json_of(&r);
    assert_eq!((v["name"].as_str(), v["photo"].as_str(), v["banner"].as_str(), v["fans"].as_u64(), v["verified"].as_bool()),
        (Some("Muse"), Some("https://dz/xl.jpg"), Some("https://commons/muse.jpg"), Some(5_000_000), Some(true)));

    let h = harness(Default::default());
    h.http.on("api.deezer.com/search/artist", 200, r#"{"data":[{"id":2,"name":"Tiny Band","nb_fan":5,"nb_album":1}]}"#);
    h.http.on(
        "music.youtube.com/youtubei/v1/search",
        200,
        r#"{"contents":{"tabbedSearchResultsRenderer":{"tabs":[{"tabRenderer":{"content":{"sectionListRenderer":{"contents":[
                {"musicShelfRenderer":{"contents":[
                    {"musicResponsiveListItemRenderer":{"flexColumns":[
                        {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Tiny Band"}]}}},
                        {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Artist • 2.5K monthly audience"}]}}}
                    ]}}
                ]}}
            ]}}}}]}}}"#,
    );
    let acc = Accounts {
        store: Arc::new(MemStore::default()),
        blobs: None,
        cache_blobs: None,
        entropy: Arc::new(DummyRng),
        origin: "https://glyph.test".into(),
        extra_origins: Vec::new(),
        rp_id: None,
        push: None,
    };
    let s = server(&h).with_accounts(acc);

    for install in ["inst-a", "inst-b"] {
        let req = Request::new(Method::Post, "/v1/artist/follow", vec![(INSTALL_ID_HEADER.into(), install.into())], br#"{"name":"Tiny Band","on":true}"#.to_vec(), None);
        assert_eq!(block_on(s.handle(req)).status, 200);
    }
    let v = json_of(&block_on(s.handle(get("/v1/artist?name=Tiny%20Band"))));
    assert_eq!((v["fans"].as_u64(), v["glyph_fans"].as_u64()), (Some(2502), Some(2)));

    let unfollow = Request::new(Method::Post, "/v1/artist/follow", vec![(INSTALL_ID_HEADER.into(), "inst-a".into())], br#"{"name":"Tiny Band","on":false}"#.to_vec(), None);
    let uf_resp = block_on(s.handle(unfollow));
    assert_eq!(uf_resp.status, 200);
    assert_eq!(json_of(&uf_resp)["glyph_fans"], 1);
    let v2 = json_of(&block_on(s.handle(get("/v1/artist?name=Tiny%20Band"))));
    assert_eq!((v2["fans"].as_u64(), v2["glyph_fans"].as_u64()), (Some(2501), Some(1)));
}

#[test]
fn multi_playlist_import_rate_limit_does_not_trigger_abuse_ban() {
    let h = harness(all_secrets());
    h.http.on("api/token", 200, r#"{"access_token":"T","expires_in":3600}"#);
    h.http.on("fields=name", 200, r#"{"name":"List","tracks":{"total":1}}"#);
    h.http.on("/items?", 200, r#"{"items":[{"track":{"id":"a","name":"A","artists":[{"name":"X"}]}}],"next":null}"#);
    let s = server(&h);
    // Transfer 25 distinct playlists in one minute from one guest IP:
    // first 8 succeed, remaining receive soft `rate_limited` (never `temporarily_blocked`).
    for i in 0..25 {
        let body = format!(r#"{{"url":"spotify:playlist:list{i}","offset":0}}"#);
        let req = Request::new(Method::Post, "/v1/import/spotify", vec![], body.into_bytes(), Some("203.0.113.42".into()));
        let resp = block_on(s.handle(req));
        if i < 8 {
            assert_eq!(resp.status, 200, "playlist {i} should succeed");
        } else {
            assert_eq!(resp.status, 429, "playlist {i} should be softly rate limited");
            assert_eq!(json_of(&resp)["code"], "rate_limited", "import-start must not trigger abuse ban");
        }
    }
    // Other API endpoints are NOT abuse-banned for this IP.
    let lyrics_req = Request::new(Method::Get, "/v1/lyrics?title=x&artist=y", vec![], vec![], Some("203.0.113.42".into()));
    assert_ne!(block_on(s.handle(lyrics_req)).status, 429);
}

#[test]
fn resolve_marks_unavailable_and_clears_when_found_again() {
    struct FastRt;
    #[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
    #[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
    impl crate::Runtime for FastRt {
        fn now_ms(&self) -> u64 { 0 }
        async fn sleep(&self, ms: u64) {
            // Keep timeouts pending; the shortest one is Audius search with 2.5 s.
            if ms >= 2_000 { futures::future::pending::<()>().await; }
        }
    }
    let h = harness(Default::default());
    h.http.on("audius.co", 200, r#"{"data":[]}"#);
    let s = Server::new(Services {
        http: h.svc.http.clone(),
        cache: h.svc.cache.clone(),
        limiter: h.svc.limiter.clone(),
        rt: std::sync::Arc::new(FastRt),
        cmds: h.svc.cmds.clone(),
        config: h.svc.config.clone(),
    });
    let t = track("dz1", ProviderId::Deezer, "Rare Track", "Hidden Artist", 200);

    // 1. Resolve fails -> song is marked unavailable globally.
    let body = serde_json::to_vec(&ResolveRequest {
        track: t.clone(),
        priority: vec![ProviderId::Audius],
        youtube_only: false,
        queue_check: false,
    })
    .unwrap();
    let r = block_on(s.handle(Request::new(Method::Post, "/v1/resolve", vec![], body.clone(), None)));
    assert_eq!(r.status, 200);
    let rr: glyph_protocol::ResolveResponse = serde_json::from_slice(r.bytes().unwrap()).unwrap();
    assert!(rr.source.is_none());
    assert!(rr.unavailable);

    // 2. Any client querying /v1/tracks/availability sees it as unavailable.
    let q_body = serde_json::to_vec(&glyph_protocol::TrackAvailabilityRequest {
        tracks: vec![
            glyph_protocol::TrackAvailabilityQuery {
                key: "rare track|hidden artist".into(),
                title: "Rare Track".into(),
                artist: "Hidden Artist".into(),
            },
            glyph_protocol::TrackAvailabilityQuery {
                key: "other|artist".into(),
                title: "Other".into(),
                artist: "Artist".into(),
            },
        ],
    })
    .unwrap();
    let qr = block_on(s.handle(Request::new(Method::Post, "/v1/tracks/availability", vec![], q_body.clone(), None)));
    assert_eq!(qr.status, 200);
    let qres: glyph_protocol::TrackAvailabilityResponse = serde_json::from_slice(qr.bytes().unwrap()).unwrap();
    assert_eq!(qres.unavailable, vec!["rare track|hidden artist".to_string()]);

    // 3. Song becomes available again -> resolve clears the global mark.
    h.http.rules.lock().unwrap().clear();
    h.http.on(
        "audius.co",
        200,
        r#"{"data":[{"id":"au99","title":"Rare Track","duration":200,"user":{"name":"Hidden Artist"}}]}"#,
    );
    // Clear search cache so the fresh provider response is seen.
    let r2 = block_on(s.handle(Request::new(
        Method::Post,
        "/v1/resolve",
        vec![],
        serde_json::to_vec(&ResolveRequest {
            track: t.clone(),
            priority: vec![ProviderId::Audius],
            youtube_only: false,
            queue_check: true,
        })
        .unwrap(),
        None,
    )));
    assert_eq!(r2.status, 200);
    let rr2: glyph_protocol::ResolveResponse = serde_json::from_slice(r2.bytes().unwrap()).unwrap();
    assert!(rr2.source.is_some());
    assert!(!rr2.unavailable);

    let qr2 = block_on(s.handle(Request::new(Method::Post, "/v1/tracks/availability", vec![], q_body, None)));
    assert_eq!(qr2.status, 200);
    let qres2: glyph_protocol::TrackAvailabilityResponse = serde_json::from_slice(qr2.bytes().unwrap()).unwrap();
    assert!(qres2.unavailable.is_empty());
}
