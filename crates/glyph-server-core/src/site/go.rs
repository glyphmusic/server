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

/// Where `path` (without its trailing `/`) goes, if it is a short link.
pub fn target(path: &str) -> Option<String> {
    if path == "/status" {
        return Some(crate::site::status_url());
    }
    LINKS.iter().find(|(p, _)| *p == path).map(|(_, to)| (*to).to_string())
}

pub fn owns(path: &str) -> bool {
    target(path).is_some()
}

/// The redirect for `path`; short links may change, so browsers keep them a day only.
pub fn handle(path: &str) -> Option<Response> {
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
        assert_eq!(target("/updates/music").as_deref(), Some("https://api.github.com/repos/glyphmusic/apps/releases?per_page=15"));
        assert!(target("/issues/browser").unwrap().starts_with(GH));
        assert!(target("/updates/browser").unwrap().starts_with(GH_API));
        assert_eq!(target("/status").as_deref(), Some("https://status.glyph.my"));
        assert!(handle("/nope").is_none() && !owns("/x/y"));
    }
}
