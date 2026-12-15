use super::*;

impl Accounts {
    /// Where short playlist links point: the share origin, else this server.
    pub(super) fn share_link(&self, svc: &Services, id: &str) -> String {
        let origin = svc.config.share_origin.as_deref().unwrap_or(&self.origin);
        format!("{}/p/{id}", origin.trim_end_matches('/'))
    }

    pub(super) async fn shared(&self, id: &str) -> Result<SharedPlaylist, ApiErr> {
        let missing = || ApiErr::not_found("no such playlist link");
        if !crate::share::valid_id(id) {
            return Err(missing());
        }
        let s = self.store.share(id).await.map_err(store_err)?.filter(|s| s.kind != crate::share::MATCH_KIND).ok_or_else(missing)?;
        let author = if s.kind == "album" { None } else { self.store.user(&s.owner_id).await.map_err(store_err)?.map(|u| u.handle) };
        Ok(SharedPlaylist { code: s.code, name: s.name, songs: s.songs, kind: s.kind, author, has_cover: s.cover.is_some(), color: s.color })
    }

    /// `POST /v1/share`, `GET|DELETE /v1/share/<id>`, the `/p/<id>` page with
    /// its `/cover` and `/listen/<n>`, `/embed/p/<id>` and `/oembed`.
    pub(super) async fn share(&self, svc: &Services, req: &Request, path: &str) -> Result<Response, ApiErr> {
        let m = req.method;
        if path == "/v1/share/match" || path.starts_with("/m/") {
            return self.share_match(svc, req, path).await;
        }
        if path == "/oembed" || path.starts_with("/embed/p/") || path.starts_with("/p/") {
            if m != Method::Get {
                return Err(method());
            }
        }
        let lang = crate::share::lang(req.header("accept-language"));
        if path == "/oembed" {
            let id = req.query.get("url").and_then(crate::share::id_from_url).ok_or_else(|| ApiErr::not_found("not a Glyph link"))?;
            if req.query.get("format").is_some_and(|f| f != "json") {
                return Err(ApiErr::new(501, "not_implemented", "only format=json"));
            }
            let p = self.shared(&id).await?;
            let mut r = Response::json(200, &crate::share::oembed(&p, &self.share_link(svc, &id), lang));
            r.headers.push(("access-control-allow-origin".into(), "*".into()));
            r.headers.push(("cache-control".into(), "public, max-age=3600".into()));
            return Ok(r);
        }
        if let Some(id) = path.strip_prefix("/embed/p/") {
            return Ok(match self.shared(id).await {
                Ok(p) => crate::share::embed(Some((&p, &self.share_link(svc, id))), lang),
                Err(_) => crate::share::embed(None, lang),
            });
        }
        if let Some(rest) = path.strip_prefix("/p/") {
            let (id, sub) = rest.split_once('/').unwrap_or((rest, ""));
            if sub == "cover" {
                return self.share_cover(svc, req, id, None).await;
            }
            if let Some(n) = sub.strip_prefix("cover/") {
                let n = n.parse().map_err(|_| ApiErr::not_found("no such song"))?;
                return self.share_cover(svc, req, id, Some(n)).await;
            }
            if let Some(n) = sub.strip_prefix("listen/") {
                return self.share_listen(svc, req, id, n).await;
            }
            // Hosts stream `/p/<id>/audio/<n>` themselves (`Server::share_audio`).
            if let Some(n) = sub.strip_prefix("audio/") {
                let n = n.split(['/', '.']).next().unwrap_or_default();
                return Ok(redirect(&format!("/p/{id}/listen/{n}"), "no-store"));
            }
            if !sub.is_empty() {
                return Err(ApiErr::not_found("unknown endpoint"));
            }
            return Ok(match self.shared(id).await {
                Ok(p) => crate::share::page(Some((&p, &self.share_link(svc, id))), lang),
                Err(_) => crate::share::page(None, lang),
            });
        }
        if let Some(id) = path.strip_prefix("/v1/share/") {
            return match m {
                Method::Get => Ok(Response::json(200, &self.shared(id).await?)),
                Method::Delete => {
                    let a = self.auth(svc, req).await?;
                    if !self.store.delete_share(&a.user.id, id).await.map_err(store_err)? {
                        return Err(ApiErr::not_found("no such playlist link"));
                    }
                    Ok(Response::json(200, &serde_json::json!({})))
                }
                _ => Err(method()),
            };
        }
        if m != Method::Post {
            return Err(method());
        }
        let a = self.auth(svc, req).await?;
        self.limit(svc, &format!("share:{}", a.user.id), crate::share::CREATES_PER_HOUR, 3600).await?;
        let r: ShareRequest = json_body(req, crate::share::MAX_CODE_BYTES + 4096)?;
        let code = crate::share::clean_code(&r.code).ok_or_else(|| ApiErr::bad_request("code must be a glyph:playlist: code"))?;
        let mut id = crate::share::id_for(&a.user.id, &code, 8);
        if self.store.share(&id).await.map_err(store_err)?.is_some_and(|s| s.owner_id != a.user.id || s.code != code) {
            id = crate::share::id_for(&a.user.id, &code, crate::share::LONG_ID_LEN);
        }
        // Only a picture this account uploaded (`PUT /v1/sync/covers/<sha>`).
        let cover = match (&self.blobs, r.cover.as_deref().map(str::trim).filter(|c| is_sha256_hex(c))) {
            (Some(blobs), Some(sha)) => {
                let key = format!("users/{}/covers/{sha}", a.user.id);
                blobs.get(&key).await.map_err(store_err)?.map(|_| sha.to_ascii_lowercase())
            }
            _ => None,
        };
        let share = Share {
            cover,
            color: crate::share::clean_color(r.color.as_deref()),
            id: id.clone(),
            owner_id: a.user.id.clone(),
            name: crate::share::clean_name(r.name),
            songs: r.songs.unwrap_or(0),
            kind: crate::share::clean_kind(r.kind.as_deref()),
            created_at: svc.rt.now_ms(),
            code,
        };
        self.store.put_share(&share).await.map_err(store_err)?;
        Ok(Response::json(200, &ShareResponse { url: self.share_link(svc, &id), id }))
    }

