//! The public sites across `glyph.my` and its product subdomains:
//! - `glyph.my`: main Glyph landing page, multi-product `/download`, `/plugins`, `/changelog`, `/privacy`, `/p/*`, `/web/*`
//! - `music.glyph.my`: Glyph Music landing page, Music-focused `/download`, `/web/*`, `/plugins`
//! - `browser.glyph.my`: Glyph Browser landing page, Browser-focused `/download`
//! - `id.glyph.my`: Glyph ID account hub at `/` (with `/id` redirecting here on `glyph.my`)
//! - `docs.glyph.my`: documentation (`docs.rs`)
//! - `errors.glyph.my`: error code directory (`errors.rs`)
//!
//! On localhost and self-hosted domains without subdomains, `/`, `/id`, `/browser`,
//! `/download`, `/plugins`, `/changelog`, `/privacy`, `/docs` and `/errors` all
//! keep working directly on the single host. Short links for the apps
//! (`/x`, `/issues`, `/updates/music`, ...) live in `go.rs`.

pub mod changelog;
pub mod docs;
pub mod errors;
pub mod go;
pub mod plugins;
pub mod web;

use crate::error::ApiErr;
use crate::server::{Body, Request, Response};
use crate::traits::Method;

/// Every page of the site (/, /download, /plugins, /changelog, docs): the
/// app's Settings window look.
pub const PANEL_CSS: &str = include_str!("site/panel.css");
/// The phone menu of the panel pages.
pub const MENU_JS: &str = include_str!("site/panel.js");

/// The app's icons the site's titlebar and menu draw (glyph-apps/assets/icons/ui).
const IC_DOWNLOAD: &str = r#"<svg class="ic" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3L12 11.3"/><path fill="currentColor" d="M11.13 14.54L9.07 12.26Q8.2 11.3 9.5 11.3L14.5 11.3Q15.8 11.3 14.93 12.26L12.87 14.54Q12 15.5 11.13 14.54Z"/><path d="M3.5 15.5V17a4 4 0 0 0 4 4h9a4 4 0 0 0 4-4v-1.5"/></svg>"#;
const IC_MENU: &str = r#"<svg class="ic" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M4.5 7h15"/><path d="M4.5 12h15"/><path d="M4.5 17h15"/></svg>"#;
const IC_BACK: &str = r#"<svg class="ic" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M11.5 5.5L6.13 10.87Q5 12 6.13 13.13L11.5 18.5"/><path d="M5.7 12H18.5"/></svg>"#;

/// Glyph Browser on the site (its page, links, downloads): off until it is
/// released. The test copy turns it on with `SITE_BROWSER = "1"` (Worker env).
static BROWSER_PUBLIC: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_browser_public(on: bool) {
    BROWSER_PUBLIC.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn browser_public() -> bool {
    BROWSER_PUBLIC.load(std::sync::atomic::Ordering::Relaxed)
}

/// Keeps or drops the Browser parts of a page: `<!--BROWSER-->..<!--/BROWSER-->`
/// (and `/*BROWSER*/../*/BROWSER*/` in scripts) only show with the Browser on,
/// `NOBROWSER` blocks only with it off.
pub fn filter_browser(text: &str) -> String {
    filter_browser_as(text, browser_public())
}

fn filter_browser_as(text: &str, on: bool) -> String {
    let mut out = text.to_string();
    for (open, close, keep) in [
        ("<!--BROWSER-->", "<!--/BROWSER-->", on),
        ("<!--NOBROWSER-->", "<!--/NOBROWSER-->", !on),
        ("/*BROWSER*/", "/*/BROWSER*/", on),
        ("/*NOBROWSER*/", "/*/NOBROWSER*/", !on),
    ] {
        let mut s = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(i) = rest.find(open) {
            s.push_str(&rest[..i]);
            let after = &rest[i + open.len()..];
            let Some(j) = after.find(close) else {
                rest = after;
                continue;
            };
            if keep {
                s.push_str(&after[..j]);
            }
            rest = &after[j + close.len()..];
        }
        s.push_str(rest);
        out = s;
    }
    out
}

/// Where the docs live, linked from the main site's pages.
pub const DOCS_URL: &str = "https://docs.glyph.my";
/// Where the error directory lives.
pub const ERRORS_URL: &str = "https://errors.glyph.my";
/// The status page (its own Worker, repo glyphmusic/status), up when the rest is down.
pub const STATUS_URL: &str = "https://status.glyph.my";
/// Official product subdomain origins (defaults when `service_domain` is `glyph.my`).
pub const MAIN_ORIGIN: &str = "https://glyph.my";
pub const ID_ORIGIN: &str = "https://id.glyph.my";
pub const MUSIC_ORIGIN: &str = "https://music.glyph.my";
pub const BROWSER_ORIGIN: &str = "https://browser.glyph.my";

/// Sets the service domain for links, docs, error directory and product hosts
/// (`""` = `glyph.my`).
pub fn set_service_domain(raw: &str) {
    glyph_protocol::service::set_domain(raw);
}

/// The active service domain (`glyph.my` unless configured otherwise).
pub fn service_domain() -> String {
    glyph_protocol::service::domain()
}

/// Hostname part of [`service_domain`] without any `:port`.
pub fn service_host() -> String {
    let d = service_domain();
    d.split(':').next().unwrap_or(&d).to_string()
}

/// `https://<service_domain>` (`http://` for localhost while testing).
pub fn main_origin() -> String {
    glyph_protocol::service::origin()
}

/// `https://<sub>.<service_domain>` (`http://` for localhost while testing).
pub fn sub_origin(sub: &str) -> String {
    let d = service_domain();
    let local = d.starts_with("localhost") || d.starts_with("127.0.0.1");
    format!("{}://{sub}.{d}", if local { "http" } else { "https" })
}

pub fn docs_url() -> String {
    sub_origin("docs")
}

pub fn errors_url() -> String {
    sub_origin("errors")
}

pub fn status_url() -> String {
    sub_origin("status")
}

pub fn id_domain_origin() -> String {
    sub_origin("id")
}

pub fn music_origin() -> String {
    sub_origin("music")
}

pub fn browser_origin() -> String {
    sub_origin("browser")
}

/// True when `h` (lowercase hostname, no port) is the configured service domain
/// or a subdomain of it.
pub fn is_service_host_name(h: &str) -> bool {
    let d = service_host();
    h == d || h.ends_with(&format!(".{d}"))
}

/// Rewrites embedded `glyph.my` references in static site templates when a
/// custom `service_domain` is configured.
pub fn apply_service_domain(text: &str) -> String {
    apply_service_domain_for(text, &service_domain())
}

fn apply_service_domain_for(text: &str, d: &str) -> String {
    if d == "glyph.my" || !text.contains("glyph.my") {
        return text.to_string();
    }
    let out = text.replace("glyph.my", d);
    if d.starts_with("localhost") || d.starts_with("127.0.0.1") {
        let mut s = out.replace(&format!("https://{d}"), &format!("http://{d}"));
        for sub in ["docs", "errors", "status", "id", "music", "browser", "api"] {
            s = s.replace(&format!("https://{sub}.{d}"), &format!("http://{sub}.{d}"));
        }
        s
    } else {
        out
    }
}

/// Which product/hub host a request targets.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SiteHost {
    Main,
    Id,
    Music,
    Browser,
}

