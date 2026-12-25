//! Messages to every Glyph app, shown there as a dialog. The status service
//! (`status.<service domain>`) holds the live connection to every open app, so
//! this only passes them on to its `/api/admin/announcements`.

use super::types::{AnnounceRequest, AnnouncementsResponse, RemoveAnnouncementRequest};
use crate::error::ApiErr;
use crate::traits::{with_timeout, HttpRequest, Method, Services};
use serde_json::{json, Value};

pub(super) async fn list(svc: &Services) -> Result<AnnouncementsResponse, ApiErr> {
    call(svc, json!({ "action": "list" })).await
}

pub(super) async fn send(svc: &Services, b: &AnnounceRequest) -> Result<AnnouncementsResponse, ApiErr> {
    let mut body = json!({ "action": "send", "title": b.title, "text": b.text, "keep": b.keep });
    if let Some(days) = b.days {
        body["days"] = days.into();
    }
    call(svc, body).await
}

pub(super) async fn remove(svc: &Services, b: &RemoveAnnouncementRequest) -> Result<AnnouncementsResponse, ApiErr> {
    call(svc, json!({ "action": "remove", "id": b.id })).await
}

async fn call(svc: &Services, body: Value) -> Result<AnnouncementsResponse, ApiErr> {
    let token = svc.config.status_token.as_ref().ok_or_else(|| {
        ApiErr::new(501, "not_supported", "messages to every app need the secret STATUS_ADMIN_TOKEN on this server")
    })?;
    let mut req = HttpRequest::get(format!("{}/api/admin/announcements", crate::site::status_url()))
        .header("authorization", format!("Bearer {}", token.0))
        .header("content-type", "application/json");
    req.method = Method::Post;
    req.body = Some(body.to_string().into_bytes());
    let failed = || ApiErr::new(502, "status_unreachable", "the status service did not answer");
    let res = with_timeout(&*svc.rt, 15_000, svc.http.send(req)).await.ok_or_else(failed)?.map_err(|_| failed())?;
    if res.status == 200 {
        return serde_json::from_slice(&res.body).map_err(|_| failed());
    }
    let why = serde_json::from_slice::<Value>(&res.body).ok().and_then(|v| v["error"].as_str().map(str::to_string));
    Err(match (res.status, why) {
        (400, Some(why)) => ApiErr::bad_request(why),
        (404, Some(why)) => ApiErr::not_found(why),
        (401, _) => ApiErr::new(502, "status_denied", "the status service does not accept STATUS_ADMIN_TOKEN"),
        _ => failed(),
    })
}