    /// Where a Taste Match link points: the share origin, else this server.
    fn match_link(&self, svc: &Services, id: &str) -> String {
        let origin = svc.config.share_origin.as_deref().unwrap_or(&self.origin);
        format!("{}/m/{id}", origin.trim_end_matches('/'))
    }

    /// `PUT /v1/share/match?with=<handle>&score=<0..100>` (the picture as the
    /// body) makes a link to a Taste Match picture; sharing again with the same
    /// person replaces the picture and keeps the link. `GET /m/<id>` is its
    /// page, `GET /m/<id>/image` the picture (link cards show it).
    async fn share_match(&self, svc: &Services, req: &Request, path: &str) -> Result<Response, ApiErr> {
        use crate::share::{MATCH_IMAGE_BYTES, MATCH_KIND};
        let lang = crate::share::lang(req.header("accept-language"));
        let blob_key = |owner: &str, sha: &str| format!("users/{owner}/match/{sha}");
        if let Some(rest) = path.strip_prefix("/m/") {
            if req.method != Method::Get {
                return Err(method());
            }
            let (id, sub) = rest.split_once('/').unwrap_or((rest, ""));
            let found = match crate::share::valid_id(id) {
                true => self.store.share(id).await.map_err(store_err)?.filter(|s| s.kind == MATCH_KIND),
                false => None,
            };
            let sharer = match &found {
                Some(s) => self.store.user(&s.owner_id).await.map_err(store_err)?,
                None => None,
            };
            if sub == "image" {
                let ip = req.limit_ip().unwrap_or_else(|| "unknown".into());
                self.limit(svc, &format!("cover:{ip}"), 1200, 3600).await?;
                if let (Some(blobs), Some(s), Some(_)) = (&self.blobs, &found, &sharer) {
                    if let Some(sha) = s.cover.as_deref().filter(|c| is_sha256_hex(c)) {
                        if let Some((bytes, ct)) = blobs.get(&blob_key(&s.owner_id, sha)).await.map_err(store_err)? {
                            return Ok(image(200, bytes, &ct, "public, max-age=3600"));
                        }
                    }
                }
                return Ok(redirect("/og.png", "public, max-age=300"));
            }
            if !sub.is_empty() {
                return Err(ApiErr::not_found("unknown endpoint"));
            }
            return Ok(match (&found, &sharer) {
                (Some(s), Some(u)) => {
                    let link = self.match_link(svc, id);
                    let version = s.cover.as_deref().unwrap_or_default().get(..12).unwrap_or_default();
                    let picture = format!("{link}/image?v={version}");
                    crate::share::match_page(Some((&u.handle, &s.name, s.songs.min(100), &link, &picture)), lang)
                }
                _ => crate::share::match_page(None, lang),
            });
        }
        if req.method != Method::Put {
            return Err(method());
        }
        let a = self.auth(svc, req).await?;
        self.limit(svc, &format!("share:{}", a.user.id), crate::share::CREATES_PER_HOUR, 3600).await?;
        let Some(blobs) = &self.blobs else { return Err(ApiErr::not_found("image storage disabled")) };
        let gone = || ApiErr::not_found("no such profile");
        let with = super::normalize_handle(req.query.get("with").unwrap_or_default()).map_err(|_| gone())?;
        let other = self.store.user_by_handle(&with).await.map_err(store_err)?.ok_or_else(gone)?;
        if other.id == a.user.id || self.store.blocked_pair(&a.user.id, &other.id).await.map_err(store_err)? {
            return Err(gone());
        }
        let score: u32 = req.query.get("score").and_then(|s| s.parse().ok()).filter(|s| *s <= 100).ok_or_else(|| ApiErr::bad_request("score must be 0 to 100"))?;
        let bytes = super::to_webp(&req.body, 1200, 630, MATCH_IMAGE_BYTES)?;
        let sha = hex(&Sha256::digest(&bytes));
        let now = svc.rt.now_ms();
        let id = crate::share::id_for(&a.user.id, &format!("match:{}", other.id), 8);
        self.storage_write(&a.user.id, now, async {
            let old = self.store.share(&id).await.map_err(store_err)?;
            if old.as_ref().is_some_and(|s| s.owner_id != a.user.id || s.kind != MATCH_KIND) {
                return Err(ApiErr::new(409, "conflict", "link id taken"));
            }
            let old_sha = old.and_then(|s| s.cover).filter(|c| *c != sha);
            if self.used_bytes(&a.user.id).await? + bytes.len() as u64 > super::routes::account_limit(svc) {
                return Err(super::account_full());
            }
            blobs.put(&blob_key(&a.user.id, &sha), bytes, "image/webp").await.map_err(store_err)?;
            self.store
                .put_share(&Share {
                    id: id.clone(),
                    owner_id: a.user.id.clone(),
                    code: format!("glyph:match:{}", other.id),
                    name: other.handle.clone(),
                    songs: score,
                    kind: MATCH_KIND.to_string(),
                    created_at: now,
                    cover: Some(sha),
                    color: None,
                })
                .await
                .map_err(store_err)?;
            if let Some(old) = old_sha {
                blobs.delete_prefix(&blob_key(&a.user.id, &old)).await.map_err(store_err)?;
            }
            Ok(())
        })
        .await?;
        Ok(Response::json(200, &ShareResponse { url: self.match_link(svc, &id), id }))
    }

