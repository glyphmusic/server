use glyph_protocol::ProviderId;

/// Server-held provider credentials. Never serialized, never logged.
#[derive(Clone, Default)]
pub struct Secrets {
    pub youtube_api_key: Option<String>,
    pub jamendo_client_id: Option<String>,
    pub soundcloud_client_id: Option<String>,
    pub soundcloud_client_secret: Option<String>,
    pub spotify_client_id: Option<String>,
    pub spotify_client_secret: Option<String>,
    pub lastfm_api_key: Option<String>,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let set = |o: &Option<String>| if o.is_some() { "<set>" } else { "<unset>" };
        f.debug_struct("Secrets")
            .field("youtube_api_key", &set(&self.youtube_api_key))
            .field("jamendo_client_id", &set(&self.jamendo_client_id))
            .field("soundcloud_client_id", &set(&self.soundcloud_client_id))
            .field("soundcloud_client_secret", &set(&self.soundcloud_client_secret))
            .field("spotify_client_id", &set(&self.spotify_client_id))
            .field("spotify_client_secret", &set(&self.spotify_client_secret))
            .field("lastfm_api_key", &set(&self.lastfm_api_key))
            .finish()
    }
}

/// [`Config::ytdlp_path`] on a Worker: the companion runs the commands.
pub const REMOTE_YTDLP: &str = "remote";

/// Key names accepted by the admin API / `server.toml` / Worker secrets
/// (the latter in upper case), with the provider each belongs to.
pub const KEY_NAMES: [(&str, ProviderId); 7] = [
    ("youtube_api_key", ProviderId::YouTube),
    ("jamendo_client_id", ProviderId::Jamendo),
    ("soundcloud_client_id", ProviderId::SoundCloud),
    ("soundcloud_client_secret", ProviderId::SoundCloud),
    ("spotify_client_id", ProviderId::Spotify),
    ("spotify_client_secret", ProviderId::Spotify),
    ("lastfm_api_key", ProviderId::LastFm),
];

/// Show only the last 4 characters, and only for keys long enough that this
/// reveals little; shorter values are fully hidden.
pub fn mask_secret(s: &str) -> String {
    let n = s.chars().count();
    if n >= 12 {
        let tail: String = s.chars().skip(n - 4).collect();
        format!("****{tail}")
    } else {
        "****".to_string()
    }
}

impl Secrets {
    fn slot(&mut self, name: &str) -> Option<&mut Option<String>> {
        Some(match name {
            "youtube_api_key" => &mut self.youtube_api_key,
            "jamendo_client_id" => &mut self.jamendo_client_id,
            "soundcloud_client_id" => &mut self.soundcloud_client_id,
            "soundcloud_client_secret" => &mut self.soundcloud_client_secret,
            "spotify_client_id" => &mut self.spotify_client_id,
            "spotify_client_secret" => &mut self.spotify_client_secret,
            "lastfm_api_key" => &mut self.lastfm_api_key,
            _ => return None,
        })
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        match name {
            "youtube_api_key" => self.youtube_api_key.as_deref(),
            "jamendo_client_id" => self.jamendo_client_id.as_deref(),
            "soundcloud_client_id" => self.soundcloud_client_id.as_deref(),
            "soundcloud_client_secret" => self.soundcloud_client_secret.as_deref(),
            "spotify_client_id" => self.spotify_client_id.as_deref(),
            "spotify_client_secret" => self.spotify_client_secret.as_deref(),
            "lastfm_api_key" => self.lastfm_api_key.as_deref(),
            _ => None,
        }
    }

    /// Set (or with `None`/empty clear) a key by name; false for unknown names.
    pub fn set(&mut self, name: &str, value: Option<String>) -> bool {
        let v = value.map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        match self.slot(name) {
            Some(s) => {
                *s = v;
                true
            }
            None => false,
        }
    }

