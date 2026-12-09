//! Agent- and human-readable Glyph error code directory on `errors.glyph.my`
//! (any `errors.*` host) and `/errors` on any Glyph server host.
//!
//! Built directly from the compiled [`glyph_errors::CATALOG`], so every route
//! responds in sub-millisecond time without external fetches and works offline
//! on self-hosted servers and Cloudflare Workers alike.
//!
//! Endpoints (relative to `https://errors.glyph.my` or `/errors`):
//! * `/` - interactive HTML directory (or Markdown/JSON via `Accept` header)
//! * `/llms.txt` - concise llmstxt.org directory of areas, endpoints and MCP
//! * `/llms-full.txt` - every error code in one clean Markdown document
//! * `/errors.json`, `/search.json` - structured JSON catalog (CORS `*`)
//! * `/gx-play-012`, `/gx-play-012.md`, `/gx-play-012.json` - single code view
//! * `/area/play`, `/area/play.md`, `/area/play.json` - all codes in one area
//! * `/mcp` (and `/errors/mcp`) - public Streamable HTTP MCP server (no auth)
//!   with `lookup_error`, `search_errors`, and `list_error_areas`.

use crate::server::{Body, Request, Response};
use crate::traits::Method;
use glyph_errors::{display_code, lookup, normalize_code, Area, ErrorSpec, CATALOG};
use serde_json::{json, Value};

pub const ERRORS_ORIGIN: &str = "https://errors.glyph.my";
const PROTOCOLS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
const DEFAULT_LIMIT: usize = 8;
const MAX_LIMIT: usize = 25;

const MCP_INSTRUCTIONS: &str = "Glyph error code directory (GX-AREA-NNN, e.g. GX-PLAY-012 or gx-sync-003). \
When a user reports a Glyph error code, call lookup_error with the code. \
When a user describes a symptom without a code, call search_errors with a few English keywords (and optional area like PLAY, SYNC, AUTH, JAM, IMP, UPD, PLG, BRW, SRV, MCP). \
Use list_error_areas to browse all areas or list every code in one area. Cite the code and its URL.";

const ERRORS_CSP: &str = "default-src 'none'; img-src 'self' data:; manifest-src 'self'; script-src 'unsafe-inline'; connect-src 'self'; style-src 'unsafe-inline' https://fonts.googleapis.com; font-src 'self' https://fonts.gstatic.com; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

