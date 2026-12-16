use super::*;
use serde_json::{json, Value};

const CLAIM: &str = "/v1/supporters/github";
const HOOK: &str = "/v1/webhooks/github-sponsors";
const PENDING: &str = "_github_sponsors";

pub(super) fn owns(path: &str) -> bool {
    matches!(path, CLAIM | HOOK)
}

fn page(message: &str) -> Response {
    crate::site::html_response_csp(
        200,
        format!(
            r#"<!doctype html><html lang="en"><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1"><title>Glyph Supporter</title>
<style>body{{color-scheme:dark;background:#141417;color:#fafafa;font:17px/1.6 system-ui;margin:9vh auto;padding:24px;max-width:34rem}}code{{display:block;font-size:1.2rem;color:#ff91c8;user-select:all;overflow-wrap:anywhere}}a{{color:inherit}}input,button{{box-sizing:border-box;font:inherit;border:0;border-radius:8px;padding:10px 14px}}input{{width:100%;margin:8px 0 16px}}button{{background:#ff91c8;color:#161616;cursor:pointer}}</style>
<h1>Glyph Supporter</h1>{message}<p><a href="https://glyph.my/#support">Back to Glyph</a></p></html>"#
        ),
        "no-store",
        "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'self'",
        false,
    )
}

fn claim_form(proof: &str, error: &str) -> Response {
    let challenge = hash(proof);
    page(&format!(
        r#"{error}<p>Verify the GitHub account you used to sponsor Glyph. Keep this page open.</p>
<p>1. Copy this line into a <a href="https://gist.github.com/" target="_blank" rel="noopener noreferrer">new Gist</a> as the file contents. Choose <b>Create secret gist</b>.</p>
<code>glyph-verify-{challenge}</code>
<form method="post"><input type="hidden" name="proof" value="{proof}">
<label>2. Paste the Gist URL here.<input required type="url" name="gist" placeholder="https://gist.github.com/…"></label>
<button>Get supporter code</button></form>
<p>Anyone with the Gist link can read it. Only use the line shown here. You can delete the Gist after verification.</p>"#
    ))
}

// The Gist contains only a digest. Knowing the URL and contents cannot replay the proof.
async fn gist_owner(svc: &Services, req: &Request) -> Result<Option<u64>, ApiErr> {
    let fields =
        url::form_urlencoded::parse(&req.body).collect::<std::collections::HashMap<_, _>>();
    let Some(proof) = fields.get("proof").filter(|p| p.len() == 43) else {
        return Ok(None);
    };
    let Some(url) = fields
        .get("gist")
        .and_then(|v| url::Url::parse(v.trim()).ok())
    else {
        return Ok(None);
    };
    if url.host_str() != Some("gist.github.com") {
        return Ok(None);
    }
    let id = url
        .path()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(None);
    }
    let r = svc
        .http
        .send(HttpRequest {
            method: Method::Get,
            url: format!("https://api.github.com/gists/{id}"),
            headers: vec![("user-agent".into(), "Glyph-Sponsors".into())],
            body: None,
        })
        .await
        .map_err(|_| ApiErr::unavailable("Could not reach GitHub"))?;
    if r.status == 404 {
        return Ok(None);
    }
    if r.status != 200 {
        return Err(ApiErr::unavailable(
            "GitHub Gist lookup failed. Try again later.",
        ));
    }
    let data: Value = serde_json::from_slice(&r.body)
        .map_err(|_| ApiErr::unavailable("Invalid GitHub response"))?;
    let expected = format!("glyph-verify-{}", hash(proof));
    if data["public"] != false
        || !data["files"].as_object().is_some_and(|files| {
            files
                .values()
                .any(|f| f["content"].as_str().map(str::trim) == Some(expected.as_str()))
        })
    {
        return Ok(None);
    }
    Ok(data["owner"]["id"].as_u64())
}

fn sponsor_prefix(id: u64) -> String {
    format!("{}:", hash(&format!("github-user:{id}")))
}

fn claim_code(secret: &str, tx: &str) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(tx.as_bytes());
    let letters: String = mac.finalize().into_bytes()[..8]
        .iter()
        .map(|b| USER_CODE_ALPHABET[(b & 31) as usize] as char)
        .collect();
    format!("GLYPH-{}-{}", &letters[..4], &letters[4..])
}

