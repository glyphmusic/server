//! Private, expiring playback mailboxes. Identity always comes from authentication.
use super::*;
use glyph_protocol::playback::{Delivery, Output, Poll, Receipt, Send, State};

pub const LIVE_HEADER: &str = "x-glyph-playback-live";

const PREFIX: &str = "/v1/devices/playback/";
const BODY_LIMIT: usize = 256 * 1024;
const PRESENCE_TTL: u64 = 45_000;
const COMMAND_TTL: u64 = 30_000;
const WS_TICKET_SCOPE: &str = "_ws_ticket";
const WS_TICKET_TTL: u64 = 30_000;

/// Non-music account sessions (Glyph ID page, Glyph Browser) never play music
/// or receive offline downloads, so they do not belong in playback poll lists.
fn is_non_music_device(d: &Device) -> bool {
    if !d.service.is_empty() && !d.service.eq_ignore_ascii_case("music") {
        return true;
    }
    let n = d.name.trim().to_ascii_lowercase();
    n.starts_with("glyph id") || n.starts_with("glyph browser")
}

impl Accounts {
    pub(super) async fn playback_route(
        &self,
        svc: &Arc<Services>,
        req: &Request,
        path: &str,
    ) -> Result<Response, ApiErr> {
        let now = svc.rt.now_ms();
        // Browser WebSocket upgrade authenticated via single-use 30s ticket
        // (browsers cannot attach custom Authorization headers to WebSocket).
        if req.method == Method::Get && path == "/v1/devices/playback/live" && req.header("authorization").is_none() {
            if let Some(ticket) = req.query.get("ticket") {
                if self.push.is_none() { return Err(ApiErr::not_found("playback push unavailable")); }
                if !req.header("upgrade").is_some_and(|u| u.eq_ignore_ascii_case("websocket")) {
                    return Err(ApiErr::new(426, "websocket_required", "connect with a WebSocket"));
                }
                if ticket.len() != 32 || !ticket.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(unauthorized());
                }
                let Some(val) = self.store.mcp_get(WS_TICKET_SCOPE, ticket, now).await.map_err(store_err)? else {
                    return Err(unauthorized());
                };
                let _ = self.store.mcp_delete(WS_TICKET_SCOPE, ticket).await;
                let Some((user_id, device_id)) = val.split_once(':') else {
                    return Err(unauthorized());
                };
                self.limit(svc, &format!("playback-live:{device_id}"), 60, 3600).await?;
                return Ok(Response {
                    status: 200,
                    headers: vec![(LIVE_HEADER.into(), format!("{user_id} {device_id}"))],
                    body: Body::Bytes(vec![]),
                });
            }
        }
        let a = self.auth(svc, req).await?;
        if req.method != Method::Post && !(req.method == Method::Get && path.ends_with("/live")) {
            return Err(method());
        }
        let scope = format!("playback:{}", a.user.id);
        let devices = self.store.devices(&a.user.id).await.map_err(store_err)?;
        // Every report passes here: counted where it costs no database write.
        if let RateDecision::Limited { retry_after_s } = svc.limiter.check_often(&format!("playback:{}", a.device.id), 600, 60).await {
            return Err(ApiErr::rate_limited(retry_after_s));
        }
        match path.strip_prefix(PREFIX) {
            Some("live/ticket") => {
                if self.push.is_none() { return Err(ApiErr::not_found("playback push unavailable")); }
                self.limit(svc, &format!("playback-live:{}", a.device.id), 60, 3600).await?;
                let ticket = hex(&self.random(16));
                let val = format!("{}:{}", a.user.id, a.device.id);
                self.store.mcp_put(WS_TICKET_SCOPE, &ticket, &val, now + WS_TICKET_TTL).await.map_err(store_err)?;
                Ok(Response::json(200, &serde_json::json!({ "ticket": ticket })))
            }
            Some("live") => {
                if self.push.is_none() { return Err(ApiErr::not_found("playback push unavailable")); }
                if !req.header("upgrade").is_some_and(|u| u.eq_ignore_ascii_case("websocket")) { return Err(ApiErr::new(426, "websocket_required", "connect with a WebSocket")); }
                self.limit(svc, &format!("playback-live:{}", a.device.id), 60, 3600).await?;
                Ok(Response { status: 200, headers: vec![(LIVE_HEADER.into(), format!("{} {}", a.user.id, a.device.id))], body: Body::Bytes(vec![]) })
            }
            Some("ack") => {
                let mut receipt: Receipt = json_body(req, 4096)?;
                if receipt.id.len() != 16 || !receipt.id.bytes().all(|c| c.is_ascii_hexdigit()) { return Err(ApiErr::bad_request("invalid receipt")); }
                let key = format!("delivery:{}:{}", a.device.id, receipt.id);
                if self.store.mcp_get(&scope, &key, now).await.map_err(store_err)?.is_none() { return Err(ApiErr::not_found("command expired or not addressed to this device")); }
                receipt.done = true;
                receipt.error = receipt.error.map(|e| e.chars().take(512).collect());
                self.store.mcp_put(&scope, &format!("receipt:{}", receipt.id), &serde_json::to_string(&receipt).unwrap(), now + COMMAND_TTL).await.map_err(store_err)?;
                self.store.mcp_delete(&scope, &key).await.map_err(store_err)?;
                if let Some(push) = &self.push {
                    if let Ok(Some(sender)) = self.store.mcp_get(&scope, &format!("sender:{}", receipt.id), now).await {
                        let frame = serde_json::to_string(&glyph_protocol::playback::Live::Receipt { receipt: receipt.clone() }).unwrap_or_default();
                        push.send(&scope, jam::To::Member(sender), Some(&frame), None).await;
                    }
                }
                Ok(Response::json(200, &receipt))
            }
            Some("receipt") => {
                let receipt: Receipt = json_body(req, 4096)?;
                let owner = self.store.mcp_get(&scope, &format!("sender:{}", receipt.id), now).await.map_err(store_err)?;
                if owner.as_deref() != Some(a.device.id.as_str()) { return Err(ApiErr::not_found("command not sent by this device")); }
                let receipt = self.store.mcp_get(&scope, &format!("receipt:{}", receipt.id), now).await.map_err(store_err)?.and_then(|v| serde_json::from_str::<Receipt>(&v).ok()).unwrap_or(receipt);
                Ok(Response::json(200, &receipt))
            }
            Some("poll") => {
                let mut state: State = json_body(req, BODY_LIMIT)?;
                if !state.volume.is_finite() || !(0.0..=1.0).contains(&state.volume) {
                    return Err(ApiErr::bad_request("invalid volume"));
                }
                state.upcoming.truncate(glyph_protocol::playback::MAX_SYNC_UPCOMING);
                state.manual_len = state.manual_len.min(state.upcoming.len());
                if state.audio_fx.is_some_and(|fx| !fx.is_valid()) {
                    state.audio_fx = None;
                }
                let mut online = self.playback_states(&scope, &a.device.id, Some(&state), &devices, now).await?;
                let mut outputs = Vec::new();
                for device in devices {
                    let state = online.remove(&device.id);
                    if device.id != a.device.id && state.is_none() && is_non_music_device(&device) {
                        continue;
                    }
                    outputs.push(Output {
                        device: wire_device(&device, &a.device.id),
                        online: state.is_some(),
                        state: state.unwrap_or_default(),
                    });
                }
                let commands = self
                    .store
                    .mcp_take(&scope, &format!("command:{}:", a.device.id), now)
                    .await
                    .map_err(store_err)?
                    .into_iter()
                    .filter_map(|(_, v)| serde_json::from_str(&v).ok())
                    .collect();
                let deliveries = self.store.mcp_list(&scope, &format!("delivery:{}:", a.device.id), now).await.map_err(store_err)?.into_iter().filter_map(|(_, v)| serde_json::from_str(&v).ok()).collect();
                Ok(Response::json(
                    200,
                    &Poll {
                        devices: outputs,
                        commands,
                        deliveries,
                    },
                ))
            }
            Some("command") => {
                let send: Send = json_body(req, BODY_LIMIT)?;
                if let Some(request_id) = &send.request_id {
                    if request_id.len() != 32 || !request_id.bytes().all(|b| b.is_ascii_hexdigit()) { return Err(ApiErr::bad_request("invalid command request id")); }
                    if let Some(id) = self.store.mcp_get(&scope, &format!("request:{}:{request_id}", a.device.id), now).await.map_err(store_err)? {
                        return Ok(Response::json(200, &serde_json::json!({"id":id})));
                    }
                }
                if !devices.iter().any(|d| d.id == send.target) {
                    return Err(ApiErr::not_found("device is not in this account"));
                }
                let state = self.playback_states(&scope, &a.device.id, None, &devices, now).await?.remove(&send.target);
                let confirm = req.query.get("confirm").is_some_and(|s| s == "1");
                let Some(target_state) = state.filter(|s| s.available && (!confirm || s.acknowledgements)) else {
                    return Err(ApiErr::new(
                        409,
                        "device_unavailable",
                        "device is offline or busy",
                    ));
                };
                if let Err(msg) = send.command.validate() {
                    return Err(ApiErr::bad_request(msg));
                }
                // Fast path: unconfirmed controls to a live-capable device go straight
                // over its WebSocket without touching D1.
                if !confirm && target_state.live_commands {
                    if let Some(push) = &self.push {
                        let frame = serde_json::to_string(&glyph_protocol::playback::Live::Command {
                            command: send.command.clone(),
                        })
                        .unwrap();
                        if push.send_delivered(&scope, jam::To::Member(send.target.clone()), &frame).await {
                            return Ok(Response::json(200, &serde_json::json!({"id": None::<String>})));
                        }
                    }
                }
                let id = hex(&self.random(8));
                let key = if confirm { format!("delivery:{}:{id}", send.target) } else { format!("command:{}:{now:020}:{id}", send.target) };
                let payload = if confirm { serde_json::to_string(&Delivery { id: id.clone(), command: send.command.clone() }).unwrap() } else { serde_json::to_string(&send.command).unwrap() };
                self.store
                    .mcp_put(
                        &scope,
                        &key,
                        &payload,
                        now + COMMAND_TTL,
                    )
                    .await
                    .map_err(store_err)?;
                if confirm { self.store.mcp_put(&scope, &format!("sender:{id}"), &a.device.id, now + COMMAND_TTL * 2).await.map_err(store_err)?; }
                if confirm {
                    if let Some(request_id) = send.request_id { self.store.mcp_put(&scope, &format!("request:{}:{request_id}", a.device.id), &id, now + COMMAND_TTL * 2).await.map_err(store_err)?; }
                }
                if let Some(push) = &self.push { push.send(&scope, jam::To::Member(send.target), Some("{\"t\":\"wake\"}"), None).await; }
                Ok(Response::json(200, &serde_json::json!({"id": if confirm { Some(id) } else { None }})))
            }
            _ => Err(ApiErr::not_found("unknown playback endpoint")),
        }
    }

    /// States of the account's online devices, after storing `report` as
    /// `me`'s. The push room keeps them when there is one (no database
    /// writes); otherwise they expire in the account store.
    async fn playback_states(
        &self,
        scope: &str,
        me: &str,
        report: Option<&State>,
        devices: &[Device],
        now: u64,
    ) -> Result<std::collections::HashMap<String, State>, ApiErr> {
        if devices.iter().all(|d| d.id == me) {
            let mut online = std::collections::HashMap::new();
            if let Some(state) = report {
                online.insert(me.to_string(), state.clone());
            }
            return Ok(online);
        }
        if let Some(push) = &self.push {
            if let Some(states) = push.playback_states(scope, me, report).await {
                return Ok(states.into_iter().collect());
            }
        }
        if let Some(state) = report {
            self.store
                .mcp_put(scope, &format!("state:{me}"), &serde_json::to_string(state).unwrap(), now + PRESENCE_TTL)
                .await
                .map_err(store_err)?;
        }
        let mut online = std::collections::HashMap::new();
        for device in devices {
            if let Some(state) = self
                .store
                .mcp_get(scope, &format!("state:{}", device.id), now)
                .await
                .map_err(store_err)?
                .and_then(|raw| serde_json::from_str::<State>(&raw).ok())
            {
                online.insert(device.id.clone(), state);
            }
        }
        Ok(online)
    }
}
