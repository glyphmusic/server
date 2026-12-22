//! `glyph config`: read and change `server.toml` without editing it by hand.
//! Every option is listed with its default and the environment variable that
//! overrides it; API keys are never printed, only whether they are set.

use crate::{exit::{self, CliError}, remote::{emit, Opts}, settings::{self, FileConfig}, ui};
use anstream::{eprintln, println};
use clap::Subcommand;
use std::path::Path;

#[derive(Subcommand)]
pub enum ConfigCmd {
    /// List every option with its value, where it comes from and its default
    List,
    /// Print one option (`keys.*` only shows whether it is set)
    Get { key: String },
    /// Change an option. Omit a secret to enter it without echo, or pipe it with --stdin
    Set {
        key: String,
        value: Option<String>,
        /// Read one line from standard input, keeping secrets out of shell history
        #[arg(long, conflicts_with = "value")]
        stdin: bool,
    },
    /// Remove an option so its default applies again
    Unset { key: String },
    /// Print the path of the config file
    Path,
}

pub fn read_value(value: Option<String>, stdin: bool) -> Result<Option<String>, CliError> {
    if !stdin { return Ok(value); }
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).map_err(|e| e.to_string())?;
    if line.trim().is_empty() {
        return Err(CliError::new(exit::USAGE, "expected a non-empty value on standard input"));
    }
    Ok(Some(line.trim_end_matches(['\r', '\n']).to_string()))
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Text,
    Int,
    Bool,
    Secret,
}

struct Opt {
    key: &'static str,
    kind: Kind,
    env: Option<&'static str>,
    default: &'static str,
    help: &'static str,
}

const fn opt(key: &'static str, kind: Kind, env: Option<&'static str>, default: &'static str, help: &'static str) -> Opt {
    Opt { key, kind, env, default, help }
}

