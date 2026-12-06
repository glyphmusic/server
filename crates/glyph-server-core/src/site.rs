//! The public site on the share origin (`https://glyph.my`): the landing page
//! at `/`, `/download`, `/privacy`, `/changelog` (every release of every repository),
//! `/plugins` (the plugin catalog, loaded from GitHub in the browser), the
//! docs (`docs.rs`, on `docs.*` hosts and `/docs`), and
//! what crawlers and chat apps look for (robots.txt, sitemap.xml, llms.txt, icons, the link-card image). The `/p/` playlist page
//! (`share.rs`) uses the same stylesheet and ASCII note. The web player at
//! `/web` (`web.rs`) is served by the hosts from its built files.

pub mod changelog;
pub mod docs;
pub mod errors;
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

/// Where the docs live, linked from the main site's pages.
pub const DOCS_URL: &str = "https://docs.glyph.my";
/// The status page (its own Worker, repo glyphmusic/status), up when the rest is down.
pub const STATUS_URL: &str = "https://status.glyph.my";

/// The site's pages: (key, label, path under the site, a full address, or
/// `None` for the docs).
const PAGES: &[(&str, &str, Option<&str>)] = &[
    ("home", "Home", Some("/")),
    ("id", "Glyph ID", Some("/id")),
    ("download", "Download", Some("/download")),
    ("plugins", "Plugins", Some("/plugins")),
    ("changelog", "Changelog", Some("/changelog")),
    ("docs", "Docs", None),
    ("status", "Status", Some(STATUS_URL)),
];

