//! Account actual R2 bytes, including protected uploads. Reserve before writes;
//! release only after confirmed deletion. Ambiguous writes remain charged.
use worker::{D1Database, Bucket, wasm_bindgen::JsValue};

pub const RESERVE: &str = r#"WITH budget AS (
 SELECT COALESCE((SELECT json_extract(value,'$.audio_cache_max_gb')*1000000000
 FROM server_settings WHERE key='limits'),?5) AS cap
)
INSERT INTO audio_cache(key,size,created,state,generation)
SELECT ?1,?2,?3,'pending',?4 FROM budget
WHERE (SELECT ready FROM audio_cache_inventory WHERE id=1)=1
AND COALESCE((SELECT SUM(size) FROM audio_cache),0)+?2 <= cap-MIN(500000000,cap/2)
ON CONFLICT(key) DO NOTHING RETURNING key"#;
/// Claims up to ?4 victims at once: every expired object, then the least used
/// ones while the bytes left would still be over ?2. `freed` counts the bytes
/// of the victims ordered before a row, so the batch stops at the budget.
pub const CLAIM: &str = r#"WITH cand AS (
 SELECT key,size,hits,last_access,created,
 (created<=?1 OR (hits=0 AND created<=?3 AND key GLOB 'audio/*')) AS expired
 FROM audio_cache WHERE state='ready' AND (key GLOB 'audio/*' OR key GLOB 'covers/*')
), ranked AS (
 SELECT key,expired,
 SUM(size) OVER (ORDER BY expired DESC,hits,last_access,created,key ROWS UNBOUNDED PRECEDING)-size AS freed
 FROM cand
)
UPDATE audio_cache SET state='deleting'
WHERE key IN (SELECT key FROM ranked
 WHERE expired OR freed<(SELECT COALESCE(SUM(size),0) FROM audio_cache)-?2
 ORDER BY expired DESC,freed LIMIT ?4)
AND state='ready' RETURNING key,generation"#;
/// R2 deletes at most 1000 keys per call.
const BATCH: u64 = 1000;
/// Batches a write may evict to make room for itself (one batch frees far
/// more than one file needs; scheduled maintenance does the rest).
pub const STORE_BATCHES: u32 = 1;
pub const OBSERVE: &str = r#"INSERT INTO audio_cache(key,size,created,state,generation,seen)
SELECT json_extract(value,'$.key'),json_extract(value,'$.size'),json_extract(value,'$.created'),'ready',COALESCE(json_extract(value,'$.generation'),'inventory'),?2
FROM json_each(?1) WHERE 1
ON CONFLICT(key) DO UPDATE SET size=excluded.size,created=excluded.created,seen=excluded.seen,
state=CASE WHEN audio_cache.state='pending' AND audio_cache.generation=excluded.generation AND audio_cache.size=excluded.size THEN 'ready' ELSE audio_cache.state END
WHERE audio_cache.state='ready' OR (audio_cache.state='pending' AND audio_cache.generation=excluded.generation AND audio_cache.size=excluded.size)"#;

fn n(v: u64) -> JsValue { JsValue::from_f64(v as f64) }
fn s(v: &str) -> JsValue { JsValue::from_str(v) }
fn now() -> u64 { worker::Date::now().as_millis() }
/// Songs nobody fetched again (only preloaded or downloaded to a device)
/// leave the cache after this many days; played songs stay `audio_cache_days`.
pub const UNPLAYED_DAYS: u64 = 2;
pub fn target(cap: u64) -> u64 { cap.saturating_sub(500_000_000.min(cap/2)) }
#[derive(serde::Deserialize, serde::Serialize)]
struct Entry { key: String, generation: String }
#[derive(serde::Deserialize)]
struct Inventory { cursor: Option<String>, ready: u32, scan_id: u64 }

/// One persisted inventory page. Hourly scans recount actual objects, not just
/// the ledger. New writes pause while a scan is incomplete; reads continue.
pub async fn inventory(db: &D1Database, bucket: &Bucket) -> worker::Result<bool> {
    let state = db.prepare("SELECT cursor,ready,scan_id FROM audio_cache_inventory WHERE id=1").first::<Inventory>(None).await?
        .ok_or_else(|| worker::Error::RustError("storage inventory missing".into()))?;
    if state.ready == 1 { return Ok(true); }
    super::storage::guarded(db, 4*1024*1024, inventory_inner(db, bucket, state)).await
}
async fn inventory_inner(db: &D1Database, bucket: &Bucket, state: Inventory) -> worker::Result<bool> {
    let mut list = bucket.list().limit(1000).include(vec![worker::Include::CustomMetadata]);
    if let Some(cursor) = &state.cursor { list = list.cursor(cursor.clone()); }
    let page = list.execute().await?;
    let objects: Vec<_> = page.objects().iter().map(|obj| serde_json::json!({
        "key":obj.key(),"size":obj.size(),"created":obj.uploaded().as_millis(),
        "generation":obj.custom_metadata().ok().and_then(|m|m.get("generation").cloned())
    })).collect();
    db.prepare(OBSERVE).bind(&[s(&serde_json::to_string(&objects)?),n(state.scan_id)])?.run().await?;
    db.prepare("UPDATE audio_cache_inventory SET cursor=?1,ready=?2,finished=CASE WHEN ?2=1 THEN ?4 ELSE finished END WHERE id=1 AND cursor IS ?3 AND ready=0 AND scan_id=?5")
        .bind(&[page.cursor().map(|v| s(&v)).unwrap_or(JsValue::NULL), n(u64::from(!page.truncated())),
            state.cursor.as_deref().map(s).unwrap_or(JsValue::NULL),n(now()),n(state.scan_id)])?.run().await?;
    if !page.truncated() {
        // Only completed scans may discard absent ready objects. Pending or
        // interrupted writes retain their reservations conservatively.
        db.prepare("DELETE FROM audio_cache WHERE state='ready' AND seen<>?1 AND created<?1 AND (SELECT ready FROM audio_cache_inventory WHERE id=1)=1")
            .bind(&[n(state.scan_id)])?.run().await?;
    }
    Ok(!page.truncated())
}

