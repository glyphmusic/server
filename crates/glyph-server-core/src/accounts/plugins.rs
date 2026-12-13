//! Synced plugins & offline device delivery.
//!
//! * `GET /v1/plugins/sync`: list all synced plugins (and device-targeted queued
//!   installs / removals) for the signed-in account.
//! * `PUT /v1/plugins/sync/{id}`: upsert a synced plugin entry (all devices or
//!   specific registered devices).
//! * `POST /v1/plugins/sync/{id}/ack`: confirm this device applied the entry.
//! * `DELETE /v1/plugins/sync/{id}`: mark a synced plugin deleted (tombstone so
//!   other signed-in devices uninstall it unless kept local-only).
//! * `PUT|GET|DELETE /v1/sync/plugins/{sha256}`: store/fetch packed `.zip` blobs
//!   for own/AI plugins in R2 (counting toward the account's storage quota).
//!
//! Also provides server-side MCP execution for `check_own_plugin`,
//! `install_own_plugin`, `install_plugin`, `list_plugins`, `uninstall_plugin`,
//! and `enable_plugin` so AI assistants can install plugins even when zero
//! devices are currently online: online devices install immediately and offline
//! devices receive them as soon as they reconnect.

use super::*;
use base64::Engine;
use flate2::{read::DeflateDecoder, write::DeflateEncoder, Compression};
use glyph_protocol::plugin_sync::{AckRequest, SyncedPlugin, MAX_PLUGIN_BLOB};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};

const PLUGIN_SCOPE_PREFIX: &str = "plugins:";
const PLUGIN_BLOB_SCOPE_PREFIX: &str = "plugin_blob:";
/// Synced plugin records persist for 10 years (refreshed on update).
const PLUGIN_TTL: u64 = 10 * 365 * DAY;
/// Fallback mailbox blob cap when R2 (`self.blobs`) is unavailable.
const MAILBOX_BLOB_CAP: usize = 512 * 1024;
const MAX_UNPACKED: usize = 24 * 1024 * 1024;
const MAX_ENTRIES: usize = 1000;
const MAX_MANIFEST: usize = 256 * 1024;
const PLUGIN_INDEX_URL: &str = "https://raw.githubusercontent.com/glyphmusic/plugins/main/index.json";

pub fn owns(path: &str) -> bool {
    path == "/v1/plugins/sync"
        || path.starts_with("/v1/plugins/sync/")
        || path.starts_with("/v1/sync/plugins/")
}

pub fn max_body_bytes(path: &str) -> Option<usize> {
    if path.starts_with("/v1/sync/plugins/") {
        Some(MAX_PLUGIN_BLOB)
    } else if path.starts_with("/v1/plugins/sync") {
        Some(64 * 1024)
    } else {
        None
    }
}

pub(super) fn plugin_scope(user_id: &str) -> String {
    format!("{PLUGIN_SCOPE_PREFIX}{user_id}")
}

pub(super) fn plugin_blob_scope(user_id: &str) -> String {
    format!("{PLUGIN_BLOB_SCOPE_PREFIX}{user_id}")
}

