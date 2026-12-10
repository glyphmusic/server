//! Short links the apps open (`glyph.my/x`, `glyph.my/issues`, ...) and the
//! update feeds they read (`glyph.my/updates/music`). The apps only know their
//! service domain; where each link really goes is decided here, so it can
//! change without a new app version.

use crate::server::{Body, Response};

const GH: &str = "https://github.com/glyphmusic";
const GH_API: &str = "https://api.github.com/repos/glyphmusic";

/// (path, where it goes). `/updates/*` answer with the GitHub releases list
/// the in-app updaters read (redirected, so the JSON comes straight from GitHub).
const LINKS: &[(&str, &str)] = &[
    ("/x", "https://x.com/glyph_my"),
    ("/tiktok", "https://www.tiktok.com/@glyph_my"),
    ("/donate", "https://buymeacoffee.com/glyphmusic"),
    // Discord server: set invite URL and uncomment together with the ABOUT_LINKS entry when ready.
    // ("/discord", "https://discord.gg/..."),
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

#[derive(serde::Serialize)]
struct AboutLink {
    id: &'static str,
    icon: &'static str,
    label: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    label_key: Option<&'static str>,
    path: &'static str,
}

/// Links shown at the bottom of Settings > About in the apps.
/// Served at `/links.json` so entries can be added, hidden or reordered
/// from the service domain without a new app release.
const ABOUT_LINKS: &[AboutLink] = &[
    AboutLink { id: "github", icon: "github", label: "GitHub", label_key: None, path: "/source" },
    AboutLink { id: "x", icon: "x-logo", label: "X", label_key: None, path: "/x" },
    AboutLink { id: "tiktok", icon: "tiktok", label: "TikTok", label_key: None, path: "/tiktok" },
    // Discord server: uncomment once the server and `/discord` redirect above are ready.
    // AboutLink { id: "discord", icon: "discord", label: "Discord", label_key: None, path: "/discord" },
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

/// The redirect for `path`, or `/links.json` for the dynamic app links list.
pub fn handle(path: &str) -> Option<Response> {
    if path == "/links.json" {
        let body = serde_json::to_vec(&serde_json::json!({ "about": ABOUT_LINKS })).ok()?;
        return Some(Response {
            status: 200,
            headers: vec![
                ("content-type".into(), "application/json; charset=utf-8".into()),
                ("cache-control".into(), "public, max-age=300".into()),
                ("access-control-allow-origin".into(), "*".into()),
                ("x-content-type-options".into(), "nosniff".into()),
            ],
            body: Body::Bytes(body),
        });
    }
    let to = target(path)?;
    let cache = if path.starts_with("/updates/") { "public, max-age=300" } else { "public, max-age=86400" };
    Some(Response {
        status: 302,
        headers: vec![("location".into(), to.into()), ("cache-control".into(), cache.into())],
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
        assert!(target("/updates/browser").unwrap().starts_with(GH_API));
        assert_eq!(target("/status").as_deref(), Some("https://status.glyph.my"));
        let list = handle("/links.json").unwrap();
        assert_eq!(list.status, 200);
        assert!(list.headers.iter().any(|(k, v)| k == "access-control-allow-origin" && v == "*"));
        assert!(handle("/nope").is_none() && !owns("/x/y"));
    }
}