fn host_name(req: &Request) -> String {
    req.header("host")
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

pub fn site_host(req: &Request) -> SiteHost {
    let h = host_name(req);
    if h.starts_with("id.") {
        SiteHost::Id
    } else if h.starts_with("music.") {
        SiteHost::Music
    } else if h.starts_with("browser.") {
        SiteHost::Browser
    } else {
        SiteHost::Main
    }
}

pub fn is_official_host(req: &Request) -> bool {
    let h = host_name(req);
    !is_debug_host(req) && is_service_host_name(&h)
}

/// The test copy (`debug.glyph.my` and its subdomains): laid out like the
/// official site, but its links and redirects stay on the debug hosts.
pub fn is_debug_host(req: &Request) -> bool {
    if service_host() == DEBUG_DOMAIN {
        return false;
    }
    let h = host_name(req);
    h == DEBUG_DOMAIN || h.ends_with(".debug.glyph.my")
}

const DEBUG_DOMAIN: &str = "debug.glyph.my";

/// `https://<sub>.debug.glyph.my`
fn debug_origin(sub: &str) -> String {
    format!("https://{sub}.{DEBUG_DOMAIN}")
}

struct SiteLinks {
    site: String,
    id: String,
    music: String,
    music_dl: String,
    browser: String,
    browser_dl: String,
    web: String,
    download: String,
    privacy: String,
}

impl SiteLinks {
    fn for_request(req: &Request) -> Self {
        let sh = site_host(req);
        let h = host_name(req);
        let official = is_official_host(req);
        let debug = is_debug_host(req);
        let main = main_origin();
        let id_orig = id_domain_origin();
        let music_orig = music_origin();
        let browser_orig = browser_origin();
        // Derive parent domain for custom subdomains (e.g. id.example.com -> https://example.com).
        let parent = match sh {
            SiteHost::Main => String::new(),
            SiteHost::Id => h.strip_prefix("id.").map(|d| format!("https://{d}")).unwrap_or_else(|| main.clone()),
            SiteHost::Music => h.strip_prefix("music.").map(|d| format!("https://{d}")).unwrap_or_else(|| main.clone()),
            SiteHost::Browser => h.strip_prefix("browser.").map(|d| format!("https://{d}")).unwrap_or_else(|| main.clone()),
        };
        if official {
            Self {
                site: if sh == SiteHost::Main { String::new() } else { main.clone() },
                id: if sh == SiteHost::Id { "/".into() } else { id_orig },
                music: if sh == SiteHost::Music { "/".into() } else { music_orig.clone() },
                music_dl: if sh == SiteHost::Music { "/download".into() } else { format!("{music_orig}/download") },
                browser: if sh == SiteHost::Browser { "/".into() } else { browser_orig.clone() },
                browser_dl: if sh == SiteHost::Browser { "/download".into() } else { format!("{browser_orig}/download") },
                web: if matches!(sh, SiteHost::Main | SiteHost::Music) { "/web/".into() } else { format!("{music_orig}/web/") },
                download: match sh {
                    SiteHost::Main | SiteHost::Music | SiteHost::Browser => "/download".into(),
                    SiteHost::Id => format!("{main}/download"),
                },
                privacy: if sh == SiteHost::Main { "/privacy".into() } else { format!("{main}/privacy") },
            }
        } else if sh != SiteHost::Main {
            Self {
                site: parent.clone(),
                id: if sh == SiteHost::Id { "/".into() } else if debug { debug_origin("id") } else { format!("{parent}/id") },
                music: if sh == SiteHost::Music { "/".into() } else if debug { debug_origin("music") } else { format!("{parent}/") },
                music_dl: if sh == SiteHost::Music { "/download".into() } else if debug { format!("{}/download", debug_origin("music")) } else { format!("{parent}/download?app=music") },
                browser: if sh == SiteHost::Browser { "/".into() } else if debug { debug_origin("browser") } else { format!("{parent}/browser") },
                browser_dl: if sh == SiteHost::Browser { "/download".into() } else if debug { format!("{}/download", debug_origin("browser")) } else { format!("{parent}/download?app=browser") },
                web: if sh == SiteHost::Music { "/web/".into() } else { format!("{parent}/web/") },
                download: if matches!(sh, SiteHost::Music | SiteHost::Browser) { "/download".into() } else { format!("{parent}/download") },
                privacy: format!("{parent}/privacy"),
            }
        } else if debug {
            Self {
                site: String::new(),
                id: debug_origin("id"),
                music: debug_origin("music"),
                music_dl: format!("{}/download", debug_origin("music")),
                browser: debug_origin("browser"),
                browser_dl: format!("{}/download", debug_origin("browser")),
                web: "/web/".into(),
                download: "/download".into(),
                privacy: "/privacy".into(),
            }
        } else {
            Self {
                site: String::new(),
                id: "/id".into(),
                music: "/download?app=music".into(),
                music_dl: "/download?app=music".into(),
                browser: "/browser".into(),
                browser_dl: "/download?app=browser".into(),
                web: "/web/".into(),
                download: "/download".into(),
                privacy: "/privacy".into(),
            }
        }
    }
}

/// The site's pages: (key, label, path under the site, a full address, or
/// `None` for the docs).
const PAGES: &[(&str, &str, Option<&str>)] = &[
    ("home", "Home", Some("/")),
    ("music", "Music", Some("/")),
    ("browser", "Browser", Some("/browser")),
    ("id", "Glyph ID", Some("/id")),
    ("download", "Download", Some("/download")),
    ("plugins", "Plugins", Some("/plugins")),
    ("changelog", "Changelog", Some("/changelog")),
    ("docs", "Docs", None),
    ("errors", "Errors", Some("/errors")),
    ("status", "Status", Some(STATUS_URL)),
];

fn brand_sub_for(cur: &str, sh: Option<SiteHost>) -> Option<&'static str> {
    match (sh, cur) {
        (_, "docs") => Some("Docs"),
        (_, "errors") => Some("Errors"),
        (_, "plugins") => Some("Plugins"),
        (_, "changelog") => Some("Changelog"),
        (Some(SiteHost::Id), _) | (_, "id") => Some("ID"),
        (Some(SiteHost::Browser), _) | (_, "browser") => Some("Browser"),
        (Some(SiteHost::Music), _) | (_, "music") => Some("Music"),
        _ => None,
    }
}

fn brand_mark_for(cur: &str, sh: Option<SiteHost>) -> &'static str {
    match (sh, cur) {
        (Some(SiteHost::Id), _) | (_, "id") => LOCK_SM_SVG,
        (Some(SiteHost::Browser), _) | (_, "browser") => COMPASS_SM_SVG,
        _ => MARK_SM_SVG,
    }
}

