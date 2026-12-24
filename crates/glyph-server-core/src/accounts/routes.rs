use super::*;

impl Accounts {
    // All quota checks and writes share a durable per-account lease. A unique
    // owner prevents a late cleanup from releasing the next writer's lease.
    pub(super) async fn storage_write<T>(&self, user: &str, now: u64, write: impl std::future::Future<Output = Result<T, ApiErr>>) -> Result<T, ApiErr> {
        let owner = self.token("write_");
        if !self.store.reserve_storage(user, &owner, now).await.map_err(store_err)? {
            return Err(ApiErr::unavailable("account storage busy, retry shortly"));
        }
        let result = write.await;
        self.store.consume_entry("storage_write", user, &owner).await.map_err(store_err)?;
        result
    }

    pub(super) async fn dispatch(&self, svc: &Arc<Services>, req: &Request) -> Result<Response, ApiErr> {
        let path = req.path.trim_end_matches('/');
        if path.starts_with("/v1/devices/playback/") {
            return self.playback_route(svc, req, path).await;
        }
        if mcp::owns(path) {
            return self.mcp_route(svc, req, path).await;
        }
        if plugins::owns(path) {
            return self.plugin_route(svc, req, path).await;
        }
        if jam::owns(path) {
            return self.jam_route(svc, req, path).await;
        }
        if collab::owns(path) {
            return self.collab_route(svc, req, path).await;
        }
        if path == "/v1/badges" || path.starts_with("/v1/badges/") {
            return self.badge_route(svc, req, path).await;
        }
        if supporter::owns(path) {
            return self.supporter_route(svc, req, path).await;
        }
        let m = req.method;
        if m == Method::Options {
            return Ok(Response { status: 204, headers: vec![("allow".into(), "GET, POST, PUT, PATCH, DELETE, OPTIONS".into())], body: Body::Bytes(vec![]) });
        }
        let now = svc.rt.now_ms();
        let ip = req.limit_ip().unwrap_or_else(|| "unknown".into());

        if let Some(id) = path.strip_prefix("/account/login/") {
            if m != Method::Get {
                return Err(method());
            }
            // Official hosts show it on the Glyph ID host (older apps still open api.*).
            if let Some(id_origin) = crate::site::id_origin(req).filter(|_| crate::site::site_host(req) != crate::site::SiteHost::Id) {
                let q = req.query.get("action").filter(|a| a.bytes().all(|b| b.is_ascii_lowercase())).map(|a| format!("?action={a}")).unwrap_or_default();
                return Ok(redirect(&format!("{id_origin}/account/login/{id}{q}"), "no-store"));
            }
            return Ok(page(req));
        }
        if let Some(hash_hex) = path.strip_prefix("/v1/covers/") {
            if m != Method::Get {
                return Err(method());
            }
            return self.cached_cover(svc, req, hash_hex).await;
        }
        if let Some(h) = path.strip_prefix("/v1/account/handle/") {
            if m != Method::Get {
                return Err(method());
            }
            self.limit(svc, &format!("acct-handle:{ip}"), 30, 60).await?;
            let check = match normalize_handle(h) {
                Err(reason) => HandleCheck { handle: h.to_ascii_lowercase(), available: false, reason: Some(reason.into()) },
                Ok(h) => {
                    let free = self.store.handle_free(&h, now).await.map_err(store_err)?;
                    HandleCheck { handle: h, available: free, reason: (!free).then(|| "taken".into()) }
                }
            };
            return Ok(Response::json(200, &check));
        }
        if let Some(h) = path.strip_prefix("/v1/account/password/salt/") {
            if m != Method::Get {
                return Err(method());
            }
            self.limit(svc, &format!("acct-salt:{ip}"), 30, 60).await?;
            let salt = match normalize_handle(h) {
                Ok(h) => self.store.user_by_handle(&h).await.map_err(store_err)?.and_then(|u| u.pw_salt),
                Err(_) => None,
            };
            let salt = salt.ok_or_else(|| ApiErr::new(404, "no_password", "no password set for this handle"))?;
            return Ok(Response::json(200, &PasswordSalt { salt }));
        }
        if path == "/v1/favicon" {
            return self.favicon(svc, req).await;
        }
        if path == "/v1/services" {
            if m != Method::Get {
                return Err(method());
            }
            // The test copy (debug.glyph.my) keeps local paths, so its links stay on the test hosts.
            let d_host = crate::site::service_host();
            let official = !crate::site::is_debug_host(req)
                && !self.origin.contains("debug.glyph.my")
                && (crate::site::is_official_host(req) || self.origin.contains(&d_host));
            return Ok(Response::json(200, &services::catalog_for(official)));
        }
        if path == "/v1/account/services" || path.starts_with("/v1/account/services/") {
            let a = self.auth(svc, req).await?;
            if path == "/v1/account/services" {
                if m != Method::Get {
                    return Err(method());
                }
                return Ok(Response::json(200, &self.service_sessions(&a.user.id, now).await?));
            }
            let sid = path.trim_start_matches("/v1/account/services/");
            if sid.is_empty() || sid.contains('/') {
                return Err(ApiErr::not_found("no such service"));
            }
            return match m {
                Method::Delete => {
                    if !self.revoke_service_session(&a.user.id, sid, now).await? {
                        return Err(ApiErr::not_found("no such service"));
                    }
                    Ok(Response::json(200, &serde_json::json!({})))
                }
                _ => Err(method()),
            };
        }
        if path == "/v1/profile" || path.starts_with("/v1/profile/") || path.starts_with("/v1/profiles/") {
            return self.profile_route(svc, req, path).await;
        }
        if let Some(rest) = path.strip_prefix("/v1/devices/") {
            let a = self.auth(svc, req).await?;
            if rest == "self/signout" {
                if m != Method::Post {
                    return Err(method());
                }
                self.store.delete_device(&a.user.id, &a.device.id).await.map_err(store_err)?;
                return Ok(Response::json(200, &serde_json::json!({})));
            }
            if rest == "all/signout" {
                if m != Method::Post {
                    return Err(method());
                }
                self.store.delete_user_devices(&a.user.id).await.map_err(store_err)?;
                return Ok(Response::json(200, &serde_json::json!({})));
            }
            return match m {
                Method::Delete => {
                    if !self.store.delete_device(&a.user.id, rest).await.map_err(store_err)? {
                        return Err(ApiErr::not_found("no such device"));
                    }
                    Ok(Response::json(200, &serde_json::json!({})))
                }
                Method::Patch => {
                    let p: DevicePatch = json_body(req, 4096)?;
                    let mut d = self.store.devices(&a.user.id).await.map_err(store_err)?.into_iter().find(|d| d.id == rest).ok_or_else(|| ApiErr::not_found("no such device"))?;
                    d.name = clean_name(&p.name);
                    self.store.put_device(&d).await.map_err(store_err)?;
                    Ok(Response::json(200, &wire_device(&d, &a.device.id)))
                }
                _ => Err(method()),
            };
        }
        if let Some(name) = path.strip_prefix("/v1/sync/covers/") {
            return self.own_cover(svc, req, name).await;
        }
        if let Some(name) = path.strip_prefix("/v1/sync/backgrounds/") {
            return self.own_background(svc, req, name).await;
        }
        if path == "/v1/share" || path.starts_with("/v1/share/") || path.starts_with("/p/") || path.starts_with("/m/") || path.starts_with("/embed/p/") || path == "/oembed" {
            return self.share(svc, req, path).await;
        }

        match (path, m) {
            ("/v1/account/login/start", Method::Post) => {
                self.limit(svc, &format!("acct-start:{ip}"), 30, 600).await?;
                let r: LoginStartRequest = json_body(req, 4096)?;
                let login_id = b64(&self.random(16));
                let poll_secret = self.token("gs_");
                let login = Login {
                    id: login_id.clone(),
                    poll_hash: hash(&poll_secret),
                    user_code: self.user_code(),
                    device_name: clean_name(&r.device_name),
                    platform: clean_platform(&r.platform),
                    expires: now + LOGIN_TTL,
                    ..Default::default()
                };
                self.store.put_login(&login).await.map_err(store_err)?;
                // Relayed to the approving device only; the server cannot use
                // it without the part of the code it never sees.
                // Without a mailbox the devices pair as before, without the key.
                if let Some(pake) = r.pake.as_deref().filter(|p| valid_pake(p)) {
                    let _ = self.store.mcp_put(PAIR_SCOPE, &login.id, pake, login.expires).await;
                }
                Ok(Response::json(
                    200,
                    &LoginStartResponse {
                        url: format!("{}/account/login/{login_id}", crate::site::id_origin(req).unwrap_or_else(|| self.origin.trim_end_matches('/').to_string())),
                        login_id,
                        poll_secret,
                        user_code: login.user_code,
                        expires_in_s: LOGIN_TTL / SEC,
                    },
                ))
            }
            ("/v1/account/login/poll", Method::Post) => {
                let r: LoginPollRequest = json_body(req, 4096)?;
                let expired = || Ok(Response::json(200, &LoginPollResponse::Expired));
                let Some(login) = self.store.login(&r.login_id).await.map_err(store_err)? else {
                    // Finished, but the answer got lost: the same session again.
                    let Some(done) = self.store.mcp_get(DELIVERED_SCOPE, &r.login_id, now).await.map_err(store_err)? else { return expired() };
                    let Some(user_id) = done.strip_prefix(&format!("{}:", hash(&r.poll_secret))) else { return Err(unauthorized()) };
                    let Some(user) = self.store.user(user_id).await.map_err(store_err)? else { return expired() };
                    let new = NewSession::of_login(&r.login_id, &r.poll_secret);
                    return match self.delivered_session(&user, &new, now).await? {
                        Some(session) => Ok(Response::json(200, &LoginPollResponse::Done { session })),
                        None => expired(),
                    };
                };
                if login.poll_hash != hash(&r.poll_secret) {
                    return Err(unauthorized());
                }
                if login.expires <= now {
                    self.store.delete_login(&login.id).await.map_err(store_err)?;
                    return Ok(Response::json(200, &LoginPollResponse::Expired));
                }
                let Some(user_id) = login.user_id.clone() else {
                    return Ok(Response::json(200, &LoginPollResponse::Pending));
                };
                let Some(user) = self.store.user(&user_id).await.map_err(store_err)? else {
                    self.store.delete_login(&login.id).await.map_err(store_err)?;
                    return Ok(Response::json(200, &LoginPollResponse::Expired));
                };
                // The session comes first and the login goes last, so an error
                // in between leaves a sign-in the next poll can finish.
                let new = NewSession::of_login(&login.id, &r.poll_secret);
                let session = match self.delivered_session(&user, &new, now).await? {
                    Some(session) => session,
                    None => {
                        if self.service_full(&user, &login.device_name).await? {
                            return Ok(Response::json(200, &LoginPollResponse::DeviceLimit));
                        }
                        self.add_session(&user, new, &login.device_name, &login.platform, now).await?
                    }
                };
                let _ = self.store.mcp_put(DELIVERED_SCOPE, &login.id, &format!("{}:{}", login.poll_hash, user.id), now + DELIVERED_TTL).await;
                self.store.claim_login(&login).await.map_err(store_err)?;
                Ok(Response::json(200, &LoginPollResponse::Done { session }))
            }
            ("/v1/account/login/approve", Method::Post) => {
                let a = self.auth(svc, req).await?;
                self.limit(svc, &format!("acct-approve:{}", a.user.id), 10, 60).await?;
                let r: ApproveRequest = json_body(req, 1024)?;
                let code = normalize_user_code(&r.user_code).ok_or_else(|| ApiErr::bad_request("invalid code"))?;
                let mut login = self.store.login_by_code(&code).await.map_err(store_err)?
                    .filter(|l| l.expires > now && l.user_id.is_none())
                    .ok_or_else(|| ApiErr::not_found("unknown or expired code"))?;
                login.user_id = Some(a.user.id.clone());
                login.challenge = None;
                self.store.put_login(&login).await.map_err(store_err)?;
                let full = self.service_full(&a.user, &login.device_name).await?;
                let pake = self.store.mcp_get(PAIR_SCOPE, &login.id, now).await.ok().flatten();
                Ok(Response::json(
                    200,
                    &ApproveResponse { device_name: login.device_name, platform: login.platform, device_limit_reached: full, pake },
                ))
            }
            ("/v1/account/login/devices", Method::Post) | ("/v1/account/login/remove_device", Method::Post) => {
                let r: PageReq = json_body(req, 4096)?;
                let login = self.pending(svc, &r.login_id).await?;
                let (Some(user_id), Some(ph)) = (login.user_id.as_deref(), login.page_hash.as_deref()) else { return Err(unauthorized()) };
                if ph != hash(&r.page_secret) {
                    return Err(unauthorized());
                }
                if let Some(id) = r.device_id.as_deref().filter(|_| path.ends_with("remove_device")) {
                    self.store.delete_device(user_id, id).await.map_err(store_err)?;
                }
                let user = self.store.user(user_id).await.map_err(store_err)?.ok_or_else(unauthorized)?;
                let devices = self.store.devices(user_id).await.map_err(store_err)?;
                Ok(Response::json(200, &DevicesResponse { devices: devices.iter().map(|d| wire_device(d, "")).collect(), device_limit: user.device_limit }))
            }
            ("/v1/account/passkey/register/options", Method::Post) => {
                self.limit(svc, &format!("acct-wa:{ip}"), 60, 600).await?;
                let r: RegisterOptionsReq = json_body(req, 4096)?;
                let mut login = self.pending(svc, &r.login_id).await?;
                let (handle, user_id) = if login.link {
                    (login.pending_handle.clone().unwrap_or_default(), login.pending_user_id.clone().unwrap_or_default())
                } else {
                    self.check_account_cap(svc).await?;
                    let handle = normalize_handle(&r.handle).map_err(|why| ApiErr::new(400, &format!("handle_{why}"), "this handle cannot be used"))?;
                    if !self.store.handle_free(&handle, now).await.map_err(store_err)? {
                        return Err(ApiErr::new(409, "handle_taken", "this handle is taken"));
                    }
                    (handle, format!("u_{}", hex(&self.random(12))))
                };
                let challenge = self.challenge();
                login.challenge = Some(challenge.clone());
                login.pending_handle = Some(handle.clone());
                login.pending_user_id = Some(user_id.clone());
                self.store.put_login(&login).await.map_err(store_err)?;
                Ok(Response::json(200, &serde_json::json!({ "publicKey": {
                    "challenge": challenge,
                    "rp": { "id": self.rp_id(), "name": "Glyph" },
                    "user": { "id": b64(user_id.as_bytes()), "name": format!("@{handle}"), "displayName": format!("@{handle}") },
                    "pubKeyCredParams": [{ "type": "public-key", "alg": webauthn::ES256 }, { "type": "public-key", "alg": webauthn::RS256 }],
                    "authenticatorSelection": { "residentKey": "required", "requireResidentKey": true, "userVerification": "required" },
                    "attestation": "none",
                    "timeout": 120000
                }})))
            }
            ("/v1/account/passkey/register/verify", Method::Post) => {
                let r: RegisterVerifyReq = json_body(req, 64 * 1024)?;
                let login = self.pending(svc, &r.login_id).await?;
                let (Some(ch), Some(handle), Some(user_id)) = (login.challenge.clone(), login.pending_handle.clone(), login.pending_user_id.clone()) else {
                    return Err(ApiErr::bad_request("request options first"));
                };
                let cd = unb64(&r.client_data_json).ok_or_else(|| ApiErr::bad_request("bad base64"))?;
                let att = unb64(&r.attestation_object).ok_or_else(|| ApiErr::bad_request("bad base64"))?;
                let origins = self.origins();
                let cred = webauthn::verify_registration(&Expect { rp_id: self.rp_id(), origins: &origins, challenge: &ch }, &cd, &att)
                    .map_err(|e| ApiErr::new(400, "passkey_invalid", e.to_string()))?;
                let pk = Passkey { cred_id: cred.cred_id, user_id: user_id.clone(), alg: cred.alg, public_key: cred.public_key, sign_count: cred.sign_count, created_at: now };
                if self.store.passkey(&pk.cred_id).await.map_err(store_err)?.is_some() {
                    return Err(ApiErr::new(409, "passkey_exists", "this passkey is already registered"));
                }
                if login.link {
                    // Adding a passkey to a signed-in account: no new device, no new session.
                    self.store.user(&user_id).await.map_err(store_err)?.ok_or_else(unauthorized)?;
                    self.store.add_passkey(&pk).await.map_err(store_err)?;
                    self.store.delete_login(&login.id).await.map_err(store_err)?;
                    return Ok(Response::json(200, &serde_json::json!({ "handle": handle, "linked": true })));
                }
                self.check_account_cap(svc).await?;
                let recovery = self.recovery_code();
                let user = self.blank_user(user_id, handle, &recovery, now).await?;
                if !self.store.create_user(&user, Some(&pk), now).await.map_err(store_err)? {
                    return Err(ApiErr::new(409, "handle_taken", "this handle is taken"));
                }
                self.approve_on_page(req, now, login, &user, Some(recovery)).await
            }
            ("/v1/account/passkey/login/options", Method::Post) => {
                self.limit(svc, &format!("acct-wa:{ip}"), 60, 600).await?;
                let r: LoginIdReq = json_body(req, 4096)?;
                let mut login = self.pending(svc, &r.login_id).await?;
                let challenge = self.challenge();
                login.challenge = Some(challenge.clone());
                self.store.put_login(&login).await.map_err(store_err)?;
                Ok(Response::json(200, &serde_json::json!({ "publicKey": {
                    "challenge": challenge,
                    "rpId": self.rp_id(),
                    "allowCredentials": [],
                    "userVerification": "required",
                    "timeout": 120000
                }})))
            }
            ("/v1/account/passkey/login/verify", Method::Post) => {
                let r: AssertVerifyReq = json_body(req, 64 * 1024)?;
                let mut login = self.pending(svc, &r.login_id).await?;
                let Some(ch) = login.challenge.take() else { return Err(ApiErr::bad_request("request options first")) };
                // One attempt per challenge.
                self.store.put_login(&login).await.map_err(store_err)?;
                let bad = || ApiErr::new(400, "passkey_invalid", "unknown passkey");
                let pk = self.store.passkey(r.id.trim_end_matches('=')).await.map_err(store_err)?.ok_or_else(bad)?;
                if let Some(uh) = r.user_handle.as_deref().filter(|s| !s.is_empty()) {
                    if unb64(uh).as_deref() != Some(pk.user_id.as_bytes()) {
                        return Err(bad());
                    }
                }
                let cd = unb64(&r.client_data_json).ok_or_else(|| ApiErr::bad_request("bad base64"))?;
                let ad = unb64(&r.authenticator_data).ok_or_else(|| ApiErr::bad_request("bad base64"))?;
                let sig = unb64(&r.signature).ok_or_else(|| ApiErr::bad_request("bad base64"))?;
                let origins = self.origins();
                let count = webauthn::verify_assertion(&Expect { rp_id: self.rp_id(), origins: &origins, challenge: &ch }, pk.alg, &pk.public_key, pk.sign_count, &cd, &ad, &sig)
                    .map_err(|e| ApiErr::new(400, "passkey_invalid", e.to_string()))?;
                self.store.set_sign_count(&pk.cred_id, count).await.map_err(store_err)?;
                let user = self.store.user(&pk.user_id).await.map_err(store_err)?.ok_or_else(bad)?;
                self.approve_on_page(req, now, login, &user, None).await
            }
            ("/v1/account/recover", Method::Post) => {
                self.limit(svc, &format!("acct-recover:{ip}"), 5, 600).await?;
                let r: RecoverReq = json_body(req, 4096)?;
                let login = self.pending(svc, &r.login_id).await?;
                let handle = normalize_handle(&r.handle).map_err(|_| ApiErr::new(401, "recovery_failed", "handle or code wrong"))?;
                self.limit(svc, &format!("acct-recover-h:{handle}"), 5, 3600).await?;
                let user = self.store.user_by_handle(&handle).await.map_err(store_err)?
                    .filter(|u| u.recovery_hash == hash(r.recovery_code.trim()))
                    .ok_or_else(|| ApiErr::new(401, "recovery_failed", "handle or code wrong"))?;
                // A used code is replaced right away.
                let fresh = self.recovery_code();
                self.store.set_recovery(&user.id, &hash(&fresh)).await.map_err(store_err)?;
                self.approve_on_page(req, now, login, &user, Some(fresh)).await
            }
            ("/v1/account/login/continue", Method::Post) => {
                self.limit(svc, &format!("acct-cont:{ip}"), 20, 600).await?;
                let r: ContinueReq = json_body(req, 4096)?;
                let login = self.pending(svc, &r.login_id).await?;
                if login.link || login.user_id.is_some() {
                    return Err(ApiErr::bad_request("this sign-in is already finished"));
                }
                // A different tab may have changed accounts since the page loaded.
                let expired = || ApiErr::new(401, "remember_expired", "sign in again");
                if req.header("authorization").is_some() {
                    let a = self.auth(svc, req).await?;
                    if r.handle.as_deref() != Some(a.user.handle.as_str()) {
                        return Err(expired());
                    }
                    return self.approve_login(login, &a.user, None).await;
                }
                let (token, user) = self.remembered(req, now).await.ok_or_else(expired)?;
                if r.handle.is_some_and(|h| h != user.handle) {
                    return Err(expired());
                }
                // One use per token: a fresh one replaces it.
                let _ = self.store.mcp_delete(REMEMBER_SCOPE, &hash(&token)).await;
                self.approve_on_page(req, now, login, &user, None).await
            }
            ("/v1/account/login/forget", Method::Post) => {
                if let Some(token) = remember_token(req) {
                    let _ = self.store.mcp_delete(REMEMBER_SCOPE, &hash(&token)).await;
                }
                let mut r = Response::json(200, &serde_json::json!({ "ok": true }));
                r.headers.push(("set-cookie".into(), remember_cookie(req, "", 0)));
                Ok(r)
            }
            ("/v1/account/login/info", Method::Post) => {
                let r: LoginIdReq = json_body(req, 4096)?;
                let login = self.pending(svc, &r.login_id).await?;
                let has_password = if login.link {
                    match login.pending_user_id.as_deref() {
                        Some(uid) => self.store.user(uid).await.map_err(store_err)?.is_some_and(|u| u.pw_hash.is_some()),
                        None => false,
                    }
                } else {
                    false
                };
                let remembered = if login.link {
                    None
                } else if req.header("authorization").is_some() {
                    Some(self.auth(svc, req).await?.user.handle)
                } else {
                    self.remembered(req, now).await.map(|(_, u)| u.handle)
                };
                Ok(Response::json(200, &serde_json::json!({
                    "remembered": remembered,
                    "web_session": !login.link && req.header("authorization").is_some(),
                    "link": login.link,
                    "handle": if login.link { login.pending_handle.clone() } else { None },
                    "has_password": has_password,
                    "user_code": if login.link { None } else { Some(login.user_code.clone()) },
                })))
            }
            ("/v1/account/link/password", Method::Post) => {
                self.limit(svc, &format!("acct-link-pw:{ip}"), 20, 600).await?;
                let r: LinkPasswordReq = json_body(req, 4096)?;
                let (login, user) = self.link_login(svc, &r.login_id).await?;
                let salt = decode_exact(&r.salt, glyph_protocol::password_kdf::SALT_LEN, "salt")?;
                let key = decode_exact(&r.key, glyph_protocol::password_kdf::KEY_LEN, "key")?;
                self.store.set_password(&user.id, &b64(&salt), &key_hash(&key)).await.map_err(store_err)?;
                self.store.delete_login(&login.id).await.map_err(store_err)?;
                Ok(Response::json(200, &serde_json::json!({ "handle": user.handle, "password_saved": true })))
            }
            ("/v1/account/link/recovery_code", Method::Post) => {
                self.limit(svc, &format!("acct-link-rc:{ip}"), 10, 600).await?;
                let r: LoginIdReq = json_body(req, 4096)?;
                let (login, user) = self.link_login(svc, &r.login_id).await?;
                let fresh = self.recovery_code();
                self.store.set_recovery(&user.id, &hash(&fresh)).await.map_err(store_err)?;
                self.store.delete_login(&login.id).await.map_err(store_err)?;
                Ok(Response::json(200, &serde_json::json!({ "handle": user.handle, "recovery_code": fresh })))
            }
            ("/v1/account/link/delete", Method::Post) => {
                self.limit(svc, &format!("acct-link-del:{ip}"), 10, 600).await?;
                let r: LinkDeleteReq = json_body(req, 1024)?;
                let (_, user) = self.link_login(svc, &r.login_id).await?;
                if r.confirm_handle.trim().trim_start_matches('@').to_ascii_lowercase() != user.handle {
                    return Err(ApiErr::new(400, "handle_mismatch", "confirm_handle does not match"));
                }
                self.delete_account(&user.id, now).await?;
                Ok(Response::json(200, &serde_json::json!({ "handle": user.handle, "deleted": true })))
            }
            ("/v1/account/passkey/link", Method::Post) => {
                let a = self.auth(svc, req).await?;
                self.limit(svc, &format!("acct-link:{}", a.user.id), 10, 600).await?;
                let login_id = b64(&self.random(16));
                let login = Login {
                    id: login_id.clone(),
                    // Nobody polls a link login: an unguessable, unused poll hash.
                    poll_hash: hash(&self.token("gs_")),
                    user_code: self.user_code(),
                    device_name: a.device.name.clone(),
                    platform: a.device.platform.clone(),
                    pending_handle: Some(a.user.handle.clone()),
                    pending_user_id: Some(a.user.id.clone()),
                    link: true,
                    expires: now + LOGIN_TTL,
                    ..Default::default()
                };
                self.store.put_login(&login).await.map_err(store_err)?;
                Ok(Response::json(
                    200,
                    &LinkStartResponse { url: format!("{}/account/login/{login_id}", crate::site::id_origin(req).unwrap_or_else(|| self.origin.trim_end_matches('/').to_string())), expires_in_s: LOGIN_TTL / SEC },
                ))
            }
            ("/v1/account/login/password", Method::Post) | ("/v1/account/login/password_register", Method::Post) => {
                let r: PagePasswordReq = json_body(req, 4096)?;
                let login = self.pending(svc, &r.login_id).await?;
                if login.link || login.user_id.is_some() {
                    return Err(ApiErr::bad_request("this sign-in is already finished"));
                }
                let key = decode_exact(&r.key, glyph_protocol::password_kdf::KEY_LEN, "key")?;
                if path.ends_with("password_register") {
                    self.limit(svc, &format!("acct-signup:{ip}"), 5, 3600).await?;
                    self.check_account_cap(svc).await?;
                    let handle = normalize_handle(&r.handle).map_err(|why| ApiErr::new(400, &format!("handle_{why}"), "this handle cannot be used"))?;
                    let salt = decode_exact(r.salt.as_deref().unwrap_or_default(), glyph_protocol::password_kdf::SALT_LEN, "salt")?;
                    let recovery = self.recovery_code();
                    let mut user = self.blank_user(format!("u_{}", hex(&self.random(12))), handle, &recovery, now).await?;
                    user.pw_salt = Some(b64(&salt));
                    user.pw_hash = Some(key_hash(&key));
                    if !self.store.create_user(&user, None, now).await.map_err(store_err)? {
                        return Err(ApiErr::new(409, "handle_taken", "this handle is taken"));
                    }
                    return self.approve_on_page(req, now, login, &user, Some(recovery)).await;
                }
                self.limit(svc, &format!("acct-pw:{ip}"), 20, 600).await?;
                let failed = || ApiErr::new(401, "login_failed", "handle or password wrong");
                let handle = normalize_handle(&r.handle).map_err(|_| failed())?;
                self.limit(svc, &format!("acct-pw-h:{handle}"), 10, 3600).await?;
                let user = self.store.user_by_handle(&handle).await.map_err(store_err)?
                    .filter(|u| u.pw_hash.as_deref() == Some(key_hash(&key).as_str()))
                    .ok_or_else(failed)?;
                self.password_ok(svc, &handle).await;
                self.approve_on_page(req, now, login, &user, None).await
            }
            ("/v1/account/password/register", Method::Post) => {
                self.limit(svc, &format!("acct-signup:{ip}"), 5, 3600).await?;
                self.check_account_cap(svc).await?;
                let r: PasswordRegisterRequest = json_body(req, 4096)?;
                let handle = normalize_handle(&r.handle).map_err(|why| ApiErr::new(400, &format!("handle_{why}"), "this handle cannot be used"))?;
                let salt = decode_exact(&r.salt, glyph_protocol::password_kdf::SALT_LEN, "salt")?;
                let key = decode_exact(&r.key, glyph_protocol::password_kdf::KEY_LEN, "key")?;
                let recovery = self.recovery_code();
                let mut user = self.blank_user(format!("u_{}", hex(&self.random(12))), handle, &recovery, now).await?;
                user.pw_salt = Some(b64(&salt));
                user.pw_hash = Some(key_hash(&key));
                if !self.store.create_user(&user, None, now).await.map_err(store_err)? {
                    return Err(ApiErr::new(409, "handle_taken", "this handle is taken"));
                }
                let session = self.new_device(&user, &r.device_name, &r.platform, now).await?;
                Ok(Response::json(200, &SignupResponse { session, recovery_code: recovery }))
            }
            ("/v1/account/password/login", Method::Post) => {
                self.limit(svc, &format!("acct-pw:{ip}"), 20, 600).await?;
                let r: PasswordLoginRequest = json_body(req, 4096)?;
                let failed = || ApiErr::new(401, "login_failed", "handle or password wrong");
                let handle = normalize_handle(&r.handle).map_err(|_| failed())?;
                self.limit(svc, &format!("acct-pw-h:{handle}"), 10, 3600).await?;
                let key = decode_exact(&r.key, glyph_protocol::password_kdf::KEY_LEN, "key")?;
                let user = self.store.user_by_handle(&handle).await.map_err(store_err)?
                    .filter(|u| u.pw_hash.as_deref() == Some(key_hash(&key).as_str()))
                    .ok_or_else(failed)?;
                self.password_ok(svc, &handle).await;
                if self.service_full(&user, &r.device_name).await? {
                    return Err(ApiErr::new(409, "device_limit", "remove a device first"));
                }
                let session = self.new_device(&user, &r.device_name, &r.platform, now).await?;
                Ok(Response::json(200, &session))
            }
            // A device signed in without the password (passkey, browser) checks
            // it before deriving the key for the encrypted settings with it.
            ("/v1/account/password/check", Method::Post) => {
                let a = self.auth(svc, req).await?;
                self.limit(svc, &format!("acct-pw-h:{}", a.user.handle), 10, 3600).await?;
                let r: glyph_protocol::PasswordCheckRequest = json_body(req, 4096)?;
                let key = decode_exact(&r.key, glyph_protocol::password_kdf::KEY_LEN, "key")?;
                if a.user.pw_hash.as_deref() != Some(key_hash(&key).as_str()) {
                    // 403, not 401: the session itself is fine.
                    return Err(ApiErr::new(403, "wrong_password", "the password is wrong"));
                }
                self.password_ok(svc, &a.user.handle).await;
                Ok(Response::json(200, &serde_json::json!({ "ok": true })))
            }
            ("/v1/account/password", Method::Put) => {
                let a = self.auth(svc, req).await?;
                let r: PasswordSetRequest = json_body(req, 4096)?;
                let salt = decode_exact(&r.salt, glyph_protocol::password_kdf::SALT_LEN, "salt")?;
                let key = decode_exact(&r.key, glyph_protocol::password_kdf::KEY_LEN, "key")?;
                self.store.set_password(&a.user.id, &b64(&salt), &key_hash(&key)).await.map_err(store_err)?;
                let user = self.store.user(&a.user.id).await.map_err(store_err)?.ok_or_else(unauthorized)?;
                Ok(Response::json(200, &account_of(&user)))
            }
            ("/v1/account/token/refresh", Method::Post) => {
                self.limit(svc, &format!("acct-refresh:{ip}"), 30, 60).await?;
                let r: RefreshRequest = json_body(req, 4096)?;
                let mut d = self.device_by_refresh_or_grace(&hash(r.refresh_token.trim()), now).await?
                    .filter(|d| d.refresh_exp > now)
                    .ok_or_else(unauthorized)?;
                let user = self.store.user(&d.user_id).await.map_err(store_err)?.ok_or_else(unauthorized)?;
                check_session_ban(svc, &d, now)?;
                let prev_access_hash = d.access_hash.clone();
                let prev_refresh_hash = d.refresh_hash.clone();
                let access = self.token("ga_");
                let refresh = self.token("gr_");
                d.access_hash = hash(&access);
                d.access_exp = now + ACCESS_TTL;
                d.refresh_hash = hash(&refresh);
                d.refresh_exp = now + REFRESH_TTL;
                d.last_seen = now;
                if req.approximate_location.is_some() { d.approximate_location = req.approximate_location.clone(); }
                // The way back for a lost answer is stored before the old tokens end.
                let owner = format!("{}:{}", d.user_id, d.id);
                let _ = self.store.mcp_put(PREV_ACCESS_SCOPE, &prev_access_hash, &owner, now + PREV_ACCESS_TTL).await;
                let _ = self.store.mcp_put(PREV_REFRESH_SCOPE, &prev_refresh_hash, &owner, now + PREV_REFRESH_TTL).await;
                self.store.put_device(&d).await.map_err(store_err)?;
                Ok(Response::json(
                    200,
                    &Session { access_token: access, refresh_token: refresh, access_expires_in_s: ACCESS_TTL / SEC, device_id: d.id, account: account_of(&user) },
                ))
            }
            ("/v1/account/recovery_code", Method::Post) => {
                let a = self.auth(svc, req).await?;
                let fresh = self.recovery_code();
                self.store.set_recovery(&a.user.id, &hash(&fresh)).await.map_err(store_err)?;
                Ok(Response::json(200, &serde_json::json!({ "recovery_code": fresh })))
            }
            ("/v1/account", Method::Get) => {
                let a = self.auth(svc, req).await?;
                Ok(Response::json(200, &account_of(&a.user)))
            }
            ("/v1/account/storage", Method::Get) => {
                let a = self.auth(svc, req).await?;
                let used = self.used_bytes(&a.user.id).await?;
                Ok(Response::json(200, &serde_json::json!({ "used_bytes": used, "limit_bytes": account_limit(svc) })))
            }
            ("/v1/account", Method::Patch) => {
                let a = self.auth(svc, req).await?;
                let p: AccountPatch = json_body(req, 4096)?;
                // The client is open source and untrusted: limits are server settings.
                if p.device_limit.is_some() {
                    return Err(ApiErr::new(403, "server_setting", "the device limit is set by the server operator"));
                }
                if let Some(h) = p.handle.as_deref() {
                    let h = normalize_handle(h).map_err(|why| ApiErr::new(400, &format!("handle_{why}"), "this handle cannot be used"))?;
                    if h != a.user.handle {
                        if a.user.handle_changed_at != 0 && now < a.user.handle_changed_at + HANDLE_COOLDOWN {
                            return Err(ApiErr::new(409, "handle_cooldown", "the handle can change once every 30 days"));
                        }
                        if !self.store.change_handle(&a.user.id, &h, now, now + HANDLE_HOLD).await.map_err(store_err)? {
                            return Err(ApiErr::new(409, "handle_taken", "this handle is taken"));
                        }
                    }
                }
                let user = self.store.user(&a.user.id).await.map_err(store_err)?.ok_or_else(unauthorized)?;
                Ok(Response::json(200, &account_of(&user)))
            }
            ("/v1/account", Method::Delete) => {
                let a = self.auth(svc, req).await?;
                let r: DeleteAccountRequest = json_body(req, 1024)?;
                if r.confirm_handle.trim().trim_start_matches('@').to_ascii_lowercase() != a.user.handle {
                    return Err(ApiErr::bad_request("confirm_handle does not match"));
                }
                self.delete_account(&a.user.id, now).await?;
                Ok(Response::json(200, &serde_json::json!({})))
            }
            ("/v1/account/data", Method::Delete) => {
                // Deletes the synced data of one Glyph app (or of all of them) and keeps
                // the account. Tombstones go out, so every signed-in device drops its copy too.
                let a = self.auth(svc, req).await?;
                let r: DeleteDataRequest = json_body(req, 1024)?;
                if r.confirm_handle.trim().trim_start_matches('@').to_ascii_lowercase() != a.user.handle {
                    return Err(ApiErr::bad_request("confirm_handle does not match"));
                }
                let app = DataApp::parse(&r.app).ok_or_else(|| ApiErr::bad_request("app must be music, browser or all"))?;
                let live = self.store.items_since(&a.user.id, 0, 1_000_000).await.map_err(store_err)?;
                let tombs: Vec<Item> = live
                    .into_iter()
                    .filter(|i| !i.deleted && app.owns(&i.kind))
                    .map(|i| Item {
                        updated_at: now.max(i.updated_at + 1),
                        device_id: a.device.id.clone(),
                        value: None,
                        deleted: true,
                        ..i
                    })
                    .collect();
                let mut deleted = 0u32;
                for chunk in tombs.chunks(MAX_PUSH_ITEMS) {
                    let (accepted, _) = self.store.push_items(&a.user.id, chunk).await.map_err(store_err)?;
                    deleted += accepted.iter().filter(|ok| **ok).count() as u32;
                }
                if app.music() {
                    if let Some(b) = &self.blobs {
                        for dir in ["covers", "backgrounds", "plugins"] {
                            b.delete_prefix(&format!("users/{}/{dir}/", a.user.id)).await.map_err(store_err)?;
                        }
                    }
                    let _ = self.store.mcp_list(&super::plugins::plugin_scope(&a.user.id), "", now).await;
                    let _ = self.store.mcp_list(&super::plugins::plugin_blob_scope(&a.user.id), "", now).await;
                }
                Ok(Response::json(200, &serde_json::json!({ "deleted": deleted })))
            }
            ("/v1/devices", Method::Get) => {
                let a = self.auth(svc, req).await?;
                let devices = self.store.devices(&a.user.id).await.map_err(store_err)?;
                Ok(Response::json(
                    200,
                    &DevicesResponse { devices: devices.iter().map(|d| wire_device(d, &a.device.id)).collect(), device_limit: a.user.device_limit },
                ))
            }
            ("/v1/sync/push", Method::Post) => {
                let a = self.auth(svc, req).await?;
                let r: SyncPushRequest = json_body(req, MAX_PUSH_BYTES)?;
                if r.items.len() > MAX_PUSH_ITEMS {
                    return Err(ApiErr::new(413, "payload_too_large", "at most 500 items per push"));
                }
                let mut items = Vec::with_capacity(r.items.len());
                for i in r.items {
                    let kind_ok = (1..=24).contains(&i.kind.len()) && i.kind.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
                    if !kind_ok || i.key.is_empty() || i.key.len() > 512 || i.deleted == i.value.is_some() {
                        return Err(ApiErr::bad_request("invalid sync item"));
                    }
                    let value = match i.value {
                        Some(v) => {
                            if i.kind == "playlist" {
                                let tracks = v.get("tracks").and_then(serde_json::Value::as_array)
                                    .ok_or_else(|| ApiErr::bad_request("playlist tracks must be an array"))?;
                                if tracks.len() > svc.config.playlist_max_tracks {
                                    return Err(ApiErr::bad_request(format!("playlists may contain at most {} songs", svc.config.playlist_max_tracks)));
                                }
                            }
                            let s = v.to_string();
                            if s.len() > MAX_ITEM_BYTES {
                                return Err(ApiErr::new(413, "payload_too_large", "sync item too large"));
                            }
                            Some(s)
                        }
                        None => None,
                    };
                    items.push(Item {
                        kind: i.kind,
                        key: i.key,
                        value,
                        updated_at: i.updated_at.min(now + CLOCK_SKEW),
                        device_id: a.device.id.clone(),
                        deleted: i.deleted,
                        rev: i.rev,
                    });
                }
                self.storage_write(&a.user.id, svc.rt.now_ms(), async {
                    // The whole account has a size limit (however many playlists): a push that
                    // grows it past the limit is refused, one that shrinks it always goes through.
                    let incoming: u64 = items.iter().map(|i| i.value.as_ref().map_or(0, |v| v.len() as u64)).sum();
                    if incoming > 0 {
                        let keys: Vec<(String, String)> = items.iter().map(|i| (i.kind.clone(), i.key.clone())).collect();
                        let replaced: u64 = self.store.items(&a.user.id, &keys).await.map_err(store_err)?
                            .iter().filter(|i| !i.deleted).map(|i| i.value.as_ref().map_or(0, |v| v.len() as u64)).sum();
                        if incoming > replaced {
                            let used = self.used_bytes(&a.user.id).await?;
                            if used.saturating_sub(replaced) + incoming > account_limit(svc) {
                                return Err(account_full());
                            }
                        }
                    }
                    self.store.purge_tombstones(&a.user.id, now.saturating_sub(TOMBSTONE_TTL)).await.map_err(store_err)?;
                    let (accepted, rev) = self.store.push_items(&a.user.id, &items).await.map_err(store_err)?;
                    // The search shows readable shown playlists; a failure must not fail the push.
                    let _ = self.public_after_push(&a.user.id, &items, &accepted).await;
                    let lost: Vec<(String, String)> = items.iter().zip(&accepted).filter(|(_, ok)| !**ok).map(|(i, _)| (i.kind.clone(), i.key.clone())).collect();
                    let stale = if lost.is_empty() { vec![] } else { self.store.items(&a.user.id, &lost).await.map_err(store_err)? };
                    Ok(Response::json(
                        200,
                        &SyncPushResponse { rev, accepted: accepted.iter().filter(|a| **a).count() as u32, stale: stale.into_iter().map(to_wire).collect() },
                    ))
                }).await
            }
            ("/v1/sync/pull", Method::Get) => {
                let a = self.auth(svc, req).await?;
                let since: u64 = match req.query.get("since") {
                    Some(s) => s.parse().map_err(|_| ApiErr::bad_request("since must be a number"))?,
                    None => 0,
                };
                let limit: u32 = match req.query.get("limit") {
                    Some(s) => s.parse().map_err(|_| ApiErr::bad_request("limit must be a number"))?,
                    None => 500,
                }
                .clamp(1, 1000);
                if since > 0 && since < a.user.purged_rev {
                    return Ok(Response::json(200, &SyncPullResponse { reset: true, ..Default::default() }));
                }
                let mut items = self.store.items_since(&a.user.id, since, limit + 1).await.map_err(store_err)?;
                let more = items.len() > limit as usize;
                items.truncate(limit as usize);
                let last = items.last().map_or(since, |i| i.rev);
                let rev = if more { last } else { a.user.rev.max(last) };
                Ok(Response::json(200, &SyncPullResponse { items: items.into_iter().map(to_wire).collect(), rev, more, reset: false }))
            }
            ("/v1/sync/export", Method::Get) => {
                let a = self.auth(svc, req).await?;
                let items = self.store.items_since(&a.user.id, 0, 1_000_000).await.map_err(store_err)?;
                let live: Vec<SyncItem> = items.into_iter().filter(|i| !i.deleted).map(to_wire).collect();
                let mut r = Response::json(200, &serde_json::json!({ "account": account_of(&a.user), "items": live }));
                r.headers.push(("content-disposition".into(), "attachment; filename=\"glyph-export.json\"".into()));
                Ok(r)
            }
            (p, _) if matches!(p, "/v1/account" | "/v1/account/data" | "/v1/devices" | "/v1/sync/push" | "/v1/sync/pull" | "/v1/sync/export" | "/v1/account/recovery_code")
                || p.starts_with("/v1/account/login/") || p.starts_with("/v1/account/passkey/") || p.starts_with("/v1/account/password") || p.starts_with("/v1/account/link/")
                || p == "/v1/account/recover" || p == "/v1/account/token/refresh" =>
            {
                Err(method())
            }
            _ => Err(ApiErr::not_found("unknown endpoint")),
        }
    }