const OPTS: &[Opt] = &[
    opt("bind", Kind::Text, Some("GLYPH_BIND"), "0.0.0.0:8787 (443 with tls)", "address and port to listen on"),
    opt("public_url", Kind::Text, Some("GLYPH_PUBLIC_URL"), "-", "URL clients use, e.g. https://glyph.example.com"),
    opt("service_domain", Kind::Text, Some("GLYPH_SERVICE_DOMAIN"), "glyph.my", "service domain for links, docs and product hosts"),
    opt("cache_dir", Kind::Text, Some("GLYPH_CACHE_DIR"), "in memory", "directory for the response cache"),
    opt("cache_entries", Kind::Int, Some("GLYPH_CACHE_ENTRIES"), "10000", "cached responses kept"),
    opt("trust_proxy", Kind::Bool, Some("GLYPH_TRUST_PROXY"), "false", "read client IPs from X-Forwarded-For (behind a reverse proxy)"),
    opt("rate_limit_per_min", Kind::Int, Some("GLYPH_RATE_LIMIT_PER_MIN"), "60", "anonymous requests per minute and IP"),
    opt("require_account", Kind::Bool, Some("GLYPH_REQUIRE_ACCOUNT"), "false", "only signed-in apps may use the API"),
    opt("youtube_daily_budget_units", Kind::Int, Some("YOUTUBE_DAILY_BUDGET_UNITS"), "9000", "YouTube Data API units per day"),
    opt("ytdlp_path", Kind::Text, Some("YTDLP_PATH"), "from PATH", "yt-dlp executable for YouTube"),
    opt("rdlp_path", Kind::Text, Some("GLYPH_RDLP_PATH"), "next to binary / PATH", "r-dlp executable for fast YouTube audio"),
    opt("proxy_audio", Kind::Bool, Some("GLYPH_PROXY_AUDIO"), "true", "stream audio through this server"),
    opt("playlist_max_tracks", Kind::Int, None, "5000", "maximum songs per playlist (1-50000)"),
    opt("account_max_mb", Kind::Int, None, "50", "space per account in MB: synced data and pictures (1-10000)"),
    opt("max_accounts", Kind::Int, Some("GLYPH_MAX_ACCOUNTS"), "0 (no limit)", "maximum total accounts allowed on this server (0 = no limit)"),
    opt("import_max_pages", Kind::Int, None, "5", "pages fetched per playlist import"),
    opt("youtube_per_day", Kind::Int, None, "0 (no limit)", "YouTube songs per account or address and day"),
    opt("update_repo", Kind::Text, Some("GLYPH_SERVER_REPO"), "glyphmusic/server", "GitHub repository used for updates"),
    opt("min_app_version", Kind::Text, Some("GLYPH_MIN_APP_VERSION"), "- (every version)", "oldest Glyph app version that still works; older apps are told to update"),
    opt("stable_app_version", Kind::Text, None, "- (GitHub decides)", "app release the Stable update channel offers"),
    opt("latest_app_version", Kind::Text, None, "- (newest)", "app release the Latest update channel offers"),
    opt("web_dir", Kind::Text, Some("GLYPH_WEB_DIR"), "- (disabled)", "folder with the built web player served at /web"),
    opt("tls.domain", Kind::Text, Some("GLYPH_TLS_DOMAIN"), "-", "domain for automatic Let's Encrypt HTTPS"),
    opt("tls.email", Kind::Text, Some("GLYPH_TLS_EMAIL"), "-", "contact address for Let's Encrypt"),
    opt("tls.cache_dir", Kind::Text, None, "tls-cache next to server.toml", "where certificates are kept"),
    opt("tls.staging", Kind::Bool, None, "false", "use the Let's Encrypt staging environment"),
    opt("keys.youtube_api_key", Kind::Secret, Some("YOUTUBE_API_KEY"), "-", "YouTube Data API key (playlist import)"),
    opt("keys.jamendo_client_id", Kind::Secret, Some("JAMENDO_CLIENT_ID"), "-", "Jamendo client ID"),
    opt("keys.soundcloud_client_id", Kind::Secret, Some("SOUNDCLOUD_CLIENT_ID"), "-", "SoundCloud client ID"),
    opt("keys.soundcloud_client_secret", Kind::Secret, Some("SOUNDCLOUD_CLIENT_SECRET"), "-", "SoundCloud client secret"),
    opt("keys.spotify_client_id", Kind::Secret, Some("SPOTIFY_CLIENT_ID"), "-", "Spotify client ID (playlist import)"),
    opt("keys.spotify_client_secret", Kind::Secret, Some("SPOTIFY_CLIENT_SECRET"), "-", "Spotify client secret"),
    opt("keys.lastfm_api_key", Kind::Secret, Some("LASTFM_API_KEY"), "-", "Last.fm API key (radio, similar artists)"),
];

fn find(key: &str) -> Result<&'static Opt, String> {
    let key = key.trim().to_ascii_lowercase().replace('-', "_");
    // `glyph config set lastfm_api_key ...` works without the `keys.` prefix.
    OPTS.iter()
        .find(|o| o.key == key || o.key.strip_prefix("keys.") == Some(key.as_str()))
        .ok_or_else(|| format!("unknown option `{key}`; `glyph config list` shows all options"))
}

