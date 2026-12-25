//! Short links the apps open (`glyph.my/x`, `glyph.my/issues`, ...) and the
//! update feeds they read (`glyph.my/updates/music`). The apps only know their
//! service domain; where each link really goes is decided here, so it can
//! change without a new app version.
//!
//! The lists here are the defaults. The owner can change, add or hide links
//! while the server runs (`glyph links`, stored by `accounts/links.rs`).

use crate::admin::types::{LinkChange, LinkRow};
use crate::server::{Body, Response};
use std::collections::BTreeMap;

/// Runtime changes by link name (`discord` for `/discord`).
pub type Changes = BTreeMap<String, LinkChange>;

const GH: &str = "https://github.com/glyphmusic";

/// (path, where it goes). `/updates/*` answer with the GitHub releases list
/// the in-app updaters read (redirected, so the JSON comes straight from GitHub).
const LINKS: &[(&str, &str)] = &[
    ("/x", "https://x.com/glyph_my"),
    ("/tiktok", "https://www.tiktok.com/@glyph_my"),
    ("/donate", "https://buymeacoffee.com/glyphmusic"),
    ("/discord", "https://discord.gg/uVagdgwNwK"),
    ("/github", GH),
    ("/source", "https://github.com/glyphmusic/apps"),
    ("/source/browser", "https://github.com/glyphmusic/browser"),
    ("/issues", "https://github.com/glyphmusic/apps/issues/new"),
    ("/issues/browser", "https://github.com/glyphmusic/browser/issues/new"),
    ("/releases", "https://github.com/glyphmusic/apps/releases"),
    ("/releases/browser", "https://github.com/glyphmusic/browser/releases"),
    ("/plugin-guide", "https://github.com/glyphmusic/plugins#readme"),
    ("/updates/music", "https://api.github.com/repos/glyphmusic/apps/releases?per_page=15"),
    ("/updates/browser", "https://api.github.com/repos/glyphmusic/browser/releases?per_page=15"),
];

struct AboutLink {
    id: &'static str,
    icon: &'static str,
    label: &'static str,
    label_key: Option<&'static str>,
    path: &'static str,
}

/// One entry of `/links.json`.
#[derive(serde::Serialize)]
struct AppLink {
    id: String,
    icon: String,
    label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    label_key: Option<&'static str>,
    path: String,
}

/// Links shown at the bottom of Settings > About in the apps.
/// Served at `/links.json` so entries can be added, hidden or reordered
/// from the service domain without a new app release.
const ABOUT_LINKS: &[AboutLink] = &[
    AboutLink { id: "github", icon: "github", label: "GitHub", label_key: None, path: "/source" },
    AboutLink { id: "x", icon: "x-logo", label: "X", label_key: None, path: "/x" },
    AboutLink { id: "tiktok", icon: "tiktok", label: "TikTok", label_key: None, path: "/tiktok" },
    AboutLink { id: "discord", icon: "discord", label: "Discord", label_key: None, path: "/discord" },
    AboutLink { id: "releases", icon: "external-link", label: "Releases", label_key: Some("sp.link.releases"), path: "/releases" },
    AboutLink { id: "support", icon: "life-buoy", label: "Support", label_key: Some("sp.support"), path: "/issues" },
    AboutLink { id: "donate", icon: "heart", label: "Buy Me a Coffee", label_key: None, path: "/donate" },
];

/// Where `path` (without its trailing `/`) goes, if it is a short link.
pub fn target(path: &str) -> Option<String> {
    if path == "/status" {
        return Some(crate::site::status_url());
    }
    LINKS.iter().find(|(p, _)| *p == path).map(|(_, to)| (*to).to_string())
}

pub fn owns(path: &str) -> bool {
    path == "/links.json" || target(path).is_some()
}

/// Name of a short link that can be changed at runtime: `discord` or
/// `issues/browser`. The update feeds and the status page stay fixed.
pub fn name(path: &str) -> Option<&str> {
    let name = path.strip_prefix('/')?;
    let part = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    (name.len() <= 40 && name.split('/').count() <= 2 && name.split('/').all(part) && name != "status" && !name.starts_with("updates")).then_some(name)
}

/// Built in, as a short link or as an entry of the app's list.
pub fn built_in(name: &str) -> bool {
    target(&format!("/{name}")).is_some() || ABOUT_LINKS.iter().any(|l| l.id == name)
}

fn target_with(path: &str, changes: &Changes) -> Option<String> {
    name(path).and_then(|n| changes.get(n)?.to.clone()).or_else(|| target(path))
}

/// The app's list: the defaults with the runtime changes, new links at the end
/// unless they have a position.
fn app_links(changes: &Changes) -> Vec<AppLink> {
    let mut out: Vec<AppLink> = ABOUT_LINKS
        .iter()
        .map(|l| {
            let c = changes.get(l.id);
            let label = c.and_then(|c| c.label.clone());
            AppLink {
                id: l.id.into(),
                icon: c.and_then(|c| c.icon.clone()).unwrap_or_else(|| l.icon.into()),
                // The app prefers the translated label, so a changed one drops the key.
                label_key: l.label_key.filter(|_| label.is_none()),
                label: label.unwrap_or_else(|| l.label.into()),
                path: if c.is_some_and(|c| c.to.is_some()) { format!("/{}", l.id) } else { l.path.into() },
            }
        })
        .collect();
    for (name, c) in changes {
        let Some(label) = c.label.clone().filter(|_| !ABOUT_LINKS.iter().any(|l| l.id == name)) else { continue };
        out.push(AppLink {
            id: name.clone(),
            icon: c.icon.clone().unwrap_or_else(|| "external-link".into()),
            label,
            label_key: None,
            path: format!("/{name}"),
        });
    }
    out.retain(|l| !changes.get(&l.id).is_some_and(|c| c.hidden));
    let mut placed: Vec<(u8, String)> = changes.iter().filter_map(|(n, c)| Some((c.position?, n.clone()))).collect();
    placed.sort();
    for (position, name) in placed {
        if let Some(i) = out.iter().position(|l| l.id == name) {
            let link = out.remove(i);
            out.insert(usize::from(position.max(1) - 1).min(out.len()), link);
        }
    }
    out
}

