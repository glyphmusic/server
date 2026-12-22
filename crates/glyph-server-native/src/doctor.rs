//! `glyph doctor`: checks everything a working server needs and says
//! in plain words what to do about each problem.

use crate::platform::ReqwestClient;
use crate::settings::{self, Settings};
use crate::ui;
use anstream::println;
use glyph_server_core::admin::auth;
use glyph_server_core::Config;

#[derive(serde::Serialize)]
struct Check {
    section: &'static str,
    status: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix: Option<String>,
}

struct Report {
    section: &'static str,
    checks: Vec<Check>,
}

impl Report {
    fn ok(&mut self, message: impl Into<String>) {
        self.checks.push(Check {
            section: self.section,
            status: "ok",
            message: message.into(),
            fix: None,
        });
    }
    fn warn(&mut self, message: impl Into<String>, fix: impl Into<String>) {
        self.checks.push(Check {
            section: self.section,
            status: "warning",
            message: message.into(),
            fix: Some(fix.into()),
        });
    }
    fn fail(&mut self, message: impl Into<String>, fix: impl Into<String>) {
        self.checks.push(Check {
            section: self.section,
            status: "failed",
            message: message.into(),
            fix: Some(fix.into()),
        });
    }

    fn finish(self, offline: bool, json: bool) -> bool {
        let failures = self.checks.iter().filter(|c| c.status == "failed").count();
        let warnings = self.checks.iter().filter(|c| c.status == "warning").count();
        let ok = failures == 0;
        if json {
            println!(
                "{}",
                serde_json::json!({
                    "ok": ok, "offline": offline, "version": env!("CARGO_PKG_VERSION"),
                    "failures": failures, "warnings": warnings, "checks": self.checks,
                })
            );
        } else {
            println!("{}\n", ui::title(format!("glyph {} doctor{}", env!("CARGO_PKG_VERSION"), if offline { " (offline)" } else { "" })));
            let width = self.checks.iter().map(|c| c.section.len()).max().unwrap_or_default();
            for c in self.checks {
                // Only the status word is loud, and passing rows step back.
                let (status, message) = match c.status {
                    "ok" => (ui::good("ok  "), ui::muted(c.message)),
                    "warning" => (ui::warn("warn"), c.message),
                    _ => (ui::bad("fail"), c.message),
                };
                println!("  {status}  {:width$}  {message}", c.section);
                if let Some(fix) = c.fix {
                    println!("        {:width$}  {}", "", ui::hint(&fix));
                }
            }
            let count = |n: usize, word: &str| format!("{n} {word}{}", if n == 1 { "" } else { "s" });
            println!("\n{}", match (failures, warnings) {
                (0, 0) => ui::good("No problems found."),
                (0, w) => ui::warn(format!("No problems found, {}.", count(w, "warning"))),
                (f, 0) => ui::bad(format!("{} found.", count(f, "problem"))),
                (f, w) => ui::bad(format!("{} found, {}.", count(f, "problem"), count(w, "warning"))),
            });
        }
        ok
    }
}

async fn yt_version(configured: Option<&str>) -> Option<(&str, String)> {
    let names = configured.into_iter().chain(crate::platform::YTDLP_NAMES);
    for name in names.filter(|s| !s.trim().is_empty()) {
        if let Some(version) = crate::diagnostics::tool_version(name, false).await {
            return Some((name, version));
        }
    }
    None
}