    /// `GET /v1/covers/{sha256(url)}?u={url}`: fetch once, keep in R2.
    pub(super) async fn cached_cover(&self, svc: &Arc<Services>, req: &Request, name: &str) -> Result<Response, ApiErr> {
        let Some(blobs) = self.cache_blobs.as_ref().or(self.blobs.as_ref()) else { return Err(ApiErr::not_found("cover cache disabled")) };
        let url = req.query.required("u")?;
        if !is_sha256_hex(name) || hash(url) != name || !glyph_protocol::cover_cache_allowed(url) {
            return Err(ApiErr::bad_request("cover url not allowed"));
        }
        const CACHE: &str = "public, max-age=31536000, immutable";
        let key = format!("covers/{name}");
        if let Some((bytes, ct)) = blobs.get(&key).await.map_err(store_err)? {
            return Ok(image(200, bytes, &ct, CACHE));
        }
        // Only a miss fetches and stores: limit those per client.
        let ip = req.limit_ip().unwrap_or_else(|| "unknown".into());
        self.limit(svc, &format!("cover-fetch:{ip}"), 300, 3600).await?;
        let fetched = crate::traits::with_timeout(&*svc.rt, svc.config.provider_timeout_ms.max(5000), svc.http.send(crate::HttpRequest::get(url))).await;
        let Some(Ok(resp)) = fetched else { return Err(ApiErr::new(502, "upstream_error", "cover fetch failed")) };
        if resp.status != 200 || resp.body.len() > MAX_CACHED_COVER {
            return Err(ApiErr::new(502, "upstream_error", "cover fetch failed"));
        }
        let ct = sniff_image(&resp.body).ok_or_else(|| ApiErr::new(502, "upstream_error", "not an image"))?;
        blobs.put(&key, resp.body.clone(), ct).await.map_err(store_err)?;
        Ok(image(200, resp.body, ct, CACHE))
    }

