//! `glyph remote …`: manage a running server (on this machine or
//! anywhere) through its admin API with the admin password.
//!
//! `remote login` exchanges the password for a token pair; only the refresh
//! token is kept, in the OS keychain (Windows Credential Manager, macOS
//! Keychain, Secret Service on Linux). Where no keychain exists it falls back
//! to a file readable only by the current user. The password itself is never
//! stored. Each command gets a fresh 15-minute access token.
//!
//! Every read prints text, or JSON with `--json`. Changes that affect every
//! user of a server ask first on a terminal (`--yes` skips the question,
//! `--dry-run` only shows what would change).

use crate::exit::{self, CliError};
use clap::{Args, Subcommand};
use glyph_server_core::admin::types::*;
use glyph_server_core::bans::{Ban, BanKind};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::PathBuf;

const KEYRING_SERVICE: &str = "glyph-server-remote";

#[derive(Debug, Args)]
pub struct RemoteArgs {
    /// Server to talk to (default: the one from `remote use` / the last `remote login`)
    #[arg(long, global = true)]
    pub server: Option<String>,
    #[command(subcommand)]
    pub cmd: RemoteCmd,
}

/// Global flags of the CLI that change how a command runs.
#[derive(Debug, Clone, Copy, Default)]
pub struct Opts {
    /// Machine-readable output.
    pub json: bool,
    /// Do not ask before changes.
    pub yes: bool,
    /// Show what would change, change nothing.
    pub dry_run: bool,
}

#[derive(Debug, Subcommand)]
pub enum RemoteCmd {
    /// Log in with the admin password (asked for, or --password-stdin)
    Login(LoginArgs),
    /// Forget the stored login for this server
    Logout,
    /// Servers you are logged in to (* = default)
    List,
    /// Make a logged-in server the default for every `remote` command
    Use { url: String },
    /// Version, uptime, sources and limits
    Status,
    /// Accounts, active users, bans and cache of the server
    Stats,
    /// Show, set or test API keys
    Keys {
        #[command(subcommand)]
        cmd: Option<KeysCmd>,
    },
    /// Cache statistics or clear the cache
    Cache {
        #[command(subcommand)]
        cmd: Option<CacheCmd>,
    },
    /// Show or change rate limits
    Limits {
        /// Require a signed-in account for API and media access (true/false)
        #[arg(long)]
        require_account: Option<bool>,
        /// Requests per minute per client
        #[arg(long)]
        rate: Option<u32>,
        /// YouTube API units per day
        #[arg(long)]
        youtube_budget: Option<u64>,
        /// YouTube songs per account (or address, for guests) and day; 0 = no limit
        #[arg(long)]
        youtube_per_day: Option<u32>,
        /// YouTube audio and downloads only for signed-in accounts (true/false; Worker)
        #[arg(long)]
        youtube_require_account: Option<bool>,
        /// Max pages per playlist import
        #[arg(long)]
        import_pages: Option<u32>,
        /// Maximum songs per playlist (1-50000)
        #[arg(long)]
        playlist_max_tracks: Option<usize>,
        /// Days companion audio stays in R2 (Worker)
        #[arg(long)]
        audio_days: Option<u32>,
        /// Cloudflare plan: auto (daily self check), free or paid (Worker)
        #[arg(long, value_parser = ["auto", "free", "paid"])]
        cloudflare_plan: Option<String>,
        /// Total R2 storage ceiling in GB (Worker)
        #[arg(long = "r2-max-gb", visible_alias = "audio-max-gb")]
        audio_max_gb: Option<u32>,
        /// Independent D1 database ceiling in MB (Worker)
        #[arg(long)]
        d1_max_mb: Option<u32>,
        /// Space one account may use in MB (synced data and pictures)
        #[arg(long)]
        account_max_mb: Option<u32>,
        /// Maximum total accounts allowed on this server; 0 = no limit
        #[arg(long)]
        max_accounts: Option<u32>,
        /// Oldest Glyph app version still accepted (e.g. 0.13.0), or `none` for every version
        #[arg(long)]
        min_app_version: Option<String>,
        /// App release the Stable update channel offers (e.g. 0.12.10), or `none` to let GitHub decide
        #[arg(long)]
        stable_version: Option<String>,
        /// App release the Latest update channel offers, or `none` for the newest
        #[arg(long)]
        latest_version: Option<String>,
    },
    /// Same as `glyph companion on|off|status --server <url>` (kept for scripts)
    #[command(hide = true)]
    Companion {
        #[command(subcommand)]
        cmd: Option<SwitchCmd>,
    },
    /// Let AI assistants (MCP) control signed-in apps through this server; no argument shows it
    Mcp {
        #[command(subcommand)]
        cmd: Option<SwitchCmd>,
    },
    /// List, inspect and manage accounts, including permanent deletion
    Accounts {
        #[command(subcommand)]
        cmd: Option<AccountsCmd>,
    },
    /// Ban an account, a device, an IP address or range, hardware or an install
    Ban {
        #[command(subcommand)]
        cmd: BanCmd,
    },
    /// Lift bans: a ban id, @handle (its account and everything banned with it), IP/CIDR or hash
    Unban { target: String },
    /// Recent server log lines
    Logs(LogArgs),
    /// Check for or install a server update
    Update {
        /// Install it (the server restarts itself if it can)
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Debug, Args)]
pub struct LoginArgs {
    /// Server address, e.g. glyph.example.com or http://127.0.0.1:8787
    url: String,
    /// Read the password from standard input (scripts)
    #[arg(long)]
    password_stdin: bool,
}

#[derive(Debug, Args)]
pub struct LogArgs {
    /// Number of lines (1-1000)
    #[arg(short = 'n', long, default_value_t = 100)]
    lines: usize,
    /// Keep printing new lines
    #[arg(short, long)]
    follow: bool,
}

#[derive(Debug, Subcommand)]
pub enum KeysCmd {
    /// List keys (masked)
    List,
    /// Set a key, e.g. `keys set youtube_api_key` (the value is asked for hidden)
    Set {
        name: String,
        /// Value (avoid: it ends up in your shell history)
        value: Option<String>,
    },
    /// Remove a key
    Unset { name: String },
    /// Test the stored keys of a source, e.g. `keys test youtube`
    Test { provider: String },
}

#[derive(Debug, Subcommand)]
pub enum AccountsCmd {
    /// List accounts on the server (handle, devices, sync size, last seen, ban state)
    List {
        /// Only show handles containing this text
        #[arg(long, short = 'q')]
        search: Option<String>,
        /// Accounts per page (1-500, default 100 or 500 with --all)
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=500))]
        limit: Option<u32>,
        /// Skip this many accounts (for paging)
        #[arg(long, default_value_t = 0)]
        offset: u32,
        /// Fetch all matching pages, starting at the requested offset
        #[arg(long)]
        all: bool,
    },
    /// Show or change the device limit for accounts without their own
    DefaultLimit {
        /// New default (1-100)
        limit: Option<u8>,
    },
    /// Show or change the maximum total accounts allowed on this server (0 = no limit)
    MaxAccounts {
        /// New cap (0 = no limit, up to 1000000)
        limit: Option<u32>,
    },
    /// Show or change the storage limit per account in MB (1-10000)
    StorageLimit {
        /// New storage limit per account in MB (1-10000)
        mb: Option<u32>,
    },
    /// Show storage, followers, badges, device limits and signed-in devices
    Show {
        #[arg(value_parser = parse_handle)]
        handle: String,
    },
    /// Permanently delete an account and its data (server owner only)
    ///
    /// Start with --dry-run to check the server, account, devices and follows.
    /// Type the handle to confirm. Scripts and --json require --yes to delete.
    Delete {
        /// Exact account handle, with or without @
        #[arg(value_parser = parse_handle)]
        handle: String,
    },
    /// Give one account its own device limit, or `default` to drop it
    Limit {
        #[arg(value_parser = parse_handle)]
        handle: String,
        /// Number (1-100) or `default`
        limit: String,
    },
    /// Sign out one device of an account (its id from `accounts show`), or all of them
    Revoke {
        #[arg(value_parser = parse_handle)]
        handle: String,
        /// Device id; leave out to sign out every device
        device: Option<String>,
    },
    /// Let an account use the admin dashboard in the app (`--off` takes it away)
    Admin {
        #[arg(value_parser = parse_handle)]
        handle: String,
        /// Take the admin role away instead
        #[arg(long)]
        off: bool,
    },
    /// Remove an account's profile picture and/or banner (default: both)
    ResetProfile {
        #[arg(value_parser = parse_handle)]
        handle: String,
        /// Only reset the profile picture
        #[arg(long)]
        avatar: bool,
        /// Only reset the banner
        #[arg(long)]
        banner: bool,
    },
    /// Set the badges shown on an account's profile (team, plugin, supporter, bugcatcher or any id from the badge list; none = remove all)
    Badges {
        #[arg(value_parser = parse_handle)]
        handle: String,
        badges: Vec<String>,
    },
}

#[derive(Debug, Args)]
pub struct BanOpts {
    /// Note for yourself (never shown to the banned user)
    #[arg(long)]
    reason: Option<String>,
    /// Lift the ban after this many days (default: until `glyph remote unban`)
    #[arg(long)]
    days: Option<u32>,
}

