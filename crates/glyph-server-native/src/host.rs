//! Native implementation of the admin host: persists to `server.toml`, serves
//! the log ring buffer and drives self-update.

use crate::logbuf::LogBuffer;
use crate::settings::{load_file, save, write_private};
use crate::update;
use async_trait::async_trait;
use glyph_server_core::admin::host::{AdminHost, AdminRefreshResult, AdminSession, HostError};
use glyph_server_core::admin::types::*;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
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
    /// Serializes durable refresh-token generation updates in this process.
    pub session_lock: Mutex<()>,
    pub guest_activity: Mutex<BTreeMap<u16, u64>>,
}

impl NativeHost {
    fn sessions_path(&self) -> PathBuf {
        self.config_path.with_extension("admin-sessions.json")
    }

    fn load_sessions(&self) -> Result<BTreeMap<String, AdminSession>, HostError> {
        let path = self.sessions_path();
        match std::fs::read_to_string(&path) {
            Ok(value) => serde_json::from_str(&value)
                .map_err(|e| HostError::Failed(format!("could not read {}: {e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(HostError::Failed(format!("could not read {}: {e}", path.display()))),
        }
    }

    fn save_sessions(&self, sessions: &BTreeMap<String, AdminSession>) -> Result<(), HostError> {
        let path = self.sessions_path();
        let value = serde_json::to_string(sessions)
            .map_err(|e| HostError::Failed(format!("could not encode admin sessions: {e}")))?;
        write_private(&path, &value)
            .map(|_| ())
            .map_err(|e| HostError::Failed(format!("could not save {}: {e}", path.display())))
    }
}

#[async_trait]
impl AdminHost for NativeHost {
    fn platform(&self) -> &'static str {
        "native"
    }

    async fn mark_guest(&self, slot: u16, now: u64) {
        let mut slots = self.guest_activity.lock().unwrap();
        let seen = slots.entry(slot).or_default();
        *seen = (*seen).max(now);
    }

    async fn guest_slots(&self, since: u64) -> Option<u32> {
        let mut slots = self.guest_activity.lock().unwrap();
        slots.retain(|_, seen| *seen >= since);
        Some(slots.len() as u32)
    }

    fn uptime_s(&self) -> Option<u64> {
        Some(self.started.elapsed().as_secs())
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities { set_keys: true, set_limits: true, cache_clear: true, logs: true, update: true }
    }

    async fn create_admin_session(&self, sid: &str, session: &AdminSession, now_s: u64) -> Result<(), HostError> {
        let _guard = self.session_lock.lock().unwrap();
        let mut sessions = self.load_sessions()?;
        sessions.retain(|_, state| state.active(now_s));
        sessions.insert(sid.to_string(), session.clone());
        self.save_sessions(&sessions)
    }

    async fn admin_session_active(&self, sid: &str, now_s: u64) -> Result<bool, HostError> {
        let _guard = self.session_lock.lock().unwrap();
        Ok(self.load_sessions()?.get(sid).is_some_and(|session| session.active(now_s)))
    }

    async fn rotate_admin_session(
        &self,
        sid: &str,
        generation: u64,
        expires_at: u64,
        now_s: u64,
    ) -> Result<AdminRefreshResult, HostError> {
        let _guard = self.session_lock.lock().unwrap();
        let mut sessions = self.load_sessions()?;
        let Some(session) = sessions.get_mut(sid) else {
            return Ok(AdminRefreshResult::Invalid);
        };
        let result = session.rotate(generation, expires_at, now_s);
        if !matches!(result, AdminRefreshResult::Invalid) {
            self.save_sessions(&sessions)?;
        }
        Ok(result)
    }

    async fn revoke_admin_session(&self, sid: &str) -> Result<(), HostError> {
        let _guard = self.session_lock.lock().unwrap();
        let mut sessions = self.load_sessions()?;
        if let Some(session) = sessions.get_mut(sid) {
            session.revoked = true;
            self.save_sessions(&sessions)?;
        }
        Ok(())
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
            session_lock: Mutex::new(()),
            guest_activity: Default::default(),
        };
        let mut m = BTreeMap::new();
        m.insert("youtube_api_key".to_string(), Some("AIzaSECRET".to_string()));
        host.persist_keys(&m).await.unwrap();
        host.persist_limits(&Limits { require_account: false, rate_limit_per_min: 7, youtube_daily_budget_units: 500, import_max_pages: 2, playlist_max_tracks: 5000, companion_enabled: false, mcp_relay: true, audio_cache_days: 15, audio_cache_max_gb: 10, d1_max_mb: 500, account_max_mb: 50, max_accounts: 25, youtube_per_day: 0, youtube_require_account: false, min_app_version: Some("0.13.0".into()), stable_app_version: None, latest_app_version: None, cloudflare_plan: Default::default(), cloudflare: None })
            .await
            .unwrap();
        assert!(host.companion_flag.exists());
        host.persist_limits(&Limits { require_account: false, rate_limit_per_min: 7, youtube_daily_budget_units: 500, import_max_pages: 2, playlist_max_tracks: 8000, companion_enabled: true, mcp_relay: true, audio_cache_days: 15, audio_cache_max_gb: 10, d1_max_mb: 500, account_max_mb: 50, max_accounts: 25, youtube_per_day: 0, youtube_require_account: false, min_app_version: Some("0.13.0".into()), stable_app_version: None, latest_app_version: None, cloudflare_plan: Default::default(), cloudflare: None })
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
            session_lock: Mutex::new(()),
            guest_activity: Default::default(),
        };
        let session = AdminSession { generation: 0, expires_at: 1000, revoked: false };
        let host = make_host();
        host.create_admin_session("a", &session, 100).await.unwrap();
        host.create_admin_session("b", &session, 100).await.unwrap();
        host.revoke_admin_session("a").await.unwrap();
        let restarted = make_host();
        assert!(!restarted.admin_session_active("a", 999).await.unwrap());
        assert_eq!(restarted.rotate_admin_session("a", 0, 1000, 999).await.unwrap(), AdminRefreshResult::Invalid);
        assert!(restarted.admin_session_active("b", 999).await.unwrap());
        assert!(!restarted.admin_session_active("b", 1000).await.unwrap());
    }
}