    /// `GET /p/<id>/cover` (for link cards: the playlist's own picture, else
    /// the first song's cover) and `/p/<id>/cover/<n>` (song rows); the app
    /// icon when there is none.
    pub(super) async fn share_cover(&self, svc: &Services, req: &Request, id: &str, n: Option<usize>) -> Result<Response, ApiErr> {
        let ip = req.limit_ip().unwrap_or_else(|| "unknown".into());
        self.limit(svc, &format!("cover:{ip}"), 1200, 3600).await?;
        if n.is_none() && crate::share::valid_id(id) {
            if let (Some(blobs), Some(s)) = (&self.blobs, self.store.share(id).await.map_err(store_err)?) {
                if let Some(sha) = s.cover.filter(|c| is_sha256_hex(c)) {
                    if let Some((bytes, ct)) = blobs.get(&format!("users/{}/covers/{sha}", s.owner_id)).await.map_err(store_err)? {
                        // Links die with their account: keep caches short.
                        return Ok(image(200, bytes, &ct, "public, max-age=3600"));
                    }
                }
            }
        }
        let n = n.unwrap_or(0);
        let p = self.shared(id).await?;
        let song = crate::share::songs(&p.code).into_iter().take(crate::share::MAX_LISTED).nth(n);
        let cover = match song {
            Some(t) => crate::server::find_cover(svc, &t).await,
            None => None,
        };
        Ok(redirect(&cover.unwrap_or_else(|| "/og.png".into()), "public, max-age=86400"))
    }