    /// `PUT|GET /v1/sync/covers/{sha256}`: the user's own playlist pictures.
    pub(super) async fn own_cover(&self, svc: &Arc<Services>, req: &Request, name: &str) -> Result<Response, ApiErr> {
        let Some(blobs) = &self.blobs else { return Err(ApiErr::not_found("cover storage disabled")) };
        let a = self.auth(svc, req).await?;
        if !is_sha256_hex(name) {
            return Err(ApiErr::bad_request("name must be the sha256 of the image"));
        }
        let key = format!("users/{}/covers/{name}", a.user.id);
        match req.method {
            Method::Put => {
                if req.body.len() > MAX_OWN_COVER {
                    return Err(ApiErr::new(413, "payload_too_large", "cover larger than 512 KB"));
                }
                if hex(&Sha256::digest(&req.body)) != name {
                    return Err(ApiErr::bad_request("sha256 does not match"));
                }
                sniff_image(&req.body).ok_or_else(|| ApiErr::bad_request("JPEG, PNG, WebP or GIF only"))?;
                // Stored as WebP under the name the app gave it (the hash of what it sent).
                let webp = to_webp(&req.body, 512, 512, MAX_OWN_COVER)?;
                self.storage_write(&a.user.id, svc.rt.now_ms(), async {
                    if blobs.get(&key).await.map_err(store_err)?.is_none()
                        && self.used_bytes(&a.user.id).await? + webp.len() as u64 > account_limit(svc)
                    {
                        return Err(account_full());
                    }
                    blobs.put(&key, webp, "image/webp").await.map_err(store_err)?;
                    Ok(Response::json(200, &serde_json::json!({})))
                }).await
            }
            Method::Get => {
                let (bytes, ct) = blobs.get(&key).await.map_err(store_err)?.ok_or_else(|| ApiErr::not_found("no such cover"))?;
                Ok(image(200, bytes, &ct, "private, max-age=31536000, immutable"))
            }
            _ => Err(method()),
        }
    }