/// Fills the shared parts of a panel page using default `site`/`docs` links
/// (used by docs, errors, plugins and changelog).
pub fn panel_page(html: &str, cur: &str, site: &str, docs: &str) -> String {
    let main = main_origin();
    let docs_default = docs_url();
    let official = (site.is_empty() && docs == docs_default) || site == main;
    let music_href = if official && !site.is_empty() { music_origin() } else { format!("{site}/") };
    let id_href = if official && !site.is_empty() { id_domain_origin() } else { format!("{site}/id") };
    let browser_href = if official && !site.is_empty() { browser_origin() } else { format!("{site}/browser") };
    let errors_href = if official && !site.is_empty() { errors_url() } else { format!("{site}/errors") };
    let dl_href = format!("{site}/download");
    let sub = brand_sub_for(cur, None);
    let mark = brand_mark_for(cur, None);
    panel_page_with_links(html, cur, site, docs, &music_href, &id_href, &browser_href, &errors_href, &dl_href, mark, sub)
}

fn panel_page_for(req: &Request, html: &str, cur: &str) -> String {
    let sh = site_host(req);
    let links = SiteLinks::for_request(req);
    let mark = brand_mark_for(cur, Some(sh));
    let errors_href = if is_official_host(req) { errors_url() } else { format!("{}/errors", links.site) };
    let sub = brand_sub_for(cur, Some(sh));
    let docs = docs_url();
    panel_page_with_links(html, cur, &links.site, &docs, &links.music, &links.id, &links.browser, &errors_href, &links.download, mark, sub)
}