fn host(req: &Request) -> String {
    req.header("host")
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

pub fn is_errors_host(req: &Request) -> bool {
    host(req).starts_with("errors.")
}

/// Public MCP endpoint for error codes: `POST https://errors.glyph.my/mcp` or `/errors/mcp`.
pub fn owns_mcp(req: &Request) -> bool {
    let p = req.path.trim_end_matches('/');
    (is_errors_host(req) && p == "/mcp") || p == "/errors/mcp"
}

/// Public web & agent-readable error code directory: `errors.*` or `/errors...`.
pub fn owns(req: &Request, path: &str) -> bool {
    is_errors_host(req) || path == "/errors" || path.starts_with("/errors/")
}

fn with_cors(mut r: Response) -> Response {
    r.headers.push(("access-control-allow-origin".into(), "*".into()));
    r.headers.push(("access-control-expose-headers".into(), "mcp-protocol-version".into()));
    r
}

fn text_response(status: u16, content_type: &str, cache: &str, body: Vec<u8>) -> Response {
    with_cors(Response {
        status,
        headers: vec![
            ("content-type".into(), content_type.into()),
            ("cache-control".into(), cache.into()),
            ("x-content-type-options".into(), "nosniff".into()),
        ],
        body: Body::Bytes(body),
    })
}

fn html_response(status: u16, html: String) -> Response {
    crate::site::html_response_csp(status, html, "public, max-age=300", ERRORS_CSP, false)
}

fn redirect(to: &str, status: u16) -> Response {
    Response {
        status,
        headers: vec![("location".into(), to.into()), ("cache-control".into(), "public, max-age=3600".into())],
        body: Body::Bytes(Vec::new()),
    }
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

fn wants_json(req: &Request) -> bool {
    req.header("accept").is_some_and(|a| {
        let a = a.to_ascii_lowercase();
        a.contains("application/json") && !a.contains("text/html")
    })
}

fn wants_markdown(req: &Request) -> bool {
    req.header("accept").is_some_and(|a| {
        let a = a.to_ascii_lowercase();
        (a.contains("text/markdown") || a.contains("text/plain")) && !a.contains("text/html")
    })
}

fn area_related_doc(area: Area) -> (&'static str, &'static str) {
    match area {
        Area::Play => ("help/playback", "Playback help"),
        Area::Src => ("using-glyph/search-and-sources", "Search and sources"),
        Area::Srch => ("help/search-and-transfer", "Search, links and transfer help"),
        Area::Lib => ("using-glyph/library-and-queue", "Library, playlists and queue"),
        Area::Imp => ("help/search-and-transfer", "Search, links and transfer help"),
        Area::Sync => ("help/accounts-and-sync", "Accounts and sync help"),
        Area::Auth => ("help/accounts-and-sync", "Accounts and sync help"),
        Area::Jam => ("help/jam", "Jam help"),
        Area::Dev => ("using-glyph/devices", "Speakers and TVs"),
        Area::Dl => ("using-glyph/downloads-and-quality", "Downloads and audio quality"),
        Area::Upd => ("help/install-and-updates", "Install and updates help"),
        Area::Plg => ("plugins/troubleshooting", "Plugin troubleshooting"),
        Area::Net => ("help", "Help overview"),
        Area::Cfg => ("using-glyph/config-file", "Settings file"),
        Area::Fs => ("using-glyph/local-files", "Local files"),
        Area::Mob => ("using-glyph/mobile", "Android app"),
        Area::Web => ("using-glyph/web-player", "Web player"),
        Area::Brw => ("browser/troubleshooting", "Glyph Browser"),
        Area::Mcp => ("using-glyph/ai-assistants", "AI assistants (MCP)"),
        Area::Srv => ("help/server", "Your own server help"),
        Area::Cmp => ("self-hosting/companion", "YouTube companion"),
        Area::Rdlp => ("components/r-dlp", "r-dlp"),
    }
}

fn spec_json(spec: &ErrorSpec, origin: &str) -> Value {
    let lower = display_code(spec.code);
    let (doc_path, doc_title) = area_related_doc(spec.area);
    let docs_origin = crate::site::docs_url();
    let related_doc_url = format!("{docs_origin}/{doc_path}");
    let docs_base = format!("{docs_origin}/help/error-codes");
    json!({
        "code": spec.code,
        "display_code": lower,
        "area": spec.area.as_str(),
        "area_name": spec.area.name(),
        "title": spec.title,
        "i18n_key": spec.i18n_key,
        "what_happened": spec.what_happened,
        "what_to_do": spec.what_to_do,
        "when_to_report": spec.when_to_report,
        "deprecated": spec.deprecated,
        "url": format!("{origin}/{lower}"),
        "markdown_url": format!("{origin}/{lower}.md"),
        "json_url": format!("{origin}/{lower}.json"),
        "docs_url": format!("{docs_base}#{lower}"),
        "related_doc_title": doc_title,
        "related_doc_url": related_doc_url,
    })
}

fn spec_markdown(spec: &ErrorSpec, origin: &str) -> String {
    let lower = display_code(spec.code);
    let (doc_path, doc_title) = area_related_doc(spec.area);
    let status = if spec.deprecated { " *(no longer used)*" } else { "" };
    let docs_origin = crate::site::docs_url();
    let docs_base = format!("{docs_origin}/help/error-codes");
    format!(
        "# {code}{status}\n\n\
         **{title}**\n\n\
         - **Area:** `{area}` - {area_name}\n\
         - **What happened:** {what}\n\
         - **What you can do:** {todo}\n\
         - **When to open an issue:** {report}\n\
         - **Related guide:** [{doc_title}]({docs_origin}/{doc_path})\n\
         - **URL:** {origin}/{lower}\n\
         - **Docs:** {docs_base}#{lower}\n",
        code = spec.code,
        title = spec.title,
        area = spec.area.as_str(),
        area_name = spec.area.name(),
        what = spec.what_happened,
        todo = spec.what_to_do,
        report = spec.when_to_report,
    )
}

fn area_markdown(area: Area, origin: &str) -> String {
    let mut out = format!(
        "# {} - {}\n\n> {}\n\nSource: {}/area/{}.md\n",
        area.as_str(),
        area.name(),
        area.description(),
        origin,
        area.as_str().to_ascii_lowercase()
    );
    for spec in CATALOG.iter().filter(|s| s.area == area) {
        let lower = display_code(spec.code);
        let dep = if spec.deprecated { " *(no longer used)*" } else { "" };
        out.push_str(&format!(
            "\n## {}{}\n\n**{}**\n\n- **What happened:** {}\n- **What you can do:** {}\n- **When to open an issue:** {}\n- **Direct link:** {}/{}\n",
            spec.code, dep, spec.title, spec.what_happened, spec.what_to_do, spec.when_to_report, origin, lower
        ));
    }
    out
}

fn catalog_json(origin: &str) -> Vec<u8> {
    let areas: Vec<Value> = Area::ALL
        .iter()
        .map(|a| {
            let count = CATALOG.iter().filter(|s| s.area == *a).count();
            let slug = a.as_str().to_ascii_lowercase();
            json!({
                "id": a.as_str(),
                "name": a.name(),
                "description": a.description(),
                "count": count,
                "url": format!("{origin}/area/{slug}"),
                "markdown_url": format!("{origin}/area/{slug}.md"),
                "json_url": format!("{origin}/area/{slug}.json"),
            })
        })
        .collect();
    let codes: Vec<Value> = CATALOG.iter().map(|s| spec_json(s, origin)).collect();
    serde_json::to_vec(&json!({
        "schema_version": 1,
        "origin": origin,
        "mcp_url": format!("{origin}/mcp"),
        "llms_txt": format!("{origin}/llms.txt"),
        "llms_full_txt": format!("{origin}/llms-full.txt"),
        "total": CATALOG.len(),
        "areas": areas,
        "codes": codes,
    }))
    .unwrap_or_default()
}

fn llms_txt(origin: &str) -> String {
    let mut out = format!(
        "# Glyph error codes\n\n\
         > Canonical directory of all {n} Glyph error codes (`GX-AREA-NNN`, shown lowercase in the app like `gx-play-012`) across {a} areas: what happened, how to fix it, and when to open an issue.\n\n\
         ## Agent endpoints\n\n\
         - [MCP server]({origin}/mcp): Streamable HTTP JSON-RPC 2.0 (no sign-in) with tools `lookup_error`, `search_errors`, and `list_error_areas`\n\
         - [All error codes as Markdown]({origin}/llms-full.txt): complete catalog in one Markdown file\n\
         - [Structured JSON catalog]({origin}/errors.json): machine-readable JSON for every area and code\n\
         - Single code lookup: `{origin}/<code-lowercase>.md` or `{origin}/<code-lowercase>.json` (for example `{origin}/gx-play-012.md`)\n\
         - Content negotiation: send `Accept: text/markdown` or `Accept: application/json` to `{origin}/<code-lowercase>`\n\
         - [Full documentation]({docs_origin}/help/error-codes): human docs page and [Docs MCP]({docs_origin}/mcp)\n\n\
         ## Areas\n\n",
        n = CATALOG.len(),
        a = Area::ALL.len(),
        docs_origin = crate::site::docs_url(),
    );
    for area in Area::ALL {
        let count = CATALOG.iter().filter(|s| s.area == *area).count();
        let slug = area.as_str().to_ascii_lowercase();
        out.push_str(&format!(
            "- [{id} - {name}]({origin}/area/{slug}.md) ({count} codes): {desc}\n",
            id = area.as_str(),
            name = area.name(),
            desc = area.description(),
        ));
    }
    out
}

fn llms_full(origin: &str) -> String {
    let mut out = format!(
        "# Glyph error codes (complete catalog)\n\n\
         > {n} codes across {a} areas. MCP endpoint: {origin}/mcp · JSON: {origin}/errors.json\n",
        n = CATALOG.len(),
        a = Area::ALL.len(),
    );
    for area in Area::ALL {
        out.push_str("\n---\n\n");
        out.push_str(&area_markdown(*area, origin));
    }
    out
}

fn robots(origin: &str) -> String {
    format!("# Glyph error codes -- {origin}\nUser-agent: *\nAllow: /\nDisallow: /mcp\nDisallow: /cdn-cgi/\n\nSitemap: {origin}/sitemap.xml\n")
}

fn sitemap(origin: &str) -> String {
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n");
    xml.push_str(&format!("  <url><loc>{}</loc></url>\n", escape(&format!("{origin}/"))));
    for area in Area::ALL {
        let slug = area.as_str().to_ascii_lowercase();
        xml.push_str(&format!("  <url><loc>{}</loc></url>\n", escape(&format!("{origin}/area/{slug}"))));
    }
    for spec in CATALOG {
        let lower = display_code(spec.code);
        xml.push_str(&format!("  <url><loc>{}</loc></url>\n", escape(&format!("{origin}/{lower}"))));
    }
    xml.push_str("</urlset>\n");
    xml
}

// ---------------------------------------------------------------- HTML pages

const PAGE_STYLE: &str = r#"
.nav .list { padding-bottom: 16px; }
.doc { max-width: 780px; min-width: 0; }
.doc h1 { margin: 0; font-size: 18px; font-weight: 600; color: #fff; display: flex; flex-wrap: wrap; align-items: center; gap: 8px; }
.doc .lead { margin: 6px 0 16px; font-size: 13.5px; line-height: 1.5; color: rgba(255,255,255,.58); }
.agent-bar { display: flex; flex-wrap: wrap; gap: 6px; margin: 0 0 20px; }
.pill { display: inline-flex; align-items: center; gap: 6px; height: 28px; padding: 0 10px; border-radius: 8px; background: rgba(255,255,255,.06); color: rgba(255,255,255,.82); font-size: 12.5px; text-decoration: none; transition: background-color .12s, color .12s; }
.pill:hover { background: rgba(255,255,255,.12); color: #fff; }
.pill .mono { font-size: 11.5px; color: var(--accent); }
.area-hd { margin: 28px 0 10px; padding-top: 20px; border-top: 1px solid rgba(255,255,255,.06); display: flex; align-items: baseline; justify-content: space-between; gap: 12px; }
.area-hd h2 { margin: 0; font-size: 15px; font-weight: 600; color: #fff; }
.area-hd .am { font-size: 12px; color: rgba(255,255,255,.45); }
.area-hd .am a { color: rgba(255,255,255,.6); text-decoration: none; }
.area-hd .am a:hover { color: #fff; }
.area-desc { margin: 0 0 12px; font-size: 13px; color: rgba(255,255,255,.55); }
.cards { display: flex; flex-direction: column; gap: 8px; }
.ecard { padding: 14px 16px; border-radius: 10px; background: rgba(255,255,255,.035); display: flex; flex-direction: column; gap: 6px; }
.ecard:target { background: rgba(255,95,210,.09); }
.etop { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; }
.ecode { display: inline-flex; align-items: center; height: 24px; padding: 0 8px; border-radius: 6px; background: rgba(255,255,255,.08); color: #fff; font: 600 12px/1 var(--mono); text-decoration: none; cursor: pointer; border: 0; }
.ecode:hover { background: rgba(255,255,255,.14); }
.etitle { font-size: 14px; font-weight: 600; color: rgba(255,255,255,.94); text-decoration: none; }
.etitle:hover { color: #fff; }
.elinks { margin-left: auto; display: inline-flex; gap: 8px; font-size: 12px; }
.elinks a { color: rgba(255,255,255,.5); text-decoration: none; }
.elinks a:hover { color: var(--accent); }
.emeta { margin: 0; font-size: 13px; line-height: 1.5; color: rgba(255,255,255,.72); }
.emeta b { color: rgba(255,255,255,.9); font-weight: 500; }
.cnt { margin-left: auto; font-size: 11.5px; color: rgba(255,255,255,.4); font-family: var(--mono); }
.empty { padding: 24px 0; font-size: 13.5px; color: rgba(255,255,255,.5); display: none; }
.back { display: inline-flex; align-items: center; gap: 6px; margin-bottom: 14px; font-size: 13px; color: rgba(255,255,255,.6); text-decoration: none; }
.back:hover { color: #fff; }
"#;

fn render_shell(title: &str, desc: &str, base: &str, site: &str, docs: &str, md_href: &str, nav: &str, body: &str) -> String {
    let raw = format!(
        r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="dark">
<title>{title} - Glyph error codes</title>
<meta name="description" content="{desc}">
<link rel="alternate" type="text/markdown" href="{md_href}">
<link rel="alternate" type="application/json" href="{base}/errors.json">
<link rel="help" type="text/markdown" href="{base}/llms.txt" title="llms.txt">
<meta name="theme-color" content="#030303">
<link rel="icon" type="image/svg+xml" href="/favicon-music.svg">
<link rel="icon" href="/favicon.ico" sizes="any">
<link rel="preconnect" href="https://fonts.googleapis.com">
<link rel="preconnect" href="https://fonts.gstatic.com" crossorigin>
<link rel="stylesheet" href="https://fonts.googleapis.com/css2?family=Inter:wght@400;500;600;700&family=JetBrains+Mono:wght@400;600;700&display=swap">
<style>
/*PANEL*/
{PAGE_STYLE}
</style>
</head>
<body>
<canvas class="bgfx" id="glow" aria-hidden="true"></canvas><canvas class="bgfx" id="ascii" aria-hidden="true"></canvas>
<!--TITLEBAR-->
<div class="win">
<aside class="nav" id="menu" aria-label="Error areas">
  <div class="mhead"><!--MBACK--><h2>Error codes</h2><span class="sp"></span></div>
  <label class="search"><svg class="ic" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path fill="currentColor" stroke="none" fill-rule="evenodd" d="M10.5 3a7.5 7.5 0 1 0 0 15 7.5 7.5 0 0 0 0-15Zm1.4 3.1a.95.95 0 0 0-.3 1.88 2.65 2.65 0 0 1 1.92 1.92.95.95 0 1 0 1.84-.48 4.55 4.55 0 0 0-3.3-3.3.95.95 0 0 0-.16-.02Z"/><path stroke-width="2.6" d="M15.6 15.6L20.5 20.5"/></svg><input id="err-q" type="search" placeholder="Filter code or text" aria-label="Filter error codes" autocomplete="off" spellcheck="false"><kbd>/</kbd></label>
  <div class="list">{nav}</div>
  <!--MSITE-->
</aside>
<main class="content">
<article class="prose doc">
{body}
</article>
<footer class="foot">
  <span>Glyph · <a href="{base}/llms.txt">llms.txt</a> · <a href="{base}/llms-full.txt">llms-full.txt</a> · <a href="{base}/errors.json">errors.json</a> · <a href="{docs}/getting-started/ask-an-ai">MCP</a></span>
  <span><a href="{docs}/help/error-codes">Docs</a> · <a href="https://status.glyph.my">Status</a> · <a href="https://github.com/glyphmusic/apps">GitHub</a></span>
</footer>
</main>
</div>
<script>/*GLOW*/
/*MENU*/
(() => {{
  const glow = glyphGlow(document.getElementById("glow"), document.getElementById("ascii"), 44);
  glow.palette(0x6a2a5e, 0xd291c4, 0xf3d6ec);
  const input = document.getElementById("err-q");
  const cards = [...document.querySelectorAll(".ecard")];
  const groups = [...document.querySelectorAll(".egroup")];
  const empty = document.querySelector(".empty");
  if (input && cards.length) {{
    const apply = () => {{
      const q = input.value.trim().toLowerCase();
      let shown = 0;
      for (const c of cards) {{
        const ok = !q || (c.dataset.q || "").includes(q);
        c.hidden = !ok;
        if (ok) shown++;
      }}
      for (const g of groups) {{
        g.hidden = !g.querySelector(".ecard:not([hidden])");
      }}
      if (empty) empty.style.display = shown ? "none" : "block";
    }};
    input.addEventListener("input", apply);
    document.addEventListener("keydown", e => {{
      if (e.key === "/" && document.activeElement !== input && !e.metaKey && !e.ctrlKey) {{
        e.preventDefault(); input.focus();
      }}
    }});
  }}
  document.querySelectorAll(".ecode[data-copy]").forEach(b => {{
    b.addEventListener("click", async () => {{
      const code = b.dataset.copy;
      try {{ await navigator.clipboard.writeText(code); }} catch {{}}
      const prev = b.textContent;
      b.textContent = "copied";
      setTimeout(() => (b.textContent = prev), 1200);
    }});
  }});
}})();
</script>
</body>
</html>"##,
        title = escape(title),
        desc = escape(desc),
        md_href = escape(md_href),
        base = escape(base),
        docs = escape(docs),
    );
    crate::site::panel_page(&raw, "errors", site, docs).replace("/*GLOW*/", crate::share::GLOW_JS)
}

fn render_nav(base: &str, active_area: Option<Area>) -> String {
    let mut nav = format!(
        r#"<div class="gl">Directory</div><a class="pg" href="{base}/"{}><span class="nm">All error codes</span><span class="cnt">{}</span></a><div class="gl">Areas</div>"#,
        if active_area.is_none() { r#" aria-current="page""# } else { "" },
        CATALOG.len()
    );
    for area in Area::ALL {
        let count = CATALOG.iter().filter(|s| s.area == *area).count();
        let slug = area.as_str().to_ascii_lowercase();
        let cur = if active_area == Some(*area) { r#" aria-current="page""# } else { "" };
        nav.push_str(&format!(
            r#"<a class="pg" href="{base}/area/{slug}"{cur}><span class="nm">{name}</span><span class="cnt">{count}</span></a>"#,
            name = escape(area.name()),
        ));
    }
    nav
}

fn render_card(spec: &ErrorSpec, base: &str) -> String {
    let lower = display_code(spec.code);
    let q = escape(&format!(
        "{} {} {} {} {}",
        lower,
        spec.area.as_str().to_ascii_lowercase(),
        spec.title.to_ascii_lowercase(),
        spec.what_happened.to_ascii_lowercase(),
        spec.what_to_do.to_ascii_lowercase()
    ));
    format!(
        r#"<div class="ecard" id="{lower}" data-q="{q}">
  <div class="etop">
    <button type="button" class="ecode" data-copy="{code}" title="Copy {code}">{lower}</button>
    <a class="etitle" href="{base}/{lower}">{title}</a>
    <span class="elinks"><a href="{base}/{lower}.md">.md</a><a href="{base}/{lower}.json">.json</a></span>
  </div>
  <p class="emeta"><b>What happened:</b> {what}</p>
  <p class="emeta"><b>What you can do:</b> {todo}</p>
  <p class="emeta"><b>When to report:</b> {report}</p>
</div>"#,
        code = escape(spec.code),
        title = escape(spec.title),
        what = escape(spec.what_happened),
        todo = escape(spec.what_to_do),
        report = escape(spec.when_to_report),
    )
}

fn render_directory_html(base: &str, site: &str, docs: &str, origin: &str, filter_area: Option<Area>) -> String {
    let (title, lead, md_href) = match filter_area {
        Some(a) => (
            format!("{} - {}", a.as_str(), a.name()),
            a.description().to_string(),
            format!("{base}/area/{}.md", a.as_str().to_ascii_lowercase()),
        ),
        None => (
            "Error codes".to_string(),
            format!(
                "All {} Glyph error codes across {} areas: readable by humans and AI agents via Markdown, JSON, llms.txt, and MCP.",
                CATALOG.len(),
                Area::ALL.len()
            ),
            format!("{base}/llms-full.txt"),
        ),
    };
    let mut body = String::new();
    if filter_area.is_some() {
        body.push_str(&format!(r#"<a class="back" href="{base}/">← All error codes</a>"#));
    }
    body.push_str(&format!(
        r#"<h1>{}</h1><p class="lead">{}</p>
<div class="agent-bar">
  <a class="pill" href="{base}/llms.txt">llms.txt</a>
  <a class="pill" href="{base}/llms-full.txt">llms-full.txt</a>
  <a class="pill" href="{base}/errors.json">errors.json</a>
  <a class="pill" href="{docs}/getting-started/ask-an-ai">MCP <span class="mono">{origin}/mcp</span></a>
</div>"#,
        escape(&title),
        escape(&lead),
        origin = escape(origin),
    ));

    let areas: Vec<Area> = match filter_area {
        Some(a) => vec![a],
        None => Area::ALL.to_vec(),
    };
    for area in areas {
        let slug = area.as_str().to_ascii_lowercase();
        let (doc_path, doc_title) = area_related_doc(area);
        body.push_str(&format!(
            r#"<section class="egroup" id="area-{slug}">
  <div class="area-hd"><h2>{id} - {name}</h2><span class="am"><a href="{docs}/{doc_path}">{doc_title}</a> · <a href="{base}/area/{slug}.md">.md</a> · <a href="{base}/area/{slug}.json">.json</a></span></div>
  <p class="area-desc">{desc}</p>
  <div class="cards">"#,
            id = area.as_str(),
            name = escape(area.name()),
            desc = escape(area.description()),
            doc_title = escape(doc_title),
        ));
        for spec in CATALOG.iter().filter(|s| s.area == area) {
            body.push_str(&render_card(spec, base));
        }
        body.push_str("</div></section>");
    }
    body.push_str(r#"<div class="empty">No matching error codes.</div>"#);
    render_shell(&title, &lead, base, site, docs, &md_href, &render_nav(base, filter_area), &body)
}

fn render_single_html(spec: &ErrorSpec, base: &str, site: &str, docs: &str, origin: &str) -> String {
    let lower = display_code(spec.code);
    let area_slug = spec.area.as_str().to_ascii_lowercase();
    let (doc_path, doc_title) = area_related_doc(spec.area);
    let body = format!(
        r#"<a class="back" href="{base}/area/{area_slug}">← {area_id} - {area_name}</a>
<h1><span>{code}</span></h1>
<p class="lead">{title}</p>
<div class="agent-bar">
  <a class="pill" href="{docs}/{doc_path}">{doc_title}</a>
  <a class="pill" href="{base}/{lower}.md">Markdown (.md)</a>
  <a class="pill" href="{base}/{lower}.json">JSON (.json)</a>
  <a class="pill" href="{docs}/help/error-codes#{lower}">Docs anchor</a>
  <a class="pill" href="{docs}/getting-started/ask-an-ai">MCP <span class="mono">{origin}/mcp</span></a>
</div>
{card}"#,
        area_id = spec.area.as_str(),
        area_name = escape(spec.area.name()),
        code = escape(spec.code),
        title = escape(spec.title),
        doc_title = escape(doc_title),
        origin = escape(origin),
        card = render_card(spec, base),
    );
    render_shell(
        &format!("{} - {}", spec.code, spec.title),
        spec.what_happened,
        base,
        site,
        docs,
        &format!("{base}/{lower}.md"),
        &render_nav(base, Some(spec.area)),
        &body,
    )
}

// ---------------------------------------------------------------- HTTP router

pub fn handle(req: &Request) -> Response {
    let path = req.path.trim_end_matches('/');
    let errors_host = is_errors_host(req);
    if errors_host && crate::site::shared_file(path) {
        return crate::site::handle(req).unwrap_or_else(Response::error);
    }
    if req.method != Method::Get {
        return Response::error(crate::error::ApiErr::new(405, "method_not_allowed", "wrong HTTP method for this endpoint"));
    }
    let rest = if errors_host { path } else { path.strip_prefix("/errors").unwrap_or("") };
    if !errors_host && crate::site::is_official_host(req) {
        return redirect(&format!("{}{rest}", crate::site::errors_url()), 301);
    }
    let base = if errors_host { "" } else { "/errors" };
    let site = if errors_host { format!("https://{}", &host(req)["errors.".len()..]) } else { String::new() };
    let docs = if errors_host { format!("https://docs.{}", &host(req)["errors.".len()..]) } else { crate::site::docs_url() };
    let origin = format!("{}{base}", crate::site::origin(req));

    if errors_host && path == "/robots.txt" {
        return text_response(200, "text/plain; charset=utf-8", "public, max-age=3600", robots(&origin).into_bytes());
    }
    let slug = rest.trim_start_matches('/');
    match slug {
        "sitemap.xml" => return text_response(200, "application/xml; charset=utf-8", "public, max-age=3600", sitemap(&origin).into_bytes()),
        "llms.txt" => return text_response(200, "text/markdown; charset=utf-8", "public, max-age=300", llms_txt(&origin).into_bytes()),
        "llms-full.txt" => return text_response(200, "text/markdown; charset=utf-8", "public, max-age=300", llms_full(&origin).into_bytes()),
        "errors.json" | "search.json" => return text_response(200, "application/json; charset=utf-8", "public, max-age=300", catalog_json(&origin)),
        "" => {
            if wants_json(req) {
                return text_response(200, "application/json; charset=utf-8", "public, max-age=300", catalog_json(&origin));
            }
            if wants_markdown(req) {
                return text_response(200, "text/markdown; charset=utf-8", "public, max-age=300", llms_txt(&origin).into_bytes());
            }
            return html_response(200, render_directory_html(base, &site, &docs, &origin, None));
        }
        _ => {}
    }

    // `/area/<AREA>[.md|.json]`
    if let Some(area_rest) = slug.strip_prefix("area/") {
        let (raw_area, ext) = split_ext(area_rest);
        if let Some(area) = Area::from_code_str(&raw_area.to_ascii_uppercase()) {
            let fmt = ext.unwrap_or_else(|| if wants_json(req) { "json" } else if wants_markdown(req) { "md" } else { "html" });
            return match fmt {
                "md" => text_response(200, "text/markdown; charset=utf-8", "public, max-age=300", area_markdown(area, &origin).into_bytes()),
                "json" => {
                    let codes: Vec<Value> = CATALOG.iter().filter(|s| s.area == area).map(|s| spec_json(s, &origin)).collect();
                    let body = serde_json::to_vec(&json!({
                        "area": area.as_str(),
                        "name": area.name(),
                        "description": area.description(),
                        "count": codes.len(),
                        "codes": codes,
                    })).unwrap_or_default();
                    text_response(200, "application/json; charset=utf-8", "public, max-age=300", body)
                }
                _ => html_response(200, render_directory_html(base, &site, &docs, &origin, Some(area))),
            };
        }
    }

    // `/<GX-AREA-NNN>[.md|.json]` (case-insensitive)
    let (raw_code, ext) = split_ext(slug);
    if let Some(spec) = lookup(raw_code) {
        let fmt = ext.unwrap_or_else(|| if wants_json(req) { "json" } else if wants_markdown(req) { "md" } else { "html" });
        return match fmt {
            "md" => text_response(200, "text/markdown; charset=utf-8", "public, max-age=300", spec_markdown(spec, &origin).into_bytes()),
            "json" => text_response(200, "application/json; charset=utf-8", "public, max-age=300", serde_json::to_vec(&spec_json(spec, &origin)).unwrap_or_default()),
            _ => html_response(200, render_single_html(spec, base, &site, &docs, &origin)),
        };
    }

    if ext == Some("json") || wants_json(req) {
        return Response::error(crate::error::ApiErr::not_found("unknown error code"));
    }
    if ext == Some("md") || wants_markdown(req) {
        return text_response(404, "text/plain; charset=utf-8", "no-store", b"unknown error code\n".to_vec());
    }
    let body = format!(
        r#"<h1>Unknown error code</h1><p class="lead">No Glyph error code matches <code>{}</code>. Browse <a href="{base}/">all error codes</a> or read <a href="{base}/llms.txt">llms.txt</a>.</p>"#,
        escape(slug)
    );
    html_response(404, render_shell("Not found", "Unknown Glyph error code.", base, &site, &docs, &format!("{base}/llms.txt"), &render_nav(base, None), &body))
}

fn split_ext(s: &str) -> (&str, Option<&str>) {
    if let Some(stem) = s.strip_suffix(".md") {
        (stem, Some("md"))
    } else if let Some(stem) = s.strip_suffix(".json") {
        (stem, Some("json"))
    } else {
        (s, None)
    }
}

// ---------------------------------------------------------------- MCP server

fn empty(status: u16) -> Response {
    Response { status, headers: vec![("cache-control".into(), "no-store".into())], body: Body::Bytes(Vec::new()) }
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

pub fn mcp_tools() -> Vec<Value> {
    let ro = json!({ "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false });
    vec![
        json!({
            "name": "lookup_error",
            "title": "Look up a Glyph error code",
            "description": "Look up one or more Glyph error codes (e.g. \"GX-PLAY-012\" or \"gx-sync-003\"). Returns what happened, what the user can do, when to open an issue, and direct docs links.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "code": { "type": "string", "description": "Error code in GX-AREA-NNN format (case-insensitive), e.g. \"gx-play-012\"." },
                    "codes": { "type": "array", "items": { "type": "string" }, "description": "Optional list of multiple error codes to look up at once (max 20)." }
                }
            },
            "annotations": ro.clone(),
        }),
        json!({
            "name": "search_errors",
            "title": "Search Glyph error codes",
            "description": "Search Glyph error codes by symptom, keywords, or area (e.g. \"audio output\", \"rate limit\", \"passkey\", \"signature\").",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Keywords or symptom in English, or a partial code." },
                    "area": { "type": "string", "description": "Optional area filter (PLAY, SRC, SRCH, LIB, IMP, SYNC, AUTH, JAM, DEV, DL, UPD, PLG, NET, CFG, FS, MOB, WEB, BRW, MCP, SRV, CMP, RDLP)." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "description": "Maximum number of codes to return (default 8)." }
                },
                "required": ["query"]
            },
            "annotations": ro.clone(),
        }),
        json!({
            "name": "list_error_areas",
            "title": "List Glyph error code areas",
            "description": format!("List all {} Glyph error areas with counts, or pass `area` (e.g. \"PLAY\") to list every error code in that area.", Area::ALL.len()),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "area": { "type": "string", "description": "Optional area code (e.g. PLAY, SYNC, SRV) to list all codes in that area." }
                }
            },
            "annotations": ro,
        }),
    ]
}

fn text_ok(text: String, structured: Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": structured,
        "isError": false
    })
}

fn text_err(msg: &str) -> Value {
    let tagged = glyph_errors::append_code(msg, glyph_errors::codes::GX_MCP_005);
    json!({ "content": [{ "type": "text", "text": tagged }], "isError": true })
}

/// Executes `lookup_error`, `search_errors`, or `list_error_areas` in-process.
/// Also reused by `docs.glyph.my/mcp` and `accounts/mcp.rs`.
pub fn mcp_call_tool(origin: &str, name: &str, args: &Value) -> Option<Value> {
    match name {
        "lookup_error" | "error_lookup" => Some(tool_lookup(origin, args)),
        "search_errors" | "error_search" => Some(tool_search(origin, args)),
        "list_error_areas" => Some(tool_list_areas(origin, args)),
        _ => None,
    }
}

fn tool_lookup(origin: &str, args: &Value) -> Value {
    let mut wanted: Vec<String> = Vec::new();
    if let Some(c) = args.get("code").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        wanted.push(c.to_string());
    }
    if let Some(arr) = args.get("codes").and_then(Value::as_array) {
        for v in arr.iter().take(20) {
            if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if !wanted.iter().any(|x| x.eq_ignore_ascii_case(s)) {
                    wanted.push(s.to_string());
                }
            }
        }
    }
    if wanted.is_empty() {
        return text_err("Provide `code` (e.g. \"GX-PLAY-012\") or `codes` to look up.");
    }
    let mut found_json = Vec::new();
    let mut missing = Vec::new();
    let mut md = String::new();
    for raw in &wanted {
        if let Some(spec) = lookup(raw) {
            if !md.is_empty() {
                md.push_str("\n---\n\n");
            }
            md.push_str(&spec_markdown(spec, origin));
            found_json.push(spec_json(spec, origin));
        } else {
            missing.push(normalize_code(raw).unwrap_or_else(|| raw.clone()));
        }
    }
    if found_json.is_empty() {
        return text_err(&format!("Unknown Glyph error code(s): {}. Use search_errors or list_error_areas.", missing.join(", ")));
    }
    if !missing.is_empty() {
        md.push_str(&format!("\nUnknown codes: {}\n", missing.join(", ")));
    }
    text_ok(md, json!({ "results": found_json, "missing": missing }))
}

fn tool_search(origin: &str, args: &Value) -> Value {
    let query = args.get("query").and_then(Value::as_str).unwrap_or("").trim();
    if query.is_empty() {
        return text_err("Provide a non-empty `query` to search error codes.");
    }
    let area_filter = args
        .get("area")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| Area::from_code_str(&s.to_ascii_uppercase()));
    if let Some(None) = area_filter {
        return text_err("Unknown `area`. Call list_error_areas to see all valid areas.");
    }
    let area_filter = area_filter.flatten();
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, MAX_LIMIT))
        .unwrap_or(DEFAULT_LIMIT);

    let q_lower = query.to_ascii_lowercase();
    let tokens: Vec<&str> = q_lower
        .split(|c: char| !c.is_alphanumeric() && c != '-')
        .filter(|t| t.len() >= 2)
        .collect();

    let mut scored: Vec<(u32, &'static ErrorSpec)> = Vec::new();
    for spec in CATALOG {
        if area_filter.is_some_and(|a| spec.area != a) {
            continue;
        }
        let code_l = spec.code.to_ascii_lowercase();
        let title_l = spec.title.to_ascii_lowercase();
        let what_l = spec.what_happened.to_ascii_lowercase();
        let todo_l = spec.what_to_do.to_ascii_lowercase();
        let area_l = spec.area.as_str().to_ascii_lowercase();

        let mut score = 0u32;
        if code_l == q_lower {
            score += 100;
        } else if code_l.contains(&q_lower) {
            score += 40;
        }
        if title_l.contains(&q_lower) {
            score += 25;
        }
        if what_l.contains(&q_lower) || todo_l.contains(&q_lower) {
            score += 12;
        }
        for tok in &tokens {
            if code_l.contains(tok) { score += 15; }
            if area_l == *tok { score += 10; }
            if title_l.contains(tok) { score += 8; }
            if what_l.contains(tok) { score += 4; }
            if todo_l.contains(tok) { score += 3; }
        }
        if score > 0 {
            scored.push((score, spec));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.code.cmp(b.1.code)));
    scored.truncate(limit);

    if scored.is_empty() {
        return text_ok(
            format!("No Glyph error codes matched \"{query}\"."),
            json!({ "query": query, "results": [] }),
        );
    }
    let mut md = format!("Matching Glyph error codes for \"{query}\":\n\n");
    let mut out_json = Vec::new();
    for (_, spec) in &scored {
        let lower = display_code(spec.code);
        md.push_str(&format!(
            "- **{}** (`{}`): {} - {} ({}/{})\n",
            spec.code, lower, spec.title, spec.what_happened, origin, lower
        ));
        out_json.push(spec_json(spec, origin));
    }
    text_ok(md, json!({ "query": query, "results": out_json }))
}

fn tool_list_areas(origin: &str, args: &Value) -> Value {
    if let Some(raw_area) = args.get("area").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        let Some(area) = Area::from_code_str(&raw_area.to_ascii_uppercase()) else {
            return text_err(&format!("Unknown `area`. Omit `area` to list all {} valid areas.", Area::ALL.len()));
        };
        let codes: Vec<Value> = CATALOG.iter().filter(|s| s.area == area).map(|s| spec_json(s, origin)).collect();
        return text_ok(
            area_markdown(area, origin),
            json!({ "area": area.as_str(), "name": area.name(), "description": area.description(), "codes": codes }),
        );
    }
    let mut md = format!("Glyph error code areas ({} codes across {} areas):\n\n", CATALOG.len(), Area::ALL.len());
    let mut areas_json = Vec::new();
    for area in Area::ALL {
        let count = CATALOG.iter().filter(|s| s.area == *area).count();
        let slug = area.as_str().to_ascii_lowercase();
        md.push_str(&format!(
            "- **{}** - {} ({} codes): {} ({}/area/{}.md)\n",
            area.as_str(), area.name(), count, area.description(), origin, slug
        ));
        areas_json.push(json!({
            "id": area.as_str(),
            "name": area.name(),
            "description": area.description(),
            "count": count,
            "url": format!("{origin}/area/{slug}"),
            "markdown_url": format!("{origin}/area/{slug}.md"),
        }));
    }
    text_ok(md, json!({ "total": CATALOG.len(), "areas": areas_json }))
}

fn mcp_answer(origin: &str, msg: &Value) -> Option<Value> {
    let id = msg.get("id").filter(|v| !v.is_null()).cloned()?;
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        return Some(rpc_error(id, -32600, "invalid request: no method"));
    };
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
    let result = match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
            let version = PROTOCOLS.iter().find(|v| **v == asked).copied().unwrap_or(PROTOCOLS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "glyph-errors", "title": "Glyph error codes", "version": env!("CARGO_PKG_VERSION") },
                "instructions": MCP_INSTRUCTIONS,
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": mcp_tools() }),
        "resources/list" => json!({ "resources": [] }),
        "resources/templates/list" => json!({ "resourceTemplates": [] }),
        "prompts/list" => json!({ "prompts": [] }),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match mcp_call_tool(origin, name, &args) {
                Some(r) => r,
                None => return Some(rpc_error(id, -32602, &format!("unknown tool: {name}"))),
            }
        }
        _ => return Some(rpc_error(id, -32601, &format!("method not found: {method}"))),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

pub fn handle_mcp(req: &Request) -> Response {
    match req.method {
        Method::Post => {}
        Method::Options => {
            let mut r = with_cors(empty(204));
            r.headers.push(("access-control-allow-methods".into(), "POST, OPTIONS".into()));
            r.headers.push(("access-control-allow-headers".into(), "content-type, accept, mcp-protocol-version, mcp-session-id, authorization".into()));
            r.headers.push(("access-control-max-age".into(), "86400".into()));
            return r;
        }
        _ => {
            let mut r = with_cors(empty(405));
            r.headers.push(("allow".into(), "POST, OPTIONS".into()));
            return r;
        }
    }
    let msg: Value = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(_) => return with_cors(Response::json(400, &rpc_error(Value::Null, -32700, "parse error: the body is not JSON"))),
    };
    let origin = if is_errors_host(req) {
        crate::site::origin(req)
    } else {
        format!("{}/errors", crate::site::origin(req))
    };
    let answer = match msg {
        Value::Array(items) => {
            let out: Vec<Value> = items.iter().take(20).filter_map(|m| mcp_answer(&origin, m)).collect();
            (!out.is_empty()).then(|| Value::Array(out))
        }
        m => mcp_answer(&origin, &m),
    };
    match answer {
        Some(a) => with_cors(Response::json(200, &a)),
        None => with_cors(empty(202)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(host: &str, path: &str, accept: Option<&str>) -> Request {
        let mut h = vec![("host".into(), host.into())];
        if let Some(a) = accept {
            h.push(("accept".into(), a.into()));
        }
        Request::new(Method::Get, path, h, vec![], Some("127.0.0.1".into()))
    }

    #[test]
    fn errors_host_serves_html_markdown_json_and_llms_txt() {
        let r_html = handle(&get("errors.glyph.my", "/", Some("text/html")));
        assert_eq!(r_html.status, 200);
        assert!(String::from_utf8_lossy(r_html.bytes().unwrap()).contains("gx-play-012"));

        let r_llms = handle(&get("errors.glyph.my", "/llms.txt", None));
        assert_eq!(r_llms.status, 200);
        let llms = String::from_utf8_lossy(r_llms.bytes().unwrap());
        assert!(llms.contains("https://errors.glyph.my/mcp") && llms.contains("/area/play.md"));

        let r_md = handle(&get("errors.glyph.my", "/gx-play-012.md", None));
        assert_eq!(r_md.status, 200);
        assert!(String::from_utf8_lossy(r_md.bytes().unwrap()).contains("# GX-PLAY-012"));

        let r_json = handle(&get("errors.glyph.my", "/GX-SYNC-002.json", None));
        assert_eq!(r_json.status, 200);
        let v: Value = serde_json::from_slice(r_json.bytes().unwrap()).unwrap();
        assert_eq!(v["code"], "GX-SYNC-002");

        // Content negotiation on bare code path
        let r_neg = handle(&get("errors.glyph.my", "/gx-play-012", Some("text/markdown")));
        assert_eq!(r_neg.status, 200);
        assert!(r_neg.headers.iter().any(|(k, v)| k == "content-type" && v.starts_with("text/markdown")));

        let r_redir = handle(&get("glyph.my", "/errors", None));
        assert_eq!(r_redir.status, 301);
        assert!(r_redir.headers.iter().any(|(k, v)| k == "location" && v == "https://errors.glyph.my"));

        let r_redir_code = handle(&get("glyph.my", "/errors/gx-brw-001", None));
        assert_eq!(r_redir_code.status, 301);
        assert!(r_redir_code.headers.iter().any(|(k, v)| k == "location" && v == "https://errors.glyph.my/gx-brw-001"));

        let r_local = handle(&get("localhost:8080", "/errors/gx-brw-003.json", None));
        assert_eq!(r_local.status, 200);
        let v: Value = serde_json::from_slice(r_local.bytes().unwrap()).unwrap();
        assert_eq!(v["code"], "GX-BRW-003");
        assert_eq!(v["area"], "BRW");
        assert_eq!(v["related_doc_url"], "https://docs.glyph.my/browser/troubleshooting");
    }

    #[test]
    fn errors_mcp_answers_initialize_list_lookup_and_search() {
        let post = |body: Value| {
            Request::new(
                Method::Post,
                "/mcp",
                vec![("host".into(), "errors.glyph.my".into())],
                serde_json::to_vec(&body).unwrap(),
                Some("127.0.0.1".into()),
            )
        };
        let init = handle_mcp(&post(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}})));
        assert_eq!(init.status, 200);
        let iv: Value = serde_json::from_slice(init.bytes().unwrap()).unwrap();
        assert_eq!(iv["result"]["serverInfo"]["name"], "glyph-errors");

        let lookup_res = handle_mcp(&post(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"lookup_error","arguments":{"code":"gx-play-012"}}})));
        let lv: Value = serde_json::from_slice(lookup_res.bytes().unwrap()).unwrap();
        assert_eq!(lv["result"]["isError"], false);
        assert_eq!(lv["result"]["structuredContent"]["results"][0]["code"], "GX-PLAY-012");

        let search_res = handle_mcp(&post(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"search_errors","arguments":{"query":"checksum","area":"UPD"}}})));
        let sv: Value = serde_json::from_slice(search_res.bytes().unwrap()).unwrap();
        assert_eq!(sv["result"]["isError"], false);
        assert!(sv["result"]["structuredContent"]["results"].as_array().unwrap().iter().any(|r| r["code"] == "GX-UPD-008"));

        let brw_res = handle_mcp(&post(json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"list_error_areas","arguments":{"area":"BRW"}}})));
        let bv: Value = serde_json::from_slice(brw_res.bytes().unwrap()).unwrap();
        assert_eq!(bv["result"]["isError"], false);
        assert_eq!(bv["result"]["structuredContent"]["area"], "BRW");
        assert!(bv["result"]["structuredContent"]["codes"].as_array().unwrap().len() >= 6);
    }
}
