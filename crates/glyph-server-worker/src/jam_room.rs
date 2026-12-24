//! Jam pushes (`GET /v1/jam/{code}/live`): one Durable Object per jam code
//! relays to the apps' WebSockets. For jams it stores nothing (the jam lives
//! in D1) and sleeps between messages: sockets hibernate, and the apps'
//! keepalives are answered by the runtime without waking it. The core counts
//! every connection and push against its daily budget, so the free plan holds.
//!
//! An account's room (`playback:{user}`, devices' `/v1/devices/playback/live`)
//! also keeps each device's playback state in its own storage instead of D1:
//! a device reports changes over its socket and the room passes them on to
//! the other devices at once; reports by HTTP poll come in through `/states`.
use async_trait::async_trait;
use glyph_protocol::jam::{Live, Op, OpFrom, LIVE_PING, LIVE_PONG};
use glyph_protocol::playback::{Live as DeviceLive, State as DeviceState};
use std::collections::HashMap;
use glyph_server_core::accounts::jam::{JamPush, To};
use serde::{Deserialize, Serialize};
use worker::{
    durable_object, DurableObject, Env, Headers, ListOptions, ObjectNamespace, Request, RequestInit, Response, Result,
    State, WebSocket, WebSocketIncomingMessage, WebSocketPair,
};

pub const BINDING: &str = "JAM_ROOM";
const HOST: &str = "host";
const HOST_V2: &str = "host2";
const GUEST: &str = "guest";
const V2: &str = "v2";
const DEVICE: &str = "device";
/// Largest clock skew accepted on direct `PushNow` frames (matches core).
const MAX_CLOCK_SKEW: u64 = 5_000;
/// Per-device storage key prefix (account rooms only).
const DEV_PREFIX: &str = "dev:";
/// A device without a socket counts as online this long after its last report
/// (the core's poll presence).
const PRESENCE_MS: u64 = 45_000;
/// Reports equal to the stored one are still stored after this (presence).
const REFRESH_MS: u64 = 20_000;
/// States not reported for this long are dropped.
const KEEP_MS: u64 = 86_400_000;
/// Largest report taken over a socket (as the core's poll body limit).
const MAX_REPORT: usize = 256 * 1024;

#[derive(Serialize, Deserialize)]
struct Stored {
    state: DeviceState,
    at: u64,
    #[serde(default)]
    offline: bool,
}

/// `POST /states`: a device's report (if any) and the states it gets back.
#[derive(Serialize, Deserialize)]
struct States {
    device: String,
    report: Option<DeviceState>,
}

fn now_ms() -> u64 {
    worker::Date::now().as_millis()
}

/// What the Worker asks a room to do (`POST /send`).
#[derive(Serialize, Deserialize)]
struct Send {
    /// `all`, `host`, `guest` or `u:<handle>`.
    to: String,
    msg: Option<String>,
    close: Option<u16>,
}

fn dev_key(device: &str) -> String {
    format!("{DEV_PREFIX}{device}")
}

fn user_tag(handle: &str) -> String {
    format!("u:{handle}")
}

// `websocket` also exports `fetch`.
#[durable_object(websocket)]
pub struct JamRoom {
    state: State,
}

impl JamRoom {
    fn tell_guests(&self, online: bool) {
        let msg = serde_json::to_string(&Live::Host { online }).unwrap_or_default();
        for ws in self.state.get_websockets_with_tag(GUEST) {
            let _ = ws.send_with_str(&msg);
        }
    }

    /// A socket went away: when it was the host's last one, the guests
    /// learn that the host is gone.
    fn gone(&self, ws: &WebSocket) {
        if !self.state.get_tags(ws).iter().any(|t| t == HOST) {
            return;
        }
        if !self.state.get_websockets_with_tag(HOST).iter().any(|other| other != ws) {
            self.tell_guests(false);
        }
    }

    /// The device id of an account room's socket.
    fn device_of(&self, ws: &WebSocket) -> Option<String> {
        let tags = self.state.get_tags(ws);
        if !tags.iter().any(|t| t == DEVICE) {
            return None;
        }
        tags.iter().find_map(|t| t.strip_prefix("u:").map(String::from))
    }