#[allow(clippy::too_many_arguments)]
fn panel_page_with_links(
    html: &str,
    cur: &str,
    site: &str,
    docs: &str,
    music_href: &str,
    id_href: &str,
    browser_href: &str,
    errors_href: &str,
    dl_href: &str,
    logo_svg: &str,
    brand_sub: Option<&str>,
) -> String {
    let href = |key: &str, path: Option<&str>| match (key, path) {
        (_, None) => docs.to_string(),
        ("music", _) => music_href.to_string(),
        ("id", _) => id_href.to_string(),
        ("browser", _) => browser_href.to_string(),
        ("errors", _) => errors_href.to_string(),
        ("download", _) => dl_href.to_string(),
        ("status", _) => status_url(),
        (_, Some(p)) if p.starts_with("https://") => p.to_string(),
        (_, Some(p)) => format!("{site}{p}"),
    };
    let current = |key: &str| if key == cur { r#" aria-current="page""# } else { "" };
    let home_href = if site.is_empty() { "/".to_string() } else { format!("{site}/") };
    let sub_html = brand_sub.map(|s| format!(r#"<span class="logo-sub">{s}</span>"#)).unwrap_or_default();
    let logo_html = format!(r#"<a class="logo" href="{home_href}" aria-label="Glyph home">{logo_svg}<span>glyph</span>{sub_html}</a>"#);
    let mut bar = format!(r#"<header class="titlebar">{logo_html}<nav class="tnav" aria-label="Site">"#);
    let shown = |key: &str| key != "browser" || browser_public();
    for (key, label, path) in PAGES.iter().filter(|p| !matches!(p.0, "home" | "download" | "changelog" | "status") && shown(p.0)) {
        bar += &format!(r#"<a class="{key}" href="{}"{}>{label}</a>"#, href(key, *path), current(key));
    }
    bar += &format!(
        r#"<a class="dl" href="{dl_href}"{}>{IC_DOWNLOAD}<span>Download</span></a><button type="button" class="menubtn" aria-label="Menu" aria-controls="menu" aria-expanded="false">{IC_MENU}</button></nav></header>"#,
        current("download")
    );
    let mut menu = String::from(r#"<div class="msite"><div class="gl">Glyph</div>"#);
    for (key, label, path) in PAGES.iter().filter(|p| shown(p.0)) {
        menu += &format!(r#"<a class="pg" href="{}"{}><span class="nm">{label}</span></a>"#, href(key, *path), current(key));
    }
    menu += r#"<a class="pg" href="https://github.com/glyphmusic/apps"><span class="nm">GitHub</span></a><a class="pg" href="https://buymeacoffee.com/glyphmusic" rel="noopener"><span class="nm">Buy Me a Coffee</span></a></div>"#;
    apply_service_domain(&filter_browser(html))
        .replace("/*PANEL*/", PANEL_CSS)
        .replace("/*MENU*/", MENU_JS)
        .replace("<!--TITLEBAR-->", &bar)
        .replace("<!--MSITE-->", &menu)
        .replace("<!--MBACK-->", &format!(r#"<button type="button" class="bk" aria-label="Close menu">{IC_BACK}</button>"#))
}

/// The Glyph mark: the note drawn as big halftone dots (`currentColor`).
pub const MARK_SVG: &str = include_str!("site/mark.svg");
/// The same mark with heavier characters, for small sizes (titlebar logo).
pub const MARK_SM_SVG: &str = include_str!("site/mark-sm.svg");
/// The Glyph Browser ASCII compass mark.
pub const COMPASS_SVG: &str = include_str!("site/compass.svg");
pub const COMPASS_SM_SVG: &str = include_str!("site/compass-sm.svg");
/// The Glyph ID ASCII padlock mark.
pub const LOCK_SM_SVG: &str = include_str!("site/lock-sm.svg");

/// The brand lockup for titlebars: pink dot mark + "glyph" wordmark.
/// `href` must already be escaped.
pub fn logo(href: &str) -> String {
    format!(r#"<a class="logo" href="{href}" aria-label="Glyph home">{MARK_SM_SVG}<span>glyph</span></a>"#)
}

/// `glyphNote(canvas, rowH)`: the app's splash animation.
pub const NOTE_JS: &str = include_str!("site/note.js");
/// CSP for the site's HTML pages: inline script and style, the web font.
pub const PAGE_CSP: &str = "default-src 'none'; img-src 'self' data:; manifest-src 'self'; script-src 'unsafe-inline'; connect-src https://api.github.com; style-src 'unsafe-inline' https://fonts.googleapis.com; font-src 'self' https://fonts.gstatic.com; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

/// The Glyph ID page talks to the same origin (`/v1/...`) and loads the
/// account's profile picture from this server; nothing else.
pub const ID_CSP: &str = "default-src 'none'; img-src 'self' data:; manifest-src 'self'; script-src 'unsafe-inline'; connect-src 'self'; style-src 'unsafe-inline' https://fonts.googleapis.com; font-src 'self' https://fonts.gstatic.com; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

/// Paths owned by this module (`path` without its trailing `/`).
pub fn owns(path: &str) -> bool {
    path.is_empty()
        || path == "/id"
        || path == "/browser"
        || path == "/download"
        || path == "/changelog"
        || path == "/privacy"
        || path == "/sitemap.xml"
        || plugins::owns(path)
        || go::owns(path)
        || shot(path).is_some()
        || file(path).is_some()
}

pub(crate) const ICON_PNG: &[u8] = include_bytes!("site/icon-256.png");

/// Files at fixed paths: (path, content type, cache seconds, bytes). Text
/// files have `{ORIGIN}` replaced by the origin the request came to.
const FILES: &[(&str, &str, u32, &[u8])] = &[
    ("/robots.txt", "text/plain; charset=utf-8", 3600, include_bytes!("site/robots.txt")),
    ("/llms.txt", "text/markdown; charset=utf-8", 3600, include_bytes!("site/llms.txt")),
    ("/.well-known/security.txt", "text/plain; charset=utf-8", 86400, include_bytes!("site/security.txt")),
    ("/site.webmanifest", "application/manifest+json", 86400, include_bytes!("site/site.webmanifest")),
    ("/og.png", "image/png", 86400, include_bytes!("site/og.png")),
    ("/og-download.png", "image/png", 86400, include_bytes!("site/og-download.png")),
    ("/og-plugins.png", "image/png", 86400, include_bytes!("site/og-plugins.png")),
    ("/og-changelog.png", "image/png", 86400, include_bytes!("site/og-changelog.png")),
    ("/og-docs.png", "image/png", 86400, include_bytes!("site/og-docs.png")),
    ("/og-privacy.png", "image/png", 86400, include_bytes!("site/og-privacy.png")),
    ("/og-browser.png", "image/png", 86400, include_bytes!("site/og-browser.png")),
    ("/og-id.png", "image/png", 86400, include_bytes!("site/og-id.png")),
    ("/favicon.ico", "image/x-icon", 604800, include_bytes!("site/glyph.ico")),
    ("/favicon-music.svg", "image/svg+xml", 604800, include_bytes!("site/favicon-music.svg")),
    ("/favicon-browser.svg", "image/svg+xml", 604800, include_bytes!("site/favicon-browser.svg")),
    // The app's font, so the site reads like Glyph (OFL licence next to it).
    ("/fonts/figtree.ttf", "font/ttf", 2592000, include_bytes!("site/figtree.ttf")),
    ("/fonts/figtree-OFL.txt", "text/plain; charset=utf-8", 86400, include_bytes!("site/figtree-OFL.txt")),
    ("/favicon-id.svg", "image/svg+xml", 604800, include_bytes!("site/favicon-id.svg")),
    ("/icon.png", "image/png", 604800, include_bytes!("site/icon-512.png")),
    ("/apple-touch-icon.png", "image/png", 604800, ICON_PNG),
];

/// `Some(address)` when an HTML page should move to its canonical host:
/// - on the API host (`api.glyph.my`), HTML pages move to `glyph.my` (or the product subdomain)
/// - on `glyph.my`, `/id` moves to `https://id.glyph.my/` and `/browser` moves to `https://browser.glyph.my/`
/// - on `id.*`, `/id` moves to `/`; on `browser.*`, `/browser` moves to `/`
/// Files (icons, robots.txt) and localhost/self-hosted hosts stay where they are.
pub fn moved_page(req: &Request, share_origin: Option<&str>) -> Option<String> {
    if req.method != Method::Get || req.local {
        return None;
    }
    let path = req.path.trim_end_matches('/');
    let host = host_name(req);
    if host.is_empty() {
        return None;
    }
    let sh = site_host(req);
    // Browser hidden: /browser is just not found (see handle).
    if path == "/browser" && !browser_public() {
        return None;
    }
    if sh == SiteHost::Id && path == "/id" {
        return Some("/".into());
    }
    if sh == SiteHost::Browser && path == "/browser" {
        return Some("/".into());
    }
    // The test copy moves /id and /browser to its own subdomains, like glyph.my does.
    if is_debug_host(req) {
        if path == "/id" && sh != SiteHost::Id {
            return Some(format!("{}/", debug_origin("id")));
        }
        if path == "/browser" && sh != SiteHost::Browser {
            return Some(format!("{}/", debug_origin("browser")));
        }
    }
    // Canonical subdomain redirects across official *.<service_domain> hosts
    // (matching <domain>/docs -> docs.<domain> and <domain>/errors -> errors.<domain>).
    if is_official_host(req) {
        if path == "/id" && sh != SiteHost::Id {
            return Some(format!("{}/", id_domain_origin()));
        }
        if path == "/browser" && sh != SiteHost::Browser {
            return Some(format!("{}/", browser_origin()));
        }
        if host == service_host() {
            return None;
        }
    }
    // First-class product subdomains serve their own HTML pages without redirecting back to glyph.my.
    if sh != SiteHost::Main {
        return None;
    }
    let share = share_origin?.trim_end_matches('/');
    let page = path.is_empty()
        || path == "/id"
        || path == "/browser"
        || path == "/download"
        || path == "/changelog"
        || path == "/privacy"
        || plugins::owns(path)
        || web::owns(path);
    let same = share.split_once("://").is_some_and(|(_, h)| h.eq_ignore_ascii_case(&host));
    if !page || same {
        return None;
    }
    if share.eq_ignore_ascii_case(&main_origin()) {
        if path == "/id" {
            return Some(format!("{}/", id_domain_origin()));
        }
        if path == "/browser" {
            return Some(format!("{}/", browser_origin()));
        }
    }
    Some(format!("{share}{}", if path.is_empty() { "/" } else { path }))
}

/// Icons and other files the docs/errors/subdomain hosts serve as they are.
pub fn shared_file(path: &str) -> bool {
    !matches!(path, "/robots.txt" | "/sitemap.xml" | "/llms.txt") && file(path).is_some()
}

/// Hosts search engines should not list: the test copy (`*.debug.glyph.my`)
/// and official hosts that only repeat glyph.my (`api.glyph.my`, `www.`).
/// Their robots.txt blocks everything and they have no sitemap.
fn hidden_host(req: &Request) -> bool {
    is_debug_host(req) || (is_official_host(req) && site_host(req) == SiteHost::Main && host_name(req) != service_host())
}

fn hidden_robots() -> String {
    format!("# Not a page for search engines; the site is {}\nUser-agent: *\nDisallow: /\n", main_origin())
}

fn omit_id_sitemap(robots: &str) -> String {
    robots
        .split_inclusive('\n')
        .filter(|line| line.trim_end_matches(['\r', '\n']) != "Sitemap: {ORIGIN}/sitemap.xml")
        .collect()
}

/// The sitemap of one host: only the pages that live on that host, so no
/// page is listed twice. Glyph ID has no indexable landing page.
fn sitemap(req: &Request) -> Option<String> {
    let pages: &[(&str, &str, &str)] = match site_host(req) {
        SiteHost::Main => &[
            ("/", "weekly", "1.0"),
            ("/download", "weekly", "0.8"),
            ("/plugins", "weekly", "0.6"),
            ("/changelog", "weekly", "0.6"),
            ("/privacy", "yearly", "0.3"),
        ],
        SiteHost::Music | SiteHost::Browser => &[("/", "weekly", "1.0"), ("/download", "weekly", "0.8")],
        SiteHost::Id => return None,
    };
    let o = origin(req);
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n");
    for (p, freq, prio) in pages {
        xml.push_str(&format!("  <url><loc>{o}{p}</loc><changefreq>{freq}</changefreq><priority>{prio}</priority></url>\n"));
    }
    xml.push_str("</urlset>\n");
    Some(xml)
}

fn text_file(mime: &str, max_age: u32, body: Vec<u8>) -> Response {
    Response {
        status: 200,
        headers: vec![
            ("content-type".into(), mime.into()),
            ("cache-control".into(), format!("public, max-age={max_age}")),
            ("x-content-type-options".into(), "nosniff".into()),
        ],
        body: Body::Bytes(body),
    }
}

fn file(path: &str) -> Option<&'static (&'static str, &'static str, u32, &'static [u8])> {
    FILES.iter().find(|f| f.0 == path)
}

/// `https://<host>` of the request, `https://glyph.my` without a usable Host.
pub(crate) fn origin(req: &Request) -> String {
    match req.header("host").filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))) {
        Some(h) if req.local && !req.secure => format!("http://{h}"),
        Some(h) => format!("https://{h}"),
        None => main_origin(),
    }
}

/// Screenshots of the real app (demo profile, `GLYPH_DEMO=1`) on the landing page.
const SHOTS: &[(&str, &[u8])] = &[
    ("/shots/home.jpg", include_bytes!("site/shots/home.jpg")),
    ("/shots/lyrics.jpg", include_bytes!("site/shots/lyrics.jpg")),
    ("/shots/list.jpg", include_bytes!("site/shots/list.jpg")),
    ("/shots/search.jpg", include_bytes!("site/shots/search.jpg")),
];

fn shot(path: &str) -> Option<&'static [u8]> {
    SHOTS.iter().find(|(p, _)| *p == path).map(|(_, b)| *b)
}

fn render_id(req: &Request) -> Response {
    let links = SiteLinks::for_request(req);
    let errors_href = if is_official_host(req) { errors_url() } else { format!("{}/errors", links.site) };
    let html = panel_page_for(req, include_str!("site/id.html"), "id")
        .replace("<!--MUSIC_HREF-->", &links.music)
        .replace("<!--BROWSER_HREF-->", &links.browser)
        .replace("<!--WEB_HREF-->", &links.web)
        .replace("<!--ERRORS_HREF-->", &errors_href)
        .replace("<!--PRIVACY_HREF-->", &links.privacy);
    html_response_csp(200, html, "no-store", ID_CSP, false)
}

/// The sign-in page a Glyph app opens (`/account/login/<id>`, see
/// accounts/page.html): the Glyph ID look, with its own CSP (`csp`).
pub fn render_login(req: &Request, html: &str, csp: &str) -> Response {
    let links = SiteLinks::for_request(req);
    let errors_href = if is_official_host(req) { errors_url() } else { format!("{}/errors", links.site) };
    let html = panel_page_for(req, html, "id")
        .replace("<!--ID_HREF-->", &links.id)
        .replace("<!--MUSIC_HREF-->", &links.music)
        .replace("<!--BROWSER_HREF-->", &links.browser)
        .replace("<!--WEB_HREF-->", &links.web)
        .replace("<!--ERRORS_HREF-->", &errors_href);
    html_response_csp(200, html, "no-store", csp, false)
}

/// `https://id.<domain>` for the official site and its test copy, where
/// sign-in pages live on the Glyph ID host; `None` for self-hosted servers.
pub fn id_origin(req: &Request) -> Option<String> {
    if is_debug_host(req) {
        Some(format!("{}", debug_origin("id")))
    } else if is_official_host(req) {
        Some(id_domain_origin())
    } else {
        None
    }
}

fn render_browser(req: &Request) -> Response {
    let links = SiteLinks::for_request(req);
    let html = panel_page_for(req, include_str!("site/browser.html"), "browser")
        .replace("<!--COMPASS-->", COMPASS_SVG)
        .replace("<!--COMPASS_SM-->", COMPASS_SM_SVG)
        .replace("<!--DL_HREF-->", &links.browser_dl)
        .replace("<!--ID_HREF-->", &links.id)
        .replace("<!--MUSIC_HREF-->", &links.music)
        .replace("<!--DOCS_HREF-->", &format!("{}/browser", docs_url()))
        .replace("<!--ERRORS_HREF-->", &errors_url())
        .replace("<!--PRIVACY_HREF-->", &links.privacy);
    html_response(200, html, "public, max-age=300")
}

fn render_download(req: &Request) -> Response {
    let sh = site_host(req);
    let links = SiteLinks::for_request(req);
    let (host_app, title, desc, canonical) = match sh {
        SiteHost::Music => (
            "music",
            "Download Glyph Music",
            "Glyph Music for Windows, macOS, Linux, Android and iPhone / iPad (Web App). Free, no ads, legal sources only.",
            format!("{}/download", music_origin()),
        ),
        SiteHost::Browser => (
            "browser",
            "Download Glyph Browser",
            "A small browser for desktop and Android with Glyph ID bookmark sync and one-click handoff to Glyph Music.",
            format!("{}/download", browser_origin()),
        ),
        _ => (
            "all",
            "Download Glyph",
            if browser_public() { "Download Glyph Music and Glyph Browser for Windows, macOS, Linux and Android." } else { "Download Glyph Music for Windows, macOS, Linux and Android." },
            format!("{}/download", main_origin()),
        ),
    };
    let favicon = if sh == SiteHost::Browser { "/favicon-browser.svg" } else { "/favicon-music.svg" };
    let html = panel_page_for(req, include_str!("site/download.html"), "download")
        .replace("/*GLOW*/", crate::share::GLOW_JS)
        .replace("<!--FAVICON-->", favicon)
        .replace("<!--HOST_APP-->", host_app)
        .replace("<!--DL_TITLE-->", title)
        .replace("<!--DL_DESC-->", desc)
        .replace("<!--CANONICAL-->", &canonical)
        .replace("<!--SITE_BASE-->", &links.site)
        .replace("<!--ID_HREF-->", &links.id)
        .replace("<!--WEB_HREF-->", &links.web)
        .replace("<!--MUSIC_DL_HREF-->", &links.music_dl)
        .replace("<!--BROWSER_DL_HREF-->", &links.browser_dl);
    html_response(200, html, "public, max-age=300")
}

fn render_index(req: &Request) -> Response {
    let sh = site_host(req);
    let links = SiteLinks::for_request(req);
    let (cur, page_title, canonical) = if sh == SiteHost::Music {
        ("music", "Glyph Music: every song, one player", format!("{}/", music_origin()))
    } else {
        ("home", if browser_public() { "Glyph: music, browser & Glyph ID" } else { "Glyph: music & Glyph ID" }, format!("{}/", main_origin()))
    };
    let html = panel_page_for(req, include_str!("site/index.html"), cur)
        .replace("/*GLOW*/", crate::share::GLOW_JS)
        .replace("/*NOTE*/", NOTE_JS)
        .replace("<!--MARK-->", MARK_SVG)
        .replace("<!--MARK_SM-->", MARK_SM_SVG)
        .replace("<!--PAGE_TITLE-->", page_title)
        .replace("<!--CANONICAL-->", &canonical)
        .replace("<!--ID_HREF-->", &links.id)
        .replace("<!--MUSIC_HREF-->", &links.music)
        .replace("<!--MUSIC_DL_HREF-->", &links.music_dl)
        .replace("<!--BROWSER_HREF-->", &links.browser)
        .replace("<!--WEB_HREF-->", &links.web);
    html_response(200, html, "public, max-age=300")
}

pub fn handle(req: &Request) -> Result<Response, ApiErr> {
    if req.method != Method::Get {
        return Err(ApiErr::new(405, "method_not_allowed", "wrong HTTP method for this endpoint"));
    }
    let path = req.path.trim_end_matches('/');
    if let Some(r) = go::handle(path) {
        return Ok(r);
    }
    if let Some(bytes) = shot(path) {
        return Ok(Response {
            status: 200,
            headers: vec![
                ("content-type".into(), "image/jpeg".into()),
                ("cache-control".into(), "public, max-age=86400".into()),
                ("x-content-type-options".into(), "nosniff".into()),
            ],
            body: Body::Bytes(bytes.to_vec()),
        });
    }
    if path == "/robots.txt" && hidden_host(req) {
        return Ok(text_file("text/plain; charset=utf-8", 3600, hidden_robots().into_bytes()));
    }
    if path == "/sitemap.xml" {
        let xml = (!hidden_host(req)).then(|| sitemap(req)).flatten()
            .ok_or_else(|| ApiErr::new(404, "not_found", "this host has no sitemap"))?;
        return Ok(text_file("application/xml; charset=utf-8", 3600, xml.into_bytes()));
    }
    if let Some((fpath, mime, max_age, bytes)) = file(path) {
        let body = if mime.starts_with("image/") || mime.starts_with("font/") {
            bytes.to_vec()
        } else {
            let o = origin(req);
            let host = o.split_once("://").map_or(o.as_str(), |x| x.1).to_string();
            let raw = String::from_utf8_lossy(bytes);
            let raw = if *fpath == "/robots.txt" && site_host(req) == SiteHost::Id {
                omit_id_sitemap(&raw)
            } else {
                raw.into_owned()
            };
            apply_service_domain(&filter_browser(&raw)).replace("{ORIGIN_HOST}", &host).replace("{ORIGIN}", &o).into_bytes()
        };
        let mut headers = vec![
            ("content-type".into(), (*mime).into()),
            ("cache-control".into(), format!("public, max-age={max_age}")),
            ("x-content-type-options".into(), "nosniff".into()),
        ];
        if *fpath == "/llms.txt" || (fpath.starts_with("/og") && fpath.ends_with(".png")) {
            headers.push(("access-control-allow-origin".into(), "*".into()));
        }
        return Ok(Response { status: 200, headers, body: Body::Bytes(body) });
    }
    let sh = site_host(req);
    if path == "/id" || (sh == SiteHost::Id && path.is_empty()) {
        return Ok(render_id(req));
    }
    if path == "/browser" || sh == SiteHost::Browser {
        if !browser_public() {
            return Err(ApiErr::new(404, "not_found", "page not found"));
        }
    }
    if path == "/browser" || (sh == SiteHost::Browser && path.is_empty()) {
        return Ok(render_browser(req));
    }
    if path == "/changelog" {
        let releases = changelog::releases();
        let html = panel_page_for(req, include_str!("site/changelog.html"), "changelog")
            .replace("/*GLOW*/", crate::share::GLOW_JS)
            .replace("<!--COUNT-->", &format!("{} releases.", releases.len()))
            .replace("<!--LATEST-->", &changelog::render_latest(&releases))
            .replace("<!--VERSIONS-->", &changelog::render_index(&releases))
            .replace("<!--RELEASES-->", &changelog::render(&releases));
        return Ok(html_response(200, html, "public, max-age=300"));
    }
    if plugins::owns(path) {
        return Ok(plugins::handle(req));
    }
    if path == "/privacy" {
        let html = panel_page_for(req, include_str!("site/privacy.html"), "privacy").replace("/*GLOW*/", crate::share::GLOW_JS);
        return Ok(html_response(200, html, "public, max-age=3600"));
    }
    if path == "/download" {
        return Ok(render_download(req));
    }
    Ok(render_index(req))
}

/// API prefixes whose errors stay JSON even in a browser.
const API_PREFIXES: &[&str] = &["/v1/", "/admin", "/internal/", "/oauth/", "/mcp", "/.well-known/oauth-"];

/// `Some(language)` when a failed request should get a special page instead
/// of the JSON error: a browser (asks for HTML) loading a page, not an API call.
pub fn page_lang(req: &Request) -> Option<crate::share::Lang> {
    let html = req.header("accept").is_some_and(|a| a.contains("text/html"));
    (req.method == Method::Get && html && !API_PREFIXES.iter().any(|p| req.path.starts_with(p)))
        .then(|| crate::share::lang(req.header("accept-language")))
}

/// Swaps a JSON error for the matching special page (`share::error_page`)
/// when [`page_lang`] said the visitor is a browser.
pub fn as_page(lang: Option<crate::share::Lang>, r: Response) -> Response {
    let json = r.headers.iter().any(|(k, v)| k == "content-type" && v.starts_with("application/json"));
    let Some(l) = lang.filter(|_| r.status >= 400 && json) else { return r };
    let err: Option<glyph_protocol::ApiError> = r.bytes().and_then(|b| serde_json::from_slice(b).ok());
    let code = err.as_ref().map_or("", |e| e.code.as_str());
    let gx = err.as_ref().and_then(|e| e.error_code.as_deref());
    crate::share::error_page(r.status, code, gx, err.as_ref().and_then(|e| e.retry_after_s), l)
}

/// An HTML page of the site with its security headers.
pub fn html_response(status: u16, html: String, cache: &str) -> Response {
    html_response_csp(status, html, cache, PAGE_CSP, false)
}

/// Like [`html_response`] with its own CSP; `framable` lets any site put the
/// page in an iframe (the embed player).
pub fn html_response_csp(status: u16, html: String, cache: &str, csp: &str, framable: bool) -> Response {
    let mut headers: Vec<(String, String)> = vec![
        ("content-type".into(), "text/html; charset=utf-8".into()),
        ("cache-control".into(), cache.into()),
        ("x-content-type-options".into(), "nosniff".into()),
        ("referrer-policy".into(), "no-referrer".into()),
    ];
    if framable {
        headers.push(("content-security-policy".into(), format!("{csp}; frame-ancestors *")));
    } else {
        headers.push(("x-frame-options".into(), "DENY".into()));
        let csp = if csp.contains("frame-ancestors") { csp.to_string() } else { format!("{csp}; frame-ancestors 'none'") };
        headers.push(("content-security-policy".into(), csp));
    }
    Response { status, headers, body: Body::Bytes(html.into_bytes()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Server;
    use crate::testutil::*;
    use futures::executor::block_on;

    #[test]
    fn landing_page() {
        set_browser_public(true); // these show the Browser parts (tests never turn it off)
        let h = harness(Default::default());
        let s = Server::from_arc(h.svc.clone());
        let get = |p: &str| Request::new(Method::Get, p, vec![], vec![], Some("1.2.3.4".into()));
        let r = block_on(s.handle(get("/")));
        let html = String::from_utf8_lossy(r.bytes().unwrap()).to_string();
        assert_eq!(r.status, 200);
        assert!(html.contains("function glyphNote") && html.contains("--pink") && !html.contains("/*NOTE*/") && !html.contains("<!--MSITE-->") && html.contains("id=\"menu\""));
        assert!(html.contains(r#"href="/id""#) && html.contains(r#"id="suite""#) && html.contains("Glyph Browser"));
        assert!(!html.contains("<!--MARK-->") && html.contains(r#"<a class="logo" href="/" aria-label="Glyph home"><svg class="mark sm""#));
        assert!(html.contains("glyph.web.account") && html.contains(r#"location.replace("/web/")"#));
        assert_eq!(block_on(s.handle(get("/shots/home.webp"))).status, 404);
        let shot = block_on(s.handle(get("/shots/home.jpg")));
        assert_eq!(shot.status, 200);
        let log = block_on(s.handle(get("/changelog")));
        let log_html = String::from_utf8_lossy(log.bytes().unwrap()).to_string();
        assert_eq!(log.status, 200);
        assert!(log_html.contains("data-repo=\"r-dlp\"") && !log_html.contains("<!--RELEASES-->") && !log_html.contains("<!--LATEST-->") && !log_html.contains("/*PANEL*/") && log_html.contains("function glyphGlow") && !log_html.contains("/*BASE*/"));
        let dl = block_on(s.handle(get("/download")));
        let dl_html = String::from_utf8_lossy(dl.bytes().unwrap()).to_string();
        assert_eq!(dl.status, 200);
        assert!(dl_html.contains("data-host-app=\"all\"") && dl_html.contains("releases/latest") && dl_html.contains("data-ch=\"latest\"") && dl_html.contains("data-app=\"browser\"") && !dl_html.contains("/*PANEL*/") && !dl_html.contains("<!--TITLEBAR-->") && dl_html.contains("class=\"menubtn\"") && dl_html.contains(r#"<a class="errors" href="/errors">Errors</a>"#) && dl_html.contains("https://status.glyph.my"));
        assert!(shot.bytes().unwrap().starts_with(&[0xff, 0xd8]));
        let pv = block_on(s.handle(get("/privacy")));
        let pv_html = String::from_utf8_lossy(pv.bytes().unwrap()).to_string();
        assert_eq!(pv.status, 200);
        assert!(pv_html.contains("support@glyph.my") && pv_html.contains("end-to-end encrypted") && !pv_html.contains("/*PANEL*/") && !pv_html.contains("<!--TITLEBAR-->") && !pv_html.contains("/*GLOW*/"));
        let id = block_on(s.handle(get("/id")));
        let id_html = String::from_utf8_lossy(id.bytes().unwrap()).to_string();
        assert_eq!(id.status, 200);
        assert!(id_html.contains("Glyph ID") && id_html.contains("glyph.web.account") && id_html.contains("Signed-in devices") && id_html.contains("Connected apps") && id_html.contains("pair-code") && id_html.contains("approve-code") && id_html.contains("Your Glyph apps") && id_html.contains("/v1/account/data") && !id_html.contains("/*PANEL*/") && !id_html.contains("<!--TITLEBAR-->"));
        let csp = id.headers.iter().find(|(k, _)| k == "content-security-policy").map(|(_, v)| v).unwrap();
        assert!(csp.contains("connect-src 'self'"), "{csp}");
        let br = block_on(s.handle(get("/browser")));
        let br_html = String::from_utf8_lossy(br.bytes().unwrap()).to_string();
        assert_eq!(br.status, 200);
        assert!(br_html.contains("Glyph Browser") && br_html.contains("glyph://settings") && !br_html.contains("<!--COMPASS-->"));
    }

    #[test]
    fn id_robots_omits_only_its_sitemap_with_lf_or_crlf() {
        let directive = "Sitemap: {ORIGIN}/sitemap.xml";
        for eol in ["\n", "\r\n"] {
            let input = format!("User-agent: *{eol}{directive}{eol}Disallow: /account/{eol}Sitemap: https://example.com/other.xml{eol}{directive}");
            let expected = format!("User-agent: *{eol}Disallow: /account/{eol}Sitemap: https://example.com/other.xml{eol}");
            assert_eq!(omit_id_sitemap(&input), expected);
        }
    }

    #[test]
    fn product_subdomains_and_downloads() {
        set_browser_public(true); // these show the Browser parts (tests never turn it off)
        let h = harness(Default::default());
        let s = Server::from_arc(h.svc.clone());
        let host_get = |host: &str, p: &str| {
            Request::new(Method::Get, p, vec![("host".into(), host.into())], vec![], Some("1.2.3.4".into()))
                .with_transport(true, false)
        };

        // id.glyph.my serves Glyph ID at / with distinct titlebar label and in-place management controls
        let id = block_on(s.handle(host_get("id.glyph.my", "/")));
        assert_eq!(id.status, 200);
        let id_html = String::from_utf8_lossy(id.bytes().unwrap()).to_string();
        assert!(
            id_html.contains("Glyph ID")
                && id_html.contains("<span class=\"logo-sub\">ID</span>")
                && id_html.contains("href=\"/favicon-id.svg\"")
                && id_html.contains(LOCK_SM_SVG)
                && id_html.contains("https://music.glyph.my")
                && id_html.contains("https://browser.glyph.my")
                && id_html.contains("https://errors.glyph.my")
                && id_html.contains("id=\"rename-handle-toggle\"")
                && id_html.contains("id=\"sec-link-btn\"")
                && id_html.contains("id=\"mcp-switch\"")
        );
        assert!(id_html.contains(r#"<meta name="robots" content="noindex">"#));
        let id_robots = block_on(s.handle(host_get("id.glyph.my", "/robots.txt")));
        assert_eq!(id_robots.status, 200);
        let id_robots = String::from_utf8_lossy(id_robots.bytes().unwrap());
        assert!(!id_robots.lines().any(|line| line.starts_with("Sitemap:") || line == "Disallow: /"));
        for rule in ["Allow: /", "Disallow: /v1/", "Disallow: /admin/", "Disallow: /account/"] {
            assert!(id_robots.lines().any(|line| line == rule), "{rule}");
        }
        assert_eq!(block_on(s.handle(host_get("id.glyph.my", "/sitemap.xml"))).status, 404);
        for host in ["glyph.my", "music.glyph.my", "browser.glyph.my"] {
            let robots = block_on(s.handle(host_get(host, "/robots.txt")));
            let robots = String::from_utf8_lossy(robots.bytes().unwrap());
            assert!(robots.contains(&format!("Sitemap: https://{host}/sitemap.xml")));
            let sitemap = block_on(s.handle(host_get(host, "/sitemap.xml")));
            assert_eq!(sitemap.status, 200);
            let sitemap = String::from_utf8_lossy(sitemap.bytes().unwrap());
            assert!(sitemap.contains(&format!("<loc>https://{host}/</loc>")));
            assert!(!sitemap.contains("id.glyph.my"));
        }
        for fav in ["/favicon-music.svg", "/favicon-browser.svg", "/favicon-id.svg"] {
            let r = block_on(s.handle(host_get("glyph.my", fav)));
            assert_eq!(r.status, 200, "{fav}");
            assert!(r.headers.iter().any(|(k, v)| k == "content-type" && v == "image/svg+xml"), "{fav}");
            assert!(String::from_utf8_lossy(r.bytes().unwrap()).starts_with("<svg "), "{fav}");
        }

        // music.glyph.my/ and /download lock to Glyph Music with Music titlebar label
        let m_home = block_on(s.handle(host_get("music.glyph.my", "/")));
        assert_eq!(m_home.status, 200);
        let m_home_html = String::from_utf8_lossy(m_home.bytes().unwrap()).to_string();
        assert!(m_home_html.contains("<span class=\"logo-sub\">Music</span>") && m_home_html.contains("Glyph Music"));

        let m_dl = block_on(s.handle(host_get("music.glyph.my", "/download")));
        assert_eq!(m_dl.status, 200);
        let m_html = String::from_utf8_lossy(m_dl.bytes().unwrap()).to_string();
        assert!(
            m_html.contains("data-host-app=\"music\"")
                && m_html.contains("<title>Download Glyph Music</title>")
                && m_html.contains("<span class=\"logo-sub\">Music</span>")
                && m_html.contains("https://music.glyph.my/download")
        );

        // browser.glyph.my serves browser landing at / and browser-only download at /download
        let b_home = block_on(s.handle(host_get("browser.glyph.my", "/")));
        assert_eq!(b_home.status, 200);
        let b_home_html = String::from_utf8_lossy(b_home.bytes().unwrap()).to_string();
        assert!(
            b_home_html.contains("Glyph Browser")
                && b_home_html.contains("<span class=\"logo-sub\">Browser</span>")
                && b_home_html.contains("href=\"/download\"")
                && b_home_html.contains("https://id.glyph.my")
        );

        let b_dl = block_on(s.handle(host_get("browser.glyph.my", "/download")));
        assert_eq!(b_dl.status, 200);
        let b_dl_html = String::from_utf8_lossy(b_dl.bytes().unwrap()).to_string();
        assert!(
            b_dl_html.contains("data-host-app=\"browser\"")
                && b_dl_html.contains("<title>Download Glyph Browser</title>")
                && b_dl_html.contains("<span class=\"logo-sub\">Browser</span>")
                && b_dl_html.contains("https://browser.glyph.my/download")
        );

        // errors.glyph.my highlights Errors (not Docs) and shows Errors brand label
        let e_home = block_on(s.handle(host_get("errors.glyph.my", "/")));
        assert_eq!(e_home.status, 200);
        let e_html = String::from_utf8_lossy(e_home.bytes().unwrap()).to_string();
        assert!(e_html.contains("<span class=\"logo-sub\">Errors</span>") && e_html.contains("class=\"errors\" href=\"https://errors.glyph.my\" aria-current=\"page\""));

        // Cross-subdomain backwards-compatibility redirects on *.glyph.my
        let b_err = block_on(s.handle(host_get("browser.glyph.my", "/errors/gx-brw-001")));
        assert_eq!(b_err.status, 301);
        assert_eq!(b_err.headers.iter().find(|(k, _)| k == "location").map(|(_, v)| v.as_str()), Some("https://errors.glyph.my/gx-brw-001"));

        let m_id = block_on(s.handle(host_get("music.glyph.my", "/id")));
        assert_eq!(m_id.status, 301);
        assert_eq!(m_id.headers.iter().find(|(k, _)| k == "location").map(|(_, v)| v.as_str()), Some("https://id.glyph.my/"));

        // Public MCP servers on errors.glyph.my/mcp and backwards-compatible /errors/mcp both work
        let mcp_init = br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#.to_vec();
        for (host, path) in [("errors.glyph.my", "/mcp"), ("glyph.my", "/errors/mcp")] {
            let r = block_on(s.handle(Request::new(Method::Post, path, vec![("host".into(), host.into())], mcp_init.clone(), Some("1.2.3.4".into())).with_transport(true, false)));
            assert_eq!(r.status, 200, "{host}{path}");
            let body = String::from_utf8_lossy(r.bytes().unwrap());
            assert!(body.contains("glyph-errors"), "{host}{path}: {body}");
        }
    }

    #[test]
    fn special_pages_for_browsers() {
        set_browser_public(true); // these show the Browser parts (tests never turn it off)
        let h = harness(Default::default());
        let s = Server::from_arc(h.svc.clone());
        let browser = |p: &str, lang: &str| Request::new(Method::Get, p, vec![("accept".into(), "text/html,*/*;q=0.8".into()), ("accept-language".into(), lang.into())], vec![], Some("1.2.3.4".into()));
        let r = block_on(s.handle(browser("/nope", "en")));
        let html = String::from_utf8_lossy(r.bytes().unwrap()).to_string();
        assert_eq!(r.status, 404);
        assert!(r.headers.iter().any(|(k, v)| k == "content-type" && v.starts_with("text/html")));
        assert!(html.contains("Page not found") && html.contains(r#"<span class="tag">404</span>"#) && html.contains("glyphGlow") && html.contains("noindex"));
        let de = String::from_utf8_lossy(block_on(s.handle(browser("/nope", "de-DE"))).bytes().unwrap()).to_string();
        assert!(de.contains("Seite nicht gefunden") && de.contains(r#"<html lang="de">"#));
        // API calls and non-browsers keep the JSON error.
        let api = block_on(s.handle(browser("/v1/nope", "en")));
        assert!(api.headers.iter().any(|(k, v)| k == "content-type" && v.starts_with("application/json")));
        let curl = block_on(s.handle(Request::new(Method::Get, "/nope", vec![], vec![], Some("1.2.3.4".into()))));
        assert!(curl.headers.iter().any(|(k, v)| k == "content-type" && v.starts_with("application/json")));
        let busy = crate::share::error_page(429, "rate_limited", None, Some(7), crate::share::Lang::En);
        let busy_html = String::from_utf8_lossy(busy.bytes().unwrap()).to_string();
        assert!(busy_html.contains("Try again in 7 s.") && busy_html.contains("gx-srv-005") && busy.headers.iter().any(|(k, v)| k == "retry-after" && v == "7"));
        assert!(String::from_utf8_lossy(crate::share::error_page(503, "queue_full", None, None, crate::share::Lang::En).bytes().unwrap()).contains("Server busy"));

        let get = |host: &str, p: &str| Request::new(Method::Get, p, vec![("host".into(), host.into())], vec![], Some("1.2.3.4".into())).with_transport(true, false);
        let share = Some("https://glyph.my");
        assert_eq!(moved_page(&get("api.glyph.my", "/plugins/"), share).as_deref(), Some("https://glyph.my/plugins"));
        assert_eq!(moved_page(&get("api.glyph.my", "/"), share).as_deref(), Some("https://glyph.my/"));
        assert_eq!(moved_page(&get("api.glyph.my", "/id"), share).as_deref(), Some("https://id.glyph.my/"));
        assert_eq!(moved_page(&get("api.glyph.my", "/browser"), share).as_deref(), Some("https://browser.glyph.my/"));
        assert_eq!(moved_page(&get("glyph.my", "/download"), share), None);
        assert_eq!(moved_page(&get("glyph.my", "/id"), share).as_deref(), Some("https://id.glyph.my/"));
        assert_eq!(moved_page(&get("id.glyph.my", "/id"), share).as_deref(), Some("/"));
        assert_eq!(moved_page(&get("api.glyph.my", "/robots.txt"), share), None);
        assert_eq!(moved_page(&get("api.glyph.my", "/web/search"), share).as_deref(), Some("https://glyph.my/web/search"));
        assert_eq!(moved_page(&get("glyph.my", "/web/"), share), None);
        assert_eq!(moved_page(&get("localhost:8787", "/").with_transport(false, true), share), None);

        let sample = "https://glyph.my/og.png https://docs.glyph.my https://status.glyph.my support@glyph.my";
        assert_eq!(apply_service_domain_for(sample, "glyph.my"), sample);
        assert_eq!(
            apply_service_domain_for(sample, "music.example.org"),
            "https://music.example.org/og.png https://docs.music.example.org https://status.music.example.org support@music.example.org"
        );
        assert_eq!(
            apply_service_domain_for(sample, "localhost:8787"),
            "http://localhost:8787/og.png http://docs.localhost:8787 http://status.localhost:8787 support@localhost:8787"
        );
    }
}
