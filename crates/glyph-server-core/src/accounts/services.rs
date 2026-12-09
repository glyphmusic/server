//! Glyph ID: the services a Glyph account can sign in to, and the scopes an
//! OAuth client may ask for.
//!
//! The list is deliberately code, not a database table: a first-party service
//! ships with the server and appears on `glyph.my/id` as soon as it is added
//! here. Third-party apps do not need an entry: they register through
//! `/oauth/register` and are shown as connected apps under their own name.
//!
//! Scopes are additive and only advertised once the server enforces them.
//! `identity` is enforced by `/oauth/userinfo`; `mcp` by the AI relay. More
//! scopes (library, sync, playback) can be added here without changing the
//! OAuth flow, but must also be checked at the routes they unlock.

use serde_json::json;

/// A first-party Glyph product or service that uses the same account.
pub struct Service {
    pub id: &'static str,
    /// `"product"` for standalone Glyph apps and hubs, `"service"` for
    /// supporting surfaces in the ecosystem.
    pub kind: &'static str,
    pub name: &'static str,
    pub tagline: &'static str,
    pub description: &'static str,
    /// Absolute address or a path on the share origin.
    pub homepage: &'static str,
    /// Scopes the service uses when it asks for access.
    pub scopes: &'static [&'static str],
}

/// A permission an OAuth client can request.
pub struct Scope {
    pub id: &'static str,
    pub title: &'static str,
    pub description: &'static str,
}

pub const SERVICES: &[Service] = &[
    Service {
        id: "music",
        kind: "product",
        name: "Glyph Music",
        tagline: "Desktop, Android & iOS",
        description: "Open-source music player for desktop and mobile, signed in with your Glyph ID.",
        homepage: "/download?app=music",
        scopes: &["identity"],
    },
    Service {
        id: "browser",
        kind: "product",
        name: "Glyph Browser",
        tagline: "Desktop & Android",
        description: "A small browser with Glyph ID sync and one-click music handoff.",
        homepage: "/download?app=browser",
        scopes: &["identity"],
    },
    Service {
        id: "web",
        kind: "product",
        name: "Glyph Web",
        tagline: "In any browser",
        description: "Your music library, queue and playlists right in a tab.",
        homepage: "/web/",
        scopes: &["identity"],
    },
    Service {
        id: "id",
        kind: "product",
        name: "Glyph ID",
        tagline: "One private account",
        description: "Your profile, devices, encrypted sync and connected apps.",
        homepage: "/id",
        scopes: &["identity"],
    },
    Service {
        id: "plugins",
        kind: "service",
        name: "Plugins",
        tagline: "Extend Glyph",
        description: "Sources, looks and tools that extend Glyph.",
        homepage: "/plugins",
        scopes: &["identity"],
    },
    Service {
        id: "jam",
        kind: "service",
        name: "Jam",
        tagline: "Listen together",
        description: "Shared sessions where friends can queue songs live.",
        homepage: "/web/",
        scopes: &["identity"],
    },
    Service {
        id: "docs",
        kind: "service",
        name: "Docs",
        tagline: "Guides & API",
        description: "Guides, the API reference and self-hosting.",
        homepage: "https://docs.glyph.my",
        scopes: &["identity"],
    },
    Service {
        id: "share",
        kind: "service",
        name: "Share links",
        tagline: "One link",
        description: "Send a playlist as one link that plays in Glyph.",
        homepage: "/",
        scopes: &["identity"],
    },
    Service {
        id: "ai",
        kind: "service",
        name: "AI assistants",
        tagline: "OAuth & MCP",
        description: "Use Glyph through an assistant that signs in with OAuth.",
        homepage: "https://docs.glyph.my/integrations/mcp",
        scopes: &["identity", "mcp"],
    },
];

pub const SCOPES: &[Scope] = &[
    Scope {
        id: "identity",
        title: "Your Glyph ID",
        description: "Your @handle, profile picture and when the account was created.",
    },
    Scope {
        id: "mcp",
        title: "AI assistants",
        description: "Let an assistant use Glyph with the permissions you chose in Settings \u{203a} Integrations.",
    },
];