#[derive(Debug, Subcommand)]
pub enum BanCmd {
    /// Every ban in force
    List,
    /// An account, plus the last IP and the hardware of each of its devices
    Account {
        #[arg(value_parser = parse_handle)]
        handle: String,
        /// Do not ban the addresses its devices used
        #[arg(long)]
        no_ip: bool,
        /// Do not ban the hardware of its devices
        #[arg(long)]
        no_hardware: bool,
        #[command(flatten)]
        opts: BanOpts,
    },
    /// One device of an account: its hardware and last IP (id from `accounts show`)
    Device {
        #[arg(value_parser = parse_handle)]
        handle: String,
        device: String,
        #[command(flatten)]
        opts: BanOpts,
    },
    /// An IP address or CIDR range, e.g. 203.0.113.7 or 203.0.113.0/24
    Ip {
        address: String,
        #[command(flatten)]
        opts: BanOpts,
    },
    /// A hardware hash (from `accounts show`); survives reinstalling the app
    Hardware {
        hash: String,
        #[command(flatten)]
        opts: BanOpts,
    },
    /// An app installation id
    Install {
        id: String,
        #[command(flatten)]
        opts: BanOpts,
    },
}

#[derive(Debug, Clone, Copy, Subcommand)]
pub enum SwitchCmd {
    On,
    Off,
    Status,
}

#[derive(Debug, Subcommand)]
pub enum CacheCmd {
    Stats,
    Clear,
}

// ------------------------------------------------------------------ storage

#[derive(Debug, Default, Serialize, Deserialize)]
struct Profile {
    /// Server every `remote` command uses unless `--server` is given.
    default: Option<String>,
    /// Every server with a stored login.
    #[serde(default)]
    servers: Vec<String>,
    /// Refresh tokens that could not go into a keychain (url -> token).
    #[serde(default)]
    fallback_tokens: BTreeMap<String, String>,
}

fn profile_path() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("glyph-server").join("remote.toml")
}

fn load_profile() -> Profile {
    let mut p: Profile = std::fs::read_to_string(profile_path()).ok().and_then(|s| toml::from_str(&s).ok()).unwrap_or_default();
    // Profiles from before `servers` existed still know their default.
    if let Some(d) = p.default.clone() {
        if !p.servers.contains(&d) {
            p.servers.push(d);
        }
    }
    p
}

fn save_profile(p: &Profile) -> Result<(), String> {
    let path = profile_path();
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let text = toml::to_string(p).map_err(|e| e.to_string())?;
    crate::settings::write_private(&path, &text).map(|_| ())
}

/// Stores the refresh token. `make_default`: a new login becomes the default;
/// a token rotated while using another server does not move it.
fn store_token(url: &str, token: &str, make_default: bool) -> Result<(), String> {
    let mut p = load_profile();
    let mut changed = match keyring::Entry::new(KEYRING_SERVICE, url).and_then(|e| e.set_password(token)) {
        Ok(()) => p.fallback_tokens.remove(url).is_some(),
        Err(e) => {
            if !p.fallback_tokens.contains_key(url) {
                eprintln!("note: no system keychain available ({e}); keeping the login in {}", profile_path().display());
            }
            p.fallback_tokens.insert(url.to_string(), token.to_string());
            true
        }
    };
    if !p.servers.iter().any(|s| s == url) {
        p.servers.push(url.to_string());
        changed = true;
    }
    if p.default.is_none() || (make_default && p.default.as_deref() != Some(url)) {
        p.default = Some(url.to_string());
        changed = true;
    }
    // A keychain rotation alone needs neither a file rewrite nor another Windows ACL change.
    if changed { save_profile(&p)?; }
    Ok(())
}

fn read_token(url: &str) -> Option<String> {
    keyring::Entry::new(KEYRING_SERVICE, url)
        .and_then(|e| e.get_password())
        .ok()
        .or_else(|| load_profile().fallback_tokens.get(url).cloned())
}

fn forget_token(url: &str) {
    if let Ok(e) = keyring::Entry::new(KEYRING_SERVICE, url) {
        let _ = e.delete_credential();
    }
    let mut p = load_profile();
    p.fallback_tokens.remove(url);
    p.servers.retain(|s| s != url);
    if p.default.as_deref() == Some(url) {
        p.default = p.servers.first().cloned();
    }
    let _ = save_profile(&p);
}

/// `https://x/`, `x:8787` -> canonical base URL without trailing slash.
pub fn normalize_url(u: &str) -> Result<String, String> {
    let u = u.trim().trim_end_matches('/');
    let with_scheme = if u.contains("://") { u.to_string() } else if is_local(u) { format!("http://{u}") } else { format!("https://{u}") };
    let parsed = url::Url::parse(&with_scheme).map_err(|_| format!("`{u}` is not a valid server address"))?;
    if !matches!(parsed.scheme(),"http"|"https") || !parsed.username().is_empty() || parsed.password().is_some() || parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("use an HTTP(S) server URL without embedded credentials, query or fragment".into());
    }
    if parsed.scheme() == "http" && !is_local(parsed.host_str().unwrap_or("")) {
        return Err("the admin API only works over HTTPS (plain http is allowed for localhost only)".into());
    }
    Ok(with_scheme)
}

fn is_local(host: &str) -> bool {
    let h = host.split(':').next().unwrap_or(host);
    matches!(h, "localhost" | "127.0.0.1" | "[::1]" | "::1")
}

// ------------------------------------------------------------------ http

pub(crate) struct Client {
    http: reqwest::Client,
    base: String,
    access: String,
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("glyph-server-remote/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("http client")
}

fn unreachable(base: &str, e: reqwest::Error) -> CliError {
    CliError::new(exit::UNREACHABLE, format!("cannot reach {base}: {}", e.without_url()))
        .hint(format!("Check the address and that the server runs: glyph check server --server {base}"))
}

async fn error_of(r: reqwest::Response) -> CliError {
    let status = r.status().as_u16();
    let body = r.text().await.unwrap_or_default();
    let msg = serde_json::from_str::<glyph_protocol::ApiError>(&body).map(|e| e.message).unwrap_or(body);
    match status {
        401 => CliError::new(exit::DENIED, format!("not logged in or the login expired ({msg})")).hint("Log in again: glyph remote login <url>"),
        403 => CliError::new(exit::DENIED, format!("forbidden: {msg}")),
        404 => CliError::new(exit::NOT_FOUND, format!("not found: {msg}"))
            .hint("An older server may not know this command yet: glyph remote update"),
        429 => CliError::new(exit::GENERAL, format!("too many attempts: {msg}")),
        501 => CliError::new(exit::GENERAL, format!("this server cannot do that: {msg}")),
        _ => CliError::new(exit::GENERAL, format!("HTTP {status}: {msg}")),
    }
}

impl Client {
    pub(crate) async fn connect(server: Option<String>) -> Result<Self, CliError> {
        let base = match server {
            Some(s) => normalize_url(&s)?,
            None => load_profile().default.ok_or_else(|| {
                CliError::new(exit::NOT_LOGGED_IN, "no server yet").hint("Run `glyph remote login <url>` first.")
            })?,
        };
        let refresh = read_token(&base).ok_or_else(|| {
            CliError::new(exit::NOT_LOGGED_IN, format!("not logged in to {base}")).hint(format!("Run `glyph remote login {base}`."))
        })?;
        let http = client();
        let r = http
            .post(format!("{base}/admin/v1/refresh"))
            .json(&RefreshRequest { refresh_token: refresh })
            .send()
            .await
            .map_err(|e| unreachable(&base, e))?;
        if !r.status().is_success() {
            return Err(error_of(r).await);
        }
        let pair: TokenPair = r.json().await.map_err(|e| e.to_string())?;
        // Rotated refresh token: keep the new one.
        store_token(&base, &pair.refresh_token, false)?;
        Ok(Self { http, base, access: pair.access_token })
    }

    async fn send<T: for<'de> Deserialize<'de>>(&self, req: reqwest::RequestBuilder) -> Result<T, CliError> {
        let r = req.bearer_auth(&self.access).send().await.map_err(|e| unreachable(&self.base, e))?;
        if !r.status().is_success() {
            return Err(error_of(r).await);
        }
        r.json().await.map_err(|e| CliError::from(e.to_string()))
    }

    pub(crate) async fn get<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T, CliError> {
        self.send(self.http.get(format!("{}/admin/v1/{path}", self.base))).await
    }

    pub(crate) async fn post<B: Serialize, T: for<'de> Deserialize<'de>>(&self, path: &str, body: &B) -> Result<T, CliError> {
        let request=self.http.post(format!("{}/admin/v1/{path}", self.base)).json(body);
        let request=if path.contains("update") || path.contains("r-dlp") {request.timeout(std::time::Duration::from_secs(180))}else{request};
        self.send(request).await
    }

