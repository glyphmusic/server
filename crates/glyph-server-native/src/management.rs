use crate::{diagnostics, remote, settings::Settings, ui, update};
use anstream::println;
use crate::{
    exit::{self, CliError},
    remote::{emit, Opts},
};
use clap::ValueEnum;
use glyph_server_core::admin::types::{
    CompanionStatus, MaintenanceResponse, StatusResponse, UpdateApplyResponse, UpdateInfo,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Component {
    Cli,
    Server,
    #[value(alias = "companoin")]
    Companion,
    #[value(name = "r-dlp", alias = "rdlp")]
    Rdlp,
    All,
}
pub(crate) async fn health(base: &str) -> Result<glyph_protocol::HealthResponse, String> {
    let builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none());
    let client = if base.starts_with("http://127.0.0.1:") {
        builder.no_proxy()
    } else {
        builder
    }
    .build()
    .map_err(|e| e.to_string())?;
    let response = client
        .get(format!("{}/v1/health", base.trim_end_matches('/')))
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    if !response.status().is_success() {
        return Err(format!("server health HTTP {}", response.status().as_u16()));
    }
    response
        .json()
        .await
        .map_err(|_| "server returned invalid health data".into())
}

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn print_version(o: Opts) {
    emit(o, &serde_json::json!({"cli":VERSION, "target":update::TARGET}), || {
        println!("{} {}", ui::title(format!("Glyph CLI {VERSION}")), ui::muted(format!("({})", update::TARGET)));
    });
}

#[derive(serde::Serialize)]
struct Tools {
    status: CompanionStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    companion_update: Option<MaintenanceResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    r_dlp_update: Option<MaintenanceResponse>,
}

fn select_local_rdlp(s: &Settings) {
    if let Some(path) = s.rdlp_path.as_deref().filter(|v| !v.trim().is_empty()) {
        crate::ytdlp_pool::init_rdlp(Some(path));
    }
}

async fn inspect_tools(s: &Settings, base: Option<&str>, check: bool, rdlp_only: bool) -> Result<Tools, CliError> {
    if let Some(base) = base {
        let client = remote::Client::connect(Some(base.into())).await?;
        let status: CompanionStatus = client.get("companion/status").await?;
        let client = &client;
        let probe = |path, enabled| async move {
            if enabled {
                client.post(path, &serde_json::json!({})).await.map(Some)
            } else {
                Ok(None)
            }
        };
        let (companion_update, r_dlp_update) = tokio::try_join!(
            probe("companion/update/check", check && !rdlp_only),
            probe("companion/r-dlp/check", check && status.r_dlp.available),
        )?;
        Ok(Tools {
            status,
            companion_update,
            r_dlp_update,
        })
    } else {
        select_local_rdlp(s);
        let status = diagnostics::snapshot(s).await;
        let r_dlp_update = if check && status.r_dlp.available {
            Some(diagnostics::maintenance(&s.update_repo, true, false).await?)
        } else {
            None
        };
        Ok(Tools {
            status,
            companion_update: None,
            r_dlp_update,
        })
    }
}

