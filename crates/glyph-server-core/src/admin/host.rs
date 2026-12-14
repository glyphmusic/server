//! What the admin API needs from the platform it runs on. The native binary
//! persists to `server.toml`; the Worker cannot change secrets at runtime and
//! keeps the defaults ("unsupported", with a pointer to the right tool).

use super::types::*;
use crate::traits::MaybeSendSync;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub enum HostError {
    Unsupported(String),
    Failed(String),
}

/// Durable state for one owner session. Refresh generations are consumed once;
/// `expires_at` is fixed at login so rotation cannot extend the session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminSession {
    pub generation: u64,
    pub expires_at: u64,
    pub revoked: bool,
}

impl AdminSession {
    pub fn active(&self, now_s: u64) -> bool {
        !self.revoked && self.expires_at > now_s
    }

    pub fn rotate(&mut self, generation: u64, expires_at: u64, now_s: u64) -> AdminRefreshResult {
        if !self.active(now_s) {
            return AdminRefreshResult::Invalid;
        }
        if self.generation != generation || self.expires_at != expires_at {
            self.revoked = true;
            return AdminRefreshResult::Reused;
        }
        let Some(next) = self.generation.checked_add(1) else {
            self.revoked = true;
            return AdminRefreshResult::Reused;
        };
        self.generation = next;
        AdminRefreshResult::Rotated(next)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminRefreshResult {
    Rotated(u64),
    Reused,
    Invalid,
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

    /// Create durable state before returning a new owner token pair.
    async fn create_admin_session(&self, _sid: &str, _session: &AdminSession, _now_s: u64) -> Result<(), HostError> {
        Err(HostError::Unsupported("durable admin sessions are not available on this server".into()))
    }
    /// Owner access tokens are accepted only while their durable session is active.
    async fn admin_session_active(&self, _sid: &str, _now_s: u64) -> Result<bool, HostError> {
        Err(HostError::Unsupported("durable admin sessions are not available on this server".into()))
    }
    /// Atomically consume `generation`, or revoke the family when an older
    /// generation is presented again.
    async fn rotate_admin_session(
        &self,
        _sid: &str,
        _generation: u64,
        _expires_at: u64,
        _now_s: u64,
    ) -> Result<AdminRefreshResult, HostError> {
        Err(HostError::Unsupported("durable admin sessions are not available on this server".into()))
    }
    async fn revoke_admin_session(&self, _sid: &str) -> Result<(), HostError> {
        Err(HostError::Unsupported("durable admin sessions are not available on this server".into()))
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
    /// A shared hash bucket, never the installation ID.
    async fn mark_guest(&self, _slot: u16, _now: u64) {}
    async fn guest_slots(&self, _since: u64) -> Option<u32> {
        None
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_generation_is_single_use_and_absolute() {
        let mut session = AdminSession { generation: 0, expires_at: 100, revoked: false };
        assert_eq!(session.rotate(0, 100, 10), AdminRefreshResult::Rotated(1));
        assert_eq!(session.generation, 1);
        assert_eq!(session.rotate(0, 100, 11), AdminRefreshResult::Reused);
        assert!(!session.active(11));

        let mut expired = AdminSession { generation: 0, expires_at: 100, revoked: false };
        assert_eq!(expired.rotate(0, 100, 100), AdminRefreshResult::Invalid);
    }
}