pub async fn touch(db: &D1Database, key: &str) {
    if let Ok(stmt) = db.prepare("UPDATE audio_cache SET hits=MIN(hits+1,2147483647),last_access=?1 WHERE key=?2 AND state='ready'")
        .bind(&[n(now()),s(key)]) { let _ = stmt.run().await; }
}

const MATCH: &str = "key IN (SELECT json_extract(value,'$.key') FROM json_each(?1) WHERE json_extract(value,'$.generation')=audio_cache.generation) AND state='deleting'";

/// Earlier evictions that stopped halfway (a Worker crash or a manual purge)
/// are finished first; otherwise their bytes would stay charged forever.
const RECLAIM: &str = r#"SELECT key,generation FROM audio_cache
WHERE state='deleting' AND (key GLOB 'audio/*' OR key GLOB 'covers/*')
ORDER BY created LIMIT ?1"#;

/// Bounded eviction in batches: each batch is one D1 claim, one R2 call for
/// up to 1000 keys and one D1 delete. Maintenance resumes until no victim
/// remains. Protected user uploads count toward the budget but are never victims.
/// `batches` comes from the Cloudflare plan budget (more on Workers Paid).
pub async fn trim(db: &D1Database, bucket: &Bucket, days: u32, max_bytes: u64, batches: u32) -> worker::Result<bool> {
    let cutoff = now().saturating_sub(u64::from(days)*86_400_000);
    let unplayed = now().saturating_sub(UNPLAYED_DAYS.min(u64::from(days))*86_400_000);
    for _ in 0..batches.max(1) {
        let old = db.prepare(RECLAIM).bind(&[n(BATCH)])?.all().await?.results::<Entry>()?;
        let old = if old.is_empty() {
            db.prepare(CLAIM).bind(&[n(cutoff), n(max_bytes), n(unplayed), n(BATCH)])?.all().await?.results::<Entry>()?
        } else { old };
        if old.is_empty() { return Ok(true); }
        let claimed = serde_json::to_string(&old)?;
        let release = || async {
            db.prepare(format!("UPDATE audio_cache SET state='ready' WHERE {MATCH}")).bind(&[s(&claimed)])?.run().await
        };
        if old.iter().any(|e| !(e.key.starts_with("audio/") || e.key.starts_with("covers/"))) {
            release().await?;
            return Err(worker::Error::RustError("invalid cache key".into()));
        }
        if let Err(e) = bucket.delete_multiple(old.iter().map(|e| e.key.as_str()).collect()).await {
            release().await?;
            return Err(e);
        }
        db.prepare(format!("DELETE FROM audio_cache WHERE {MATCH}")).bind(&[s(&claimed)])?.run().await?;
        if (old.len() as u64) < BATCH { return Ok(true); }
    }
    Ok(false)
}

pub async fn store(db: &D1Database, bucket: &Bucket, key: &str, bytes: Vec<u8>, content_type: String, days: u32, cap: u64) -> worker::Result<bool> {
    super::storage::guarded(db, 64*1024, store_inner(db,bucket,key,bytes,content_type,days,cap)).await
}
async fn store_inner(db: &D1Database, bucket: &Bucket, key: &str, bytes: Vec<u8>, content_type: String, days: u32, cap: u64) -> worker::Result<bool> {
    if !inventory(db, bucket).await? { return Ok(false); }
    let size = bytes.len() as u64;
    if size == 0 || size > 32*1024*1024 || size > target(cap) { return Ok(false); }
    trim(db, bucket, days, target(cap).saturating_sub(size), STORE_BATCHES).await?;
    // Blob keys are immutable hashes/track IDs. Never race an existing writer.
    #[derive(serde::Deserialize)] struct Existing { state: String }
    if let Some(row) = db.prepare("SELECT state FROM audio_cache WHERE key=?1").bind(&[s(key)])?.first::<Existing>(None).await? {
        return Ok(row.state == "ready");
    }
    let mut random = [0u8;16];
    getrandom::getrandom(&mut random).map_err(|_| worker::Error::RustError("cache entropy unavailable".into()))?;
    let generation: String = random.iter().map(|b| format!("{b:02x}")).collect();
    #[derive(serde::Deserialize)] struct Reserved { key: String }
    let reserved = db.prepare(RESERVE).bind(&[s(key),n(size),n(now()),s(&generation),n(cap)])?
        .first::<Reserved>(None).await?;
    if !reserved.is_some_and(|r| r.key == key) { return Ok(false); }
    let meta = worker::HttpMetadata { content_type: Some(content_type), ..Default::default() };
    bucket.put(key, bytes).http_metadata(meta).custom_metadata(std::collections::HashMap::from([("generation".to_string(),generation.clone())])).execute().await?;
    db.prepare("UPDATE audio_cache SET state='ready',seen=(SELECT scan_id FROM audio_cache_inventory WHERE id=1) WHERE key=?1 AND generation=?2 AND state='pending'")
        .bind(&[s(key),s(&generation)])?.run().await?;
    Ok(true)
}