/// Fills the shared parts of a panel page: `/*PANEL*/` (the stylesheet),
/// `/*MENU*/` (phone menu script), `<!--TITLEBAR-->`, `<!--MSITE-->` (the
/// site's pages at the end of the phone menu) and `<!--MBACK-->` (the menu's
/// back arrow). `cur` is the page's key in [`PAGES`]; `site` the origin of
/// the main site ("" on it), `docs` the docs' address. Both must be escaped.
pub fn panel_page(html: &str, cur: &str, site: &str, docs: &str) -> String {
    let href = |path: Option<&str>| match path {
        None => docs.to_string(),
        Some(p) if p.starts_with("https://") => p.to_string(),
        Some(p) => format!("{site}{p}"),
    };
    let current = |key: &str| if key == cur { r#" aria-current="page""# } else { "" };
    let mut bar = format!(r#"<header class="titlebar">{}<nav class="tnav" aria-label="Site">"#, logo(&format!("{site}/")));
    for (key, label, path) in PAGES.iter().filter(|p| !matches!(p.0, "home" | "download")) {
        bar += &format!(r#"<a class="{key}" href="{}"{}>{label}</a>"#, href(*path), current(key));
    }
    bar += &format!(
        r#"<a class="dl" href="{site}/download"{}>{IC_DOWNLOAD}<span>Download</span></a><button type="button" class="menubtn" aria-label="Menu" aria-controls="menu" aria-expanded="false">{IC_MENU}</button></nav></header>"#,
        current("download")
    );
    let mut menu = String::from(r#"<div class="msite"><div class="gl">Glyph</div>"#);
    for (key, label, path) in PAGES {
        menu += &format!(r#"<a class="pg" href="{}"{}><span class="nm">{label}</span></a>"#, href(*path), current(key));
    }
    menu += r#"<a class="pg" href="https://github.com/glyphmusic/apps"><span class="nm">GitHub</span></a></div>"#;
    html.replace("/*PANEL*/", PANEL_CSS)
        .replace("/*MENU*/", MENU_JS)
        .replace("<!--TITLEBAR-->", &bar)
        .replace("<!--MSITE-->", &menu)
        .replace("<!--MBACK-->", &format!(r#"<button type="button" class="bk" aria-label="Close menu">{IC_BACK}</button>"#))
}
/// The Glyph mark: the note drawn as big halftone dots (`currentColor`).
pub const MARK_SVG: &str = include_str!("site/mark.svg");
/// The same mark with heavier characters, for small sizes (titlebar logo).
pub const MARK_SM_SVG: &str = include_str!("site/mark-sm.svg");

/// The brand lockup for titlebars: pink dot mark + "glyph" wordmark.
/// `href` must already be escaped.
pub fn logo(href: &str) -> String {
    format!(r#"<a class="logo" href="{href}" aria-label="Glyph home">{MARK_SM_SVG}<span>glyph</span></a>"#)
}

/// `glyphNote(canvas, rowH)`: the app's splash animation.
pub const NOTE_JS: &str = include_str!("site/note.js");
/// CSP for the site's HTML pages: inline script and style, the web font.
pub const PAGE_CSP: &str = "default-src 'none'; img-src 'self' data:; manifest-src 'self'; script-src 'unsafe-inline'; connect-src https://api.github.com; style-src 'unsafe-inline' https://fonts.googleapis.com; font-src https://fonts.gstatic.com; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

/// The Glyph ID page talks to the same origin (`/v1/...`) and loads the
/// account's profile picture from this server; nothing else.
pub const ID_CSP: &str = "default-src 'none'; img-src 'self' data:; manifest-src 'self'; script-src 'unsafe-inline'; connect-src 'self'; style-src 'unsafe-inline' https://fonts.googleapis.com; font-src https://fonts.gstatic.com; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

/// Paths owned by this module (`path` without its trailing `/`).
pub fn owns(path: &str) -> bool {
    path.is_empty() || path == "/id" || path == "/download" || path == "/changelog" || path == "/privacy" || plugins::owns(path) || shot(path).is_some() || file(path).is_some()
}

pub(crate) const ICON_PNG: &[u8] = include_bytes!("site/icon-256.png");

/// Files at fixed paths: (path, content type, cache seconds, bytes). Text
/// files have `{ORIGIN}` replaced by the origin the request came to.
const FILES: &[(&str, &str, u32, &[u8])] = &[
    ("/robots.txt", "text/plain; charset=utf-8", 3600, include_bytes!("site/robots.txt")),
    ("/sitemap.xml", "application/xml; charset=utf-8", 3600, include_bytes!("site/sitemap.xml")),
    ("/llms.txt", "text/markdown; charset=utf-8", 3600, include_bytes!("site/llms.txt")),
    ("/.well-known/security.txt", "text/plain; charset=utf-8", 86400, include_bytes!("site/security.txt")),
    ("/site.webmanifest", "application/manifest+json", 86400, include_bytes!("site/site.webmanifest")),
    ("/og.png", "image/png", 86400, include_bytes!("site/og.png")),
    ("/favicon.ico", "image/x-icon", 604800, include_bytes!("site/glyph.ico")),
    ("/icon.png", "image/png", 604800, include_bytes!("site/icon-512.png")),
    ("/apple-touch-icon.png", "image/png", 604800, ICON_PNG),
];

/// `Some(address)` when an HTML page of the site (`/`, `/download`,
/// `/changelog`, `/plugins...`) is asked for on another host than the share
/// origin, such as the API host: search engines then index it only once.
/// Files (icons, robots.txt) stay where they are.
pub fn moved_page(req: &Request, share_origin: Option<&str>) -> Option<String> {
    let share = share_origin?.trim_end_matches('/');
    let path = req.path.trim_end_matches('/');
    let page = path.is_empty() || path == "/id" || path == "/download" || path == "/changelog" || path == "/privacy" || plugins::owns(path) || web::owns(path);
    let host = req.header("host").unwrap_or("").to_ascii_lowercase();
    let same = share.split_once("://").is_some_and(|(_, h)| h.eq_ignore_ascii_case(&host));
    (page && req.method == Method::Get && !req.local && !host.is_empty() && !same).then(|| format!("{share}{}", if path.is_empty() { "/" } else { path }))
}

/// Icons and other files the docs host serves as they are. Its pages,
/// robots.txt, sitemap.xml and llms.txt are its own.
pub fn shared_file(path: &str) -> bool {
    !matches!(path, "/robots.txt" | "/sitemap.xml" | "/llms.txt") && file(path).is_some()
}

fn file(path: &str) -> Option<&'static (&'static str, &'static str, u32, &'static [u8])> {
    FILES.iter().find(|f| f.0 == path)
}

/// `https://<host>` of the request, `https://glyph.my` without a usable Host.
pub(crate) fn origin(req: &Request) -> String {
    match req.header("host").filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))) {
        Some(h) if req.local && !req.secure => format!("http://{h}"),
        Some(h) => format!("https://{h}"),
        None => "https://glyph.my".into(),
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

pub fn handle(req: &Request) -> Result<Response, ApiErr> {
    if req.method != Method::Get {
        return Err(ApiErr::new(405, "method_not_allowed", "wrong HTTP method for this endpoint"));
    }
    if let Some(bytes) = shot(req.path.trim_end_matches('/')) {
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
    if let Some((path, mime, max_age, bytes)) = file(req.path.trim_end_matches('/')) {
        let body = if mime.starts_with("image/") {
            bytes.to_vec()
        } else {
            let o = origin(req);
            let host = o.split_once("://").map_or(o.as_str(), |x| x.1).to_string();
            String::from_utf8_lossy(bytes).replace("{ORIGIN_HOST}", &host).replace("{ORIGIN}", &o).into_bytes()
        };
        let mut headers = vec![
            ("content-type".into(), (*mime).into()),
            ("cache-control".into(), format!("public, max-age={max_age}")),
            ("x-content-type-options".into(), "nosniff".into()),
        ];
        if *path == "/llms.txt" || *path == "/og.png" {
            headers.push(("access-control-allow-origin".into(), "*".into()));
        }
        return Ok(Response { status: 200, headers, body: Body::Bytes(body) });
    }
    if req.path.trim_end_matches('/') == "/id" {
        // The page signs in through the same device pairing as Glyph Web and
        // keeps its session in the web player's localStorage, so the two stay
        // in step. Everything else is fetched from the account API.
        let html = panel_page(include_str!("site/id.html"), "id", "", DOCS_URL);
        return Ok(html_response_csp(200, html, "no-store", ID_CSP, false));
    }
    if req.path.trim_end_matches('/') == "/changelog" {
        let releases = changelog::releases();
        let html = panel_page(include_str!("site/changelog.html"), "changelog", "", DOCS_URL)
            .replace("/*GLOW*/", crate::share::GLOW_JS)
            .replace("<!--COUNT-->", &format!("{} releases.", releases.len()))
            .replace("<!--LATEST-->", &changelog::render_latest(&releases))
            .replace("<!--VERSIONS-->", &changelog::render_index(&releases))
            .replace("<!--RELEASES-->", &changelog::render(&releases));
        return Ok(html_response(200, html, "public, max-age=300"));
    }
    if plugins::owns(req.path.trim_end_matches('/')) {
        return Ok(plugins::handle(req));
    }
    if req.path.trim_end_matches('/') == "/privacy" {
        let html = panel_page(include_str!("site/privacy.html"), "privacy", "", DOCS_URL).replace("/*GLOW*/", crate::share::GLOW_JS);
        return Ok(html_response(200, html, "public, max-age=3600"));
    }
    if req.path.trim_end_matches('/') == "/download" {
        let html = panel_page(include_str!("site/download.html"), "download", "", DOCS_URL).replace("/*GLOW*/", crate::share::GLOW_JS);
        return Ok(html_response(200, html, "public, max-age=300"));
    }
    let html = panel_page(include_str!("site/index.html"), "home", "", DOCS_URL).replace("/*GLOW*/", crate::share::GLOW_JS).replace("/*NOTE*/", NOTE_JS).replace("<!--MARK-->", MARK_SVG).replace("<!--MARK_SM-->", MARK_SM_SVG);
    Ok(html_response(200, html, "public, max-age=300"))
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
        let h = harness(Default::default());
        let s = Server::from_arc(h.svc.clone());
        let get = |p: &str| Request::new(Method::Get, p, vec![], vec![], Some("1.2.3.4".into()));
        let r = block_on(s.handle(get("/")));
        let html = String::from_utf8_lossy(r.bytes().unwrap()).to_string();
        assert_eq!(r.status, 200);
        assert!(html.contains("function glyphNote") && html.contains("--pink") && !html.contains("/*NOTE*/") && !html.contains("<!--MSITE-->") && html.contains("id=\"menu\""));
        assert!(html.contains(r#"href="/id""#));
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
        assert!(dl_html.contains("releases/latest") && dl_html.contains("data-ch=\"latest\"") && !dl_html.contains("/*PANEL*/") && !dl_html.contains("<!--TITLEBAR-->") && dl_html.contains("class=\"menubtn\"") && dl_html.contains(r#"<a class="status" href="https://status.glyph.my">Status</a>"#));
        assert!(shot.bytes().unwrap().starts_with(&[0xff, 0xd8]));
        let pv = block_on(s.handle(get("/privacy")));
        let pv_html = String::from_utf8_lossy(pv.bytes().unwrap()).to_string();
        assert_eq!(pv.status, 200);
        assert!(pv_html.contains("support@glyph.my") && pv_html.contains("end-to-end encrypted") && !pv_html.contains("/*PANEL*/") && !pv_html.contains("<!--TITLEBAR-->") && !pv_html.contains("/*GLOW*/"));
        let id = block_on(s.handle(get("/id")));
        let id_html = String::from_utf8_lossy(id.bytes().unwrap()).to_string();
        assert_eq!(id.status, 200);
        assert!(id_html.contains("Glyph ID") && id_html.contains("glyph.web.account") && id_html.contains("Signed-in devices") && id_html.contains("Connected apps") && id_html.contains("pair-code") && !id_html.contains("/*PANEL*/") && !id_html.contains("<!--TITLEBAR-->"));
        let csp = id.headers.iter().find(|(k, _)| k == "content-security-policy").map(|(_, v)| v).unwrap();
        assert!(csp.contains("connect-src 'self'"), "{csp}");
    }

    #[test]
    fn special_pages_for_browsers() {
        let h = harness(Default::default());
        let s = Server::from_arc(h.svc.clone());
        let browser = |p: &str, lang: &str| Request::new(Method::Get, p, vec![("accept".into(), "text/html,*/*;q=0.8".into()), ("accept-language".into(), lang.into())], vec![], Some("1.2.3.4".into()));
        let r = block_on(s.handle(browser("/nope", "en")));
        let html = String::from_utf8_lossy(r.bytes().unwrap()).to_string();
        assert_eq!(r.status, 404);
        assert!(r.headers.iter().any(|(k, v)| k == "content-type" && v.starts_with("text/html")));
        assert!(html.contains("Page not found") && html.contains("[ 404 ]") && html.contains("glyphGlow") && html.contains("noindex"));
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
    }

    #[test]
    fn pages_move_to_the_share_origin() {
        let get = |host: &str, p: &str| Request::new(Method::Get, p, vec![("host".into(), host.into())], vec![], Some("1.2.3.4".into())).with_transport(true, false);
        let share = Some("https://glyph.my");
        assert_eq!(moved_page(&get("api.glyph.my", "/plugins/"), share).as_deref(), Some("https://glyph.my/plugins"));
        assert_eq!(moved_page(&get("api.glyph.my", "/"), share).as_deref(), Some("https://glyph.my/"));
        assert_eq!(moved_page(&get("glyph.my", "/download"), share), None);
        assert_eq!(moved_page(&get("api.glyph.my", "/robots.txt"), share), None);
        assert_eq!(moved_page(&get("api.glyph.my", "/web/search"), share).as_deref(), Some("https://glyph.my/web/search"));
        assert_eq!(moved_page(&get("glyph.my", "/web/"), share), None);
        assert_eq!(moved_page(&get("api.glyph.my", "/"), None), None);
        assert_eq!(moved_page(&get("localhost:8787", "/").with_transport(false, true), share), None);
    }

    #[test]
    fn crawler_files() {
        let h = harness(Default::default());
        let s = Server::from_arc(h.svc.clone());
        let get = |p: &str| Request::new(Method::Get, p, vec![("host".into(), "glyph.my".into())], vec![], Some("1.2.3.4".into())).with_transport(true, false);
        let text = |p: &str| {
            let r = block_on(s.handle(get(p)));
            assert_eq!(r.status, 200, "{p}");
            String::from_utf8_lossy(r.bytes().unwrap()).to_string()
        };
        let robots = text("/robots.txt");
        assert!(robots.contains("Sitemap: https://glyph.my/sitemap.xml") && robots.contains("Disallow: /v1/"));
        assert!(text("/sitemap.xml").contains("<loc>https://glyph.my/download</loc>"));
        assert!(text("/llms.txt").starts_with("# Glyph") && !text("/llms.txt").contains("{ORIGIN}"));
        assert!(text("/.well-known/security.txt").contains("Contact:"));
        assert!(text("/site.webmanifest").contains("\"name\": \"Glyph\""));
        for p in ["/og.png", "/icon.png", "/apple-touch-icon.png"] {
            assert!(block_on(s.handle(get(p))).bytes().unwrap().starts_with(&[0x89, b'P', b'N', b'G']), "{p}");
        }
        assert_eq!(block_on(s.handle(get("/favicon.ico"))).status, 200);
        let home = text("/");
        assert!(home.contains("og:image") && home.contains("application/ld+json") && home.contains("rel=\"manifest\""));
    }
}