/// Every link as the owner sees it: the app's list in order, then the rest.
pub fn rows(changes: &Changes) -> Vec<LinkRow> {
    let row = |name: &str, path: String, label: Option<String>, in_app: bool| LinkRow {
        to: target_with(&path, changes).unwrap_or_default(),
        changed: changes.contains_key(name) || self::name(&path).is_some_and(|n| changes.contains_key(n)),
        built_in: built_in(name),
        name: name.into(),
        path,
        label,
        in_app,
    };
    let mut out: Vec<LinkRow> = app_links(changes).into_iter().map(|l| row(&l.id, l.path, Some(l.label), true)).collect();
    let hidden = ABOUT_LINKS.iter().filter(|l| changes.get(l.id).is_some_and(|c| c.hidden));
    let paths = hidden
        .map(|l| (l.id.to_string(), if changes[l.id].to.is_some() { format!("/{}", l.id) } else { l.path.to_string() }))
        .chain(LINKS.iter().filter_map(|(p, _)| Some((name(p)?.to_string(), p.to_string()))))
        .chain(changes.iter().filter(|(_, c)| c.to.is_some()).map(|(n, _)| (n.clone(), format!("/{n}"))));
    for (n, path) in paths {
        if !out.iter().any(|r| r.path == path) {
            let label = changes.get(&n).and_then(|c| c.label.clone());
            out.push(row(&n, path, label, false));
        }
    }
    out
}

/// The redirect for `path`, or `/links.json` for the dynamic app links list.
pub fn handle(path: &str) -> Option<Response> {
    handle_with(path, &Changes::new())
}

/// [`handle`] with the runtime changes.
pub fn handle_with(path: &str, changes: &Changes) -> Option<Response> {
    if path == "/links.json" {
        let body = serde_json::to_vec(&serde_json::json!({ "about": app_links(changes) })).ok()?;
        return Some(Response {
            status: 200,
            headers: vec![
                ("content-type".into(), "application/json; charset=utf-8".into()),
                ("cache-control".into(), "public, max-age=60".into()),
                ("access-control-allow-origin".into(), "*".into()),
                ("x-content-type-options".into(), "nosniff".into()),
            ],
            body: Body::Bytes(body),
        });
    }
    let to = target_with(path, changes)?;
    Some(Response {
        status: 302,
        headers: vec![("location".into(), to), ("cache-control".into(), "public, max-age=300".into())],
        body: Body::Bytes(Vec::new()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_redirect() {
        let r = handle("/x").unwrap();
        assert_eq!(r.status, 302);
        assert!(r.headers.iter().any(|(k, v)| k == "location" && v == "https://x.com/glyph_my"));
        assert_eq!(target("/tiktok").as_deref(), Some("https://www.tiktok.com/@glyph_my"));
        assert_eq!(target("/donate").as_deref(), Some("https://buymeacoffee.com/glyphmusic"));
        assert_eq!(target("/updates/music").as_deref(), Some("https://api.github.com/repos/glyphmusic/apps/releases?per_page=15"));
        assert!(target("/issues/browser").unwrap().starts_with(GH));
        assert!(target("/updates/browser").unwrap().starts_with("https://api.github.com/repos/glyphmusic"));
        assert_eq!(target("/status").as_deref(), Some("https://status.glyph.my"));
        let list = handle("/links.json").unwrap();
        assert_eq!(list.status, 200);
        assert!(list.headers.iter().any(|(k, v)| k == "access-control-allow-origin" && v == "*"));
        assert!(handle("/nope").is_none() && !owns("/x/y"));
    }

    #[test]
    fn runtime_changes_win_over_the_defaults() {
        let changes = Changes::from([
            ("tiktok".into(), LinkChange { hidden: true, ..Default::default() }),
            ("support".into(), LinkChange { to: Some("https://example.com/help".into()), label: Some("Help".into()), ..Default::default() }),
            ("reddit".into(), LinkChange { to: Some("https://example.com/r".into()), label: Some("Reddit".into()), position: Some(1), ..Default::default() }),
        ]);
        let links = app_links(&changes);
        assert_eq!((links[0].id.as_str(), links[0].path.as_str()), ("reddit", "/reddit"));
        assert!(!links.iter().any(|l| l.id == "tiktok"));
        let support = links.iter().find(|l| l.id == "support").unwrap();
        assert_eq!((support.label.as_str(), support.label_key, support.path.as_str()), ("Help", None, "/support"));
        assert_eq!(target_with("/reddit", &changes).as_deref(), Some("https://example.com/r"));
        // Hidden in the app, the address still works; the update feeds never change.
        assert!(target_with("/tiktok", &changes).is_some());
        assert!(name("/updates/music").is_none() && name("/links.json").is_none() && name("/a/b/c").is_none());
        assert!(rows(&changes).iter().any(|r| r.name == "tiktok" && !r.in_app && r.changed));
    }
}
