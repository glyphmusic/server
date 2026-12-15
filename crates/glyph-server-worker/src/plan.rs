//! Which Cloudflare Workers plan this Worker runs on. Free allows 50 D1
//! queries (subrequests) per invocation, Workers Paid 1000+. Once a day the
//! scheduled run sends 60 tiny queries: if all pass, the plan is Paid.
//!
//! On Free the 51st query fails and the invocation can send nothing more, so
//! the check is two-phase: it first stores `probe_started`, and a later run
//! that still finds that mark records Free.
use glyph_server_core::admin::types::Limits;
use glyph_server_core::config::{Budget, CloudflareInfo, CloudflarePlan};
use worker::{wasm_bindgen::JsValue, D1Database};

const DAY_MS: u64 = 86_400_000;
const PROBE_QUERIES: u32 = 60;

/// Budget for code that only has the saved limits (not a full `Config`).
pub fn budget(l: Option<&Limits>) -> Budget {
    let paid = match l.map(|l| l.cloudflare_plan).unwrap_or_default() {
        CloudflarePlan::Paid => true,
        CloudflarePlan::Free => false,
        CloudflarePlan::Auto => l.and_then(|l| l.cloudflare.as_ref()).and_then(|c| c.detected) == Some(CloudflarePlan::Paid),
    };
    Budget { paid }
}

#[derive(serde::Deserialize)]
struct Row { cf: Option<String> }

async fn save(db: &D1Database, info: &CloudflareInfo) -> worker::Result<()> {
    let json = serde_json::to_string(info)?;
    db.prepare("UPDATE server_settings SET value=json_set(value,'$.cloudflare',json(?1)) WHERE key='limits'")
        .bind(&[JsValue::from_str(&json)])?.run().await?;
    Ok(())
}

/// Runs the daily check when due. Returns true when it ran, so the caller
/// ends this invocation (on Free its subrequest budget may be used up).
/// Needs a saved `limits` row; without one the Worker keeps the Free budget
/// until an operator saves limits or picks a plan.
pub async fn check(db: &D1Database) -> bool {
    let Ok(Some(row)) = db.prepare("SELECT json_extract(value,'$.cloudflare') AS cf FROM server_settings WHERE key='limits'")
        .first::<Row>(None).await else { return false; };
    let mut info: CloudflareInfo = row.cf.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default();
    let now = worker::Date::now().as_millis();
    if let Some(started) = info.probe_started {
        // A probe that never finished ran out of queries: Free.
        if now.saturating_sub(started) > 120_000 {
            info.probe_started = None;
            info.detected = Some(CloudflarePlan::Free);
            info.checked_at = Some(now);
            let _ = save(db, &info).await;
        }
        return false;
    }
    if info.checked_at.is_some_and(|t| now.saturating_sub(t) < DAY_MS) { return false; }
    info.probe_started = Some(now);
    if save(db, &info).await.is_err() { return true; }
    for _ in 0..PROBE_QUERIES {
        if db.prepare("SELECT 1 AS one").first::<serde_json::Value>(None).await.is_err() {
            // Free stops here and cannot write; the next run records it.
            return true;
        }
    }
    info.probe_started = None;
    info.detected = Some(CloudflarePlan::Paid);
    info.checked_at = Some(now);
    let _ = save(db, &info).await;
    true
}