/// `glyph` was the only scope before Glyph ID; existing MCP clients still send
/// it and keep working as `mcp`.
pub fn scope_id(raw: &str) -> Option<&'static str> {
    match raw {
        "glyph" => Some("mcp"),
        id => SCOPES.iter().find(|s| s.id == id).map(|s| s.id),
    }
}

pub fn scope(id: &str) -> Option<&'static Scope> {
    SCOPES.iter().find(|s| s.id == id)
}

pub fn service(id: &str) -> Option<&'static Service> {
    let id = if id == "apps" { "music" } else { id };
    SERVICES.iter().find(|s| s.id == id)
}

/// Valid, de-duplicated scopes in request order. `None` when one is unknown.
pub fn normalize(list: &[String]) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for raw in list {
        let id = scope_id(raw.trim())?;
        if !out.iter().any(|s| s == id) {
            out.push(id.to_string());
        }
    }
    Some(out)
}

/// A space-separated `scope` parameter.
pub fn parse(raw: &str) -> Option<Vec<String>> {
    let list: Vec<String> = raw.split_whitespace().map(str::to_string).collect();
    normalize(&list)
}

/// Human titles for the permissions page. Unknown entries are skipped.
pub fn titles(list: &[String]) -> Vec<(&'static str, &'static str)> {
    list.iter().filter_map(|s| scope(s)).map(|s| (s.title, s.description)).collect()
}

/// `{"services": [...], "scopes": [...]}` for the ID page and Glyph apps.
/// When `official` is true (requests on `*.glyph.my`), first-party homepages
/// resolve to their canonical product subdomains (`music.glyph.my`,
/// `browser.glyph.my`, `id.glyph.my`). Self-hosted servers keep local paths.
pub fn catalog_for(official: bool) -> serde_json::Value {
    let main = crate::site::main_origin();
    let music = crate::site::music_origin();
    let browser = crate::site::browser_origin();
    let id_orig = crate::site::id_domain_origin();
    let docs = crate::site::docs_url();
    let homepage_for = |s: &Service| -> String {
        if !official {
            return match s.id {
                "docs" => docs.clone(),
                "ai" => format!("{docs}/integrations/mcp"),
                _ => s.homepage.to_string(),
            };
        }
        match s.id {
            "music" => music.clone(),
            "browser" => browser.clone(),
            "web" => format!("{music}/web/"),
            "id" => id_orig.clone(),
            "plugins" => format!("{main}/plugins"),
            "jam" => format!("{music}/web/"),
            "docs" => docs.clone(),
            "share" => main.clone(),
            "ai" => format!("{docs}/integrations/mcp"),
            _ => s.homepage.to_string(),
        }
    };
    json!({
        // Glyph Browser stays out of the catalog until it is released.
        "services": SERVICES.iter().filter(|s| s.id != "browser" || crate::site::browser_public()).map(|s| json!({
            "id": s.id,
            "kind": s.kind,
            "name": s.name,
            "tagline": s.tagline,
            "description": s.description,
            "homepage": homepage_for(s),
            "scopes": s.scopes,
        })).collect::<Vec<_>>(),
        "scopes": SCOPES.iter().map(|s| json!({
            "id": s.id,
            "title": s.title,
            "description": s.description,
        })).collect::<Vec<_>>(),
    })
}

pub fn catalog() -> serde_json::Value {
    catalog_for(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_and_unknown_scopes() {
        assert_eq!(parse("glyph"), Some(vec!["mcp".into()]));
        assert_eq!(parse("identity  mcp identity"), Some(vec!["identity".into(), "mcp".into()]));
        assert_eq!(parse("identity nope"), None);
        assert!(service("music").is_some());
        assert!(service("apps").is_some());
        assert!(service("browser").is_some());
        assert!(service("web").is_some());
        assert!(service("id").is_some());
        assert!(scope("identity").is_some());
        for s in SERVICES {
            assert!(matches!(s.kind, "product" | "service"), "bad kind for {}", s.id);
            for id in s.scopes {
                assert!(scope(id).is_some(), "{id} of {}", s.id);
            }
        }
    }
}