    /// Treat empty / whitespace-only values as unset and trim the rest.
    pub fn normalized(mut self) -> Self {
        for f in [
            &mut self.youtube_api_key,
            &mut self.jamendo_client_id,
            &mut self.soundcloud_client_id,
            &mut self.soundcloud_client_secret,
            &mut self.spotify_client_id,
            &mut self.spotify_client_secret,
            &mut self.lastfm_api_key,
        ] {
            if let Some(s) = f.as_mut() {
                *s = s.trim().to_string();
            }
            if f.as_deref() == Some("") {
                *f = None;
            }
        }
        self
    }
}

/// Supporter integrations. Never prints secrets in Debug.
#[derive(Clone, Default)]
pub struct SupporterConfig {
    /// Buy Me a Coffee webhook signing secret (`BMC_WEBHOOK_SECRET`).
    pub bmc_webhook_secret: Option<String>,
    /// Conversion rate for USD tiers in the EUR supporter ledger.
    pub github_sponsors_eur_cents_per_usd: Option<u64>,
    pub github_sponsors_webhook_secret: Option<String>,
    /// Resend API key for sending claim-code emails (`RESEND_API_KEY`).
    pub resend_api_key: Option<String>,
    /// Sender address for claim-code emails (`RESEND_FROM`, default `Glyph <noreply@glyph.my>`).
    pub resend_from: Option<String>,
}

impl std::fmt::Debug for SupporterConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let set = |o: &Option<String>| if o.is_some() { "<set>" } else { "<unset>" };
        f.debug_struct("SupporterConfig")
            .field("bmc_webhook_secret", &set(&self.bmc_webhook_secret))
            .field("github_sponsors_webhook_secret", &set(&self.github_sponsors_webhook_secret))
            .field("resend_api_key", &set(&self.resend_api_key))
            .field("resend_from", &self.resend_from)
            .finish()
    }
}

/// Owner token of the status service (`STATUS_ADMIN_TOKEN`), which sends
/// messages to every open app. Never printed in Debug.
#[derive(Clone)]
pub struct StatusToken(pub String);

impl std::fmt::Debug for StatusToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<set>")
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    /// SHA-256 of the optional self-hosted server bearer (never an account token).
    pub server_bearer_hash: Option<String>,
    /// The host implements the streaming /v1/audio endpoint.
    pub proxy_audio: bool,
    /// Require a live account session for /v1 API calls (login and health stay public).
    pub require_account: bool,
    pub secrets: Secrets,
    pub server_version: String,
    /// Anonymous requests/minute; verified accounts get 4x, fixed IP ceiling 8x.
    pub rate_limit_per_min: u32,
    /// Multiplies the fixed per-action account limits (logins, jams,
    /// profiles, ...); 1 = as built. Only for test copies (RATE_LIMIT_SCALE).
    pub limit_scale: u32,
    pub provider_timeout_ms: u64,
    /// Stop YouTube Data API reads at this many units per UTC day.
    /// Search through yt-dlp does not consume this API budget.
    pub youtube_daily_budget_units: u64,
    /// yt-dlp executable used for YouTube search. `None` = yt-dlp is not
    /// available on this platform (Cloudflare Workers), so search is off.
    pub ytdlp_path: Option<String>,
    /// Max pages fetched per playlist import (Workers free plan: 50 subrequests).
    pub import_max_pages: u32,
    pub playlist_max_tracks: usize,
    /// Switch for the yt-dlp companion, changed with `remote companion on|off`.
    pub companion_enabled: bool,
    /// AI assistants may reach signed-in apps through this server (MCP relay,
    /// `/mcp` + OAuth). Changed with `remote mcp on|off`.
    pub mcp_relay: bool,
    /// YouTube songs per account (signed in) or per address (guests) and
    /// day through this server; 0 = no limit. `remote limits --youtube-per-day`.
    pub youtube_per_day: u32,
    /// Operator bans, checked before every request (`remote ban ...`).
    pub bans: std::sync::Arc<crate::bans::BanList>,
    /// Days / GB of companion audio kept in R2 (Worker).
    pub audio_cache_days: u32,
    pub audio_cache_max_gb: u32,
    pub d1_max_mb: u32,
    /// Space one account may use on this server (synced data and pictures), in MB.
    pub account_max_mb: u32,
    /// Maximum total accounts allowed on this server; 0 = no limit.
    pub max_accounts: u32,
    pub audius_app_name: String,
    /// Argon2id PHC hash of the admin password. `None` = admin API disabled.
    pub admin_password_hash: Option<String>,
    /// Origin of short playlist links (`https://glyph.my` -> `https://glyph.my/p/<id>`).
    /// `None` = links point at the host the request came in on.
    pub share_origin: Option<String>,
    /// Service domain for site links, docs, error directory and product hosts
    /// (`""` = `glyph.my`, `GLYPH_SERVICE_DOMAIN` / `SERVICE_DOMAIN`).
    pub service_domain: String,
    /// Oldest app version that still works with this server (`"0.13.0"`),
    /// set after a change that breaks older apps. Those apps are told to
    /// update (`/v1/health`) and their other API calls get 426. `None` =
    /// every version.
    pub min_app_version: Option<String>,
    /// App release the Stable update channel offers (`None` = GitHub's choice).
    pub stable_app_version: Option<String>,
    /// App release the Latest update channel offers (`None` = newest).
    pub latest_app_version: Option<String>,
    /// Buy Me a Coffee webhook and Resend email settings for supporter codes.
    pub supporter: SupporterConfig,
    /// `None` = messages to every app are not available on this server.
    pub status_token: Option<StatusToken>,
    /// Cloudflare plan chosen by the operator (`auto` follows the check).
    pub cloudflare_plan: CloudflarePlan,
    /// Set only on Cloudflare Workers: what the daily self check found
    /// (`None` = not checked yet, treated as Free).
    pub cloudflare: Option<CloudflareInfo>,
}