/// Returns true when nothing failed.
pub async fn run(s: &Settings, offline: bool, json: bool) -> bool {
    let mut r = Report {
        section: "Config",
        checks: Vec::new(),
    };
    let busy = ui::busy("Checking");
    if s.config_path.exists() {
        r.ok(format!("{} found", s.config_path.display()));
        if settings::is_world_readable(&s.config_path) {
            r.warn(
                "the config file is readable by other users (it may contain keys)",
                "run `glyph setup --force` or restrict the file permissions",
            );
        }
    } else {
        r.warn(
            format!("no {} (running with defaults)", s.config_path.display()),
            "run `glyph setup`",
        );
    }

    // Collect independent probes concurrently, render them in a stable order.
    let port = s.bind.rsplit(':').next().unwrap_or("8787");
    let local = async {
        if std::net::TcpListener::bind(&s.bind).is_ok() {
            return None;
        }
        Some(crate::management::health(&format!("http://127.0.0.1:{port}")).await)
    };
    let public = async {
        if offline {
            return None;
        }
        Some(crate::management::health(s.public_url.as_deref()?).await)
    };
    let providers = async {
        if offline {
            return Vec::new();
        }
        let http = ReqwestClient::new();
        crate::setup::check_keys(&http, &s.secrets).await
    };
    let updates = async {
        if offline {
            None
        } else {
            Some(crate::update::check_info(&s.update_repo).await)
        }
    };
    let (keys, yt, local, public, updates) =
        tokio::join!(providers, yt_version(s.ytdlp_path.as_deref()), local, public, updates);

    r.section = "Sources";
    let config = Config::new(s.secrets.clone());
    let enabled = config.enabled_providers();
    r.ok(format!(
        "{} on: {}",
        enabled.len(),
        enabled.iter().map(|p| p.display_name()).collect::<Vec<_>>().join(", ")
    ));
    for (id, o) in keys {
        if o.ok {
            r.ok(format!("{} key works", id.display_name()));
        } else {
            r.fail(
                format!("{} key: {}", id.display_name(), o.message),
                format!(
                    "fix it with `glyph keys set` or edit {}",
                    s.config_path.display()
                ),
            );
        }
    }

    r.section = "yt-dlp";
    match yt {
        Some((bin, v)) => r.ok(format!(
            "{bin} {v} ({})",
            if s.proxy_audio { "search + audio" } else { "search only" }
        )),
        None => r.warn(
            match &s.ytdlp_path {
                Some(p) => format!("{p} does not work, so YouTube search is off"),
                None => "not installed, so YouTube search is off".to_string(),
            },
            "install yt-dlp (https://github.com/yt-dlp/yt-dlp) or set ytdlp_path in server.toml",
        ),
    }

    r.section = "Audio";
    if s.proxy_audio {
        r.ok("audio is streamed through this server (/v1/audio/...)");
    } else {
        r.warn(
            "proxy_audio is off: clients fetch provider URLs directly",
            "set proxy_audio = true in server.toml (needed for YouTube, yt-dlp runs here)",
        );
    }

    r.section = "Admin API";
    match &s.admin_password_hash {
        None => r.warn(
            "off (no admin password)",
            "run `glyph setup` to set one, then sign in with `glyph login <url>`",
        ),
        Some(h) if auth::is_valid_hash(h) => r.ok("on"),
        Some(_) => r.fail(
            "admin password hash is invalid, the admin API stays off",
            "run `glyph hash-password` and paste the result into server.toml",
        ),
    }

    r.section = "Network";
    match local {
        None => r.warn(
            format!("nothing is listening on {} yet", s.bind),
            "start it with `glyph serve` or `glyph service install`",
        ),
        Some(Ok(h)) => r.ok(format!("server {} is running on {}", h.server_version, s.bind)),
        Some(Err(_)) if s.tls.is_some() => r.ok(format!("{} is in use (HTTPS configured)", s.bind)),
        Some(Err(_)) => r.fail(
            format!("{} is in use, but the local health check failed", s.bind),
            "check the listening address or pick another port with --bind",
        ),
    }
    match (&s.public_url, public) {
        (None, _) if !offline => r.warn(
            "no public URL set, so I cannot check reachability from outside",
            "set public_url in server.toml (e.g. https://glyph.example.com)",
        ),
        (Some(u), Some(result)) => match result {
            Ok(h) if h.protocol_version == glyph_protocol::PROTOCOL_VERSION => {
                r.ok(format!("{u} answers (protocol v{})", h.protocol_version))
            }
            Ok(h) => r.fail(
                format!(
                    "{u} speaks protocol v{} but this build speaks v{}",
                    h.protocol_version,
                    glyph_protocol::PROTOCOL_VERSION
                ),
                "update the server: `glyph update`",
            ),
            Err(e) => r.fail(
                format!("{u} is not reachable: {e}"),
                "check DNS, the tunnel / reverse proxy, or port forwarding",
            ),
        },
        _ => {}
    }

    if let Some(result) = updates {
        r.section = "Updates";
        match result {
            Ok(i) if i.update_available => r.warn(i.message, "run `glyph update`"),
            Ok(i) => r.ok(i.message),
            Err(e) => r.warn(
                format!("could not check for updates: {e}"),
                "check the internet connection",
            ),
        }
    }
    drop(busy);
    r.finish(offline, json)
}
