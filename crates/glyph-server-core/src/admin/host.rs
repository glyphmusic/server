//! What the admin API needs from the platform it runs on. The native binary
//! persists to `server.toml`; the Worker cannot change secrets at runtime and
//! keeps the defaults ("unsupported", with a pointer to the right tool).

use super::types::*;
use crate::traits::MaybeSendSync;
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub enum HostError {
    Unsupported(String),
    Failed(String),
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
pub trait AdminHost: MaybeSendSync {
    /// `native` or `worker`.
    fn platform(&self) -> &'static str;
    fn uptime_s(&self) -> Option<u64> {
        None
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    /// Persist an owner-session revocation until `expires_at_ms`.
    /// `false` lets hosts without dedicated storage use the shared cache.
    async fn revoke_owner_session(&self, _sid: &str, _expires_at_ms: u64) -> Result<bool, HostError> {
        Ok(false)
    }
    /// Read a dedicated owner-session revocation.
    /// `None` lets hosts without dedicated storage use the shared cache.
    async fn owner_session_revoked(&self, _sid: &str, _now_ms: u64) -> Result<Option<bool>, HostError> {
        Ok(None)
    }

    /// Persist key changes (`None` removes). Returns warnings for the user.
    async fn persist_keys(&self, _values: &BTreeMap<String, Option<String>>) -> Result<Vec<String>, HostError> {
        Err(HostError::Unsupported(
            "this server cannot change keys at runtime".into(),
        ))
    }
    async fn persist_limits(&self, _limits: &Limits) -> Result<(), HostError> {
        Err(HostError::Unsupported(
            "this server cannot change limits at runtime".into(),
        ))
    }
    /// Save the ban list (it keeps its salt).
    async fn persist_bans(&self, _bans: &crate::bans::BanList) -> Result<(), HostError> {
        Err(HostError::Unsupported("this server cannot store bans".into()))
    }
    async fn logs(&self, _max_lines: usize, _after: Option<u64>) -> Result<LogsResponse, HostError> {
        Err(HostError::Unsupported("logs are not available on this server".into()))
    }
    async fn update_check(&self) -> Result<UpdateInfo, HostError> {
        Err(HostError::Unsupported("updates are not managed by this server".into()))
    }
    async fn update_apply(&self) -> Result<UpdateApplyResponse, HostError> {
        Err(HostError::Unsupported("updates are not managed by this server".into()))
    }
    async fn companion_status(&self) -> Result<CompanionStatus, HostError> {
        Err(HostError::Unsupported("no companion management configured".into()))
    }
    async fn companion_update(&self, _rdlp: bool, _apply: bool) -> Result<MaintenanceResponse, HostError> {
        Err(HostError::Unsupported("no companion management configured".into()))
    }
    /// Bytes the server's storage uses; caps are filled in by the caller.
    async fn storage(&self) -> Option<StorageUsage> {
        None
    }
    /// One snapshot a day for the dashboard's charts, oldest first.
    async fn history(&self) -> Vec<DayStats> {
        Vec::new()
    }
    /// Record an active automatic block / rate limit on shared host storage.
    async fn record_block(&self, _entry: &TrackedBlock, _now: u64) -> bool {
        false
    }
    /// Read live automatic blocks from shared host storage (`None` = use in-process memory).
    async fn active_blocks(&self, _now: u64) -> Option<Vec<TrackedBlock>> {
        None
    }
    /// Remove a live block from shared host storage when lifted early.
    async fn remove_block(&self, _id: &str, _now: u64) -> Option<TrackedBlock> {
        None
    }
}

/// Used when no host is configured (tests, embedding).
pub struct NoHost;

impl AdminHost for NoHost {
    fn platform(&self) -> &'static str {
        "unknown"
    }
}
