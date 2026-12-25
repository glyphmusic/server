//! Runtime changes to the short links and the app's link list (`site/go.rs`),
//! one stored entry per link. Only the server owner can write them.

use super::{store_err, Accounts};
use crate::admin::types::{LinkChange, LinkRequest, LinksResponse};
use crate::error::ApiErr;
use crate::server::Response;
use crate::site::go::{self, Changes};

const SCOPE: &str = "_links";
/// 2100-01-01: kept until removed.
const PERMANENT_EXP: u64 = 4_102_444_800_000;
const MAX_CHANGES: usize = 100;

impl Accounts {
    /// Answers a short link or `/links.json`. When the storage does not answer,
    /// the built-in links still work.
    pub(crate) async fn link(&self, path: &str, now: u64) -> Option<Response> {
        let changes = if path == "/links.json" {
            self.link_changes(now).await.unwrap_or_default()
        } else {
            let name = go::name(path)?;
            let saved = self.store.mcp_get(SCOPE, name, now).await.ok().flatten();
            saved.and_then(|s| serde_json::from_str(&s).ok()).map(|c| Changes::from([(name.to_string(), c)])).unwrap_or_default()
        };
        go::handle_with(path, &changes)
    }

    async fn link_changes(&self, now: u64) -> Result<Changes, ApiErr> {
        let saved = self.store.mcp_list(SCOPE, "", now).await.map_err(store_err)?;
        Ok(saved.into_iter().filter_map(|(name, s)| Some((name, serde_json::from_str(&s).ok()?))).collect())
    }

    pub(crate) async fn admin_links(&self, now: u64) -> Result<LinksResponse, ApiErr> {
        Ok(LinksResponse { links: go::rows(&self.link_changes(now).await?) })
    }

    /// Changes only the fields that are set; `reset` goes back to the default.
    pub(crate) async fn admin_set_link(&self, b: LinkRequest, now: u64) -> Result<LinksResponse, ApiErr> {
        let name = b.name.trim().trim_start_matches('/').to_string();
        let mut changes = self.link_changes(now).await?;
        if b.reset {
            if changes.remove(&name).is_none() {
                return Err(ApiErr::not_found("this link was not changed"));
            }
            self.store.mcp_delete(SCOPE, &name).await.map_err(store_err)?;
            return Ok(LinksResponse { links: go::rows(&changes) });
        }
        let path = format!("/{name}");
        if go::name(&path).is_none() || (!go::built_in(&name) && taken(&path)) {
            return Err(ApiErr::bad_request("this name cannot be used: a-z, 0-9 and -, up to 40 characters, and not an address of the server"));
        }
        let old = changes.get(&name).cloned().unwrap_or_default();
        let new = LinkChange {
            to: b.to.map(|v| v.trim().to_string()).or(old.to),
            label: b.label.map(|v| v.trim().to_string()).or(old.label),
            icon: b.icon.map(|v| v.trim().to_string()).or(old.icon),
            position: b.position.or(old.position),
            hidden: b.hidden.unwrap_or(old.hidden),
        };
        if new.to.is_none() && !go::built_in(&name) {
            return Err(ApiErr::bad_request("a new link needs the address it opens"));
        }
        if new.to.as_deref().is_some_and(|to| !valid_url(to)) {
            return Err(ApiErr::bad_request("the address must start with https:// and have at most 500 characters"));
        }
        if new.label.as_deref().is_some_and(|l| l.is_empty() || l.chars().count() > 40 || l.chars().any(char::is_control)) {
            return Err(ApiErr::bad_request("the label must have 1 to 40 characters"));
        }
        if new.icon.as_deref().is_some_and(|i| i.is_empty() || i.len() > 40 || !i.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')) {
            return Err(ApiErr::bad_request("the icon must be the name of a Glyph icon"));
        }
        if new.position.is_some_and(|p| !(1..=50).contains(&p)) {
            return Err(ApiErr::bad_request("the position must be between 1 and 50"));
        }
        if !changes.contains_key(&name) && changes.len() >= MAX_CHANGES {
            return Err(ApiErr::bad_request("too many changed links; reset one first"));
        }
        let saved = serde_json::to_string(&new).map_err(|_| ApiErr::new(500, "internal", "could not save the link"))?;
        self.store.mcp_put(SCOPE, &name, &saved, PERMANENT_EXP).await.map_err(store_err)?;
        changes.insert(name, new);
        Ok(LinksResponse { links: go::rows(&changes) })
    }
}

/// Another part of the server answers here, so a link would never be reached.
fn taken(path: &str) -> bool {
    let first = path[1..].split('/').next().unwrap_or_default();
    ["admin", "docs", "errors", "internal", "mcp", "p", "v1", "web"].contains(&first) || crate::site::owns(path) || super::owns(path)
}

fn valid_url(url: &str) -> bool {
    let host = url.strip_prefix("https://").and_then(|r| r.split(['/', '?', '#']).next()).unwrap_or_default();
    url.len() <= 500 && host.contains('.') && !host.contains('@') && url.bytes().all(|b| b.is_ascii_graphic())
}