    /// `PUT|GET|DELETE /v1/sync/backgrounds/{name}`: the user's synced backgrounds
    /// (`<16 lowercase hex>.<png|jpg|webp|gif|mp4|webm>`, content-addressed by the first 8 bytes of SHA-256).
    pub(super) async fn own_background(&self, svc: &Arc<Services>, req: &Request, name: &str) -> Result<Response, ApiErr> {
        let Some(blobs) = &self.blobs else { return Err(ApiErr::not_found("background storage disabled")) };
        let a = self.auth(svc, req).await?;
        let Some((stem, ext)) = name.split_once('.') else {
            return Err(ApiErr::bad_request("invalid background name"));
        };
        let valid = stem.len() == 16
            && stem.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            && matches!(ext, "png" | "jpg" | "webp" | "gif" | "mp4" | "webm");
        if !valid {
            return Err(ApiErr::bad_request("invalid background name"));
        }
        let key = format!("users/{}/backgrounds/{name}", a.user.id);
        match req.method {
            Method::Put => {
                if req.body.len() > MAX_BACKGROUND {
                    return Err(ApiErr::new(413, "payload_too_large", "background larger than 4 MB"));
                }
                let digest = Sha256::digest(&req.body);
                let expected_stem: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
                if expected_stem != stem {
                    return Err(ApiErr::bad_request("background hash does not match"));
                }
                let ct = sniff_background(&req.body)
                    .ok_or_else(|| ApiErr::bad_request("PNG, JPEG, WebP, GIF, MP4 or WebM only"))?;
                self.storage_write(&a.user.id, svc.rt.now_ms(), async {
                    if blobs.get(&key).await.map_err(store_err)?.is_none()
                        && self.used_bytes(&a.user.id).await? + req.body.len() as u64 > account_limit(svc)
                    {
                        return Err(account_full());
                    }
                    blobs.put(&key, req.body.clone(), ct).await.map_err(store_err)?;
                    Ok(Response::json(200, &serde_json::json!({})))
                }).await
            }
            Method::Get => {
                let (bytes, ct) = blobs
                    .get(&key)
                    .await
                    .map_err(store_err)?
                    .ok_or_else(|| ApiErr::not_found("no such background"))?;
                Ok(image(200, bytes, &ct, "private, max-age=31536000, immutable"))
            }
            Method::Delete => {
                blobs.delete_prefix(&key).await.map_err(store_err)?;
                Ok(Response::json(200, &serde_json::json!({})))
            }
            _ => Err(method()),
        }
    }

