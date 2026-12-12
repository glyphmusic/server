//! Native implementation of the admin host: persists to `server.toml`, serves
//! the log ring buffer and drives self-update.

use crate::logbuf::LogBuffer;
use crate::settings::{load_file, save};
use crate::update;
use async_trait::async_trait;
use glyph_server_core::admin::host::{AdminHost, HostError};
use glyph_server_core::admin::types::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

pub struct NativeHost {
    pub config_path: PathBuf,
    /// `companion.off` marker, also written by `glyph-server companion off`.
    pub companion_flag: PathBuf,
    pub logs: Arc<LogBuffer>,
    pub started: Instant,
    pub update_repo: String,
    /// `bans.json` (see [`crate::settings::bans_path`]).
    pub bans_path: PathBuf,
    /// Durable owner-session revocations, separate from the content cache.
    pub admin_sessions_dir: PathBuf,
}

impl NativeHost {
    fn admin_session_path(&self, sid: &str) -> PathBuf {
        let digest = Sha256::digest(sid.as_bytes());
        let name: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        self.admin_sessions_dir.join(name)
    }
}

#[async_trait]
impl AdminHost for NativeHost {
    fn platform(&self) -> &'static str {
        "native"
    }

    fn uptime_s(&self) -> Option<u64> {
        Some(self.started.elapsed().as_secs())
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { set_keys: true, set_limits: true, cache_clear: true, logs: true, update: true }
    }

    async fn revoke_owner_session(&self, sid: &str, expires_at_ms: u64) -> Result<bool, HostError> {
        crate::settings::write_private(&self.admin_session_path(sid), &expires_at_ms.to_string())
            .map(|_| true)
            .map_err(|e| HostError::Failed(format!("could not save the admin session revocation: {e}")))
    }

    async fn owner_session_revoked(&self, sid: &str, now_ms: u64) -> Result<Option<bool>, HostError> {
        let path = self.admin_session_path(sid);
        let expires_at_ms = match std::fs::read_to_string(&path) {
            Ok(value) => value
                .parse::<u64>()
                .map_err(|_| HostError::Failed("the admin session revocation store is invalid".into()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Some(false)),
            Err(e) => {
                return Err(HostError::Failed(format!("could not read the admin session revocation store: {e}")));
            }
        };
        if expires_at_ms > now_ms {
            return Ok(Some(true));
        }
        let _ = std::fs::remove_file(path);
        Ok(Some(false))
    }

    async fn persist_keys(&self, values: &BTreeMap<String, Option<String>>) -> Result<Vec<String>, HostError> {
        let mut cfg = load_file(&self.config_path, false).map_err(HostError::Failed)?;
        let mut warnings = Vec::new();
        for (name, v) in values {
            cfg.keys.set(name, v.clone());
            let env_name = name.to_ascii_uppercase();
            if std::env::var(&env_name).map(|e| !e.trim().is_empty()).unwrap_or(false) {
                warnings.push(format!(
                    "The environment variable {env_name} is set and takes priority after a restart; \
                     remove it so the saved value is used."
                ));
            }
        }
        warnings.extend(save(&self.config_path, &cfg).map_err(HostError::Failed)?);
        Ok(warnings)
    }

    async fn persist_limits(&self, l: &Limits) -> Result<(), HostError> {
        if l.audio_cache_days != 15 || l.audio_cache_max_gb != 10 || l.d1_max_mb != 500 {
            return Err(HostError::Unsupported("D1/R2 storage limits are Worker-only; this native server does not store audio".into()));
        }
        let mut cfg = load_file(&self.config_path, false).map_err(HostError::Failed)?;
        cfg.rate_limit_per_min = Some(l.rate_limit_per_min);
        cfg.require_account = Some(l.require_account);
        cfg.youtube_daily_budget_units = Some(l.youtube_daily_budget_units);
        cfg.import_max_pages = Some(l.import_max_pages);
        cfg.playlist_max_tracks = Some(l.playlist_max_tracks);
        cfg.account_max_mb = Some(l.account_max_mb);
        cfg.max_accounts = (l.max_accounts > 0).then_some(l.max_accounts);
        cfg.youtube_per_day = (l.youtube_per_day > 0).then_some(l.youtube_per_day);
        cfg.min_app_version = l.min_app_version.clone();
        cfg.stable_app_version = l.stable_app_version.clone();
        cfg.latest_app_version = l.latest_app_version.clone();
        save(&self.config_path, &cfg).map_err(HostError::Failed)?;
        let switched = if l.companion_enabled {
            std::fs::remove_file(&self.companion_flag).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(e) })
        } else {
            std::fs::write(&self.companion_flag, b"off
")
        };
        switched.map_err(|e| HostError::Failed(format!("could not switch the companion: {e}")))
    }

    async fn persist_bans(&self, bans: &glyph_server_core::bans::BanList) -> Result<(), HostError> {
        crate::settings::save_bans(&self.bans_path, bans).map(|_| ()).map_err(HostError::Failed)
    }

    async fn logs(&self, max_lines: usize, after: Option<u64>) -> Result<LogsResponse, HostError> {
        Ok(self.logs.read(max_lines, after))
    }

    async fn update_check(&self) -> Result<UpdateInfo, HostError> {
        update::check_info(&self.update_repo).await.map_err(HostError::Failed)
    }

    async fn update_apply(&self) -> Result<UpdateApplyResponse, HostError> {
        update::apply(&self.update_repo).await.map_err(HostError::Failed)
    }
    async fn companion_status(&self) -> Result<CompanionStatus,HostError> {
        let file=load_file(&self.config_path,false).map_err(HostError::Failed)?;
        let settings=crate::settings::Settings::resolve(file,None,self.config_path.clone());
        Ok(crate::diagnostics::snapshot(&settings).await)
    }
    async fn companion_update(&self, rdlp: bool, apply: bool) -> Result<MaintenanceResponse,HostError> {
        crate::diagnostics::maintenance(&self.update_repo,rdlp,apply).await.map_err(HostError::Failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn persists_keys_and_limits_to_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let host = NativeHost {
            config_path: dir.path().join("server.toml"),
            companion_flag: dir.path().join("companion.off"),
            logs: LogBuffer::new(),
            started: Instant::now(),
            update_repo: "x/y".into(),
            bans_path: dir.path().join("bans.json"),
            admin_sessions_dir: dir.path().join("admin-sessions"),
        };
        let mut m = BTreeMap::new();
        m.insert("youtube_api_key".to_string(), Some("AIzaSECRET".to_string()));
        host.persist_keys(&m).await.unwrap();
        host.persist_limits(&Limits { require_account: false, rate_limit_per_min: 7, youtube_daily_budget_units: 500, import_max_pages: 2, playlist_max_tracks: 5000, companion_enabled: false, mcp_relay: true, audio_cache_days: 15, audio_cache_max_gb: 10, d1_max_mb: 500, account_max_mb: 50, max_accounts: 25, youtube_per_day: 0, youtube_require_account: false, min_app_version: Some("0.13.0".into()), stable_app_version: None, latest_app_version: None })
            .await
            .unwrap();
        assert!(host.companion_flag.exists());
        host.persist_limits(&Limits { require_account: false, rate_limit_per_min: 7, youtube_daily_budget_units: 500, import_max_pages: 2, playlist_max_tracks: 8000, companion_enabled: true, mcp_relay: true, audio_cache_days: 15, audio_cache_max_gb: 10, d1_max_mb: 500, account_max_mb: 50, max_accounts: 25, youtube_per_day: 0, youtube_require_account: false, min_app_version: Some("0.13.0".into()), stable_app_version: None, latest_app_version: None })
            .await
            .unwrap();
        assert!(!host.companion_flag.exists());
        let cfg = load_file(&host.config_path, true).unwrap();
        assert_eq!(cfg.keys.youtube_api_key.as_deref(), Some("AIzaSECRET"));
        assert_eq!(cfg.rate_limit_per_min, Some(7));
        assert_eq!(cfg.playlist_max_tracks, Some(8000));
        assert_eq!(cfg.max_accounts, Some(25));
        assert_eq!(cfg.min_app_version.as_deref(), Some("0.13.0"));
        assert_eq!(cfg.require_account,Some(false));
        let mut bans = crate::settings::load_bans(&host.bans_path);
        assert_eq!(bans.salt.len(), 64, "a fresh list gets a salt and is saved");
        bans.bans.push(glyph_server_core::bans::Ban { id: "b1".into(), kind: glyph_server_core::bans::BanKind::Ip, value: "203.0.113.7".into(), label: None, reason: None, created_at: 1, expires_at: None, origin: None });
        host.persist_bans(&bans).await.unwrap();
        assert_eq!(crate::settings::load_bans(&host.bans_path), bans);
        // removing
        m.insert("youtube_api_key".to_string(), None);
        host.persist_keys(&m).await.unwrap();
        assert!(load_file(&host.config_path, true).unwrap().keys.youtube_api_key.is_none());
        assert!(host.uptime_s().is_some());
    }

    #[tokio::test]
    async fn owner_session_revocations_survive_host_reconstruction() {
        let dir = tempfile::tempdir().unwrap();
        let make_host = || NativeHost {
            config_path: dir.path().join("server.toml"),
            companion_flag: dir.path().join("companion.off"),
            logs: LogBuffer::new(),
            started: Instant::now(),
            update_repo: "x/y".into(),
            bans_path: dir.path().join("bans.json"),
            admin_sessions_dir: dir.path().join("admin-sessions"),
        };
        let host = make_host();
        assert_eq!(host.owner_session_revoked("session-a", 100).await.unwrap(), Some(false));
        assert!(host.revoke_owner_session("session-a", 1_000).await.unwrap());
        assert_eq!(make_host().owner_session_revoked("session-a", 999).await.unwrap(), Some(true));
        assert_eq!(make_host().owner_session_revoked("session-b", 999).await.unwrap(), Some(false));
        assert_eq!(make_host().owner_session_revoked("session-a", 1_000).await.unwrap(), Some(false));
    }
}