    /// A device's last socket closed: tell the others and mark it offline so a
    /// reconnect with the same state broadcasts `Live::State` again.
    async fn device_gone(&self, ws: &WebSocket) {
        let Some(device) = self.device_of(ws) else { return };
        if self.state.get_websockets_with_tag(&user_tag(&device)).iter().any(|other| other != ws) {
            return;
        }
        let msg = serde_json::to_string(&DeviceLive::Gone { device: device.clone() }).unwrap_or_default();
        for other in self.state.get_websockets_with_tag(DEVICE) {
            if &other != ws {
                let _ = other.send_with_str(&msg);
            }
        }
        let key = dev_key(&device);
        if let Ok(Some(mut entry)) = self.state.storage().get::<Stored>(&key).await {
            if !entry.offline {
                entry.offline = true;
                let _ = self.state.storage().put(&key, &entry).await;
            }
        }
    }

    async fn stored_device(&self, device: &str) -> Result<Option<Stored>> {
        self.state.storage().get::<Stored>(&dev_key(device)).await
    }

    async fn stored_all(&self) -> Result<HashMap<String, Stored>> {
        let map = self.state.storage().list_with_options(ListOptions::new().prefix(DEV_PREFIX)).await?;
        let mut out = HashMap::new();
        for entry in map.entries() {
            let Ok(pair) = entry else { continue };
            let arr = worker::js_sys::Array::from(&pair);
            let Some(k) = arr.get(0).as_string() else { continue };
            let Some(id) = k.strip_prefix(DEV_PREFIX) else { continue };
            if let Ok(js_str) = worker::js_sys::JSON::stringify(&arr.get(1)) {
                if let Some(raw) = js_str.as_string() {
                    if let Ok(stored) = serde_json::from_str::<Stored>(&raw) {
                        out.insert(id.to_string(), stored);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Stores `device`'s state under its own key; a change goes to the other
    /// devices at once. Unchanged reports only refresh presence now and then.
    async fn report(&self, device: &str, state: DeviceState) -> Result<()> {
        let now = now_ms();
        let old = self.stored_device(device).await?;
        let changed = old.as_ref().is_none_or(|old| old.offline || old.state.differs(&state, now.saturating_sub(old.at)));
        if !changed && old.as_ref().is_some_and(|old| now.saturating_sub(old.at) < REFRESH_MS) {
            return Ok(());
        }
        if changed {
            let msg = serde_json::to_string(&DeviceLive::State { device: device.to_string(), state: state.clone() }).unwrap_or_default();
            let own = user_tag(device);
            for ws in self.state.get_websockets_with_tag(DEVICE) {
                if !self.state.get_tags(&ws).contains(&own) {
                    let _ = ws.send_with_str(&msg);
                }
            }
        }
        self.state.storage().put(&dev_key(device), &Stored { state, at: now, offline: false }).await
    }

    /// Devices with an open socket or a recent report, with their states.
    /// Devices report only changes, so a playing song's position is moved on
    /// by the time since its report.
    async fn online(&self) -> Result<Vec<(String, DeviceState)>> {
        let now = now_ms();
        let all = self.stored_all().await?;
        let mut stale = Vec::new();
        let mut out = Vec::new();
        for (id, mut s) in all {
            let has_ws = !self.state.get_websockets_with_tag(&user_tag(&id)).is_empty();
            if !has_ws && now.saturating_sub(s.at) >= KEEP_MS {
                stale.push(dev_key(&id));
                continue;
            }
            if (!s.offline && now.saturating_sub(s.at) < PRESENCE_MS) || has_ws {
                if s.state.playing {
                    let position = s.state.position_ms.saturating_add(now.saturating_sub(s.at));
                    s.state.position_ms = s.state.duration_ms.map_or(position, |d| position.min(d));
                }
                out.push((id, s.state));
            }
        }
        for key in stale {
            let _ = self.state.storage().delete(&key).await;
        }
        Ok(out)
    }

    /// A device just connected: advertise direct-command support, then send the
    /// other devices' states so it needs no poll to show them.
    async fn greet(&self, ws: &WebSocket, device: &str) -> Result<()> {
        let _ = ws.send_with_str(serde_json::to_string(&DeviceLive::Ready).unwrap_or_default());
        for (id, state) in self.online().await? {
            if id != device {
                let _ = ws.send_with_str(serde_json::to_string(&DeviceLive::State { device: id, state }).unwrap_or_default());
            }
        }
        Ok(())
    }
}

impl DurableObject for JamRoom {
    fn new(state: State, _env: Env) -> Self {
        Self { state }
    }

    async fn fetch(&self, mut req: Request) -> Result<Response> {
        match req.path().as_str() {
            "/connect" => {
                // Answered by the runtime itself: keepalives never wake the room.
                if let Ok(pair) = worker::worker_sys::WebSocketRequestResponsePair::new(LIVE_PING, LIVE_PONG) {
                    self.state.set_websocket_auto_response(&pair);
                }
                let role = req.headers().get("x-glyph-role")?.unwrap_or_default();
                let handle = req.headers().get("x-glyph-handle")?.unwrap_or_default();
                let v2 = req.headers().get("x-glyph-live-v")?.as_deref() == Some("2");
                if !matches!(role.as_str(), HOST | GUEST | DEVICE) || handle.is_empty() {
                    return Response::error("bad connect", 400);
                }
                let pair = WebSocketPair::new()?;
                let tag = user_tag(&handle);
                match (role.as_str(), v2) {
                    (HOST, true) => self.state.accept_websocket_with_tags(&pair.server, &[HOST, tag.as_str(), V2, HOST_V2]),
                    (GUEST, true) => self.state.accept_websocket_with_tags(&pair.server, &[GUEST, tag.as_str(), V2]),
                    _ => self.state.accept_websocket_with_tags(&pair.server, &[role.as_str(), tag.as_str()]),
                }
                if role == HOST {
                    if v2 {
                        let _ = pair.server.send_with_str(serde_json::to_string(&Live::Ready).unwrap_or_default());
                    }
                    self.tell_guests(true);
                } else if role == GUEST {
                    if v2 {
                        let _ = pair.server.send_with_str(serde_json::to_string(&Live::Ready).unwrap_or_default());
                    }
                    // Guests learn right away whether the host is on push too;
                    // if not, they keep asking.
                    let online = !self.state.get_websockets_with_tag(HOST).is_empty();
                    let _ = pair.server.send_with_str(serde_json::to_string(&Live::Host { online }).unwrap_or_default());
                } else if role == DEVICE {
                    self.greet(&pair.server, &handle).await?;
                }
                Response::from_websocket(pair.client)
            }
            "/states" => {
                let s: States = req.json().await?;
                if let Some(state) = s.report {
                    self.report(&s.device, state).await?;
                }
                Response::from_json(&self.online().await?)
            }
            "/send" => {
                let s: Send = req.json().await?;
                let sockets = if s.to == "all" { self.state.get_websockets() } else { self.state.get_websockets_with_tag(&s.to) };
                let mut delivered = false;
                for ws in sockets {
                    if let Some(msg) = &s.msg {
                        if ws.send_with_str(msg).is_ok() {
                            delivered = true;
                        }
                    }
                    if let Some(code) = s.close {
                        let _ = ws.close(Some(code), Some(""));
                    }
                }
                Response::from_json(&serde_json::json!({ "delivered": delivered }))
            }
            _ => Response::error("not found", 404),
        }
    }

    /// Devices report playback state and relay direct controls; Jam guests
    /// relay direct ops to the host, and Jam hosts push fast position updates.
    async fn websocket_message(&self, ws: WebSocket, message: WebSocketIncomingMessage) -> Result<()> {
        let WebSocketIncomingMessage::String(text) = message else { return Ok(()) };
        if text.len() > MAX_REPORT {
            return Ok(());
        }
        if let Some(device) = self.device_of(&ws) {
            match serde_json::from_str::<DeviceLive>(&text) {
                Ok(DeviceLive::Report { mut state }) => {
                    if state.volume.is_finite() && (0.0..=1.0).contains(&state.volume) {
                        state.upcoming.truncate(glyph_protocol::playback::MAX_SYNC_UPCOMING);
                        state.manual_len = state.manual_len.min(state.upcoming.len());
                        if state.audio_fx.is_some_and(|fx| !fx.is_valid()) {
                            state.audio_fx = None;
                        }
                        self.report(&device, state).await?;
                    }
                }
                Ok(DeviceLive::Send { target, command }) => {
                    if target.is_empty() || target == device || command.requires_confirm() || command.validate().is_err() {
                        return Ok(());
                    }
                    let sockets = self.state.get_websockets_with_tag(&user_tag(&target));
                    let target_ok = !sockets.is_empty()
                        && self
                            .stored_device(&target)
                            .await?
                            .is_some_and(|s| s.state.available && s.state.live_commands);
                    if target_ok {
                        let msg = serde_json::to_string(&DeviceLive::Command { command }).unwrap_or_default();
                        let mut sent = false;
                        for target_ws in sockets {
                            if target_ws.send_with_str(&msg).is_ok() {
                                sent = true;
                            }
                        }
                        if sent {
                            return Ok(());
                        }
                    }
                    // Target is not reachable live: prompt sender to refresh.
                    let gone = serde_json::to_string(&DeviceLive::Gone { device: target }).unwrap_or_default();
                    let _ = ws.send_with_str(&gone);
                }
                _ => {}
            }
            return Ok(());
        }
        let tags = self.state.get_tags(&ws);
        if tags.iter().any(|t| t == GUEST) {
            let Some(handle) = tags.iter().find_map(|t| t.strip_prefix("u:").map(String::from)) else {
                return Ok(());
            };
            if let Ok(Live::SendOp { op }) = serde_json::from_str::<Live>(&text) {
                if matches!(op, Op::Join | Op::Leave | Op::Knock) {
                    return Ok(());
                }
                let hosts = self.state.get_websockets_with_tag(HOST_V2);
                if !hosts.is_empty() {
                    let msg = serde_json::to_string(&Live::Op {
                        op: OpFrom { from: handle, op, avatar: None },
                    })
                    .unwrap_or_default();
                    for h in hosts {
                        let _ = h.send_with_str(&msg);
                    }
                }
            }
        } else if tags.iter().any(|t| t == HOST) {
            if let Ok(Live::PushNow { mut now }) = serde_json::from_str::<Live>(&text) {
                let t = now_ms();
                if now.at_ms.abs_diff(t) > MAX_CLOCK_SKEW {
                    now.at_ms = t;
                }
                let msg = serde_json::to_string(&Live::Now { rev: 0, now, server_ms: t }).unwrap_or_default();
                for g in self.state.get_websockets_with_tag(GUEST) {
                    if self.state.get_tags(&g).iter().any(|tag| tag == V2) {
                        let _ = g.send_with_str(&msg);
                    }
                }
            }
        }
        Ok(())
    }

    async fn websocket_close(&self, ws: WebSocket, code: usize, _reason: String, _was_clean: bool) -> Result<()> {
        self.gone(&ws);
        self.device_gone(&ws).await;
        // Completes the closing handshake (1005/1006 cannot be sent back).
        let code = u16::try_from(code).ok().filter(|c| !matches!(c, 1005 | 1006)).unwrap_or(1000);
        let _ = ws.close(Some(code), Some(""));
        Ok(())
    }

    async fn websocket_error(&self, ws: WebSocket, _error: worker::Error) -> Result<()> {
        self.gone(&ws);
        self.device_gone(&ws).await;
        Ok(())
    }
}

/// The core's pushes, through the jam's room.
pub struct RoomPush {
    pub ns: ObjectNamespace,
}

#[async_trait(?Send)]
impl JamPush for RoomPush {
    async fn send(&self, code: &str, to: To, msg: Option<&str>, close: Option<u16>) {
        let to = match to {
            To::All => "all".to_string(),
            To::Host => HOST.to_string(),
            To::HostV2 => HOST_V2.to_string(),
            To::Guests => GUEST.to_string(),
            To::Member(handle) => user_tag(&handle),
        };
        let body = Send { to, msg: msg.map(String::from), close };
        let work = async {
            let stub = self.ns.get_by_name(code)?;
            let headers = Headers::new();
            headers.set("content-type", "application/json")?;
            let mut init = RequestInit::new();
            init.with_method(worker::Method::Post)
                .with_headers(headers)
                .with_body(Some(serde_json::to_string(&body).map_err(|e| worker::Error::RustError(e.to_string()))?.into()));
            stub.fetch_with_request(Request::new_with_init("https://jam-room/send", &init)?).await
        };
        if let Err(e) = work.await {
            worker::console_error!("jam push failed: {e}");
        }
    }

    async fn send_delivered(&self, code: &str, to: To, msg: &str) -> bool {
        let to = match to {
            To::All => "all".to_string(),
            To::Host => HOST.to_string(),
            To::HostV2 => HOST_V2.to_string(),
            To::Guests => GUEST.to_string(),
            To::Member(handle) => user_tag(&handle),
        };
        let body = Send { to, msg: Some(msg.to_string()), close: None };
        let work = async {
            let stub = self.ns.get_by_name(code)?;
            let headers = Headers::new();
            headers.set("content-type", "application/json")?;
            let mut init = RequestInit::new();
            init.with_method(worker::Method::Post)
                .with_headers(headers)
                .with_body(Some(serde_json::to_string(&body).map_err(|e| worker::Error::RustError(e.to_string()))?.into()));
            let mut resp = stub.fetch_with_request(Request::new_with_init("https://jam-room/send", &init)?).await?;
            if resp.status_code() != 200 {
                return Ok::<bool, worker::Error>(false);
            }
            let val: serde_json::Value = resp.json().await?;
            Ok(val["delivered"].as_bool().unwrap_or(false))
        };
        work.await.unwrap_or(false)
    }

    async fn playback_states(&self, scope: &str, device: &str, report: Option<&DeviceState>) -> Option<Vec<(String, DeviceState)>> {
        let body = States { device: device.to_string(), report: report.cloned() };
        let work = || async {
            let stub = self.ns.get_by_name(scope)?;
            let headers = Headers::new();
            headers.set("content-type", "application/json")?;
            let mut init = RequestInit::new();
            init.with_method(worker::Method::Post)
                .with_headers(headers)
                .with_body(Some(serde_json::to_string(&body).map_err(|e| worker::Error::RustError(e.to_string()))?.into()));
            let url = if scope.starts_with("playback:") { "https://playback-room/states" } else { "https://jam-room/states" };
            let mut resp = stub.fetch_with_request(Request::new_with_init(url, &init)?).await?;
            if resp.status_code() != 200 {
                return Err(worker::Error::RustError(format!("status {}", resp.status_code())));
            }
            resp.json::<Vec<(String, DeviceState)>>().await
        };
        // The room may just have moved or restarted; asking twice changes nothing.
        let states = match work().await {
            Err(_) => work().await,
            ok => ok,
        };
        match states {
            Ok(states) => Some(states),
            Err(e) => {
                worker::console_error!("playback states failed: {e}");
                None
            }
        }
    }
}

/// Hands an app's WebSocket to the jam's room (`live`: `<role> <handle> [v2]`,
/// as the core checked it).
pub async fn connect(env: &Env, code: &str, live: &str) -> Result<worker::Response> {
    let mut parts = live.split_whitespace();
    let role = parts.next().unwrap_or_default();
    let handle = parts.next().unwrap_or_default();
    let v2 = parts.next() == Some("v2");
    let open = || async {
        let stub = env.durable_object(BINDING)?.get_by_name(code)?;
        let headers = Headers::new();
        headers.set("upgrade", "websocket")?;
        headers.set("x-glyph-role", role)?;
        headers.set("x-glyph-handle", handle)?;
        if v2 {
            headers.set("x-glyph-live-v", "2")?;
        }
        let mut init = RequestInit::new();
        init.with_method(worker::Method::Get).with_headers(headers);
        let url = if code.starts_with("playback:") { "https://playback-room/connect" } else { "https://jam-room/connect" };
        stub.fetch_with_request(Request::new_with_init(url, &init)?).await
    };
    // The room may just have moved or restarted: try a second time.
    match open().await {
        Err(_) => open().await,
        ok => ok,
    }
}