/// Cloudflare Workers plan setting. Free allows 50 subrequests (and D1
/// queries) per invocation and 10 ms CPU, Workers Paid 1000+ and 30 s.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CloudflarePlan {
    #[default]
    Auto,
    Free,
    Paid,
}

/// What the Worker found about its own plan (read-only in `/admin/v1/limits`).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CloudflareInfo {
    /// `free` or `paid`; `None` until the first check ran.
    #[serde(default)]
    pub detected: Option<CloudflarePlan>,
    /// Unix milliseconds of the last check.
    #[serde(default)]
    pub checked_at: Option<u64>,
    /// Set while a check runs; a check that never finished means Free.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe_started: Option<u64>,
}

/// Per-request work bounds that depend on the Cloudflare plan. Free keeps
/// every request inside 50 subrequests and 10 ms CPU; Paid (and the native
/// server, which has no such limits) may do much more in one go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub paid: bool,
}

impl Budget {
    fn pick<T>(&self, free: T, paid: T) -> T { if self.paid { paid } else { free } }
    /// Album tracklists indexed per artist request.
    pub fn albums_per_call(&self) -> usize { self.pick(14, 50) }
    /// Deezer album pages (100 releases each) fetched per artist.
    pub fn album_pages(&self) -> usize { self.pick(2, 4) }
    /// Uncached artists resolved per `POST /v1/artists/meta` batch.
    pub fn meta_uncached(&self) -> usize { self.pick(10, 25) }
    /// Uncached explicit-rating lookups per track list.
    pub fn rating_lookups(&self) -> usize { self.pick(10, 20) }
    /// Live artist tag lookups per recommendation request.
    pub fn live_tag_lookups(&self) -> usize { self.pick(4, 12) }
    /// Cache cleanup batches (up to 1000 files each) per run.
    pub fn trim_batches(&self) -> u32 { self.pick(3, 20) }
    /// R2 inventory pages (1000 objects each) per maintenance tick.
    pub fn inventory_pages(&self) -> u32 { self.pick(2, 10) }
}

impl Config {
    /// True when the larger Workers Paid budget applies. The native server
    /// is not on Cloudflare and always gets it.
    pub fn paid_plan(&self) -> bool {
        match self.cloudflare_plan {
            CloudflarePlan::Paid => true,
            CloudflarePlan::Free => false,
            CloudflarePlan::Auto => match &self.cloudflare {
                None => true,
                Some(info) => info.detected == Some(CloudflarePlan::Paid),
            },
        }
    }
    pub fn budget(&self) -> Budget {
        Budget { paid: self.paid_plan() }
    }
}