fn parse(opt: &Opt, raw: &str) -> Result<toml::Value, String> {
    let raw = raw.trim();
    match opt.kind {
        Kind::Bool => match raw.to_ascii_lowercase().as_str() {
            "true" | "on" | "yes" | "1" => Ok(true.into()),
            "false" | "off" | "no" | "0" => Ok(false.into()),
            _ => Err(format!("{}: use true or false", opt.key)),
        },
        Kind::Int => {
            let n = raw.parse::<u32>().map_err(|_| format!("{}: use a whole number", opt.key))?;
            let range = match opt.key {
                "playlist_max_tracks" => 1..=50_000,
                "account_max_mb" => 1..=10_000,
                "max_accounts" => 0..=1_000_000,
                "youtube_per_day" => 0..=100_000,
                _ => 0..=u32::MAX,
            };
            if !range.contains(&n) {
                return Err(format!("{}: use a number from {} to {}", opt.key, range.start(), range.end()));
            }
            Ok(toml::Value::Integer(n.into()))
        }
        Kind::Text | Kind::Secret => {
            if raw.is_empty() {
                return Err(format!("{}: empty value; use `glyph config unset {}`", opt.key, opt.key));
            }
            match opt.key {
                "bind" if raw.parse::<std::net::SocketAddr>().is_err() => Err("bind: use address:port, e.g. 0.0.0.0:8787".into()),
                "public_url" => crate::setup::validate_public_url(raw).map(toml::Value::String),
                "service_domain" => {
                    let s = raw.strip_prefix("https://").or_else(|| raw.strip_prefix("http://")).unwrap_or(raw).trim_end_matches('/').to_ascii_lowercase();
                    let ok = !s.is_empty()
                        && s.len() <= 253
                        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
                        && !s.starts_with(['.', '-', ':']);
                    if !ok {
                        Err("service_domain: use a domain like example.org".into())
                    } else {
                        Ok(s.into())
                    }
                }
                "tls.email" if !raw.contains('@') => Err("tls.email: not an e-mail address".into()),
                "update_repo" if raw.split('/').count() != 2 => Err("update_repo: use owner/name".into()),
                _ => Ok(raw.to_string().into()),
            }
        }
    }
}

fn load(path: &Path) -> Result<toml::Table, String> {
    match std::fs::read_to_string(path) {
        Ok(s) => s.parse::<toml::Table>().map_err(|e| settings::config_error(path, &s, e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(toml::Table::new()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn lookup<'a>(table: &'a toml::Table, key: &str) -> Option<&'a toml::Value> {
    match key.split_once('.') {
        Some((section, rest)) => table.get(section)?.as_table()?.get(rest),
        None => table.get(key),
    }
}

fn store(table: &mut toml::Table, key: &str, value: Option<toml::Value>) {
    match key.split_once('.') {
        Some((section, rest)) => {
            let sub = table.entry(section).or_insert_with(|| toml::Value::Table(toml::Table::new()));
            let Some(sub) = sub.as_table_mut() else { return };
            match value {
                Some(v) => {
                    sub.insert(rest.into(), v);
                }
                None => {
                    sub.remove(rest);
                }
            }
            if sub.is_empty() {
                table.remove(section);
            }
        }
        None => match value {
            Some(v) => {
                table.insert(key.into(), v);
            }
            None => {
                table.remove(key);
            }
        },
    }
}

fn shown(opt: &Opt, v: &toml::Value) -> String {
    match (opt.kind, v) {
        (Kind::Secret, _) => "set".into(),
        (_, toml::Value::String(s)) => s.clone(),
        _ => v.to_string(),
    }
}

fn env_value(opt: &Opt) -> Option<(&'static str, String)> {
    let name = opt.env?;
    std::env::var(name).ok().filter(|v| !v.trim().is_empty()).map(|v| (name, v))
}

#[derive(serde::Serialize)]
struct Setting {
    key: &'static str,
    value: String,
    source: &'static str,
    default: &'static str,
    env: Option<&'static str>,
    secret: bool,
    help: &'static str,
}

fn setting(table: &toml::Table, opt: &Opt) -> Setting {
    let secret = opt.kind == Kind::Secret;
    let default = if secret { "not set" } else { opt.default };
    let (value, source) = match (env_value(opt), lookup(table, opt.key)) {
        (Some((name, v)), _) => (if secret { "set".into() } else { v }, name),
        (None, Some(v)) => (shown(opt, v), "server.toml"),
        _ => (default.into(), "default"),
    };
    Setting { key: opt.key, value, source, default, env: opt.env, secret, help: opt.help }
}

#[derive(serde::Serialize)]
struct Change<'a> {
    path: &'a Path,
    key: &'static str,
    previous: Option<String>,
    value: Option<String>,
    overridden_by: Option<&'static str>,
    dry_run: bool,
}

fn usage(msg: String) -> CliError {
    CliError::new(exit::USAGE, msg)
}

/// Validate the same document for previews and real writes. Only display masked values.
fn change<'a>(path: &'a Path, key: &str, value: Option<&str>, dry_run: bool) -> Result<Change<'a>, CliError> {
    let opt = find(key).map_err(usage)?;
    let mut table = load(path)?;
    let value = value.map(|v| parse(opt, v)).transpose().map_err(usage)?;
    let result = Change {
        path, key: opt.key, dry_run,
        previous: lookup(&table, opt.key).map(|v| shown(opt, v)),
        value: value.as_ref().map(|v| shown(opt, v)),
        overridden_by: env_value(opt).map(|(name, _)| name),
    };
    store(&mut table, opt.key, value);
    let cfg: FileConfig = toml::Value::Table(table).try_into()
        .map_err(|_: toml::de::Error| "invalid configuration, check the setting types in server.toml")?;
    if !dry_run {
        for warning in settings::save(path, &cfg)? {
            eprintln!("{} {warning}", ui::warn("warning:"));
        }
    }
    Ok(result)
}

