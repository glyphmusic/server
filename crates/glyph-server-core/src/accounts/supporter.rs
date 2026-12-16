//! Buy Me a Coffee and GitHub Sponsors share one-time supporter codes.
//!
//! Buy Me a Coffee flow:
//! 1. Buy Me a Coffee posts a signed `donation.created` / `membership.started`
//!    event to `POST /v1/webhooks/bmc` (`X-Signature-Sha256`).
//! 2. The server generates a one-time claim code (`GLYPH-XXXX-XXXX`), stores
//!    only its SHA-256 hash and the amount in cents, and emails the code via
//!    Resend to `supporter_email`. The email address is never stored or logged.
//! 3. A signed-in user redeems the code via `POST /v1/account/redeem`, which
//!    adds the amount to their cumulative supporter total, grants the
//!    `supporter` badge, and unlocks/upgrades their avatar crown tier.

mod github;

use super::profile::badges_of;
use super::store::Profile;
use super::{hash, json_body, method, store_err, Accounts, DAY, USER_CODE_ALPHABET};
use crate::error::ApiErr;
use crate::server::{Request, Response};
use crate::traits::{HttpRequest, Method, Services};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

/// Scoped KV namespaces in `AccountStore::mcp_*` (zero schema migrations).
const CODE_SCOPE: &str = "_supporter_code";
const TX_SCOPE: &str = "_supporter_tx";
const TOTAL_SCOPE: &str = "_supporter_total";
const STATS_SCOPE: &str = "_supporter_stats";
const STATS_KEY: &str = "summary";
/// Default monthly hosting/infrastructure goal in cents (25.00 EUR/month).
const DEFAULT_GOAL_CENTS: u64 = 2500;

/// Year 2100 UTC in ms (fits safely in JS `MAX_SAFE_INTEGER` and SQLite `INTEGER`).
const PERMANENT_EXP: u64 = 4_102_444_800_000;
/// Claim codes stay valid for 10 years.
const CODE_TTL: u64 = 10 * 365 * DAY;

const DEFAULT_RESEND_FROM: &str = "Glyph <noreply@glyph.my>";
const RESEND_URL: &str = "https://api.resend.com/emails";

type HmacSha256 = Hmac<Sha256>;

pub fn owns(path: &str) -> bool {
    github::owns(path) || path == "/v1/webhooks/bmc" || path == "/v1/account/redeem" || path == "/v1/supporters/stats"
}