impl Config {
    pub fn new(secrets: Secrets) -> Self {
        Self {
            server_bearer_hash: None,
            proxy_audio: false,
            require_account: false,
            secrets: secrets.normalized(),
            server_version: crate::SERVER_VERSION.to_string(),
            rate_limit_per_min: 60,
            limit_scale: 1,
            provider_timeout_ms: 4000,
            youtube_daily_budget_units: 9000,
            ytdlp_path: None,
            import_max_pages: 5,
            playlist_max_tracks: 5_000,
            companion_enabled: true,
            mcp_relay: true,
            youtube_per_day: 0,
            bans: Default::default(),
            audio_cache_days: 15,
            audio_cache_max_gb: 10,
            d1_max_mb: 500,
            account_max_mb: 50,
            max_accounts: 0,
            audius_app_name: "glyph".to_string(),
            admin_password_hash: None,
            share_origin: None,
            service_domain: String::new(),
            min_app_version: None,
            stable_app_version: None,
            latest_app_version: None,
            supporter: SupporterConfig::default(),
            status_token: None,
            cloudflare_plan: CloudflarePlan::Auto,
            cloudflare: None,
        }
    }

    /// yt-dlp runs on the companion, not on this machine (Cloudflare Worker).
    pub fn ytdlp_is_remote(&self) -> bool {
        self.ytdlp_path.as_deref() == Some(REMOTE_YTDLP)
    }

    pub fn provider_enabled(&self, id: ProviderId) -> bool {
        let s = &self.secrets;
        match id {
            ProviderId::Audius | ProviderId::Archive | ProviderId::Deezer | ProviderId::LrcLib => true,
            ProviderId::Jamendo => s.jamendo_client_id.is_some(),
            ProviderId::SoundCloud => {
                s.soundcloud_client_id.is_some() && s.soundcloud_client_secret.is_some()
            }
            // Search needs yt-dlp; the API key alone only enables playlist import.
            ProviderId::YouTube => self.ytdlp_path.is_some(),
            ProviderId::Spotify => s.spotify_client_id.is_some() && s.spotify_client_secret.is_some(),
            ProviderId::LastFm => s.lastfm_api_key.is_some(),
            // MusicBrainz is not served by this server.
            ProviderId::MusicBrainz => false,
        }
    }

    pub fn enabled_providers(&self) -> Vec<ProviderId> {
        ProviderId::ALL.into_iter().filter(|p| self.provider_enabled(*p)).collect()
    }

    /// Providers queried by `/v1/search`.
    pub fn search_providers(&self) -> Vec<ProviderId> {
        use ProviderId::*;
        [Audius, Jamendo, Archive, SoundCloud, YouTube, Spotify, Deezer]
            .into_iter()
            .filter(|p| self.provider_enabled(*p))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masking_and_secrets_get_set() {
        assert_eq!(mask_secret("AIzaSyD-abcdefghijklmnop1234"), "****1234");
        assert_eq!(mask_secret("short"), "****");
        assert_eq!(mask_secret("elevenchars"), "****");
        assert_eq!(mask_secret("twelve_chars"), "****hars");
        assert_eq!(mask_secret(""), "****");
        assert!(mask_secret(&"x".repeat(500)).len() == 8);

        let mut s = Secrets::default();
        assert!(s.set("youtube_api_key", Some("  k  ".into())));
        assert_eq!(s.get("youtube_api_key"), Some("k"));
        assert!(s.set("youtube_api_key", Some("".into())));
        assert_eq!(s.get("youtube_api_key"), None);
        assert!(!s.set("nope", Some("x".into())));
        for (n, _) in KEY_NAMES {
            assert!(s.set(n, Some("v".into())), "{n}");
            assert_eq!(s.get(n), Some("v"));
        }
    }
}