pub fn run(cmd: ConfigCmd, path: &Path, o: Opts) -> Result<(), CliError> {
    let edit = match cmd {
        ConfigCmd::Path => {
            emit(o, &serde_json::json!({"path":path}), || println!("{}", path.display()));
            return Ok(());
        }
        ConfigCmd::List => {
            let table = load(path)?;
            let settings: Vec<_> = OPTS.iter().map(|opt| setting(&table, opt)).collect();
            if o.json {
                println!("{}", serde_json::json!({"path":path, "settings":settings}));
            } else {
                let width = settings.iter().map(|s| s.key.len()).max().unwrap_or_default();
                println!("{} {}", ui::title("Options"), ui::muted(format!("({})", path.display())));
                let (default, changed): (Vec<_>, Vec<_>) = settings.into_iter().partition(|s| s.source == "default");
                if !changed.is_empty() {
                    println!("\n{}", ui::title("Changed"));
                    for s in changed {
                        println!("  {:width$}  {}  {}", s.key, ui::accent(&s.value), ui::muted(ui::fit(&format!("({}) {}", s.source, s.help), width + s.value.len() + 6)));
                    }
                }
                println!("\n{}", ui::title("Default"));
                let values = default.iter().map(|s| s.value.len()).max().unwrap_or_default();
                for s in default {
                    println!("  {:width$}  {:values$}  {}", s.key, s.value, ui::muted(ui::fit(s.help, width + values + 6)));
                }
                println!("\n{}", ui::hint("Change one with `glyph config set <option> <value>`, reset it with `glyph config unset <option>`."));
            }
            return Ok(());
        }
        ConfigCmd::Get { key } => {
            let opt = find(&key).map_err(usage)?;
            let s = setting(&load(path)?, opt);
            emit(o, &s, || {
                if s.secret && Some(s.source) == s.env { println!("set (env {})", s.source); }
                else { println!("{}", s.value); }
            });
            return Ok(());
        }
        ConfigCmd::Unset { key } => change(path, &key, None, o.dry_run)?,
        ConfigCmd::Set { key, value, stdin } => {
            let opt = find(&key).map_err(usage)?;
            let value = match read_value(value, stdin)? {
                Some(v) => v,
                None if opt.kind == Kind::Secret && o.dry_run => "preview".to_owned(),
                None if opt.kind == Kind::Secret && !o.json => dialoguer::Password::with_theme(ui::theme())
                    .with_prompt(opt.key).interact().map_err(|e| e.to_string())?,
                None => return Err(usage(format!("provide a value or pipe it to `glyph config set {} --stdin`", opt.key))),
            };
            change(path, &key, Some(&value), o.dry_run)?
        }
    };
    emit(o, &edit, || {
        println!("  {}  {} -> {}", edit.key, ui::muted(edit.previous.as_deref().unwrap_or("unset")), ui::accent(edit.value.as_deref().unwrap_or("unset")));
        if o.dry_run { println!("{} Nothing changed in {}.", ui::warn("Dry run."), path.display()); }
        else { println!("{} {}", ui::good("Saved."), ui::muted(format!("Restart the server to apply ({}).", path.display()))); }
        if let Some(name) = edit.overridden_by { println!("{} {name} overrides this setting.", ui::warn("note:")); }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_get_unset_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.toml");
        change(&path, "rate-limit-per-min", Some("120"), false).unwrap();
        change(&path, "tls.domain", Some("glyph.example.com"), false).unwrap();
        change(&path, "lastfm_api_key", Some("SECRETKEY"), false).unwrap();
        change(&path, "require_account", Some("on"), false).unwrap();
        let cfg = settings::load_file(&path, true).unwrap();
        assert_eq!(cfg.rate_limit_per_min, Some(120));
        assert_eq!(cfg.tls.domain.as_deref(), Some("glyph.example.com"));
        assert_eq!(cfg.keys.lastfm_api_key.as_deref(), Some("SECRETKEY"));
        assert_eq!(cfg.require_account, Some(true));
        let before = std::fs::read(&path).unwrap();
        let table = load(&path).unwrap();
        let settings: Vec<_> = OPTS.iter().map(|opt| setting(&table, opt)).collect();
        assert!(!serde_json::to_string(&settings).unwrap().contains("SECRETKEY"));
        let preview = change(&path, "lastfm_api_key", Some("NEWSECRET"), true).unwrap();
        assert!(!serde_json::to_string(&preview).unwrap().contains("SECRET"));
        change(&path, "tls.domain", None, true).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);
        change(&path, "tls.domain", None, false).unwrap();
        let cfg = settings::load_file(&path, true).unwrap();
        assert!(cfg.tls.domain.is_none());
        assert_eq!(cfg.rate_limit_per_min, Some(120));

        let bad_path = dir.path().join("bad.toml");
        assert!(change(&bad_path, "nope", Some("1"), false).is_err());
        assert!(change(&bad_path, "trust_proxy", Some("maybe"), false).is_err());
        assert!(change(&bad_path, "cache_entries", Some("-3"), false).is_err());
        assert!(change(&bad_path, "bind", Some("localhost"), false).is_err());
        assert!(change(&bad_path, "public_url", Some("glyph.example.com"), false).is_err());
        assert!(change(&bad_path, "service_domain", Some("evil.com/path"), false).is_err());
        change(&bad_path, "trust_proxy", Some("true"), true).unwrap();
        assert!(!bad_path.exists(), "nothing is written for invalid input");
        change(&bad_path, "service_domain", Some("https://Music.Example.org/"), false).unwrap();
        assert_eq!(settings::load_file(&bad_path, true).unwrap().service_domain.as_deref(), Some("music.example.org"));
    }

    #[test]
    fn every_option_is_a_real_config_field() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.toml");
        for o in OPTS {
            let v = match o.kind {
                Kind::Bool => "true",
                Kind::Int => "7",
                _ if o.key == "bind" => "127.0.0.1:1",
                _ if o.key == "public_url" => "https://x.example",
                _ if o.key == "tls.email" => "a@b.c",
                _ if o.key == "update_repo" => "a/b",
                _ => "value",
            };
            change(&path, o.key, Some(v), false).unwrap_or_else(|e| panic!("{}: {e}", o.key));
            let text = std::fs::read_to_string(&path).unwrap();
            let leaf = o.key.rsplit('.').next().unwrap();
            assert!(text.contains(leaf), "{} was dropped by FileConfig", o.key);
        }
    }
}