/// Crown / supporter tier from cumulative donated cents and membership flag.
/// - 1: Bronze (any donation, e.g. 5 EUR)
/// - 2: Silver (15 EUR+)
/// - 3: Gold (30 EUR+)
/// - 4: Glyph Pink (50 EUR+ or monthly member)
pub fn tier_for(cents: u64, member: bool) -> Option<u8> {
    if member || cents >= 5000 {
        Some(4)
    } else if cents >= 3000 {
        Some(3)
    } else if cents >= 1500 {
        Some(2)
    } else if cents > 0 {
        Some(1)
    } else {
        None
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SupporterTotal {
    cents: u64,
    #[serde(default)]
    mrr_cents: u64,
    #[serde(default)]
    member: bool,
    #[serde(default)]
    donations_count: u32,
    #[serde(default)]
    handle: String,
    #[serde(default)]
    last_at: u64,
}

fn default_goal_cents() -> u64 {
    DEFAULT_GOAL_CENTS
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupporterStats {
    pub total_cents: u64,
    pub mrr_cents: u64,
    pub active_members: u32,
    pub donations_count: u32,
    #[serde(default = "default_goal_cents")]
    pub monthly_goal_cents: u64,
}

impl Default for SupporterStats {
    fn default() -> Self {
        Self {
            total_cents: 0,
            mrr_cents: 0,
            active_members: 0,
            donations_count: 0,
            monthly_goal_cents: DEFAULT_GOAL_CENTS,
        }
    }
}

impl SupporterStats {
    fn public_json(&self) -> serde_json::Value {
        let goal = self.monthly_goal_cents.max(1);
        let mrr_pct = ((self.mrr_cents as f64 / goal as f64) * 100.0).min(100.0).round() as u32;
        serde_json::json!({
            "total_cents": self.total_cents,
            "mrr_cents": self.mrr_cents,
            "active_members": self.active_members,
            "donations_count": self.donations_count,
            "monthly_goal_cents": self.monthly_goal_cents,
            "covered_pct": mrr_pct,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClaimRecord {
    cents: u64,
    #[serde(default)]
    member: bool,
    #[serde(default)]
    tx_key: Option<String>,
    created_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TxRecord {
    code_hash: String,
    cents: u64,
    #[serde(default)]
    member: bool,
    #[serde(default)]
    redeemed_by: Option<String>,
    #[serde(default)]
    revoked: bool,
}

#[derive(Debug, Deserialize)]
struct RedeemRequest {
    code: String,
}

#[derive(Debug, Serialize)]
pub struct RedeemResponse {
    pub tier: u8,
    pub total_cents: u64,
    pub badges: Vec<String>,
}

/// Normalize a user-typed code (`glyph-a7k9-m2x4` -> `GLYPHA7K9M2X4`).
fn normalize_code(raw: &str) -> Option<String> {
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if clean.len() < 8 || clean.len() > 32 {
        return None;
    }
    Some(clean)
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    let s = s.strip_prefix("sha256=").unwrap_or(s);
    if s.len() % 2 != 0 || s.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for i in (0..bytes.len()).step_by(2) {
        let hi = (bytes[i] as char).to_digit(16)?;
        let lo = (bytes[i + 1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

fn verify_signature(secret: &str, body: &[u8], header: &str) -> bool {
    let Some(sig) = decode_hex(header) else {
        return false;
    };
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&sig).is_ok()
}

fn parse_amount_cents(data: &serde_json::Value) -> u64 {
    let parse_val = |v: &serde_json::Value| -> Option<f64> {
        v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
    };
    if let Some(a) = data.get("amount").and_then(parse_val) {
        if a > 0.0 && a.is_finite() {
            return (a * 100.0).round() as u64;
        }
    }
    if let (Some(cnt), Some(price)) = (
        data.get("coffee_count").and_then(parse_val),
        data.get("coffee_price").and_then(parse_val),
    ) {
        let a = cnt * price;
        if a > 0.0 && a.is_finite() {
            return (a * 100.0).round() as u64;
        }
    }
    500
}

fn tier_name(tier: u8) -> &'static str {
    match tier {
        4 => "Glyph",
        3 => "Gold",
        2 => "Silver",
        _ => "Bronze",
    }
}

fn build_email_html(code: &str, tier: u8) -> String {
    let tier_label = tier_name(tier);
    format!(
        r#"<!doctype html>
<html>
<body style="margin:0;padding:32px 16px;background:#09090b;color:#f4f4f5;font-family:Inter,-apple-system,BlinkMacSystemFont,Segoe UI,sans-serif;">
  <div style="max-width:480px;margin:0 auto;background:#141418;border-radius:14px;padding:28px 24px;">
    <div style="font-size:18px;font-weight:700;color:#ffffff;margin-bottom:8px;">Thank you for supporting Glyph</div>
    <p style="margin:0 0 20px;font-size:14px;line-height:1.55;color:#a1a1aa;">
      Your supporter reward ({tier_label} crown + profile badge) is ready. Enter this one-time code in Glyph under <strong style="color:#f4f4f5;">Settings &gt; Account &gt; Supporter code</strong>:
    </p>
    <div style="background:#09090b;border-radius:10px;padding:16px;text-align:center;font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;font-size:22px;font-weight:700;letter-spacing:2px;color:#ff5fd2;margin-bottom:20px;">
      {code}
    </div>
    <p style="margin:0;font-size:12px;line-height:1.5;color:#71717a;">
      Multiple donations stack automatically on your account. Your email address was only used to deliver this code and is not stored by Glyph.
    </p>
  </div>
</body>
</html>"#
    )
}

fn build_email_text(code: &str, tier: u8) -> String {
    let tier_label = tier_name(tier);
    format!(
        "Thank you for supporting Glyph!\n\n\
         Your supporter reward ({tier_label} crown + profile badge) is ready.\n\
         Enter this one-time code in Glyph under Settings > Account > Supporter code:\n\n\
         {code}\n\n\
         Multiple donations stack automatically on your account.\n\
         Your email address was only used to deliver this code and is not stored by Glyph.\n"
    )
}

impl Accounts {
    fn generate_claim_code(&self) -> String {
        let mut raw = [0u8; 8];
        self.entropy.fill(&mut raw);
        let chars: Vec<char> = raw
            .iter()
            .map(|b| USER_CODE_ALPHABET[(*b as usize) % USER_CODE_ALPHABET.len()] as char)
            .collect();
        format!(
            "GLYPH-{}{}{}{}-{}{}{}{}",
            chars[0], chars[1], chars[2], chars[3], chars[4], chars[5], chars[6], chars[7]
        )
    }

    /// Supporter crown tier (`1..=4`) for a user, combining their cumulative
    /// redeemed donations with any manually granted `supporter` badge.
    pub async fn supporter_tier(&self, user_id: &str, p: &Profile, now: u64) -> Option<u8> {
        let from_total = self
            .store
            .mcp_get(TOTAL_SCOPE, user_id, now)
            .await
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<SupporterTotal>(&s).ok())
            .and_then(|t| tier_for(t.cents, t.member));
        from_total.or_else(|| p.badges.iter().any(|b| b == "supporter").then_some(1))
    }

    async fn load_stats(&self, now: u64) -> SupporterStats {
        self.store
            .mcp_get(STATS_SCOPE, STATS_KEY, now)
            .await
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<SupporterStats>(&s).ok())
            .unwrap_or_default()
    }

    async fn record_support(&self, cents: u64, member: bool, now: u64) {
        let mut stats = self.load_stats(now).await;
        stats.total_cents = stats.total_cents.saturating_add(cents);
        stats.donations_count = stats.donations_count.saturating_add(1);
        if member {
            stats.mrr_cents = stats.mrr_cents.saturating_add(cents);
            stats.active_members = stats.active_members.saturating_add(1);
        }
        self.save_stats(&stats).await;
    }

    async fn save_stats(&self, stats: &SupporterStats) {
        if let Ok(s) = serde_json::to_string(stats) {
            let _ = self.store.mcp_put(STATS_SCOPE, STATS_KEY, &s, PERMANENT_EXP).await;
        }
    }

    pub async fn admin_supporters(&self, now: u64) -> Result<serde_json::Value, ApiErr> {
        let stats = self.load_stats(now).await;
        let rows = self.store.mcp_list(TOTAL_SCOPE, "", now).await.map_err(store_err)?;
        let mut supporters = Vec::new();
        for (user_id, raw) in rows {
            let Ok(t) = serde_json::from_str::<SupporterTotal>(&raw) else { continue };
            let handle = if !t.handle.is_empty() {
                t.handle
            } else {
                self.store
                    .user(&user_id)
                    .await
                    .ok()
                    .flatten()
                    .map(|u| u.handle)
                    .unwrap_or_default()
            };
            supporters.push(serde_json::json!({
                "user_id": user_id,
                "handle": handle,
                "cents": t.cents,
                "mrr_cents": t.mrr_cents,
                "member": t.member,
                "tier": tier_for(t.cents, t.member),
                "donations_count": t.donations_count,
                "last_at": t.last_at,
            }));
        }
        supporters.sort_by(|a, b| {
            b["cents"].as_u64().unwrap_or(0).cmp(&a["cents"].as_u64().unwrap_or(0))
        });
        Ok(serde_json::json!({
            "stats": stats.public_json(),
            "supporters": supporters,
        }))
    }

    pub async fn admin_set_supporter_goal(&self, monthly_goal_cents: u64, now: u64) -> Result<serde_json::Value, ApiErr> {
        if !(100..=10_000_000).contains(&monthly_goal_cents) {
            return Err(ApiErr::bad_request("monthly_goal_cents must be between 100 and 10000000"));
        }
        let mut stats = self.load_stats(now).await;
        stats.monthly_goal_cents = monthly_goal_cents;
        self.save_stats(&stats).await;
        Ok(stats.public_json())
    }

    pub(super) async fn supporter_route(&self, svc: &Services, req: &Request, path: &str) -> Result<Response, ApiErr> {
        if github::owns(path) {
            return self.github_supporter_route(svc, req, path).await;
        }
        if path == "/v1/supporters/stats" {
            if req.method != Method::Get {
                return Err(method());
            }
            let stats = self.load_stats(svc.rt.now_ms()).await;
            let mut r = Response::json(200, &stats.public_json());
            r.headers.push(("cache-control".into(), "public, max-age=60".into()));
            return Ok(r);
        }
        if req.method != Method::Post {
            return Err(method());
        }
        match path {
            "/v1/webhooks/bmc" => self.handle_bmc_webhook(svc, req).await,
            "/v1/account/redeem" => self.handle_redeem(svc, req).await,
            _ => Err(ApiErr::not_found("not found")),
        }
    }

    async fn handle_bmc_webhook(&self, svc: &Services, req: &Request) -> Result<Response, ApiErr> {
        let secret = svc
            .config
            .supporter
            .bmc_webhook_secret
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ApiErr::new(503, "webhook_unconfigured", "webhook secret is not configured"))?;
        let sig = req
            .header("x-signature-sha256")
            .ok_or_else(|| ApiErr::new(401, "missing_signature", "missing webhook signature"))?;
        if !verify_signature(secret, &req.body, sig) {
            return Err(ApiErr::new(401, "invalid_signature", "invalid webhook signature"));
        }
        let payload: serde_json::Value = serde_json::from_slice(&req.body)
            .map_err(|_| ApiErr::bad_request("invalid webhook json"))?;

        let event_type = payload.get("type").and_then(|v| v.as_str()).unwrap_or_default();
        let data = payload.get("data").unwrap_or(&payload);
        let now = svc.rt.now_ms();

        // Extract transaction / membership id for deduplication and later revocations.
        let tx_id = data
            .get("transaction_id")
            .or_else(|| data.get("subscription_id"))
            .or_else(|| data.get("membership_id"))
            .or_else(|| data.get("id"))
            .and_then(|v| v.as_str().map(str::to_string).or_else(|| v.as_u64().map(|n| n.to_string())));

        let is_refund = matches!(
            event_type,
            "support.refunded" | "donation.refunded" | "extra_purchase.refunded"
        );
        let is_membership_stop = matches!(
            event_type,
            "membership.cancelled" | "membership.canceled" | "membership.paused"
        );
        if is_refund || is_membership_stop {
            return self.revoke_support(tx_id.as_deref(), is_refund, now).await;
        }

        let member = matches!(event_type, "membership.started" | "membership.updated");
        let handled = member
            || matches!(
                event_type,
                "support.created" | "donation.created" | "extra_purchase.created"
            );
        if !handled {
            return Ok(Response::json(200, &serde_json::json!({ "ok": true, "ignored": true })));
        }

        let tx_key = tx_id.as_deref().map(hash);
        if let Some(ref k) = tx_key {
            if self.store.mcp_get(TX_SCOPE, k, now).await.map_err(store_err)?.is_some() {
                return Ok(Response::json(200, &serde_json::json!({ "ok": true, "duplicate": true })));
            }
        }

        let cents = parse_amount_cents(data);
        let code = self.generate_claim_code();
        let normalized = normalize_code(&code).expect("generated code is valid");
        let code_hash = hash(&normalized);

        let record = ClaimRecord { cents, member, tx_key: tx_key.clone(), created_at: now };
        let record_json = serde_json::to_string(&record).map_err(|_| ApiErr::new(500, "internal", "serialize failed"))?;
        self.store
            .mcp_put(CODE_SCOPE, &code_hash, &record_json, now.saturating_add(CODE_TTL))
            .await
            .map_err(store_err)?;

        if let Some(ref k) = tx_key {
            let tx_rec = TxRecord {
                code_hash: code_hash.clone(),
                cents,
                member,
                redeemed_by: None,
                revoked: false,
            };
            if let Ok(s) = serde_json::to_string(&tx_rec) {
                let _ = self.store.mcp_put(TX_SCOPE, k, &s, PERMANENT_EXP).await;
            }
        }

        self.record_support(cents, member, now).await;

        // Send the one-time code to the supporter email via Resend (never stored).
        if let (Some(api_key), Some(email)) = (
            svc.config.supporter.resend_api_key.as_deref().filter(|s| !s.is_empty()),
            data.get("supporter_email").and_then(|v| v.as_str()).map(str::trim).filter(|s| s.contains('@')),
        ) {
            self.send_supporter_email(svc, api_key, email, &code, cents, member).await?;
        }

        Ok(Response::json(200, &serde_json::json!({ "ok": true })))
    }

    async fn send_supporter_email(&self, svc: &Services, api_key: &str, email: &str, code: &str, cents: u64, member: bool) -> Result<(), ApiErr> {
        let from = svc
            .config
            .supporter
            .resend_from
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_RESEND_FROM);
        let tier = tier_for(cents, member).unwrap_or(1);
        let body = serde_json::json!({
            "from": from,
            "to": [email],
            "subject": "Your Glyph Supporter Code",
            "html": build_email_html(code, tier),
            "text": build_email_text(code, tier),
        });
        let http_req = HttpRequest {
            method: Method::Post,
            url: RESEND_URL.to_string(),
            headers: vec![
                ("authorization".into(), format!("Bearer {api_key}")),
                ("content-type".into(), "application/json".into()),
            ],
            body: Some(body.to_string().into_bytes()),
        };
        let resp = svc
            .http
            .send(http_req)
            .await
            .map_err(|_| ApiErr::new(502, "mail_failed", "could not reach mail provider"))?;
        if !(200..300).contains(&resp.status) {
            return Err(ApiErr::new(502, "mail_rejected", "mail provider rejected request"));
        }
        Ok(())
    }

    async fn revoke_support(&self, tx_id: Option<&str>, is_refund: bool, now: u64) -> Result<Response, ApiErr> {
        let Some(tx) = tx_id else {
            return Ok(Response::json(200, &serde_json::json!({ "ok": true, "ignored": true })));
        };
        let tx_key = hash(tx);
        let Some(raw) = self.store.mcp_get(TX_SCOPE, &tx_key, now).await.map_err(store_err)? else {
            return Ok(Response::json(200, &serde_json::json!({ "ok": true, "unknown": true })));
        };
        let Ok(mut rec) = serde_json::from_str::<TxRecord>(&raw) else {
            return Ok(Response::json(200, &serde_json::json!({ "ok": true, "ignored": true })));
        };
        if rec.revoked {
            return Ok(Response::json(200, &serde_json::json!({ "ok": true, "duplicate": true })));
        }
        rec.revoked = true;
        if let Ok(s) = serde_json::to_string(&rec) {
            let _ = self.store.mcp_put(TX_SCOPE, &tx_key, &s, PERMANENT_EXP).await;
        }
        // Invalidate the claim code if it has not been redeemed yet.
        let _ = self.store.mcp_delete(CODE_SCOPE, &rec.code_hash).await;

        // Update aggregate totals & MRR.
        let mut stats = self.load_stats(now).await;
        if is_refund {
            stats.total_cents = stats.total_cents.saturating_sub(rec.cents);
            stats.donations_count = stats.donations_count.saturating_sub(1);
        }
        if rec.member {
            stats.mrr_cents = stats.mrr_cents.saturating_sub(rec.cents);
            stats.active_members = stats.active_members.saturating_sub(1);
        }
        self.save_stats(&stats).await;

        if let Some(ref user_id) = rec.redeemed_by {
            let mut total = self
                .store
                .mcp_get(TOTAL_SCOPE, user_id, now)
                .await
                .map_err(store_err)?
                .and_then(|s| serde_json::from_str::<SupporterTotal>(&s).ok())
                .unwrap_or_default();
            if is_refund {
                total.cents = total.cents.saturating_sub(rec.cents);
                total.donations_count = total.donations_count.saturating_sub(1);
            }
            if !is_refund || rec.member {
                total.mrr_cents = total.mrr_cents.saturating_sub(rec.cents);
                if total.mrr_cents == 0 {
                    total.member = false;
                }
            }
            if let Ok(s) = serde_json::to_string(&total) {
                let _ = self.store.mcp_put(TOTAL_SCOPE, user_id, &s, PERMANENT_EXP).await;
            }
            if tier_for(total.cents, total.member).is_none() {
                if let Some(mut p) = self.store.profile(user_id).await.map_err(store_err)? {
                    let before = p.badges.len();
                    p.badges.retain(|b| b != "supporter");
                    if p.badges.len() != before {
                        p.updated_at = now;
                        let _ = self.store.put_profile(user_id, &p).await;
                    }
                }
            }
        }
        Ok(Response::json(200, &serde_json::json!({ "ok": true, "revoked": true })))
    }

    async fn handle_redeem(&self, svc: &Services, req: &Request) -> Result<Response, ApiErr> {
        let a = self.auth(svc, req).await?;
        self.limit(svc, &format!("acct-redeem:{}", a.user.id), 10, 60).await?;
        let body: RedeemRequest = json_body(req, 1024)?;
        let normalized = normalize_code(&body.code)
            .ok_or_else(|| ApiErr::bad_request("invalid supporter code"))?;
        let code_hash = hash(&normalized);
        let now = svc.rt.now_ms();

        let raw = self
            .store
            .mcp_get(CODE_SCOPE, &code_hash, now)
            .await
            .map_err(store_err)?
            .ok_or_else(|| ApiErr::new(404, "invalid_code", "supporter code not found or already used"))?;
        let claim: ClaimRecord = serde_json::from_str(&raw)
            .map_err(|_| ApiErr::new(500, "storage_error", "corrupt supporter code"))?;

        // Single-use: consume the code immediately.
        if !self.store.consume_entry(CODE_SCOPE, &code_hash, &raw).await.map_err(store_err)? {
            return Err(ApiErr::new(404, "invalid_code", "supporter code not found or already used"));
        }

        // Link the transaction to this user so a later refund or cancel can reverse it.
        if let Some(ref k) = claim.tx_key {
            if let Ok(Some(raw_tx)) = self.store.mcp_get(TX_SCOPE, k, now).await {
                if let Ok(mut tx_rec) = serde_json::from_str::<TxRecord>(&raw_tx) {
                    tx_rec.redeemed_by = Some(a.user.id.clone());
                    if let Ok(s) = serde_json::to_string(&tx_rec) {
                        let _ = self.store.mcp_put(TX_SCOPE, k, &s, PERMANENT_EXP).await;
                    }
                }
            }
        }

        let mut total = self
            .store
            .mcp_get(TOTAL_SCOPE, &a.user.id, now)
            .await
            .map_err(store_err)?
            .and_then(|s| serde_json::from_str::<SupporterTotal>(&s).ok())
            .unwrap_or_default();
        total.cents = total.cents.saturating_add(claim.cents);
        total.donations_count = total.donations_count.saturating_add(1);
        if claim.member {
            total.member = true;
            total.mrr_cents = total.mrr_cents.saturating_add(claim.cents);
        }
        total.handle = a.user.handle.clone();
        total.last_at = now;
        let total_json = serde_json::to_string(&total).map_err(|_| ApiErr::new(500, "internal", "serialize failed"))?;
        self.store
            .mcp_put(TOTAL_SCOPE, &a.user.id, &total_json, PERMANENT_EXP)
            .await
            .map_err(store_err)?;

        let mut p = self.store.profile(&a.user.id).await.map_err(store_err)?.unwrap_or_default();
        if !p.badges.iter().any(|b| b == "supporter") {
            p.badges.push("supporter".to_string());
            p.updated_at = now;
            self.store.put_profile(&a.user.id, &p).await.map_err(store_err)?;
        }

        let admins = self.store.admins().await.unwrap_or_default();
        let is_admin = admins.iter().any(|id| id == &a.user.id);
        let badges = badges_of(&a.user, &p, is_admin, &self.badge_list(svc).await);
        let tier = tier_for(total.cents, total.member).unwrap_or(1);

        Ok(Response::json(
            200,
            &RedeemResponse {
                tier,
                total_cents: total.cents,
                badges,
            },
        ))
    }
}