    /// Space the account uses: synced data plus its pictures on this server.
    pub(super) async fn used_bytes(&self, user_id: &str) -> Result<u64, ApiErr> {
        let items = self.store.item_bytes(user_id).await.map_err(store_err)?;
        let pictures = match &self.blobs {
            Some(b) => b.prefix_bytes(&format!("users/{user_id}/")).await.map_err(store_err)?,
            None => 0,
        };
        Ok(items + pictures)
    }

    /// Resolve a live, unexpired `link` session issued for browser security actions.
    async fn link_login(&self, svc: &Arc<Services>, login_id: &str) -> Result<(Login, User), ApiErr> {
        let login = self.pending(svc, login_id).await?;
        let user_id = login.pending_user_id.as_deref().filter(|_| login.link).ok_or_else(unauthorized)?;
        let user = self.store.user(user_id).await.map_err(store_err)?.ok_or_else(unauthorized)?;
        Ok((login, user))
    }
}

/// Space one account may use, in bytes (`account_max_mb`, decimal MB).
pub(super) fn account_limit(svc: &Services) -> u64 {
    u64::from(svc.config.account_max_mb) * 1_000_000
}

#[derive(serde::Deserialize)]
struct DeleteDataRequest {
    app: String,
    confirm_handle: String,
}

/// Which app's synced data `DELETE /v1/account/data` removes. Glyph Browser only
/// syncs bookmarks; everything else (except the account's key ring) is Glyph Music.
#[derive(Clone, Copy, PartialEq)]
enum DataApp {
    Music,
    Browser,
    All,
}

const BROWSER_KINDS: &[&str] = &["browser_bookmark"];

impl DataApp {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "music" => Some(Self::Music),
            "browser" => Some(Self::Browser),
            "all" => Some(Self::All),
            _ => None,
        }
    }
    fn music(self) -> bool {
        self != Self::Browser
    }
    fn owns(self, kind: &str) -> bool {
        if kind == glyph_protocol::sync_kind::KEYRING {
            return false;
        }
        let browser = BROWSER_KINDS.contains(&kind);
        match self {
            Self::Music => !browser,
            Self::Browser => browser,
            Self::All => true,
        }
    }
}