pub fn valid_plugin_id(id: &str) -> bool {
    let len = id.len();
    (2..=64).contains(&len)
        && !id.starts_with('-')
        && !id.ends_with('-')
        && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_rel_path(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with('/')
        && !p.starts_with('\\')
        && !p.contains('\0')
        && p.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

// ------------------------------------------------------------------ minimal pure-Rust ZIP (STORED + DEFLATE)

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn le16(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

fn le32(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

/// Reads a `.zip` archive (STORED or DEFLATE) into `(path, bytes)` entries.
pub fn read_zip_entries(bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    if bytes.len() > MAX_PLUGIN_BLOB {
        return Err(format!("the .zip is larger than {} MB", MAX_PLUGIN_BLOB / (1024 * 1024)));
    }
    if bytes.len() < 22 {
        return Err("this is not a valid .zip file".into());
    }
    // Locate End of Central Directory record (within last 64 KiB + 22).
    let search_start = bytes.len().saturating_sub(65_557);
    let mut eocd = None;
    for i in (search_start..=bytes.len() - 22).rev() {
        if le32(bytes, i) == 0x0605_4b50 {
            let comment_len = le16(bytes, i + 20) as usize;
            if i + 22 + comment_len == bytes.len() {
                eocd = Some(i);
                break;
            }
        }
    }
    let eocd = eocd.ok_or_else(|| "this is not a valid .zip file".to_string())?;
    let count = le16(bytes, eocd + 10) as usize;
    let cd_size = le32(bytes, eocd + 12) as usize;
    let cd_off = le32(bytes, eocd + 16) as usize;
    if count > MAX_ENTRIES {
        return Err(format!("the .zip has more than {MAX_ENTRIES} files"));
    }
    if cd_off.checked_add(cd_size).is_none_or(|end| end > eocd) {
        return Err("broken .zip central directory".into());
    }
    let mut pos = cd_off;
    let cd_end = cd_off + cd_size;
    let mut out = Vec::with_capacity(count.min(64));
    let mut total = 0usize;
    for _ in 0..count {
        if pos + 46 > cd_end || le32(bytes, pos) != 0x0201_4b50 {
            return Err("broken .zip entry header".into());
        }
        let method = le16(bytes, pos + 10);
        let expected_crc = le32(bytes, pos + 16);
        let comp_size = le32(bytes, pos + 20) as usize;
        let uncomp_size = le32(bytes, pos + 24) as usize;
        let name_len = le16(bytes, pos + 28) as usize;
        let extra_len = le16(bytes, pos + 30) as usize;
        let comment_len = le16(bytes, pos + 32) as usize;
        let local_off = le32(bytes, pos + 42) as usize;
        let name_end = pos + 46 + name_len;
        if name_end + extra_len + comment_len > cd_end {
            return Err("broken .zip central directory bounds".into());
        }
        let raw_name = std::str::from_utf8(&bytes[pos + 46..name_end]).map_err(|_| "non-UTF-8 file name in .zip".to_string())?;
        let name = raw_name.replace('\\', "/");
        pos = name_end + extra_len + comment_len;
        if name.ends_with('/') || name.starts_with("__MACOSX/") || name.ends_with(".DS_Store") || name.ends_with("Thumbs.db") {
            continue;
        }
        if uncomp_size > MAX_UNPACKED || total.saturating_add(uncomp_size) > MAX_UNPACKED {
            return Err(format!("the plugin's files are larger than {} MB unpacked", MAX_UNPACKED / (1024 * 1024)));
        }
        if local_off + 30 > bytes.len() || le32(bytes, local_off) != 0x0403_4b50 {
            return Err(format!("{name}: broken .zip local header"));
        }
        let l_name_len = le16(bytes, local_off + 26) as usize;
        let l_extra_len = le16(bytes, local_off + 28) as usize;
        let data_start = local_off + 30 + l_name_len + l_extra_len;
        let data_end = data_start.checked_add(comp_size).ok_or_else(|| format!("{name}: broken .zip size"))?;
        if data_end > bytes.len() {
            return Err(format!("{name}: truncated .zip data"));
        }
        let comp = &bytes[data_start..data_end];
        let data = match method {
            0 => comp.to_vec(),
            8 => {
                let mut dec = DeflateDecoder::new(comp);
                let mut buf = Vec::with_capacity(uncomp_size.min(512 * 1024));
                dec.by_ref().take(uncomp_size as u64 + 1).read_to_end(&mut buf).map_err(|_| format!("{name}: broken deflate stream"))?;
                if buf.len() > uncomp_size {
                    return Err(format!("{name}: broken .zip entry size"));
                }
                buf
            }
            m => return Err(format!("{name}: unsupported .zip compression method {m}")),
        };
        if crc32(&data) != expected_crc {
            return Err(format!("{name}: .zip checksum mismatch"));
        }
        total += data.len();
        out.push((name, data));
    }
    Ok(out)
}

/// Packs `(path, bytes)` entries into a canonical DEFLATE `.zip` archive.
pub fn write_zip_entries(entries: &BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    let count = entries.len();
    if count > MAX_ENTRIES {
        return Err(format!("more than {MAX_ENTRIES} files"));
    }
    for (name, data) in entries {
        let name_b = name.as_bytes();
        let crc = crc32(data);
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(data).map_err(|e| e.to_string())?;
        let deflated = enc.finish().map_err(|e| e.to_string())?;
        let (method, payload): (u16, &[u8]) = if deflated.len() < data.len() { (8, &deflated) } else { (0, data) };
        let local_off = out.len() as u32;
        // Local file header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_b);
        out.extend_from_slice(payload);
        // Central directory header
        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes()); // version made by
        cd.extend_from_slice(&20u16.to_le_bytes()); // version needed
        cd.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes()); // extra
        cd.extend_from_slice(&0u16.to_le_bytes()); // comment
        cd.extend_from_slice(&0u16.to_le_bytes()); // disk
        cd.extend_from_slice(&0u16.to_le_bytes()); // internal attr
        cd.extend_from_slice(&0u32.to_le_bytes()); // external attr
        cd.extend_from_slice(&local_off.to_le_bytes());
        cd.extend_from_slice(name_b);
    }
    let cd_off = out.len() as u32;
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);
    // End of central directory
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(count as u16).to_le_bytes());
    out.extend_from_slice(&(count as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    if out.len() > MAX_PLUGIN_BLOB {
        return Err(format!("packed plugin exceeds {} MB", MAX_PLUGIN_BLOB / (1024 * 1024)));
    }
    Ok(out)
}

// ------------------------------------------------------------------ package validation

pub struct CheckedOwnPlugin {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub kind: String,
    pub code: bool,
    pub has_theme: bool,
    pub permissions: Vec<String>,
    pub network: Vec<String>,
    pub zip_bytes: Vec<u8>,
    pub sha256: String,
}

fn collect_look_files(look: &Value, out: &mut Vec<String>) {
    let Some(obj) = look.as_object() else { return };
    for (k, v) in obj {
        if k == "css" || k == "app_icon" || k == "background" || k == "logo" {
            if let Some(s) = v.as_str().filter(|s| !s.trim().is_empty()) {
                out.push(s.to_string());
            }
        } else if k == "fonts" || k == "icons" || k == "images" || k == "assets" {
            if let Some(m) = v.as_object() {
                for val in m.values() {
                    if let Some(s) = val.as_str().filter(|s| !s.trim().is_empty()) {
                        out.push(s.to_string());
                    } else if let Some(arr) = val.as_array() {
                        for item in arr {
                            if let Some(s) = item.as_str().filter(|s| !s.trim().is_empty()) {
                                out.push(s.to_string());
                            }
                        }
                    }
                }
            } else if let Some(arr) = v.as_array() {
                for item in arr {
                    if let Some(s) = item.as_str().filter(|s| !s.trim().is_empty()) {
                        out.push(s.to_string());
                    }
                }
            }
        }
    }
}

/// Validates an own plugin passed via `zip_base64` or `files` and returns a
/// canonical packed `.zip` + parsed metadata.
pub fn parse_and_check_own_plugin(args: &Value) -> Result<CheckedOwnPlugin, String> {
    let (raw_entries, orig_zip) = if let Some(data) = args["zip_base64"].as_str().filter(|s| !s.trim().is_empty()) {
        if data.len() > MAX_PLUGIN_BLOB / 3 * 4 + 16 {
            return Err(format!("the .zip is larger than {} MB", MAX_PLUGIN_BLOB / (1024 * 1024)));
        }
        let raw = data.trim();
        let raw = raw.split_once("base64,").map(|(_, b)| b).unwrap_or(raw);
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(raw.trim())
            .map_err(|_| "the .zip is not valid base64".to_string())?;
        let entries = read_zip_entries(&bytes)?;
        (entries, Some(bytes))
    } else if let Some(files) = args["files"].as_object().filter(|m| !m.is_empty()) {
        let mut entries = Vec::with_capacity(files.len());
        let mut total = 0usize;
        for (path, v) in files {
            let Some(text) = v.as_str() else { return Err(format!("files.{path} must be a string")) };
            let bytes = match text.strip_prefix("base64:") {
                Some(b) => base64::engine::general_purpose::STANDARD
                    .decode(b.trim())
                    .map_err(|_| format!("{path}: not valid base64"))?,
                None => text.as_bytes().to_vec(),
            };
            total = total.saturating_add(bytes.len());
            if total > MAX_UNPACKED {
                return Err(format!("the files are larger than {} MB together", MAX_UNPACKED / (1024 * 1024)));
            }
            entries.push((path.replace('\\', "/"), bytes));
        }
        (entries, None)
    } else {
        return Err("send the plugin as zip_base64 or files".into());
    };

    let manifests: Vec<&String> = raw_entries.iter().map(|(n, _)| n).filter(|n| n.rsplit('/').next() == Some("glyph-plugin.json")).collect();
    let depth = |n: &str| n.matches('/').count();
    let Some(min_depth) = manifests.iter().map(|n| depth(n)).min() else {
        return Err("no glyph-plugin.json found (it belongs at the top of the .zip or of its one folder)".into());
    };
    let top: Vec<&&String> = manifests.iter().filter(|n| depth(n) == min_depth).collect();
    if top.len() > 1 {
        return Err("more than one plugin in package; pack one plugin per .zip".into());
    }
    let prefix = top[0].strip_suffix("glyph-plugin.json").unwrap_or("").to_string();
    let mut normalized: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (name, bytes) in raw_entries {
        let Some(rel) = name.strip_prefix(&prefix) else { continue };
        let rel = rel.trim_start_matches("./").to_string();
        if !valid_rel_path(&rel) {
            return Err(format!("{rel}: not a valid file path"));
        }
        normalized.insert(rel, bytes);
    }
    let manifest_bytes = normalized.get("glyph-plugin.json").ok_or_else(|| "glyph-plugin.json missing".to_string())?;
    if manifest_bytes.len() > MAX_MANIFEST {
        return Err(format!("glyph-plugin.json is larger than {} KB", MAX_MANIFEST / 1024));
    }
    let m: Value = serde_json::from_slice(manifest_bytes).map_err(|e| format!("glyph-plugin.json is not valid JSON: {e}"))?;
    let id = m["id"].as_str().unwrap_or("").trim().to_string();
    if !valid_plugin_id(&id) {
        return Err(format!("glyph-plugin.json: invalid id \"{id}\" (use 2-64 lowercase letters, digits, or hyphens)"));
    }
    let name = m["name"].as_str().unwrap_or("").trim().to_string();
    if name.is_empty() || name.len() > 80 {
        return Err("glyph-plugin.json: name must be 1-80 characters".into());
    }
    let version = m["version"].as_str().unwrap_or("").trim().to_string();
    if version.is_empty() || version.len() > 32 {
        return Err("glyph-plugin.json: version is missing or too long".into());
    }
    let author = m["author"].as_str().unwrap_or("").trim().to_string();
    let description = m["description"].as_str().unwrap_or("").trim().to_string();
    let has_theme = m.get("theme").is_some_and(|v| v.is_object());
    let main = m["main"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    let kind = m["kind"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| if has_theme && main.is_none() { "theme".into() } else { "plugin".into() });

    if let Some(ref main_path) = main {
        if !valid_rel_path(main_path) {
            return Err(format!("{main_path}: not a valid main path"));
        }
        let Some(wasm) = normalized.get(main_path) else {
            return Err(format!("the code file {main_path} (\"main\") is missing"));
        };
        if wasm.len() < 8 || &wasm[..4] != b"\0asm" {
            return Err(format!("{main_path}: not a valid WebAssembly module"));
        }
    }
    if let Some(look) = m.get("look").filter(|v| v.is_object()) {
        let mut refs = Vec::new();
        collect_look_files(look, &mut refs);
        for f in refs {
            if !valid_rel_path(&f) {
                return Err(format!("{f}: not a valid look file path"));
            }
            if !normalized.contains_key(&f) {
                return Err(format!("{f} of the look is missing"));
            }
        }
    }
    let permissions: Vec<String> = m["permissions"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let network: Vec<String> = m["network"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();

    let zip_bytes = match orig_zip {
        Some(b) if b.len() <= MAX_PLUGIN_BLOB => b,
        _ => write_zip_entries(&normalized)?,
    };
    let sha256 = hex(&Sha256::digest(&zip_bytes));

    Ok(CheckedOwnPlugin {
        id,
        name,
        version,
        author,
        description,
        kind,
        code: main.is_some(),
        has_theme,
        permissions,
        network,
        zip_bytes,
        sha256,
    })
}

// ------------------------------------------------------------------ HTTP routes & server-side MCP tools

impl Accounts {
    // Count only applied marketplace entries. An ACK for a tombstone confirms
    // removal, and an installation requested by MCP can still be pending.
    async fn record_plugin_download(&self, user: &str, p: &SyncedPlugin) {
        if p.deleted || p.source != "marketplace" || p.delivered_devices.is_empty() {
            return;
        }
        let Some(repo) = p.repo.as_deref() else { return };
        let Some((owner, name)) = repo.split_once('/') else { return };
        if owner.is_empty() || name.is_empty() || repo.len() > 140 || name.contains('/')
            || !repo.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b)) {
            return;
        }
        let plugin = format!("{}/{}", repo.to_ascii_lowercase(), p.id);
        // Statistics must never block sync during a rolling server upgrade.
        let _ = self.store.record_plugin_download(user, &plugin).await;
    }

    pub(super) async fn plugin_route(&self, svc: &Arc<Services>, req: &Request, path: &str) -> Result<Response, ApiErr> {
        let m = req.method;
        if m == Method::Options {
            return Ok(Response { status: 204, headers: vec![("allow".into(), "GET, POST, PUT, DELETE, OPTIONS".into())], body: Body::Bytes(vec![]) });
        }
        let a = self.auth(svc, req).await?;
        let now = svc.rt.now_ms();

        if let Some(sha) = path.strip_prefix("/v1/sync/plugins/") {
            if !is_sha256_hex(sha) {
                return Err(ApiErr::bad_request("name must be the sha256 of the plugin zip"));
            }
            return match m {
                Method::Put => {
                    if req.body.len() > MAX_PLUGIN_BLOB {
                        return Err(ApiErr::new(413, "payload_too_large", "plugin archive larger than 8 MB"));
                    }
                    if hex(&Sha256::digest(&req.body)) != sha {
                        return Err(ApiErr::bad_request("sha256 does not match"));
                    }
                    // Verify valid zip before storing.
                    read_zip_entries(&req.body).map_err(|e| ApiErr::bad_request(&e))?;
                    self.put_plugin_blob(svc, &a.user.id, sha, req.body.clone(), now).await?;
                    Ok(Response::json(200, &json!({ "sha256": sha })))
                }
                Method::Get => {
                    let bytes = self.get_plugin_blob(&a.user.id, sha, now).await?.ok_or_else(|| ApiErr::not_found("no such plugin blob"))?;
                    Ok(Response {
                        status: 200,
                        headers: vec![
                            ("content-type".into(), "application/zip".into()),
                            ("cache-control".into(), "private, max-age=31536000, immutable".into()),
                        ],
                        body: Body::Bytes(bytes),
                    })
                }
                Method::Delete => {
                    self.delete_plugin_blob(&a.user.id, sha).await?;
                    Ok(Response::json(200, &json!({})))
                }
                _ => Err(method()),
            };
        }

        if path == "/v1/plugins/sync" {
            if m != Method::Get {
                return Err(method());
            }
            let list = self.list_synced_plugins(&a.user.id, now).await?;
            return Ok(Response::json(200, &list));
        }

        if let Some(rest) = path.strip_prefix("/v1/plugins/sync/") {
            if let Some(id) = rest.strip_suffix("/ack") {
                if m != Method::Post {
                    return Err(method());
                }
                if !valid_plugin_id(id) {
                    return Err(ApiErr::bad_request("invalid plugin id"));
                }
                let ack: AckRequest = json_body(req, 4096)?;
                let scope = plugin_scope(&a.user.id);
                let key = format!("p:{id}");
                if let Some(mut p) = self
                    .store
                    .mcp_get(&scope, &key, now)
                    .await
                    .map_err(store_err)?
                    .and_then(|v| serde_json::from_str::<SyncedPlugin>(&v).ok())
                {
                    if p.updated_at == ack.updated_at && !p.delivered_devices.iter().any(|d| d == &a.device.id) {
                        p.delivered_devices.push(a.device.id.clone());
                        self.store
                            .mcp_put(&scope, &key, &serde_json::to_string(&p).unwrap_or_default(), now + PLUGIN_TTL)
                            .await
                            .map_err(store_err)?;
                        self.record_plugin_download(&a.user.id, &p).await;
                    }
                }
                return Ok(Response::json(200, &json!({})));
            }

            let id = rest;
            if !valid_plugin_id(id) || id.contains('/') {
                return Err(ApiErr::bad_request("invalid plugin id"));
            }
            let scope = plugin_scope(&a.user.id);
            let key = format!("p:{id}");
            return match m {
                Method::Put => {
                    let mut p: SyncedPlugin = json_body(req, 64 * 1024)?;
                    if p.id != id {
                        return Err(ApiErr::bad_request("plugin id mismatch"));
                    }
                    p.updated_at = now;
                    p.source_device = Some(a.device.id.clone());
                    p.delivered_devices = vec![a.device.id.clone()];
                    self.store
                        .mcp_put(&scope, &key, &serde_json::to_string(&p).unwrap_or_default(), now + PLUGIN_TTL)
                        .await
                        .map_err(store_err)?;
                    self.record_plugin_download(&a.user.id, &p).await;
                    self.signal_plugin_sync(&a.user.id, p.target_devices.as_deref(), Some(&a.device.id), now).await;
                    Ok(Response::json(200, &p))
                }
                Method::Delete => {
                    let existing = self
                        .store
                        .mcp_get(&scope, &key, now)
                        .await
                        .map_err(store_err)?
                        .and_then(|v| serde_json::from_str::<SyncedPlugin>(&v).ok());
                    let mut p = existing.unwrap_or(SyncedPlugin {
                        id: id.to_string(),
                        name: id.to_string(),
                        version: String::new(),
                        author: String::new(),
                        description: String::new(),
                        kind: "plugin".into(),
                        code: false,
                        source: "own".into(),
                        blob_sha256: None,
                        repo: None,
                        path: None,
                        rev: None,
                        checked: false,
                        enabled: false,
                        apply_theme: false,
                        target_devices: None,
                        delivered_devices: Vec::new(),
                        deleted: true,
                        updated_at: now,
                        source_device: Some(a.device.id.clone()),
                    });
                    p.deleted = true;
                    p.updated_at = now;
                    p.source_device = Some(a.device.id.clone());
                    p.delivered_devices = vec![a.device.id.clone()];
                    self.store
                        .mcp_put(&scope, &key, &serde_json::to_string(&p).unwrap_or_default(), now + PLUGIN_TTL)
                        .await
                        .map_err(store_err)?;
                    self.signal_plugin_sync(&a.user.id, p.target_devices.as_deref(), Some(&a.device.id), now).await;
                    Ok(Response::json(200, &json!({ "deleted": id })))
                }
                _ => Err(method()),
            };
        }

        Err(ApiErr::not_found("unknown endpoint"))
    }

    pub(super) async fn put_plugin_blob(&self, svc: &Services, user_id: &str, sha256: &str, bytes: Vec<u8>, now: u64) -> Result<(), ApiErr> {
        self.storage_write(user_id, now, async {
            if let Some(blobs) = &self.blobs {
                let key = format!("users/{user_id}/plugins/{sha256}");
                if blobs.get(&key).await.map_err(store_err)?.is_none()
                    && self.used_bytes(user_id).await? + bytes.len() as u64 > routes::account_limit(svc)
                {
                    return Err(account_full());
                }
                blobs.put(&key, bytes, "application/zip").await.map_err(store_err)?;
                return Ok(());
            }
            // Self-hosted fallback without R2: store small blobs in mcp_mailbox.
            if bytes.len() > MAILBOX_BLOB_CAP {
                return Err(ApiErr::new(413, "payload_too_large", "plugin blob storage is limited to 512 KB without R2"));
            }
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            if self.store.mcp_get(&plugin_blob_scope(user_id), sha256, 0).await.map_err(store_err)?.is_none()
                && self.used_bytes(user_id).await? + b64.len() as u64 > routes::account_limit(svc)
            {
                return Err(account_full());
            }
            self.store
                .mcp_put(&plugin_blob_scope(user_id), sha256, &b64, now + PLUGIN_TTL)
                .await
                .map_err(store_err)
        }).await
    }

    pub(super) async fn get_plugin_blob(&self, user_id: &str, sha256: &str, now: u64) -> Result<Option<Vec<u8>>, ApiErr> {
        if let Some(blobs) = &self.blobs {
            let key = format!("users/{user_id}/plugins/{sha256}");
            if let Some((bytes, _)) = blobs.get(&key).await.map_err(store_err)? {
                return Ok(Some(bytes));
            }
        }
        if let Some(b64) = self.store.mcp_get(&plugin_blob_scope(user_id), sha256, now).await.map_err(store_err)? {
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
                return Ok(Some(bytes));
            }
        }
        Ok(None)
    }

    pub(super) async fn delete_plugin_blob(&self, user_id: &str, sha256: &str) -> Result<(), ApiErr> {
        if let Some(blobs) = &self.blobs {
            let _ = blobs.delete_prefix(&format!("users/{user_id}/plugins/{sha256}")).await;
        }
        let _ = self.store.mcp_delete(&plugin_blob_scope(user_id), sha256).await;
        Ok(())
    }

    pub(super) async fn list_synced_plugins(&self, user_id: &str, now: u64) -> Result<Vec<SyncedPlugin>, ApiErr> {
        let rows = self.store.mcp_list(&plugin_scope(user_id), "p:", now).await.map_err(store_err)?;
        let mut out: Vec<SyncedPlugin> = rows.into_iter().filter_map(|(_, v)| serde_json::from_str::<SyncedPlugin>(&v).ok()).collect();
        out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        Ok(out)
    }

    /// Signals online MCP-polling devices that plugin sync data changed so they
    /// pull and apply it right away instead of waiting for the next timer tick.
    pub(super) async fn signal_plugin_sync(&self, user_id: &str, targets: Option<&[String]>, skip_device: Option<&str>, now: u64) {
        let Ok(devices) = self.store.devices(user_id).await else { return };
        for d in devices {
            if skip_device.is_some_and(|s| s == d.id) {
                continue;
            }
            if let Some(list) = targets {
                if !list.is_empty() && !list.iter().any(|x| x == &d.id) {
                    continue;
                }
            }
            let _ = self.store.mcp_put(user_id, &format!("psync:{}", d.id), "1", now + 10 * MIN).await;
        }
    }

    /// Resolves optional `devices` argument (array of device ids or names) against
    /// the account's registered devices. `None` means all devices.
    async fn resolve_target_devices(&self, user_id: &str, args: &Value) -> Result<(Option<Vec<String>>, Vec<Device>), String> {
        let all_devices = self.store.devices(user_id).await.map_err(|_| "could not list account devices".to_string())?;
        let Some(arr) = args.get("devices").and_then(Value::as_array) else {
            return Ok((None, all_devices));
        };
        let raw: Vec<&str> = arr.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).collect();
        if raw.is_empty() || raw.iter().any(|s| s.eq_ignore_ascii_case("all") || *s == "*") {
            return Ok((None, all_devices));
        }
        let mut resolved = Vec::new();
        for want in raw {
            let found = all_devices
                .iter()
                .find(|d| d.id == want)
                .or_else(|| all_devices.iter().find(|d| d.name.eq_ignore_ascii_case(want)))
                .or_else(|| all_devices.iter().find(|d| d.name.to_lowercase().contains(&want.to_lowercase())));
            let Some(dev) = found else {
                let avail: Vec<String> = all_devices.iter().map(|d| format!("{} ({}, id: {})", d.name, d.platform, d.id)).collect();
                return Err(format!(
                    "Unknown device \"{want}\". Registered account devices: {}",
                    if avail.is_empty() { "none".into() } else { avail.join(", ") }
                ));
            };
            if !resolved.iter().any(|id| id == &dev.id) {
                resolved.push(dev.id.clone());
            }
        }
        Ok((Some(resolved), all_devices))
    }

    /// Server-side `check_own_plugin` (runs directly on the server, no online device needed).
    pub(super) fn mcp_check_own_plugin(&self, args: &Value) -> Value {
        match parse_and_check_own_plugin(args) {
            Ok(p) => glyph_protocol::mcp::text_result(
                &json!({
                    "ok": true,
                    "plugin": {
                        "id": p.id,
                        "name": p.name,
                        "version": p.version,
                        "author": p.author,
                        "description": p.description,
                        "kind": p.kind,
                        "code": p.code,
                        "permissions": p.permissions,
                        "network": p.network,
                        "sha256": p.sha256,
                        "zip_bytes": p.zip_bytes.len(),
                    },
                    "next": "Call install_own_plugin with the same input to save and sync it (optionally pass `devices` for specific devices; works even when devices are offline)."
                }),
                false,
            ),
            Err(e) => glyph_protocol::mcp::text_result(&Value::String(format!("Not ready to install: {e}")), true),
        }
    }

    /// Server-side `install_own_plugin`: validates, stores blob, queues for all
    /// or specific registered devices, wakes online devices, works completely offline!
    pub(super) async fn mcp_install_own_plugin(&self, svc: &Services, user_id: &str, args: &Value, online_ids: &[String]) -> Result<Value, ApiErr> {
        let checked = match parse_and_check_own_plugin(args) {
            Ok(c) => c,
            Err(e) => return Ok(glyph_protocol::mcp::text_result(&Value::String(format!("Not installed: {e}")), true)),
        };
        let (target_devices, all_devices) = match self.resolve_target_devices(user_id, args).await {
            Ok(x) => x,
            Err(e) => return Ok(glyph_protocol::mcp::text_result(&Value::String(e), true)),
        };
        let now = svc.rt.now_ms();
        if let Err(e) = self.put_plugin_blob(svc, user_id, &checked.sha256, checked.zip_bytes, now).await {
            return Ok(glyph_protocol::mcp::text_result(&Value::String(format!("Could not store plugin package: {}", e.body.message)), true));
        }
        let apply_theme = checked.has_theme && args["apply"].as_bool().unwrap_or(true);
        // Code an assistant brought stays off until the user turns it on in Settings > Plugins.
        let enabled = !checked.code;
        let synced = SyncedPlugin {
            id: checked.id.clone(),
            name: checked.name.clone(),
            version: checked.version.clone(),
            author: checked.author.clone(),
            description: checked.description.clone(),
            kind: checked.kind.clone(),
            code: checked.code,
            source: "own".into(),
            blob_sha256: Some(checked.sha256.clone()),
            repo: None,
            path: None,
            rev: None,
            checked: false,
            enabled,
            apply_theme,
            target_devices: target_devices.clone(),
            delivered_devices: Vec::new(),
            deleted: false,
            updated_at: now,
            source_device: None,
        };
        let scope = plugin_scope(user_id);
        self.store
            .mcp_put(&scope, &format!("p:{}", synced.id), &serde_json::to_string(&synced).unwrap_or_default(), now + PLUGIN_TTL)
            .await
            .map_err(store_err)?;
        self.signal_plugin_sync(user_id, synced.target_devices.as_deref(), None, now).await;

        let targeted: Vec<&Device> = all_devices
            .iter()
            .filter(|d| d.platform != "web" && d.platform != "wearos" && synced.applies_to(&d.id))
            .collect();
        let online_now: Vec<Value> = targeted
            .iter()
            .filter(|d| online_ids.iter().any(|id| id == &d.id))
            .map(|d| json!({ "id": d.id, "name": d.name, "platform": d.platform }))
            .collect();
        let queued_offline: Vec<Value> = targeted
            .iter()
            .filter(|d| !online_ids.iter().any(|id| id == &d.id))
            .map(|d| json!({ "id": d.id, "name": d.name, "platform": d.platform }))
            .collect();

        let scope_label = if target_devices.is_some() { "specific_devices" } else { "all_devices" };
        let mut note = if target_devices.is_some() {
            "Saved for the selected device(s). Online devices are installing it now; offline devices will install it automatically as soon as they come online.".to_string()
        } else {
            "Saved and synced to all signed-in devices. Online devices are installing it now; offline devices will install it automatically as soon as they come online.".to_string()
        };
        if checked.code {
            note.push_str(" It runs code, so it stays off until the user turns it on in Settings > Plugins.");
        }
        Ok(glyph_protocol::mcp::text_result(
            &json!({
                "installed": synced.id,
                "name": synced.name,
                "version": synced.version,
                "kind": synced.kind,
                "runs_code": synced.code,
                "enabled": synced.enabled,
                "apply_theme": synced.apply_theme,
                "synced": true,
                "scope": scope_label,
                "online_now": online_now,
                "queued_for_offline": queued_offline,
                "note": note,
            }),
            false,
        ))
    }

    /// Server-side `install_plugin` (marketplace checked plugins): works even when
    /// zero devices are online!
    pub(super) async fn mcp_install_marketplace_plugin(&self, svc: &Services, user_id: &str, args: &Value, online_ids: &[String]) -> Result<Value, ApiErr> {
        let Some(id) = args["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(glyph_protocol::mcp::text_result(&Value::String("id is missing".into()), true));
        };
        let (target_devices, all_devices) = match self.resolve_target_devices(user_id, args).await {
            Ok(x) => x,
            Err(e) => return Ok(glyph_protocol::mcp::text_result(&Value::String(e), true)),
        };
        // Fetch & cache checked plugin index (5 min TTL) from GitHub.
        let index: Value = match svc.cache.get("plugins:checked_index").await {
            Some(raw) => serde_json::from_slice(&raw).unwrap_or(Value::Null),
            None => {
                let fetched = crate::traits::with_timeout(&*svc.rt, 10_000, svc.http.send(crate::HttpRequest::get(PLUGIN_INDEX_URL))).await;
                match fetched {
                    Some(Ok(resp)) if resp.status == 200 => {
                        svc.cache.put("plugins:checked_index", resp.body.clone(), 300).await;
                        serde_json::from_slice(&resp.body).unwrap_or(Value::Null)
                    }
                    _ => {
                        return Ok(glyph_protocol::mcp::text_result(
                            &Value::String("The plugin marketplace could not be reached right now.".into()),
                            true,
                        ))
                    }
                }
            }
        };
        let list = index["plugins"].as_array().or_else(|| index.as_array());
        let Some(entry) = list.and_then(|arr| arr.iter().find(|p| p["id"].as_str() == Some(id))) else {
            return Ok(glyph_protocol::mcp::text_result(
                &Value::String(format!("No checked plugin \"{id}\" in the marketplace; use browse_plugins.")),
                true,
            ));
        };
        let now = svc.rt.now_ms();
        let kind = entry["kind"].as_str().unwrap_or("plugin").to_string();
        let apply_theme = kind == "theme" && args["apply"].as_bool().unwrap_or(true);
        let synced = SyncedPlugin {
            id: id.to_string(),
            name: entry["name"].as_str().unwrap_or(id).to_string(),
            version: entry["version"].as_str().unwrap_or("").to_string(),
            author: entry["author"].as_str().unwrap_or("").to_string(),
            description: entry["description"].as_str().unwrap_or("").to_string(),
            kind: kind.clone(),
            code: entry["code"].as_bool().unwrap_or(false) || entry["main"].is_string(),
            source: "marketplace".into(),
            blob_sha256: None,
            repo: entry["repo"].as_str().map(String::from),
            path: entry["path"].as_str().map(String::from),
            rev: entry["rev"].as_str().map(String::from),
            checked: true,
            enabled: true,
            apply_theme,
            target_devices: target_devices.clone(),
            delivered_devices: Vec::new(),
            deleted: false,
            updated_at: now,
            source_device: None,
        };
        let scope = plugin_scope(user_id);
        self.store
            .mcp_put(&scope, &format!("p:{id}"), &serde_json::to_string(&synced).unwrap_or_default(), now + PLUGIN_TTL)
            .await
            .map_err(store_err)?;
        self.signal_plugin_sync(user_id, synced.target_devices.as_deref(), None, now).await;

        let targeted: Vec<&Device> = all_devices
            .iter()
            .filter(|d| d.platform != "web" && d.platform != "wearos" && synced.applies_to(&d.id))
            .collect();
        let online_now: Vec<Value> = targeted
            .iter()
            .filter(|d| online_ids.iter().any(|id| id == &d.id))
            .map(|d| json!({ "id": d.id, "name": d.name, "platform": d.platform }))
            .collect();
        let queued_offline: Vec<Value> = targeted
            .iter()
            .filter(|d| !online_ids.iter().any(|id| id == &d.id))
            .map(|d| json!({ "id": d.id, "name": d.name, "platform": d.platform }))
            .collect();

        Ok(glyph_protocol::mcp::text_result(
            &json!({
                "installed": synced.id,
                "name": synced.name,
                "kind": synced.kind,
                "synced": true,
                "scope": if target_devices.is_some() { "specific_devices" } else { "all_devices" },
                "apply_theme": synced.apply_theme,
                "online_now": online_now,
                "queued_for_offline": queued_offline,
                "note": "Queued for your device(s). Online devices install it immediately; offline devices will install it automatically when they reconnect."
            }),
            false,
        ))
    }

    /// Server-side `list_plugins` (when no desktop/mobile app is online, or to
    /// inspect synced/queued delivery state).
    pub(super) async fn mcp_list_synced_plugins(&self, user_id: &str, now: u64) -> Result<Value, ApiErr> {
        let list = self.list_synced_plugins(user_id, now).await?;
        let devices = self.store.devices(user_id).await.unwrap_or_default();
        let items: Vec<Value> = list
            .into_iter()
            .filter(|p| !p.deleted)
            .map(|p| {
                let pending: Vec<String> = devices
                    .iter()
                    .filter(|d| d.platform != "web" && d.platform != "wearos" && p.applies_to(&d.id) && !p.delivered_devices.contains(&d.id))
                    .map(|d| d.name.clone())
                    .collect();
                json!({
                    "id": p.id,
                    "name": p.name,
                    "version": p.version,
                    "author": p.author,
                    "description": p.description,
                    "kind": p.kind,
                    "source": p.source,
                    "checked": p.checked,
                    "runs_code": p.code,
                    "enabled": p.enabled,
                    "synced": true,
                    "target_devices": p.target_devices,
                    "delivered_devices": p.delivered_devices,
                    "pending_devices": pending,
                })
            })
            .collect();
        Ok(glyph_protocol::mcp::text_result(&json!({ "plugins": items }), false))
    }

    /// Server-side `uninstall_plugin` for synced plugins (works even when offline).
    pub(super) async fn mcp_uninstall_synced_plugin(&self, svc: &Services, user_id: &str, id: &str) -> Result<Option<Value>, ApiErr> {
        let now = svc.rt.now_ms();
        let scope = plugin_scope(user_id);
        let key = format!("p:{id}");
        let Some(mut p) = self
            .store
            .mcp_get(&scope, &key, now)
            .await
            .map_err(store_err)?
            .and_then(|v| serde_json::from_str::<SyncedPlugin>(&v).ok())
            .filter(|p| !p.deleted)
        else {
            return Ok(None);
        };
        p.deleted = true;
        p.updated_at = now;
        p.delivered_devices.clear();
        self.store
            .mcp_put(&scope, &key, &serde_json::to_string(&p).unwrap_or_default(), now + PLUGIN_TTL)
            .await
            .map_err(store_err)?;
        self.signal_plugin_sync(user_id, p.target_devices.as_deref(), None, now).await;
        Ok(Some(glyph_protocol::mcp::text_result(
            &json!({ "removed": id, "synced": true, "note": "Removal synced across devices (offline devices will remove it on reconnect)." }),
            false,
        )))
    }

    /// Server-side `enable_plugin` for synced plugins (blocks enabling own WASM code!).
    pub(super) async fn mcp_enable_synced_plugin(&self, svc: &Services, user_id: &str, id: &str, on: bool) -> Result<Option<Value>, ApiErr> {
        let now = svc.rt.now_ms();
        let scope = plugin_scope(user_id);
        let key = format!("p:{id}");
        let Some(mut p) = self
            .store
            .mcp_get(&scope, &key, now)
            .await
            .map_err(store_err)?
            .and_then(|v| serde_json::from_str::<SyncedPlugin>(&v).ok())
            .filter(|p| !p.deleted)
        else {
            return Ok(None);
        };
        if on && p.source == "own" && p.code {
            return Ok(Some(glyph_protocol::mcp::text_result(
                &Value::String("Own plugins that run code can only be enabled by the user directly in Glyph: Settings > Plugins.".into()),
                true,
            )));
        }
        p.enabled = on;
        p.updated_at = now;
        p.delivered_devices.clear();
        self.store
            .mcp_put(&scope, &key, &serde_json::to_string(&p).unwrap_or_default(), now + PLUGIN_TTL)
            .await
            .map_err(store_err)?;
        self.signal_plugin_sync(user_id, p.target_devices.as_deref(), None, now).await;
        Ok(Some(glyph_protocol::mcp::text_result(&json!({ "id": id, "on": on, "synced": true }), false)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_round_trip_and_own_plugin_check() {
        let mut files = BTreeMap::new();
        files.insert(
            "glyph-plugin.json".to_string(),
            br##"{"id":"neon-glow","name":"Neon Glow","version":"1.0.0","kind":"theme","theme":{"accent":"#ff5fa2"}}"##.to_vec(),
        );
        files.insert("look/style.css".to_string(), b"body { color: #fff; }".to_vec());
        let zipped = write_zip_entries(&files).expect("pack zip");
        let unpacked = read_zip_entries(&zipped).expect("read zip");
        assert_eq!(unpacked.len(), 2);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&zipped);
        let checked = parse_and_check_own_plugin(&json!({ "zip_base64": b64 })).expect("check zip");
        assert_eq!(checked.id, "neon-glow");
        assert_eq!(checked.kind, "theme");
        assert!(!checked.code);
        assert!(checked.has_theme);

        // Also works via `files` map
        let checked2 = parse_and_check_own_plugin(&json!({
            "files": {
                "glyph-plugin.json": r##"{"id":"neon-glow","name":"Neon Glow","version":"1.0.0","kind":"theme","theme":{"accent":"#ff5fa2"}}"##
            }
        }))
        .expect("check files");
        assert_eq!(checked2.id, "neon-glow");

        let bad = parse_and_check_own_plugin(&json!({
            "files": {
                "glyph-plugin.json": r#"{"id":"bad-wasm","name":"Bad","version":"1.0.0","main":"code.wasm"}"#,
                "code.wasm": "not-wasm"
            }
        }));
        assert!(bad.is_err());

        let trav = parse_and_check_own_plugin(&json!({
            "files": {
                "glyph-plugin.json": r#"{"id":"bad-path","name":"Bad","version":"1.0.0"}"#,
                "../escape.txt": "boom"
            }
        }));
        assert!(trav.is_err());
    }
}