    async fn put<B: Serialize, T: for<'de> Deserialize<'de>>(&self, path: &str, body: &B) -> Result<T, CliError> {
        self.send(self.http.put(format!("{}/admin/v1/{path}", self.base)).json(body)).await
    }
}

fn ask_secret(prompt: &str) -> Result<String, String> {
    if std::io::stdin().is_terminal() {
        dialoguer::Password::new().with_prompt(prompt).interact().map_err(|e| e.to_string())
    } else {
        let mut s = String::new();
        std::io::stdin().read_line(&mut s).map_err(|e| e.to_string())?;
        Ok(s.trim_end_matches(['\r', '\n']).to_string())
    }
}

fn uptime(s: u64) -> String {
    match s {
        s if s >= 86_400 => format!("{}d {}h", s / 86_400, s / 3600 % 24),
        s if s >= 3600 => format!("{}h {}m", s / 3600, s / 60 % 60),
        s => format!("{}m {}s", s / 60, s % 60),
    }
}

/// Prints `value` as JSON with `--json`, otherwise runs `text`.
pub fn emit<T: Serialize>(o: Opts, value: &T, text: impl FnOnce()) {
    if o.json {
        println!("{}", serde_json::to_string_pretty(value).unwrap_or_default());
    } else {
        text();
    }
}

pub fn preview(o: Opts, what: &str) {
    emit(o, &serde_json::json!({"dry_run":true, "action":what}), || {
        println!("Dry run. Would {what}. Nothing changed.");
    });
}

fn interactive(o: Opts) -> bool {
    !o.dry_run && !o.yes && !o.json && std::io::stdin().is_terminal()
}

/// How many people a change reaches, for the confirmation question.
async fn reach(c: &Client) -> String {
    match c.get::<StatsResponse>("stats").await.ok().and_then(|s| s.accounts) {
        Some(a) => format!(" It affects every user of {} ({} accounts active in the last 7 days).", c.base, a.active_7d),
        None => format!(" It affects every user of {}.", c.base),
    }
}

/// Asks before a change. `Ok(false)` = dry run, nothing to do. Without a
/// terminal (scripts, agents) the change goes ahead; pass `--dry-run` to look first.
fn confirm(o: Opts, what: &str, reach: &str) -> Result<bool, CliError> {
    if o.dry_run {
        preview(o, what);
        return Ok(false);
    }
    if !interactive(o) {
        return Ok(true);
    }
    let ok = dialoguer::Confirm::new()
        .with_prompt(format!("{}{reach} Continue?", capitalize(what)))
        .default(false)
        .interact()
        .map_err(|e| e.to_string())?;
    if ok { Ok(true) } else { Err(CliError::new(exit::CANCELLED, "cancelled, nothing changed")) }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

fn switch(cmd: Option<SwitchCmd>) -> Option<bool> {
    match cmd {
        Some(SwitchCmd::On) => Some(true),
        Some(SwitchCmd::Off) => Some(false),
        Some(SwitchCmd::Status) | None => None,
    }
}

// ------------------------------------------------------------------ commands

pub async fn run(a: RemoteArgs, o: Opts) -> Result<(), CliError> {
    match a.cmd {
        RemoteCmd::Login(LoginArgs { url, password_stdin }) => {
            let base = normalize_url(&url)?;
            if o.dry_run {
                preview(o, &format!("log in to {base} and select it as the default"));
                return Ok(());
            }
            if o.json && !password_stdin && std::io::stdin().is_terminal() {
                return Err(CliError::new(exit::USAGE, "pipe the admin password with --password-stdin"));
            }
            let password = if password_stdin {
                let mut s = String::new();
                std::io::stdin().read_line(&mut s).map_err(|e| e.to_string())?;
                s.trim_end_matches(['\r', '\n']).to_string()
            } else {
                ask_secret(&format!("Admin password for {base}"))?
            };
            let r = client()
                .post(format!("{base}/admin/v1/login"))
                .json(&LoginRequest { password })
                .send()
                .await
                .map_err(|e| unreachable(&base, e))?;
            if !r.status().is_success() {
                let status = r.status().as_u16();
                let e = error_of(r).await;
                return Err(if status == 401 { CliError::new(exit::DENIED, "wrong password") } else { e });
            }
            let pair: TokenPair = r.json().await.map_err(|e| e.to_string())?;
            store_token(&base, &pair.refresh_token, true)?;
            emit(o, &serde_json::json!({ "server": base, "default": true }), || {
                println!("Logged in to {base}. The login stays valid for up to 30 days.");
                println!("Try: glyph remote status");
            });
            Ok(())
        }
        RemoteCmd::Logout => {
            let base = match a.server {
                Some(s) => normalize_url(&s)?,
                None => load_profile().default.ok_or_else(|| CliError::new(exit::NOT_LOGGED_IN, "not logged in anywhere"))?,
            };
            if o.dry_run {
                preview(o, &format!("log out of {base}"));
                return Ok(());
            }
            if let Ok(c) = Client::connect(Some(base.clone())).await {
                let _: Result<serde_json::Value, _> = c.post("logout", &serde_json::json!({})).await;
            }
            forget_token(&base);
            emit(o, &serde_json::json!({ "logged_out": base }), || println!("Logged out of {base}."));
            Ok(())
        }
        RemoteCmd::List => {
            let p = load_profile();
            emit(o, &serde_json::json!({ "default": p.default, "servers": p.servers }), || {
                if p.servers.is_empty() {
                    println!("Not logged in anywhere. Run `glyph remote login <url>`.");
                }
                for s in &p.servers {
                    println!("{} {s}", if p.default.as_deref() == Some(s.as_str()) { "*" } else { " " });
                }
            });
            Ok(())
        }
        RemoteCmd::Use { url } => {
            let base = normalize_url(&url)?;
            if o.dry_run {
                preview(o, &format!("select {base} as the default"));
                return Ok(());
            }
            if read_token(&base).is_none() {
                return Err(CliError::new(exit::NOT_LOGGED_IN, format!("not logged in to {base}")).hint(format!("Run `glyph remote login {base}`.")));
            }
            let mut p = load_profile();
            p.default = Some(base.clone());
            save_profile(&p)?;
            emit(o, &serde_json::json!({ "default": base }), || println!("Default server: {base}"));
            Ok(())
        }
        RemoteCmd::Status => {
            let c = Client::connect(a.server).await?;
            let s: StatusResponse = c.get("status").await?;
            emit(o, &s, || print_status(&c.base, &s));
            Ok(())
        }
        RemoteCmd::Stats => {
            let c = Client::connect(a.server).await?;
            let s: StatsResponse = c.get("stats").await?;
            emit(o, &s, || print_stats(&s));
            Ok(())
        }
        RemoteCmd::Keys { cmd } => {
            let c = Client::connect(a.server).await?;
            match cmd.unwrap_or(KeysCmd::List) {
                KeysCmd::List => {
                    let k: KeysResponse = c.get("keys").await?;
                    emit(o, &k, || {
                        for k in &k.keys {
                            println!("  {:<26} {}", k.name, if k.set { k.masked.clone().unwrap_or_else(|| "set".into()) } else { "-".into() });
                        }
                        println!("\nSet one with: glyph remote keys set <NAME>");
                    });
                }
                KeysCmd::Set { name, value } => {
                    let name = name.to_lowercase();
                    if !confirm(o, &format!("set {name} on {}", c.base), "")? { return Ok(()); }
                    let value = match value {
                        Some(v) => v,
                        None if o.json && std::io::stdin().is_terminal() => {
                            return Err(CliError::new(exit::USAGE, "pipe the key to standard input when using --json"));
                        }
                        None => ask_secret(&format!("Value for {name}"))?,
                    };
                    if value.trim().is_empty() {
                        return Err(CliError::new(exit::USAGE, "use keys unset to remove a key"));
                    }
                    let r: SetKeysResponse = c.put("keys", &SetKeysRequest { values: BTreeMap::from([(name.clone(), value)]) }).await?;
                    emit(o, &r, || {
                        for w in &r.warnings {
                            println!("warning: {w}");
                        }
                        println!("Saved {name}. It is active right away.");
                    });
                }
                KeysCmd::Unset { name } => {
                    let name = name.to_lowercase();
                    if !confirm(o, &format!("remove {name} from {} (its source stops working)", c.base), "")? { return Ok(()); }
                    let r: SetKeysResponse = c.put("keys", &SetKeysRequest { values: BTreeMap::from([(name.clone(), String::new())]) }).await?;
                    emit(o, &r, || println!("Removed {name}."));
                }
                KeysCmd::Test { provider } => {
                    let id = crate::setup::parse_provider(&provider)
                        .ok_or_else(|| CliError::new(exit::USAGE, format!("unknown source `{provider}` (e.g. youtube, jamendo, spotify, soundcloud, lastfm)")))?;
                    let r: TestResult = c.post("keys/test", &TestKeysRequest { provider: id, values: None }).await?;
                    emit(o, &r, || println!("{}: {} {}", id.display_name(), if r.ok { "OK" } else { "FAILED" }, r.message));
                }
            }
            Ok(())
        }
        RemoteCmd::Cache { cmd } => {
            let c = Client::connect(a.server).await?;
            match cmd.unwrap_or(CacheCmd::Stats) {
                CacheCmd::Stats => {
                    let r: CacheStatsResponse = c.get("cache/stats").await?;
                    emit(o, &r, || match &r.stats {
                        Some(s) => println!("{}", serde_json::to_string_pretty(s).unwrap_or_default()),
                        None => println!("this server does not report cache statistics"),
                    });
                }
                CacheCmd::Clear => {
                    if !confirm(o, &format!("clear the cache of {}", c.base), " Songs and searches load slower until it fills again.")? { return Ok(()); }
                    let r: CacheClearResponse = c.post("cache/clear", &serde_json::json!({})).await?;
                    emit(o, &r, || println!("{}", if r.cleared { "Cache cleared." } else { "This server cannot clear its cache." }));
                }
            }
            Ok(())
        }
        RemoteCmd::Limits { require_account, rate, youtube_budget, youtube_per_day, youtube_require_account, import_pages, playlist_max_tracks, audio_days, cloudflare_plan, audio_max_gb, d1_max_mb, account_max_mb, max_accounts, min_app_version, stable_version, latest_version } => {
            let c = Client::connect(a.server).await?;
            let old: Limits = c.get("limits").await?;
            let mut l = old.clone();
            if let Some(v) = require_account { l.require_account = v; }
            if let Some(v) = rate { l.rate_limit_per_min = v; }
            if let Some(v) = youtube_budget { l.youtube_daily_budget_units = v; }
            if let Some(v) = youtube_per_day { l.youtube_per_day = v; }
            if let Some(v) = youtube_require_account { l.youtube_require_account = v; }
            if let Some(v) = import_pages { l.import_max_pages = v; }
            if let Some(v) = playlist_max_tracks { l.playlist_max_tracks = v; }
            if let Some(v) = audio_days { l.audio_cache_days = v; }
            if let Some(v) = cloudflare_plan {
                l.cloudflare_plan = serde_json::from_value(serde_json::Value::String(v)).unwrap_or_default();
            }
            if let Some(v) = audio_max_gb { l.audio_cache_max_gb = v; }
            if let Some(v) = d1_max_mb { l.d1_max_mb = v; }
            if let Some(v) = account_max_mb { l.account_max_mb = v; }
            if let Some(v) = max_accounts { l.max_accounts = v; }
            if let Some(v) = min_app_version { l.min_app_version = parse_min_app_version(&v); }
            if let Some(v) = stable_version { l.stable_app_version = parse_min_app_version(&v); }
            if let Some(v) = latest_version { l.latest_app_version = parse_min_app_version(&v); }
            let Some(l) = save_limits(&c, o, &old, l).await? else { return Ok(()) };
            emit(o, &l, || print_limits(&l));
            Ok(())
        }
        RemoteCmd::Mcp { cmd } => {
            let c = Client::connect(a.server).await?;
            let old: Limits = c.get("limits").await?;
            let Some(l) = (match switch(cmd) {
                Some(on) => save_limits(&c, o, &old, Limits { mcp_relay: on, ..old.clone() }).await?,
                None => Some(old),
            }) else { return Ok(()) };
            emit(o, &serde_json::json!({ "mcp_relay": l.mcp_relay }), || {
                println!("mcp {}", if l.mcp_relay { "on (assistants sign in at /oauth/authorize, endpoint /mcp)" } else { "off (/mcp answers 404)" })
            });
            Ok(())
        }
        RemoteCmd::Companion { cmd } => companion(a.server, cmd, o).await,
        RemoteCmd::Accounts { cmd } => {
            let c = Client::connect(a.server).await?;
            match cmd.unwrap_or(AccountsCmd::List { search: None, limit: None, offset: 0, all: false }) {
                AccountsCmd::List { search, limit, offset, all } => {
                    let query = search.as_deref().unwrap_or("").trim().trim_start_matches('@');
                    let limit = limit.unwrap_or(if all { 500 } else { 100 });
                    let res = account_pages(&c, query, limit, offset, all).await?;
                    emit(o, &res, || print_accounts_list(&res, query, &c.base));
                }
                AccountsCmd::DefaultLimit { limit } => {
                    let d: AccountDefaults = match limit {
                        Some(n) => {
                            if !confirm(o, &format!("set the default device limit to {n}"), "")? { return Ok(()); }
                            c.put("account-defaults", &AccountDefaults { device_limit: n }).await?
                        }
                        None => c.get("account-defaults").await?,
                    };
                    emit(o, &d, || println!("Devices per account (default)  {}", d.device_limit));
                }
                AccountsCmd::MaxAccounts { limit } => {
                    let old: Limits = c.get("limits").await?;
                    let Some(l) = (match limit {
                        Some(n) => save_limits(&c, o, &old, Limits { max_accounts: n, ..old.clone() }).await?,
                        None => Some(old),
                    }) else { return Ok(()) };
                    emit(o, &serde_json::json!({ "max_accounts": l.max_accounts }), || {
                        println!("Max accounts  {}", if l.max_accounts == 0 { "no limit".to_string() } else { l.max_accounts.to_string() });
                    });
                }
                AccountsCmd::StorageLimit { mb } => {
                    let old: Limits = c.get("limits").await?;
                    let Some(l) = (match mb {
                        Some(n) => save_limits(&c, o, &old, Limits { account_max_mb: n, ..old.clone() }).await?,
                        None => Some(old),
                    }) else { return Ok(()) };
                    emit(o, &serde_json::json!({ "account_max_mb": l.account_max_mb }), || {
                        println!("Space per account (MB)  {}", l.account_max_mb);
                    });
                }
                AccountsCmd::Show { handle } => {
                    let path = format!("accounts/{handle}");
                    let (acc, cap_mb) = tokio::try_join!(c.get::<AdminAccount>(&path), async {
                        Ok(if o.json { None } else { c.get::<Limits>("limits").await.ok().map(|l| l.account_max_mb) })
                    })?;
                    emit(o, &acc, || print_account(&acc, cap_mb));
                }
                AccountsCmd::Delete { handle } => delete_account(&c, &handle, o).await?,
                AccountsCmd::Limit { handle, limit } => {
                    let device_limit = parse_limit(&limit)?;
                    if !confirm(o, &format!("set the device limit of @{handle} to {limit}"), "")? { return Ok(()); }
                    let acc: AdminAccount = c.put(&format!("accounts/{handle}"), &AccountLimitRequest { device_limit }).await?;
                    emit(o, &acc, || print_account(&acc, None));
                }
                AccountsCmd::Revoke { handle, device } => {
                    let what = match &device {
                        Some(d) => format!("sign out device {d} of @{handle}"),
                        None => format!("sign out every device of @{handle}"),
                    };
                    if !confirm(o, &what, " They can sign in again unless banned.")? { return Ok(()); }
                    let acc: AdminAccount = c.post(&format!("accounts/{handle}/revoke"), &RevokeRequest { device }).await?;
                    emit(o, &acc, || print_account(&acc, None));
                }
                AccountsCmd::Admin { handle, off } => {
                    let what = if off {
                        format!("take the admin role away from @{handle}")
                    } else {
                        format!("make @{handle} an admin")
                    };
                    let note = if off { "" } else { " They can see all accounts, change limits and ban people from the app (not keys or updates)." };
                    if !confirm(o, &what, note)? { return Ok(()); }
                    let acc: AdminAccount = c.post(&format!("accounts/{handle}/admin"), &AdminRoleRequest { admin: !off }).await?;
                    emit(o, &acc, || print_account(&acc, None));
                }
                AccountsCmd::ResetProfile { handle, avatar, banner } => {
                    let (avatar, banner) = if !avatar && !banner { (true, true) } else { (avatar, banner) };
                    let target = match (avatar, banner) {
                        (true, true) => "profile picture and banner",
                        (true, false) => "profile picture",
                        (false, true) => "banner",
                        (false, false) => unreachable!(),
                    };
                    if !confirm(o, &format!("reset the {target} of @{handle}"), "")? { return Ok(()); }
                    let acc: AdminAccount = c.post(&format!("accounts/{handle}/profile/reset"), &ResetProfileImagesRequest { avatar, banner }).await?;
                    emit(o, &acc, || print_account(&acc, None));
                }
                AccountsCmd::Badges { handle, badges } => {
                    let what = if badges.is_empty() {
                        format!("remove all assigned badges from @{handle}")
                    } else {
                        format!("replace the badges of @{handle} with {}", badges.join(", "))
                    };
                    if o.dry_run && o.json {
                        println!("{}", serde_json::json!({"dry_run":true, "handle":handle, "badges":badges}));
                        return Ok(());
                    }
                    if !confirm(o, &what, "")? { return Ok(()); }
                    let acc: AdminAccount = c.post(&format!("accounts/{handle}/badges"), &AccountBadgesRequest { badges, all: true }).await?;
                    emit(o, &acc, || print_account(&acc, None));
                }
            }
            Ok(())
        }
        RemoteCmd::Ban { cmd } => ban(a.server, cmd, o).await,
        RemoteCmd::Unban { target } => {
            let c = Client::connect(a.server).await?;
            let target = target.trim().to_string();
            let preview: BansResponse = c.post("bans/remove", &UnbanRequest { target: target.clone(), dry_run: true }).await?;
            if !o.json && !preview.changed.is_empty() {
                println!("Matching bans:");
                print_bans(&preview.changed);
            }
            if (o.dry_run && o.json) || !confirm(o, &format!("lift {} ban(s)", preview.changed.len()), "")? {
                emit(o, &preview, || {});
                return Ok(());
            }
            let r: BansResponse = c.post("bans/remove", &UnbanRequest { target, dry_run: false }).await?;
            emit(o, &r, || println!("Lifted {} ban(s). They apply on every location within a minute.", r.changed.len()));
            Ok(())
        }
        RemoteCmd::Logs(LogArgs { lines, follow }) => {
            let mut c = Client::connect(a.server.clone()).await?;
            let mut r: LogsResponse = c.get(&format!("logs?n={}", lines.clamp(1, 1000))).await?;
            let show = |r: &LogsResponse| {
                for l in &r.lines {
                    if o.json { println!("{}", serde_json::json!({ "line": l })); } else { println!("{l}"); }
                }
            };
            show(&r);
            let mut renewed = std::time::Instant::now();
            while follow {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                // Access tokens last 15 minutes.
                if renewed.elapsed() > std::time::Duration::from_secs(600) {
                    c = Client::connect(a.server.clone()).await?;
                    renewed = std::time::Instant::now();
                }
                r = c.get(&format!("logs?n=1000&after={}", r.next)).await?;
                show(&r);
            }
            Ok(())
        }
        RemoteCmd::Update { apply } => {
            let c = Client::connect(a.server).await?;
            if apply {
                if !confirm(o, &format!("install the latest server release on {} (it restarts)", c.base), "")? { return Ok(()); }
                let r: UpdateApplyResponse = c.post("update/apply", &serde_json::json!({})).await?;
                emit(o, &r, || {
                    println!("{}", r.message);
                    if r.restart_required {
                        println!("Restart the server to finish (a service restarts it automatically).");
                    }
                });
            } else {
                let r: UpdateInfo = c.post("update/check", &serde_json::json!({})).await?;
                emit(o, &r, || {
                    println!("{}", r.message);
                    if r.update_available {
                        println!("Install it with: glyph remote update --apply");
                    }
                });
            }
            Ok(())
        }
    }
}

/// A preview prints its own diff. Only return limits that are actually in force.
async fn save_limits(c: &Client, o: Opts, old: &Limits, new: Limits) -> Result<Option<Limits>, CliError> {
    let changes = diff(old, &new);
    if o.dry_run {
        let before = serde_json::json!(old);
        let after = serde_json::json!(new);
        let fields: BTreeMap<_, _> = changes.iter().map(|(key, _, _)| {
            (key, serde_json::json!({"from": before[key], "to": after[key]}))
        }).collect();
        emit(o, &serde_json::json!({"dry_run":true, "server":c.base, "changes":fields}), || {
            println!("Dry run for {}. Nothing changed.", c.base);
            if changes.is_empty() { println!("The requested settings are already active."); }
            for (key, from, to) in changes { println!("  {key}: {from} -> {to}"); }
        });
        return Ok(None);
    }
    if changes.is_empty() {
        return Ok(Some(new));
    }
    if !o.json {
        for (k, a, b) in &changes {
            println!("  {k}: {a} -> {b}");
        }
    }
    let what = format!("change {} on {}", changes.iter().map(|(k, _, _)| k.as_str()).collect::<Vec<_>>().join(", "), c.base);
    let impact = if interactive(o) { reach(c).await } else { String::new() };
    confirm(o, &what, &impact)?;
    let saved: Limits = c.put("limits", &new).await?;
    if !o.json {
        println!("Saved. Active at once (other Cloudflare locations within 30 seconds).");
    }
    Ok(Some(saved))
}

fn diff(old: &Limits, new: &Limits) -> Vec<(String, String, String)> {
    let (Ok(serde_json::Value::Object(a)), Ok(serde_json::Value::Object(b))) = (serde_json::to_value(old), serde_json::to_value(new)) else { return Vec::new() };
    b.iter().filter(|(k, v)| a.get(*k) != Some(*v)).map(|(k, v)| (k.clone(), a.get(k).map(|x| x.to_string()).unwrap_or_default(), v.to_string())).collect()
}

/// `glyph companion on|off|status --server <url>`: the server stops (or
/// starts) using its yt-dlp companion for everyone.
pub async fn companion(server: Option<String>, cmd: Option<SwitchCmd>, o: Opts) -> Result<(), CliError> {
    let c = Client::connect(server).await?;
    let old: Limits = c.get("limits").await?;
    let Some(l) = (match switch(cmd) {
        Some(on) => save_limits(&c, o, &old, Limits { companion_enabled: on, ..old.clone() }).await?,
        None => Some(old),
    }) else { return Ok(()) };
    emit(o, &serde_json::json!({ "server": c.base, "companion_enabled": l.companion_enabled }), || {
        println!("companion {} ({})", if l.companion_enabled { "on" } else { "off: YouTube on this server answers 403" }, c.base)
    });
    Ok(())
}

async fn delete_account(c: &Client, handle: &str, o: Opts) -> Result<(), CliError> {
    let path = format!("accounts/{handle}");
    let account: AdminAccount = c.get(&path).await?;
    if account.handle != handle || account.id.is_empty() {
        return Err(CliError::new(exit::GENERAL, "the server returned a different account, nothing changed"));
    }
    if !o.json {
        println!("Server        {}", c.base);
        print_account_summary(&account, None);
        println!("Permanent deletion removes the profile, sync data, uploads, shares, follows and sign-ins.");
        println!("The handle stays reserved for 30 days. This cannot be undone.");
    }
    if o.dry_run {
        let preview = serde_json::json!({
            "dry_run": true, "deleted": false, "server": c.base, "handle": handle, "id": account.id,
            "admin": account.admin, "banned": account.banned, "created_at": account.created_at,
            "devices": account.devices.len(), "used_bytes": account.used_bytes,
            "followers": account.followers, "following": account.following,
        });
        emit(o, &preview, || println!("Dry run. Nothing changed."));
        return Ok(());
    }
    if !o.yes {
        if o.json || !std::io::stdin().is_terminal() {
            return Err(CliError::new(exit::USAGE, "permanent account deletion requires confirmation")
                .hint("Check the target with --dry-run. Pass --yes to confirm deletion without a prompt."));
        }
        let typed = dialoguer::Input::<String>::new()
            .with_prompt(format!("Type @{handle} to delete this account or press Enter to cancel"))
            .allow_empty(true)
            .interact_text()
            .map_err(|e| e.to_string())?;
        if parse_handle(&typed).as_deref() != Ok(handle) {
            return Err(CliError::new(exit::CANCELLED, "handle not confirmed, nothing changed"));
        }
    }
    let body = AccountDeleteRequest { confirm_handle: handle.to_owned(), expected_id: Some(account.id.clone()) };
    let response: AccountDeleteResponse = c.send(c.http.delete(format!("{}/admin/v1/{path}", c.base)).json(&body)).await?;
    if !response.deleted || response.id != account.id || response.handle != handle {
        return Err(CliError::new(exit::GENERAL, "the server did not confirm deletion of the selected account"));
    }
    emit(o, &response, || println!("Deleted @{handle} from {}.", c.base));
    Ok(())
}

async fn ban(server: Option<String>, cmd: BanCmd, o: Opts) -> Result<(), CliError> {
    let c = Client::connect(server).await?;
    let (mut req, what) = match cmd {
        BanCmd::List => {
            let r: BansResponse = c.get("bans").await?;
            emit(o, &r, || if r.bans.is_empty() { println!("No bans.") } else { print_bans(&r.bans) });
            return Ok(());
        }
        BanCmd::Account { handle: h, no_ip, no_hardware, opts } => {
            let what = format!("ban @{h}{}{}", if no_ip { "" } else { ", its addresses" }, if no_hardware { "" } else { " and its devices' hardware" });
            (BanRequest { ip: !no_ip, hardware: !no_hardware, ..request(BanTarget::Account, &h, opts) }, what)
        }
        BanCmd::Device { handle: h, device, opts } => {
            (BanRequest { device: Some(device.clone()), ..request(BanTarget::Device, &h, opts) }, format!("ban device {device} of @{h} (hardware and last address)"))
        }
        BanCmd::Ip { address, opts } => (request(BanTarget::Ip, &address, opts), format!("ban {address}")),
        BanCmd::Hardware { hash, opts } => (request(BanTarget::Hardware, &hash, opts), "ban this hardware".to_string()),
        BanCmd::Install { id, opts } => (request(BanTarget::Install, &id, opts), "ban this installation".to_string()),
    };
    req.dry_run = true;
    let preview: BansResponse = c.post("bans", &req).await?;
    if !o.json {
        if preview.changed.is_empty() {
            println!("Already banned.");
            return Ok(());
        }
        println!("New bans:");
        print_bans(&preview.changed);
    }
    if (o.dry_run && o.json) || !confirm(o, &what, " Banned clients get 403 on every request.")? {
        emit(o, &preview, || {});
        return Ok(());
    }
    req.dry_run = false;
    let r: BansResponse = c.post("bans", &req).await?;
    emit(o, &r, || println!("Banned. Active at once here, on every location within a minute. Undo: glyph remote unban <id>"));
    Ok(())
}

fn request(target: BanTarget, value: &str, opts: BanOpts) -> BanRequest {
    BanRequest { target, value: value.trim().to_string(), device: None, reason: opts.reason, days: opts.days, ip: true, hardware: true, dry_run: false }
}

// ------------------------------------------------------------------ printing

fn print_status(base: &str, s: &StatusResponse) {
    println!("Server     {base}");
    println!("Version    {} (protocol v{}, {})", s.server_version, s.protocol_version, s.platform);
    if let Some(u) = s.uptime_s {
        println!("Uptime     {}", uptime(u));
    }
    println!(
        "Limits     {} req/min per client · YouTube {} units/day · {} import pages · {} MB/account",
        s.limits.rate_limit_per_min, s.limits.youtube_daily_budget_units, s.limits.import_max_pages, s.limits.account_max_mb
    );
    if s.limits.max_accounts > 0 {
        println!("Accounts   max {}", s.limits.max_accounts);
    }
    if let Some(min) = &s.limits.min_app_version {
        println!("Min app    {min}");
    }
    println!("Companion  {}", if s.limits.companion_enabled { "on" } else { "off" });
    println!("\nSources");
    for p in &s.providers {
        let state = match (p.enabled, p.skipped) {
            (true, true) => "paused (error or quota, retries in a few minutes)",
            (true, false) => "on",
            (false, _) if p.needs_key => "off (no key: glyph remote keys set …)",
            (false, _) => "off",
        };
        println!("  {:<18} {state}", p.name);
    }
}

pub(crate) fn print_stats(s: &StatsResponse) {
    if let Some(u) = s.uptime_s {
        println!("Uptime              {}", uptime(u));
    }
    match &s.accounts {
        Some(a) => {
            if s.max_accounts > 0 {
                println!("Accounts            {} / {}", a.accounts, s.max_accounts);
            } else {
                println!("Accounts            {}", a.accounts);
            }
            println!("Devices             {}", a.devices);
            println!("Active (1/7/30 d)   {} / {} / {}", a.active_1d, a.active_7d, a.active_30d);
        }
        None => println!("Accounts            not enabled on this server"),
    }
    println!("Bans                {}", s.bans);
    println!("Companion           {}", if s.companion_enabled { "on" } else { "off" });
    println!("YouTube per day     {}", if s.youtube_per_day == 0 { "no limit".to_string() } else { s.youtube_per_day.to_string() });
    if let Some(c) = &s.cache {
        println!("Cache               {}", serde_json::to_string(c).unwrap_or_default());
    }
}

fn print_limits(l: &Limits) {
    println!("Account required               {}", l.require_account);
    println!("Max accounts                    {}", if l.max_accounts == 0 { "no limit".to_string() } else { l.max_accounts.to_string() });
    println!("Requests per minute per client  {}", l.rate_limit_per_min);
    println!("YouTube units per day           {}", l.youtube_daily_budget_units);
    println!("YouTube songs per user and day  {}", if l.youtube_per_day == 0 { "no limit".to_string() } else { l.youtube_per_day.to_string() });
    println!("YouTube only for accounts       {}", l.youtube_require_account);
    println!("Songs per playlist              {}", l.playlist_max_tracks);
    println!("Space per account (MB)          {}", l.account_max_mb);
    println!("Pages per playlist import       {}", l.import_max_pages);
    println!("Min app version                 {}", l.min_app_version.as_deref().unwrap_or("every version"));
    println!("Stable app version              {}", l.stable_app_version.as_deref().unwrap_or("GitHub decides"));
    println!("Latest app version              {}", l.latest_app_version.as_deref().unwrap_or("newest"));
    println!("yt-dlp companion                {}", if l.companion_enabled { "on" } else { "off" });
    println!("AI assistants (MCP relay)       {}", if l.mcp_relay { "on" } else { "off" });
    println!("Companion audio in R2 (days)    {}", l.audio_cache_days);
    println!("R2 total ceiling (GB)          {}", l.audio_cache_max_gb);
    println!("R2 working target (GB)         {:.3}", f64::from(l.audio_cache_max_gb) - 0.5);
    println!("D1 database ceiling (MB)       {}", l.d1_max_mb);
    println!("D1 working target (MB)         {}", l.d1_max_mb - 50.min(l.d1_max_mb/10));
    if let Some(cf) = &l.cloudflare {
        use glyph_server_core::config::CloudflarePlan as P;
        let found = match cf.detected { Some(P::Paid) => "Paid", Some(P::Free) => "Free", _ => "not checked yet" };
        let set = match l.cloudflare_plan { P::Auto => format!("auto (found: {found})"), P::Free => "free".into(), P::Paid => "paid".into() };
        println!("Cloudflare plan                 {set}");
    }
}

fn print_bans(bans: &[Ban]) {
    for b in bans {
        let kind = match b.kind {
            BanKind::Account => "account",
            BanKind::Device => "device",
            BanKind::Ip => "ip",
            BanKind::IpHash => "ip (hashed)",
            BanKind::Hardware => "hardware",
            BanKind::Install => "install",
        };
        let what = b.label.clone().unwrap_or_else(|| if b.kind == BanKind::Ip { b.value.clone() } else { format!("{}…", &b.value[..b.value.len().min(12)]) });
        let until = b.expires_at.map(|t| format!(" until {}", date(t))).unwrap_or_default();
        let reason = b.reason.as_deref().map(|r| format!(" ({r})")).unwrap_or_default();
        println!("  {:<11} {:<12} {what}{until}{reason}", b.id, kind);
    }
}

/// `2026-10-22` from Unix milliseconds.
fn date(ms: u64) -> String {
    let days = (ms / 86_400_000) as i64;
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Never drop invalid characters from a target. That can select another account.
fn parse_handle(h: &str) -> Result<String, String> {
    glyph_server_core::accounts::normalize_handle(h)
        .map_err(|why| format!("{why} handle. Use 3 to 20 letters, digits or underscores with an optional @ prefix."))
}

fn parse_limit(v: &str) -> Result<Option<u8>, CliError> {
    if v.eq_ignore_ascii_case("default") {
        return Ok(None);
    }
    v.parse::<u8>()
        .ok()
        .filter(|n| (1..=100).contains(n))
        .map(Some)
        .ok_or_else(|| CliError::new(exit::USAGE, format!("`{v}`: use a number from 1 to 100 or `default`")))
}

fn parse_min_app_version(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || matches!(t.to_ascii_lowercase().as_str(), "none" | "off" | "null" | "clear" | "-") {
        None
    } else {
        Some(t.to_string())
    }
}

fn format_bytes(b: u64) -> String {
    if b >= 1_000_000_000 {
        format!("{:.2} GB", b as f64 / 1_000_000_000.0)
    } else if b >= 1_000_000 {
        format!("{:.1} MB", b as f64 / 1_000_000.0)
    } else if b >= 1_000 {
        format!("{:.1} KB", b as f64 / 1_000.0)
    } else {
        format!("{b} B")
    }
}

async fn account_pages(c: &Client, query: &str, limit: u32, offset: u32, all: bool) -> Result<AdminAccountsResponse, CliError> {
    let mut params = format!("accounts?limit={limit}");
    if !query.is_empty() {
        params.push_str("&q=");
        params.extend(url::form_urlencoded::byte_serialize(query.as_bytes()));
    }
    let mut result: AdminAccountsResponse = c.get(&format!("{params}&offset={offset}")).await?;
    if !all { return Ok(result); }
    if result.offset != offset { return Err("server ignored the requested account offset".into()); }
    let mut seen = std::collections::HashSet::new();
    let mut page = result.accounts.as_slice();
    loop {
        if page.iter().any(|a| !seen.insert(a.id.clone())) {
            return Err("duplicate account while paging, retry the search".into());
        }
        let next = u64::from(offset) + result.accounts.len() as u64;
        if next > result.total && !result.accounts.is_empty() {
            return Err("account count changed while paging, retry the search".into());
        }
        if next >= result.total { break; }
        if page.is_empty() || next > u64::from(u32::MAX) {
            return Err("incomplete account list, try a narrower search".into());
        }
        let more: AdminAccountsResponse = c.get(&format!("{params}&offset={next}")).await?;
        if u64::from(more.offset) != next || more.total != result.total {
            return Err("account list changed while paging, retry the search".into());
        }
        let start = result.accounts.len();
        result.accounts.extend(more.accounts);
        page = &result.accounts[start..];
    }
    Ok(result)
}

fn print_accounts_list(r: &AdminAccountsResponse, query: &str, server: &str) {
    if r.accounts.is_empty() {
        println!("{}", if r.total == 0 { "No accounts." } else { "No accounts on this page." });
        return;
    }
    let w = r.accounts.iter().map(|a| a.handle.len() + 1).max().unwrap_or(6).max(6);
    println!("  {:<w$}  {:<9} {:<9} {:<10} {:<10} {}", "HANDLE", "DEVICES", "SYNC", "LAST SEEN", "CREATED", "STATUS");
    for a in &r.accounts {
        let handle = format!("@{}", a.handle);
        let devs = format!("{}/{}", a.devices, a.device_limit);
        let sync = format_bytes(a.sync_bytes);
        let seen = a.last_seen.map(date).unwrap_or_else(|| "-".into());
        let created = date(a.created_at);
        let status = match (a.banned, a.admin) {
            (true, _) => "banned",
            (false, true) => "admin",
            (false, false) => "active",
        };
        println!("  {handle:<w$}  {devs:<9} {sync:<9} {seen:<10} {created:<10} {status}");
    }
    let start = u64::from(r.offset) + 1;
    let end = u64::from(r.offset) + r.accounts.len() as u64;
    println!("\nShowing {start}-{end} of {} account(s).", r.total);
    if end < r.total {
        let filter = if query.is_empty() { String::new() } else if query.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            format!(" -q {query}")
        } else {
            " -q <search>".into()
        };
        println!("Next page: glyph accounts list{filter} --limit {} --offset {end} --server {server}", r.limit);
    }
}

fn print_account_summary(a: &AdminAccount, cap_mb: Option<u32>) {
    let own = match a.device_limit_set {
        Some(_) => "own limit",
        None => "server default",
    };
    println!("@{}  ({})", a.handle, a.id);
    if a.banned {
        println!("Status        banned");
    }
    if a.admin {
        println!("Role          admin (dashboard in the app)");
    }
    if a.companion_blocked {
        println!("Companion     blocked");
    }
    if !a.badges.is_empty() {
        println!("Badges        {}", a.badges.join(", "));
    }
    if let (Some(followers), Some(following)) = (a.followers, a.following) {
        println!("Follows       {followers} followers, {following} following");
    }
    println!("Created       {}", date(a.created_at));
    match cap_mb {
        Some(mb) => println!("Storage       {} / {} MB", format_bytes(a.used_bytes), mb),
        None => println!("Storage       {}", format_bytes(a.used_bytes)),
    }
    println!("Device limit  {} ({own})", a.device_limit);
    println!("Devices       {}", a.devices.len());
}

fn print_account(a: &AdminAccount, cap_mb: Option<u32>) {
    print_account_summary(a, cap_mb);
    for d in &a.devices {
        let ver = d.app_version.as_deref().map(|v| format!(" v{v}")).unwrap_or_default();
        println!("  {:<20} {:<24} {:<8}{:<10} last seen {}", d.id, d.name, d.platform, ver, date(d.last_seen));
        if let Some(h) = &d.hardware {
            println!("  {:<20} hardware {h}", "");
        }
    }
    if !a.devices.is_empty() {
        println!("\nSign one out: glyph remote accounts revoke {} <id>   Ban: glyph remote ban device {} <id>", a.handle, a.handle);
    }
}

// ------------------------------------------------------------------ config --server

/// `glyph config list|get|set|unset --server <url>`: the live settings of a
/// running server (its limits and keys) under the names `glyph config` uses.
pub async fn config(server: Option<String>, cmd: crate::config_cmd::ConfigCmd, o: Opts) -> Result<(), CliError> {
    use crate::config_cmd::{ConfigCmd, read_value};
    use serde_json::Value;

    enum Action { Get, Set(Option<String>), Unset }
    let display = |v: &Value| match v {
        Value::Null => "-".to_owned(),
        Value::String(s) => s.clone(),
        _ => v.to_string(),
    };
    let (key, action) = match cmd {
        ConfigCmd::Path => return Err(CliError::new(exit::USAGE, "a running server has no local file, drop --server to see server.toml")),
        ConfigCmd::List => {
            let c = Client::connect(server).await?;
            let (limits, keys) = tokio::try_join!(c.get::<Limits>("limits"), c.get::<KeysResponse>("keys"))?;
            let data = serde_json::json!({ "server": c.base, "limits": limits, "keys": keys.keys });
            emit(o, &data, || {
                if let Some(map) = data["limits"].as_object() {
                    for (k, v) in map { println!("{k:<28} {}", display(v)); }
                }
                for k in &keys.keys {
                    println!("{:<28} {}", format!("keys.{}", k.name), if k.set { k.masked.as_deref().unwrap_or("set") } else { "-" });
                }
                println!("\nLive settings of {} apply at once.", c.base);
            });
            return Ok(());
        }
        ConfigCmd::Get { key } => (key, Action::Get),
        ConfigCmd::Set { key, value, stdin } => (key, Action::Set(read_value(value, stdin)?)),
        ConfigCmd::Unset { key } => (key, Action::Unset),
    };
    let key = key.trim().to_ascii_lowercase().replace('-', "_");
    let c = Client::connect(server).await?;
    if let Some(name) = key.strip_prefix("keys.") {
        if matches!(action, Action::Get) {
            let keys: KeysResponse = c.get("keys").await?;
            let k = keys.keys.into_iter().find(|k| k.name == name)
                .ok_or_else(|| CliError::new(exit::USAGE, format!("unknown key `{key}`")))?;
            emit(o, &k, || println!("{}", if k.set { k.masked.as_deref().unwrap_or("set") } else { "-" }));
            return Ok(());
        }
        let unset = matches!(action, Action::Unset);
        if !confirm(o, &format!("{} {name} on {}", if unset { "remove" } else { "set" }, c.base), "")? { return Ok(()); }
        let value = match action {
            Action::Unset => String::new(),
            Action::Set(Some(v)) if !v.is_empty() => v,
            Action::Set(None) if !o.json || !std::io::stdin().is_terminal() => ask_secret(&format!("Value for {name}"))?,
            _ => return Err(CliError::new(exit::USAGE, "provide a value with --stdin or use config unset")),
        };
        if !unset && value.trim().is_empty() {
            return Err(CliError::new(exit::USAGE, "use config unset to remove a key"));
        }
        let r: SetKeysResponse = c.put("keys", &SetKeysRequest { values: BTreeMap::from([(name.to_string(), value)]) }).await?;
        emit(o, &r, || println!("{} {name}. Active at once.", if unset { "Removed" } else { "Saved" }));
        return Ok(());
    }

    let old: Limits = c.get("limits").await?;
    let Value::Object(mut map) = serde_json::json!(old) else { return Err("unexpected limits".into()) };
    let current = map.get(&key).ok_or_else(|| CliError::new(exit::USAGE, format!("`{key}` is not a live setting"))
        .hint(format!("Live settings: {} and keys.<name>", map.keys().cloned().collect::<Vec<_>>().join(", "))))?;
    let value = match action {
        Action::Get => {
            emit(o, &serde_json::json!({ (key): current }), || println!("{}", display(current)));
            return Ok(());
        }
        Action::Unset => serde_json::json!(Limits::default())[&key].clone(),
        Action::Set(None) => return Err(CliError::new(exit::USAGE, format!("give a value: glyph config set {key} <value> --server <url>"))),
        Action::Set(Some(raw)) => match current {
            Value::Bool(_) => match raw.trim().to_ascii_lowercase().as_str() {
                "true" | "on" | "yes" | "1" => Value::Bool(true),
                "false" | "off" | "no" | "0" => Value::Bool(false),
                _ => return Err(CliError::new(exit::USAGE, format!("{key} takes true or false"))),
            },
            Value::Number(_) => raw.trim().parse::<u64>().map(Value::from)
                .map_err(|_| CliError::new(exit::USAGE, format!("{key} takes a whole number")))?,
            _ if key.ends_with("_app_version") => serde_json::json!(parse_min_app_version(&raw)),
            _ => Value::String(raw),
        },
    };
    map.insert(key, value);
    let new: Limits = serde_json::from_value(Value::Object(map)).map_err(|e| CliError::new(exit::USAGE, e.to_string()))?;
    if let Some(l) = save_limits(&c, o, &old, new).await? { emit(o, &l, || {}); }
    Ok(())
}

// ------------------------------------------------------------------ status

/// `glyph status`: the CLI, the selected server and what runs on it.
pub async fn overview(server: Option<String>, quick: bool, o: Opts) -> Result<(), CliError> {
    let cli = env!("CARGO_PKG_VERSION");
    let base = selected_server(server)?;
    let Some(base) = base else {
        emit(o, &serde_json::json!({ "cli": cli, "server": null }), || {
            println!("CLI        {cli}");
            println!("Server     none selected (glyph remote login <url>, or --server <url>)");
        });
        return Ok(());
    };
    let c = Client::connect(Some(base.clone())).await?;
    let (status, stats) = fetch_overview(&c, quick).await?;
    emit(o, &serde_json::json!({ "cli": cli, "server": base, "status": status, "stats": stats }), || {
        println!("CLI        {cli}");
        print_status(&base, &status);
        if let Some(s) = &stats {
            println!();
            print_stats(s);
        }
        println!("\nDeeper checks: glyph doctor (this machine), glyph check all --server {base}");
    });
    Ok(())
}

async fn fetch_overview(c: &Client, quick: bool) -> Result<(StatusResponse, Option<StatsResponse>), CliError> {
    tokio::try_join!(c.get::<StatusResponse>("status"), async {
        Ok(if quick { None } else { c.get::<StatsResponse>("stats").await.ok() })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn mock_server(app: axum::Router) -> (Client, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Client { http: reqwest::Client::builder().no_proxy().build().unwrap(), base, access: "test".into() };
        (client, server)
    }

    #[tokio::test]
    async fn account_paging_preserves_search_and_refuses_incomplete_results() {
        let route = axum::routing::get(|uri: axum::http::Uri| async move {
            let query: BTreeMap<_, _> = url::form_urlencoded::parse(uri.query().unwrap().as_bytes()).into_owned().collect();
            let offset = query["offset"].parse::<u32>().unwrap();
            assert_eq!(query["limit"], "1");
            let id = match query["q"].as_str() {
                "abc&x" => offset,
                "repeat" => 1,
                _ => panic!("missing filter"),
            };
            serde_json::json!({"total":3, "limit":1, "offset":offset, "accounts":[{
                "id":format!("u{id}"), "handle":format!("abc{id}"), "created_at":1,
                "device_limit":5, "devices":0, "sync_bytes":0
            }]}).to_string()
        });
        let app = axum::Router::new().route("/admin/v1/accounts", route);
        let (client, server) = mock_server(app).await;
        let page = account_pages(&client, "abc&x", 1, 1, false).await.unwrap();
        assert_eq!(page.accounts.len(), 1);
        let all = account_pages(&client, "abc&x", 1, 1, true).await.unwrap();
        assert_eq!(all.accounts.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["u1", "u2"]);
        assert!(account_pages(&client, "repeat", 1, 0, true).await.is_err());
        server.abort();
    }

    #[tokio::test]
    async fn account_deletion_requires_consent_and_pins_the_previewed_id() {
        use std::sync::{Arc, Mutex};
        let deletes = Arc::new(Mutex::new(Vec::new()));
        let recorded = deletes.clone();
        let route = axum::routing::get(|| async {
            r#"{"handle":"alice","id":"u_1","devices":[],"device_limit":5,"created_at":1}"#
        }).delete(move |body: axum::body::Bytes| async move {
            recorded.lock().unwrap().push(serde_json::from_slice::<serde_json::Value>(&body).unwrap());
            r#"{"handle":"alice","id":"u_1","deleted":true}"#
        });
        let app = axum::Router::new().route("/admin/v1/accounts/alice", route);
        let (client, server) = mock_server(app).await;
        let script = Opts { json: true, ..Default::default() };
        let confirmed = Opts { yes: true, ..script };
        delete_account(&client, "alice", Opts { dry_run: true, ..confirmed }).await.unwrap();
        assert_eq!(delete_account(&client, "alice", script).await.unwrap_err().code, exit::USAGE);
        assert!(deletes.lock().unwrap().is_empty());
        delete_account(&client, "alice", confirmed).await.unwrap();
        assert_eq!(*deletes.lock().unwrap(), [serde_json::json!({"confirm_handle":"alice","expected_id":"u_1"})]);
        server.abort();
    }

    #[test]
    fn cli_commands_and_flags_parse() {
        use clap::Parser;
        #[derive(Parser)] struct Cli { #[command(flatten)] remote: super::RemoteArgs }
        for (value, expected) in [("true", true), ("false", false)] {
            let cli = Cli::try_parse_from(["test", "limits", "--require-account", value]).unwrap();
            let super::RemoteCmd::Limits { require_account, .. } = cli.remote.cmd else { panic!("wrong command") };
            assert_eq!(require_account, Some(expected));
        }
        assert!(Cli::try_parse_from(["test", "limits", "--require-account"]).is_err());

        let cli = Cli::try_parse_from(["test", "limits", "--playlist-max-tracks", "8000", "--youtube-per-day", "200"]).unwrap();
        let super::RemoteCmd::Limits { playlist_max_tracks, youtube_per_day, .. } = cli.remote.cmd else { panic!("wrong command") };
        assert_eq!((playlist_max_tracks, youtube_per_day), (Some(8000), Some(200)));

        for flag in ["--r2-max-gb", "--audio-max-gb"] {
            let args = Cli::try_parse_from(["test", "limits", "--d1-max-mb", "250", flag, "20"]).unwrap();
            match args.remote.cmd {
                super::RemoteCmd::Limits { d1_max_mb, audio_max_gb, .. } => {
                    assert_eq!((d1_max_mb, audio_max_gb), (Some(250), Some(20)));
                }
                _ => panic!("wrong command"),
            }
        }

        let cli = Cli::try_parse_from(["t", "ban", "account", "@Kasto", "--no-ip", "--days", "7", "--reason", "spam"]).unwrap();
        let super::RemoteCmd::Ban { cmd: super::BanCmd::Account { handle, no_ip, no_hardware, opts } } = cli.remote.cmd else { panic!("wrong command") };
        assert_eq!((handle.as_str(), no_ip, no_hardware, opts.days), ("kasto", true, false, Some(7)));
        assert!(Cli::try_parse_from(["t", "accounts", "delete", "ka/sto"]).is_err());
        assert!(Cli::try_parse_from(["t", "accounts", "delete"]).is_err());
        for args in [
            vec!["t", "ban", "ip", "203.0.113.0/24"],
            vec!["t", "ban", "device", "kasto", "d_1"],
            vec!["t", "unban", "203.0.113.0/24"],
            vec!["t", "accounts", "revoke", "kasto"],
            vec!["t", "accounts", "delete", "@Kasto"],
            vec!["t", "accounts", "list", "--search", "kasto", "--limit", "50", "--offset", "10"],
            vec!["t", "accounts", "max-accounts", "100"],
            vec!["t", "accounts", "storage-limit", "80"],
        ] {
            assert!(Cli::try_parse_from(args).is_ok());
        }
        let lim = Cli::try_parse_from(["t", "limits", "--max-accounts", "250", "--account-max-mb", "100", "--min-app-version", "0.13.0"]).unwrap();
        let super::RemoteCmd::Limits { max_accounts, account_max_mb, min_app_version, .. } = lim.remote.cmd else { panic!("wrong command") };
        assert_eq!((max_accounts, account_max_mb, min_app_version.as_deref()), (Some(250), Some(100), Some("0.13.0")));
    }

    #[test]
    fn urls_are_normalised_and_https_enforced() {
        assert_eq!(normalize_url("glyph.example.com/").unwrap(), "https://glyph.example.com");
        assert_eq!(normalize_url("127.0.0.1:8787").unwrap(), "http://127.0.0.1:8787");
        assert_eq!(normalize_url("http://localhost:8787").unwrap(), "http://localhost:8787");
        assert!(normalize_url("http://glyph.example.com").is_err());
    }

    #[tokio::test]
    async fn account_arguments_and_limit_changes_are_checked() {
        assert_eq!(parse_handle(" @Kasto ").unwrap(), "kasto");
        assert!(parse_handle("a/../b").is_err());
        assert_eq!(parse_limit("Default").unwrap(), None);
        assert_eq!(parse_limit("10").unwrap(), Some(10));
        assert_eq!(parse_limit("0").unwrap_err().code, exit::USAGE);
        assert!(parse_limit("101").is_err());
        assert_eq!(parse_min_app_version("0.13.0").as_deref(), Some("0.13.0"));
        assert_eq!(parse_min_app_version("none"), None);

        let old = Limits::default();
        let new = Limits { rate_limit_per_min: 30, youtube_per_day: 200, ..old.clone() };
        let d = diff(&old, &new);
        assert_eq!(d.len(), 2);
        assert!(d.iter().any(|(k, a, b)| k == "rate_limit_per_min" && a == "60" && b == "30"));
        assert!(confirm(Opts { dry_run: true, ..Default::default() }, "x", "").is_ok_and(|go| !go));
        assert!(confirm(Opts { yes: true, ..Default::default() }, "x", "").unwrap());

        // Even with --yes, a preview must never write limits or query usage for a prompt.
        use std::sync::{Arc, Mutex};
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| async move {
            recorded.lock().unwrap().push(uri.path().to_owned());
            if uri.path() == "/admin/v1/status" {
                serde_json::json!({"server_version":"1.0.0", "protocol_version":1, "platform":"native",
                    "providers":[], "limits":Limits::default(), "capabilities":Capabilities::default()}).to_string()
            } else {
                "unsupported".into()
            }
        });
        let (client, server) = mock_server(app).await;
        let opts = Opts { yes: true, json: true, dry_run: true };
        assert!(save_limits(&client, opts, &old, new).await.unwrap().is_none());
        assert!(calls.lock().unwrap().is_empty());
        assert!(fetch_overview(&client, true).await.unwrap().1.is_none());
        assert_eq!(*calls.lock().unwrap(), ["/admin/v1/status"]);
        assert!(fetch_overview(&client, false).await.unwrap().1.is_none(), "unsupported stats must not hide status");
        assert_eq!(calls.lock().unwrap().iter().filter(|s| *s == "/admin/v1/stats").count(), 1);
        server.abort();
    }
}

/// Resolve a target without prompting or exposing a stored refresh token.
pub fn selected_server(explicit: Option<String>) -> Result<Option<String>,String> {
    explicit.or_else(||load_profile().default).map(|s|normalize_url(&s)).transpose()
}
