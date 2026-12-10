//! Plugin campaigns: official Glyph plugins the server asks apps to install
//! automatically during a window (for example a seasonal theme). Apps only
//! ever auto-install listings the plugin catalog marks official (made by
//! Glyph), and only inside the window, judged by device local dates.

/// One auto-install campaign: install the official plugin `id` on devices
/// whose local date is between `from` and `until` (inclusive, `YYYY-MM-DD`).
pub struct Campaign {
    pub id: &'static str,
    pub from: &'static str,
    pub until: &'static str,
}

/// The campaigns this server runs. Only official Glyph plugins belong here;
/// apps double-check the catalog's official flag before installing.
pub const CAMPAIGNS: &[Campaign] = &[Campaign {
    id: "jolly",
    from: "2026-12-10",
    until: "2027-01-15",
}];

/// The `GET /v1/plugins/campaigns` answer.
pub fn response_json() -> serde_json::Value {
    serde_json::json!({
        "campaigns": CAMPAIGNS
            .iter()
            .map(|c| serde_json::json!({ "id": c.id, "from": c.from, "until": c.until }))
            .collect::<Vec<_>>(),
    })
}