pub async fn inspect(
    s: &Settings,
    component: Component,
    explicit: Option<String>,
    local: bool,
    check: bool,
    o: Opts,
) -> Result<(), CliError> {
    let base = if local || component == Component::Cli {
        None
    } else {
        remote::selected_server(explicit)?
    };
    if component == Component::Server && base.is_none() {
        return Err(CliError::new(exit::NOT_LOGGED_IN, "no server selected")
            .hint("Run `glyph login <url>` or pass --server <url>."));
    }
    let cli = matches!(component, Component::Cli | Component::All);
    let server = matches!(component, Component::Server | Component::All) && base.is_some();
    let rdlp_only = component == Component::Rdlp;
    let tools = matches!(component, Component::Companion | Component::Rdlp | Component::All);
    let busy = ui::busy("Checking");
    // CLI and server share a release. Only the companion branch needs a login.
    let (release, health, tools) = tokio::join!(
        async {
            if check && (cli || server) {
                Some(update::release_version(&s.update_repo).await)
            } else {
                None
            }
        },
        async {
            if server {
                Some(health(base.as_deref().unwrap()).await)
            } else {
                None
            }
        },
        async {
            if tools {
                Some(inspect_tools(s, base.as_deref(), check, rdlp_only).await)
            } else {
                None
            }
        },
    );
    drop(busy);
    let health = health
        .transpose()
        .map_err(|msg| CliError::new(exit::UNREACHABLE, msg))?;
    let tools = tools.transpose()?;
    let release = release.transpose()?;
    let compare = |version: &str| {
        release
            .as_ref()
            .map(|v| update::compare_version(&s.update_repo, version, v))
            .transpose()
    };
    let cli_update = if cli { compare(VERSION)? } else { None };
    let server_update = match &health {
        Some(h) => compare(&h.server_version)?,
        None => None,
    };
    let problem = match &tools {
        Some(t) if rdlp_only && !t.status.r_dlp.available => {
            Some("r-dlp unavailable, install it or set GLYPH_RDLP_PATH")
        }
        Some(t) if !rdlp_only && check && !t.status.ready => {
            Some("companion not ready, check its token, enabled state, yt-dlp, r-dlp and FFmpeg")
        }
        _ => None,
    };
    if o.json {
        let mut report = serde_json::json!({"ok":problem.is_none(), "server":base});
        if cli {
            report["cli"] = VERSION.into();
            report["target"] = update::TARGET.into();
        }
        if let Some(h) = health {
            report["health"] = serde_json::json!(h);
        }
        if let Some(info) = cli_update {
            report["cli_update"] = serde_json::json!(info);
        }
        if let Some(info) = server_update {
            report["server_update"] = serde_json::json!(info);
        }
        if let Some(t) = tools {
            report["tools"] = serde_json::json!(t);
        }
        if let Some(msg) = problem {
            report["error"] = serde_json::json!({"code":exit::GENERAL, "kind":"error", "message":msg, "hint":null});
        }
        println!("{report}");
        if problem.is_some() {
            std::process::exit(exit::GENERAL);
        }
    } else {
        if cli {
            print_version(o);
        }
        if let Some(info) = cli_update {
            println!("  {}", update_text(info.update_available, &info.message));
        }
        if let (Some(base), Some(h)) = (&base, health) {
            println!("{} {}", ui::title(format!("Server {}", h.server_version)), ui::muted(format!("({base})")));
            ui::fields([
                ("Protocol", h.protocol_version.to_string()),
                ("Accounts required", ui::yes_no(h.account_required)),
            ]);
        }
        if let Some(info) = server_update {
            println!("  {}", update_text(info.update_available, &info.message));
        }
        if let Some(t) = tools {
            let place = if base.is_none() { "(on this machine, use --server <url> for a remote one)" } else { "(remote)" };
            println!("{} {}", ui::title(if rdlp_only { "Tools" } else { "Companion" }), ui::muted(place));
            if rdlp_only {
                ui::fields([("r-dlp", t.status.r_dlp.version.clone().unwrap_or_else(|| ui::warn("not installed")))]);
            } else {
                diagnostics::print(&t.status);
            }
            for (name, info) in [("Companion", t.companion_update), ("r-dlp", t.r_dlp_update)] {
                if let Some(info) = info {
                    println!("  {} {}", ui::muted(format!("{name} update:")), info.message);
                }
            }
        }
        if let Some(msg) = problem {
            return Err(msg.into());
        }
    }
    Ok(())
}

/// Yellow while an update waits, quiet when everything is current.
fn update_text(available: bool, message: &str) -> String {
    if available { ui::warn(message) } else { ui::muted(message) }
}

pub async fn upgrade(
    s: &Settings,
    component: Component,
    server: Option<String>,
    local: bool,
    check: bool,
    o: Opts,
) -> Result<(), CliError> {
    match component {
        Component::Cli if check => {
            let busy = ui::busy("Looking for an update");
            let info = update::check_info(&s.update_repo).await?;
            drop(busy);
            emit(o, &info, || {
                println!("{}", update_text(info.update_available, &info.message));
                if info.update_available { println!("{}", ui::hint("Run `glyph update` to install it.")); }
            });
        }
        Component::Cli => {
            let busy = ui::busy("Updating");
            let result = update::apply(&s.update_repo).await?;
            drop(busy);
            emit(o, &result, || println!("{}", ui::good(&result.message)));
        }
        Component::Server => {
            let client = remote::Client::connect(server).await?;
            let status: StatusResponse = client.get("status").await?;
            if check {
                let info: UpdateInfo = if status.platform == "worker" {
                    update::check_component(&s.update_repo, &status.server_version).await?
                } else {
                    client.post("update/check", &serde_json::json!({})).await?
                };
                emit(o, &info, || println!("{}", update_text(info.update_available, &info.message)));
            } else if status.platform == "worker" {
                return Err("Cloudflare Worker: use `glyph update server --worker-config /path/to/wrangler.json` (requires Cloudflare login)".into());
            } else {
                let result: UpdateApplyResponse = client.post("update/apply", &serde_json::json!({})).await?;
                emit(o, &result, || {
                    println!("{}", ui::good(&result.message));
                    if result.restart_required { println!("{}", ui::hint("Restart it, then check with `glyph version server`.")); }
                });
            }
        }
        Component::Companion | Component::Rdlp => {
            let selected = if local { None } else { remote::selected_server(server)? };
            let rdlp = component == Component::Rdlp;
            let result = if let Some(base) = selected {
                let target = if rdlp { "r-dlp" } else { "update" };
                let action = if check { "check" } else { "apply" };
                remote::Client::connect(Some(base)).await?.post::<_, MaintenanceResponse>(
                    &format!("companion/{target}/{action}"), &serde_json::json!({})).await?
            } else {
                if rdlp { select_local_rdlp(s); }
                let _busy = ui::busy(if check { "Looking for an update" } else { "Updating" });
                diagnostics::maintenance(&s.update_repo, rdlp, !check).await?
            };
            emit(o, &result, || {
                println!("{}", result.message);
                if result.restart_required { println!("{}", ui::hint("Restart the companion, then check with `glyph check companion`.")); }
            });
        }
        Component::All => return Err(CliError::new(exit::USAGE, "choose one update target (cli, server, companion or r-dlp). Use `glyph check all` to inspect all components.")),
    }
    Ok(())
}
