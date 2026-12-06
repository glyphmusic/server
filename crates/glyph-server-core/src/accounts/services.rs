//! Glyph ID: the services a Glyph account can sign in to, and the scopes an
//! OAuth client may ask for.
//!
//! The list is deliberately code, not a database table: a first-party service
//! ships with the server and appears on `glyph.my/id` as soon as it is added
//! here. Third-party apps do not need an entry — they register through
//! `/oauth/register` and are shown as connected apps under their own name.
//!
//! Scopes are additive and only advertised once the server enforces them.
//! `identity` is enforced by `/oauth/userinfo`; `mcp` by the AI relay. More
//! scopes (library, sync, playback) can be added here without changing the
//! OAuth flow, but must also be checked at the routes they unlock.

use serde_json::json;

/// A first-party Glyph surface that uses the same account.
pub struct Service {
    pub id: &'static str,
    pub name: &'static str,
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
        id: "web",
        name: "Glyph Web",
        description: "Your library, queue and playlists in the browser.",
        homepage: "/web/",
        scopes: &["identity"],
    },
    Service {
        id: "apps",
        name: "Glyph Apps",
        description: "The desktop and mobile player, signed in to the same account.",
        homepage: "/download",
        scopes: &["identity"],
    },
    Service {
        id: "plugins",
        name: "Plugins",
        description: "Sources, views and tools that extend Glyph.",
        homepage: "/plugins",
        scopes: &["identity"],
    },
    Service {
        id: "jam",
        name: "Jam",
        description: "Listen together and let friends add songs.",
        homepage: "/web/",
        scopes: &["identity"],
    },
    Service {
        id: "docs",
        name: "Docs",
        description: "Guides, the API reference and self-hosting.",
        homepage: "https://docs.glyph.my",
        scopes: &["identity"],
    },
    Service {
        id: "share",
        name: "Share links",
        description: "Send a playlist as one link that plays in Glyph.",
        homepage: "/",
        scopes: &["identity"],
    },
    Service {
        id: "ai",
        name: "AI assistants",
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

/// `{"services": [...], "scopes": [...]}` for the ID page.
pub fn catalog() -> serde_json::Value {
    json!({
        "services": SERVICES.iter().map(|s| json!({
            "id": s.id,
            "name": s.name,
            "description": s.description,
            "homepage": s.homepage,
            "scopes": s.scopes,
        })).collect::<Vec<_>>(),
        "scopes": SCOPES.iter().map(|s| json!({
            "id": s.id,
            "title": s.title,
            "description": s.description,
        })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_and_unknown_scopes() {
        assert_eq!(parse("glyph"), Some(vec!["mcp".into()]));
        assert_eq!(parse("identity  mcp identity"), Some(vec!["identity".into(), "mcp".into()]));
        assert_eq!(parse("identity nope"), None);
        assert!(service("web").is_some());
        assert!(scope("identity").is_some());
    }

    #[test]
    fn every_catalog_scope_exists() {
        for s in SERVICES {
            for id in s.scopes {
                assert!(scope(id).is_some(), "{id} of {}", s.id);
            }
        }
    }
}