    /// `GET /p/<id>/listen/<n>`: resolves song `n` and redirects to its
    /// audio, for the web players. 404 for songs that only play in the app.
    pub(super) async fn share_listen(&self, svc: &Services, req: &Request, id: &str, n: &str) -> Result<Response, ApiErr> {
        let ip = req.limit_ip().unwrap_or_else(|| "unknown".into());
        self.limit(svc, &format!("listen:{ip}"), 300, 3600).await?;
        let n: usize = n.parse().map_err(|_| ApiErr::not_found("no such song"))?;
        let p = self.shared(id).await?;
        let track = crate::share::songs(&p.code).into_iter().take(crate::share::MAX_LISTED).nth(n).ok_or_else(|| ApiErr::not_found("no such song"))?;
        let mut resolved = crate::resolver::resolve(svc, glyph_protocol::ResolveRequest { youtube_only: false, queue_check: false, track, priority: vec![] }).await;
        if svc.config.proxy_audio {
            crate::media::proxy_playback(&mut resolved);
        }
        use glyph_protocol::PlaybackSource;
        let (provider, url, preview) = match resolved.source {
            Some(PlaybackSource::Stream { provider, url, .. }) => (provider, url, false),
            Some(PlaybackSource::Preview { provider, url }) => (provider, url, true),
            _ => return Err(ApiErr::not_found("this song only plays in the Glyph app")),
        };
        // Streamed by this server: through the link, so listeners need no
        // account of their own (see `share_audio`).
        let url = if url.starts_with("/v1/audio/") { format!("/p/{id}/audio/{n}") } else { url };
        // `?json`: the web players also show the source badge (`[YT]`) and
        // `[PREVIEW 0:30]` like the app's player bar.
        if req.query.get("json").is_some() {
            let mut r = Response::json(200, &serde_json::json!({ "url": url, "badge": provider.badge(), "preview": preview }));
            r.headers.push(("cache-control".into(), "no-store".into()));
            return Ok(r);
        }
        Ok(redirect(&url, "no-store"))
    }

    /// `GET /p/<id>/audio/<n>` (HEAD too) (see `Server::share_audio`): the
    /// `/v1/audio/...` request for song `n`, on the account that shared the
    /// link, plus its `content-disposition`. The host streams it from this
    /// server's audio cache, else fetches it now (and caches it).
    pub(crate) async fn share_audio(&self, svc: &Services, req: &Request) -> Result<(Request, String), Response> {
        let fail = Response::error;
        let (id, n) = crate::share::audio_target(&req.path).ok_or_else(|| fail(ApiErr::not_found("no such song")))?;
        // Hosts map HEAD to `Get`.
        if req.method != Method::Get {
            return Err(fail(method()));
        }
        let ip = req.limit_ip().unwrap_or_else(|| "unknown".into());
        // Players ask again on every seek; the media limits apply on top.
        self.limit(svc, &format!("share-audio:{ip}"), 3000, 3600).await.map_err(fail)?;
        let share = self.store.share(id).await.map_err(store_err).map_err(fail)?.ok_or_else(|| fail(ApiErr::not_found("no such playlist link")))?;
        let track = crate::share::songs(&share.code).into_iter().take(crate::share::MAX_LISTED).nth(n).ok_or_else(|| fail(ApiErr::not_found("no such song")))?;
        if !svc.config.proxy_audio {
            // This server hands out provider links instead of streaming.
            return Err(redirect(&format!("/p/{id}/listen/{n}"), "no-store"));
        }
        let mut resolved = crate::resolver::resolve(svc, glyph_protocol::ResolveRequest { youtube_only: false, queue_check: false, track: track.clone(), priority: vec![] }).await;
        crate::media::proxy_playback(&mut resolved);
        use glyph_protocol::PlaybackSource;
        let path = match resolved.source {
            Some(PlaybackSource::Stream { url, .. } | PlaybackSource::Preview { url, .. }) if url.starts_with("/v1/audio/") => url,
            _ => return Err(fail(ApiErr::not_found("this song only plays in the Glyph app"))),
        };
        let ext = if path.starts_with("/v1/audio/youtube/") { "m4a" } else { "mp3" };
        let mut out = Request::new(req.method, &path, req.headers.clone(), Vec::new(), req.client_ip.clone()).with_transport(req.secure, req.local);
        out.approximate_location = req.approximate_location.clone();
        out.share_owner = Some(share.owner_id);
        Ok((out, crate::share::audio_disposition(&track, ext)))
    }
}