impl Accounts {
    pub(super) async fn github_supporter_route(
        &self,
        svc: &Services,
        req: &Request,
        path: &str,
    ) -> Result<Response, ApiErr> {
        let cfg = &svc.config.supporter;
        let missing = || ApiErr::unavailable("GitHub Sponsors is not configured");
        let secret = cfg
            .github_sponsors_webhook_secret
            .as_deref()
            .filter(|v| !v.is_empty())
            .ok_or_else(missing)?;
        let now = svc.rt.now_ms();
        if path == CLAIM {
            if req.method == Method::Get {
                return Ok(claim_form(&self.token(""), ""));
            }
            if req.method != Method::Post {
                return Err(method());
            }
            let ip = req.limit_ip().unwrap_or_else(|| "unknown".into());
            self.limit(svc, &format!("github-gist:{ip}"), 5, 60).await?;
            let Some(owner) = gist_owner(svc, req).await? else {
                return Ok(claim_form(
                    &self.token(""),
                    "<p>Verification failed. Check the URL and use the new line below.</p>",
                ));
            };
            let prefix = sponsor_prefix(owner);
            let mut codes = String::new();
            for (key, _) in self
                .store
                .mcp_list(PENDING, &prefix, now)
                .await
                .map_err(store_err)?
            {
                let Some(tx) = key.strip_prefix(&prefix) else {
                    continue;
                };
                let code = claim_code(secret, tx);
                let code_hash = hash(&normalize_code(&code).unwrap());
                let Some(raw) = self
                    .store
                    .mcp_get(CODE_SCOPE, &code_hash, now)
                    .await
                    .map_err(store_err)?
                else {
                    continue;
                };
                let claim: ClaimRecord =
                    serde_json::from_str(&raw).map_err(|_| ApiErr::unavailable("Invalid claim"))?;
                if claim.tx_key.as_deref() == Some(tx) {
                    codes.push_str(&format!("<code>{code}</code>"));
                }
            }
            return Ok(if codes.is_empty() {
                page("<p>Account verified. No unused codes were found. You can delete the Gist now.</p>")
            } else {
                page(&format!("<p>Thank you! You can delete the Gist now. Enter each code once in Settings &gt; Account &gt; Supporter code.</p>{codes}"))
            });
        }
        if req.method != Method::Post {
            return Err(method());
        }
        let sig = req.header("x-hub-signature-256").unwrap_or_default();
        if !sig.starts_with("sha256=") || !verify_signature(secret, &req.body, sig) {
            return Err(ApiErr::new(
                401,
                "invalid_signature",
                "invalid webhook signature",
            ));
        }
        let data: Value = serde_json::from_slice(&req.body)
            .map_err(|_| ApiErr::bad_request("invalid webhook"))?;
        let sp = &data["sponsorship"];
        let ok = || Response::json(200, &json!({"ok":true}));
        if req.header("x-github-event") != Some("sponsorship")
            || sp["sponsorable"]["id"] != 301073583
            || !matches!(data["action"].as_str(), Some("created" | "cancelled"))
        {
            return Ok(ok());
        }
        let invalid = || ApiErr::bad_request("incomplete sponsorship");
        let id = sp["node_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(invalid)?;
        let reference = format!("github:{id}");
        let tx = hash(&reference);
        if data["action"] == "cancelled" {
            if sp["tier"]["is_one_time"] == true {
                return Ok(ok());
            }
            return self.revoke_support(Some(&reference), false, now).await;
        }
        let sponsor = &sp["sponsor"];
        if sponsor["type"] != "User" {
            return Ok(ok());
        }
        let owner = sponsor["id"].as_u64().ok_or_else(invalid)?;
        let rate = cfg
            .github_sponsors_eur_cents_per_usd
            .filter(|r| (1..=1000).contains(r))
            .ok_or_else(missing)?;
        let usd = sp["tier"]["monthly_price_in_cents"]
            .as_u64()
            .filter(|v| *v > 0)
            .ok_or_else(invalid)?;
        let cents = (usd.saturating_mul(rate).saturating_add(50) / 100).max(1);
        let member = !sp["tier"]["is_one_time"].as_bool().ok_or_else(invalid)?;
        let code = claim_code(secret, &tx);
        let key = hash(&normalize_code(&code).unwrap());
        let claim = ClaimRecord {
            cents,
            member,
            tx_key: Some(tx.clone()),
            created_at: now,
        };
        let record = TxRecord {
            code_hash: key.clone(),
            cents,
            member,
            redeemed_by: None,
            revoked: false,
        };
        let expires = now.saturating_add(CODE_TTL);
        let created = self
            .store
            .insert_supporter_claim(
                (TX_SCOPE, &tx, &json!(record).to_string(), PERMANENT_EXP),
                (CODE_SCOPE, &key, &json!(claim).to_string(), expires),
            )
            .await
            .map_err(store_err)?;
        if created {
            self.record_support(cents, member, now).await;
        } else {
            let raw = self
                .store
                .mcp_get(TX_SCOPE, &tx, now)
                .await
                .map_err(store_err)?
                .ok_or_else(|| ApiErr::unavailable("Code collision"))?;
            let old: TxRecord = serde_json::from_str(&raw)
                .map_err(|_| ApiErr::unavailable("Invalid transaction"))?;
            if old.revoked || old.redeemed_by.is_some() {
                return Ok(ok());
            }
            if old.code_hash != key {
                return Err(ApiErr::unavailable("Pending code key changed"));
            }
        }
        let index = format!("{}{tx}", sponsor_prefix(owner));
        self.store
            .mcp_put(PENDING, &index, "", expires)
            .await
            .map_err(store_err)?;
        if created {
            if let (Some(api), Some(email)) = (
                cfg.resend_api_key.as_deref().filter(|v| !v.is_empty()),
                sponsor["email"]
                    .as_str()
                    .map(str::trim)
                    .filter(|v| v.contains('@')),
            ) {
                self.send_supporter_email(svc, api, email, &code, cents, member)
                    .await?;
            }
        }
        Ok(ok())
    }
}
