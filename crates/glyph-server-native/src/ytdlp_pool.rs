//! Persistent extractor pool: uses a single multiplexed `r-dlp serve --warmup`
//! process when `r-dlp` advertises the `multiplex` capability (one shared
//! HTTP/2 pool and visitor state, in-band cancellation via `req_id`), and falls
//! back to a configurable slot pool for older `r-dlp` binaries or the Python
//! `yt-dlp` worker.
use glyph_server_core::CommandError;
use std::{
    collections::HashMap,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout},
    sync::{Mutex, MutexGuard, mpsc, oneshot},
};

const DEFAULT_WORKERS: usize = 3;
static NEXT: AtomicUsize = AtomicUsize::new(0);
static LAST_PROGRAM: OnceLock<std::sync::Mutex<Option<String>>> = OnceLock::new();
type Slot = Mutex<Option<Worker>>;

fn worker_count() -> usize {
    static COUNT: OnceLock<usize> = OnceLock::new();
    *COUNT.get_or_init(|| {
        std::env::var("GLYPH_RDLP_WORKERS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map(|n| n.clamp(1, 16))
            .unwrap_or(DEFAULT_WORKERS)
    })
}

fn pool() -> &'static [Slot] {
    static POOL: OnceLock<Vec<Slot>> = OnceLock::new();
    POOL.get_or_init(|| (0..worker_count()).map(|_| Mutex::new(None)).collect())
}

// Register with every slot instead of pinning a queued request to one busy
// process. Dropping the losing lock futures also removes their waiters.
async fn available_slot(slots: &[Slot], start: usize) -> MutexGuard<'_, Option<Worker>> {
    let waits = (0..slots.len())
        .map(|offset| Box::pin(slots[(start + offset) % slots.len()].lock()))
        .collect::<Vec<_>>();
    futures::future::select_all(waits).await.0
}

fn recycle(native: bool, requests: u32) -> bool {
    !native && requests >= 100
}

static RDLP: OnceLock<Option<String>> = OnceLock::new();

/// Picks the r-dlp executable once at startup: the env var or configured path
/// if set, else `r-dlp` next to this binary or in PATH, if it answers.
pub fn init_rdlp(configured: Option<&str>) -> Option<&'static str> {
    RDLP.get_or_init(|| {
        let explicit = std::env::var("GLYPH_RDLP_PATH")
            .ok()
            .or(configured.map(str::to_string))
            .filter(|p| !p.trim().is_empty());
        if explicit.is_some() {
            return explicit;
        }
        let name = if cfg!(windows) { "r-dlp.exe" } else { "r-dlp" };
        let beside = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|d| d.join(name)))
            .filter(|p| p.is_file());
        beside
            .map(|p| p.to_string_lossy().into_owned())
            .into_iter()
            .chain([name.to_string()])
            .find(|p| {
                std::process::Command::new(p)
                    .arg("--version")
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
            })
    })
    .as_deref()
}

pub fn rdlp_path() -> Option<&'static str> {
    RDLP.get().and_then(|p| p.as_deref())
}

pub fn enabled() -> bool {
    if std::env::var("GLYPH_YTDLP_PERSISTENT").as_deref() == Ok("0") {
        return false;
    }
    // r-dlp needs no Python and answers warm requests in well under a second.
    rdlp_path().is_some()
        || (cfg!(unix)
            && std::env::var("YTDLP_SERVICE_TOKEN").is_ok_and(|token| token.len() >= 32))
}

pub struct ResolvedVideo {
    pub url: String,
    pub audio_url: Option<String>,
    pub streams: Vec<(u32, String)>,
}

async fn read_json_line(stdout: &mut BufReader<ChildStdout>) -> Result<serde_json::Value, CommandError> {
    let mut bytes = Vec::new();
    loop {
        let buffer = stdout.fill_buf().await.map_err(|_| CommandError::Failed)?;
        if buffer.is_empty() {
            return Err(CommandError::Failed);
        }
        let count = buffer
            .iter()
            .position(|b| *b == b'\n')
            .map(|n| n + 1)
            .unwrap_or(buffer.len());
        if bytes.len() + count > 65536 {
            return Err(CommandError::Failed);
        }
        bytes.extend_from_slice(&buffer[..count]);
        let complete = buffer[count - 1] == b'\n';
        stdout.consume(count);
        if complete {
            break;
        }
    }
    serde_json::from_slice(&bytes).map_err(|_| CommandError::Failed)
}

fn has_capability(ready: &serde_json::Value, cap: &str) -> bool {
    ready
        .get("capabilities")
        .and_then(|c| c.as_array())
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(cap)))
}

/// When YouTube last asked r-dlp to prove that it is no bot. That is about
/// this network, not about one video.
static BOT_CHECK_AT: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);

pub fn bot_checked_within(time: Duration) -> bool {
    BOT_CHECK_AT.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|at| at.elapsed() < time)
}

/// Videos YouTube says it does not have (deleted, private, age or country
/// limit), and whether the second route failed as well.
static GONE: std::sync::Mutex<Option<HashMap<String, (Instant, bool)>>> = std::sync::Mutex::new(None);
const GONE_FOR: Duration = Duration::from_secs(600);

fn note_refusal(id: &str, error: &str) {
    let e = error.to_ascii_lowercase();
    if e.contains("not a bot") {
        *BOT_CHECK_AT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        return;
    }
    let gone = ["video is not available", "video is unavailable", "not available in your country",
        "not made this video available in your country", "private video", "video is private",
        "has been removed", "confirm your age"];
    if gone.iter().any(|text| e.contains(text)) {
        let mut guard = GONE.lock().unwrap_or_else(|e| e.into_inner());
        let map = guard.get_or_insert_with(HashMap::new);
        map.retain(|_, (at, _)| at.elapsed() < GONE_FOR);
        map.entry(id.to_string()).or_insert((Instant::now(), false));
    }
}

/// Every route failed: with a clear "not available" from YouTube the video is
/// not asked for again for ten minutes.
pub fn confirm_gone(id: &str) {
    if let Some(entry) = GONE.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|m| m.get_mut(id)) {
        *entry = (Instant::now(), true);
    }
}

pub fn is_gone(id: &str) -> bool {
    GONE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(id))
        .is_some_and(|(at, confirmed)| *confirmed && at.elapsed() < GONE_FOR)
}

fn parse_audio_response(id: &str, response: &serde_json::Value) -> Result<Vec<u8>, CommandError> {
    if response.get("id").and_then(|v| v.as_str()) != Some(id) {
        return Err(CommandError::Failed);
    }
    if let Some(err) = response.get("error").and_then(|v| v.as_str()) {
        let code = response.get("code").and_then(|v| v.as_str()).unwrap_or("unknown");
        tracing::warn!(%id, code, error = err, "r-dlp audio lookup failed");
        note_refusal(id, err);
        return Err(CommandError::Failed);
    }
    let url = response
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or(CommandError::Failed)?;
    let bytes = format!("{url}\n").into_bytes();
    if !super::platform::usable_audio_url(&bytes) {
        return Err(CommandError::Failed);
    }
    Ok(bytes)
}

fn parse_surround_response(id: &str, response: &serde_json::Value) -> Result<u8, CommandError> {
    if response.get("kind").and_then(|v| v.as_str()) != Some("surround")
        || response.get("id").and_then(|v| v.as_str()) != Some(id)
    {
        return Err(CommandError::Failed);
    }
    if let Some(err) = response.get("error").and_then(|v| v.as_str()) {
        let code = response.get("code").and_then(|v| v.as_str()).unwrap_or("unknown");
        tracing::warn!(%id, code, error = err, "r-dlp surround lookup failed");
        note_refusal(id, err);
        return Err(CommandError::Failed);
    }
    let channels = response
        .get("channels")
        .and_then(|v| v.as_u64())
        .ok_or(CommandError::Failed)?;
    Ok(channels.min(16) as u8)
}

fn parse_video_response(id: &str, response: &serde_json::Value) -> Result<ResolvedVideo, CommandError> {
    if response.get("kind").and_then(|v| v.as_str()) != Some("video")
        || response.get("id").and_then(|v| v.as_str()) != Some(id)
    {
        return Err(CommandError::Failed);
    }
    if let Some(err) = response.get("error").and_then(|v| v.as_str()) {
        let code = response.get("code").and_then(|v| v.as_str()).unwrap_or("unknown");
        tracing::warn!(%id, code, error = err, "r-dlp video lookup failed");
        note_refusal(id, err);
        return Err(CommandError::Failed);
    }
    if response.get("height").and_then(|v| v.as_u64()).unwrap_or(0) == 0 {
        return Err(CommandError::Failed);
    }
    let url = response
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or(CommandError::Failed)?;
    if !super::platform::usable_audio_url(url.as_bytes()) {
        return Err(CommandError::Failed);
    }
    let audio_url = response
        .get("audio_url")
        .and_then(|v| v.as_str())
        .filter(|u| super::platform::usable_audio_url(u.as_bytes()))
        .map(str::to_string);
    let mut streams = Vec::new();
    if let Some(arr) = response.get("streams").and_then(|v| v.as_array()) {
        for s in arr {
            let h = s.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            if let Some(u) = s
                .get("url")
                .and_then(|v| v.as_str())
                .filter(|u| super::platform::usable_audio_url(u.as_bytes()))
            {
                if h > 0 {
                    streams.push((h, u.to_string()));
                }
            }
        }
    }
    Ok(ResolvedVideo {
        url: url.to_string(),
        audio_url,
        streams,
    })
}

// --- Multiplexed single-process r-dlp client ---

enum MultiplexSlot {
    Unchecked,
    Active(Arc<MultiplexClient>),
    Unsupported,
}

fn multiplex_slot() -> &'static Mutex<MultiplexSlot> {
    static SLOT: OnceLock<Mutex<MultiplexSlot>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(MultiplexSlot::Unchecked))
}

struct MultiplexClient {
    tx: mpsc::UnboundedSender<String>,
    next_id: AtomicU64,
    pending: Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<serde_json::Value>>>>,
    alive: Arc<AtomicBool>,
    supports_video: bool,
    supports_surround: bool,
    _child_guard: tokio::task::JoinHandle<()>,
}

impl Drop for MultiplexClient {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
        self._child_guard.abort();
    }
}

struct CancelGuard<'a> {
    client: &'a MultiplexClient,
    req_id: u64,
    completed: bool,
}

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            if let Ok(mut map) = self.client.pending.lock() {
                map.remove(&self.req_id);
            }
            let _ = self
                .client
                .tx
                .send(format!("{{\"cancel\":{}}}\n", self.req_id));
        }
    }
}

impl MultiplexClient {
    async fn start(path: &str) -> Result<Result<Arc<Self>, Worker>, CommandError> {
        let mut command = tokio::process::Command::new(path);
        command
            .args(["serve", "--warmup"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|_| CommandError::Unavailable)?;
        let mut stdin = child.stdin.take().ok_or(CommandError::Failed)?;
        let mut stdout = BufReader::new(child.stdout.take().ok_or(CommandError::Failed)?);
        let ready = read_json_line(&mut stdout).await?;
        if ready.get("ready").and_then(|v| v.as_bool()) != Some(true) {
            return Err(CommandError::Failed);
        }
        let supports_video = has_capability(&ready, "video");
        let supports_surround = has_capability(&ready, "surround");
        if !has_capability(&ready, "multiplex") {
            return Ok(Err(Worker {
                _child: child,
                stdin,
                stdout,
                program: String::new(),
                requests: 0,
                native: true,
                supports_video,
                supports_surround,
            }));
        }

        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let pending: Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<serde_json::Value>>>> =
            Arc::new(std::sync::Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));

        let writer_alive = Arc::clone(&alive);
        let writer_task = tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err()
                    || stdin.flush().await.is_err()
                {
                    break;
                }
            }
            writer_alive.store(false, Ordering::Relaxed);
        });

        let reader_pending = Arc::clone(&pending);
        let reader_alive = Arc::clone(&alive);
        let child_guard = tokio::spawn(async move {
            let _child = child;
            while let Ok(val) = read_json_line(&mut stdout).await {
                if let Some(req_id) = val.get("req_id").and_then(|v| v.as_u64()) {
                    let sender = reader_pending
                        .lock()
                        .ok()
                        .and_then(|mut map| map.remove(&req_id));
                    if let Some(tx) = sender {
                        let _ = tx.send(val);
                    }
                }
            }
            reader_alive.store(false, Ordering::Relaxed);
            writer_task.abort();
            if let Ok(mut map) = reader_pending.lock() {
                map.clear();
            }
        });

        Ok(Ok(Arc::new(Self {
            tx,
            next_id: AtomicU64::new(1),
            pending,
            alive,
            supports_video,
            supports_surround,
            _child_guard: child_guard,
        })))
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed) && !self.tx.is_closed()
    }

    async fn call(&self, mut payload: serde_json::Value) -> Result<serde_json::Value, CommandError> {
        if !self.is_alive() {
            return Err(CommandError::Failed);
        }
        let req_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        payload["req_id"] = serde_json::json!(req_id);
        let line = format!("{payload}\n");
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self.pending.lock().map_err(|_| CommandError::Failed)?;
            map.insert(req_id, tx);
        }
        let mut guard = CancelGuard {
            client: self,
            req_id,
            completed: false,
        };
        if self.tx.send(line).is_err() {
            return Err(CommandError::Failed);
        }
        let response = rx.await.map_err(|_| CommandError::Failed)?;
        guard.completed = true;
        Ok(response)
    }
}

async fn get_multiplex() -> Result<Option<Arc<MultiplexClient>>, CommandError> {
    let Some(path) = rdlp_path() else {
        return Ok(None);
    };
    let mut slot = multiplex_slot().lock().await;
    match &*slot {
        MultiplexSlot::Unsupported => return Ok(None),
        MultiplexSlot::Active(client) if client.is_alive() => return Ok(Some(Arc::clone(client))),
        _ => {}
    }
    match MultiplexClient::start(path).await? {
        Ok(client) => {
            *slot = MultiplexSlot::Active(Arc::clone(&client));
            Ok(Some(client))
        }
        Err(legacy_worker) => {
            *slot = MultiplexSlot::Unsupported;
            // Seed the first pool slot with the already-warmed legacy r-dlp process.
            if let Some(first) = pool().first() {
                if let Ok(mut guard) = first.try_lock() {
                    if guard.is_none() {
                        *guard = Some(legacy_worker);
                    }
                }
            }
            Ok(None)
        }
    }
}

// --- Legacy slot-pool worker (older r-dlp or Python yt-dlp fallback) ---

enum WorkerErr {
    VideoFailed,
    Unavailable,
    Broken,
}

impl From<WorkerErr> for CommandError {
    fn from(e: WorkerErr) -> Self {
        match e {
            WorkerErr::Unavailable => CommandError::Unavailable,
            WorkerErr::VideoFailed | WorkerErr::Broken => CommandError::Failed,
        }
    }
}

struct Worker {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    program: String,
    requests: u32,
    native: bool,
    supports_video: bool,
    supports_surround: bool,
}

impl Worker {
    async fn start(program: &str) -> Result<Self, CommandError> {
        let native_path = rdlp_path();
        let native = native_path.is_some();
        let mut command = if let Some(path) = native_path {
            let mut command = tokio::process::Command::new(path);
            command.args(["serve", "--warmup"]);
            command
        } else {
            let python = std::env::var("GLYPH_PYTHON_PATH").unwrap_or_else(|_| "python3".into());
            let mut command = tokio::process::Command::new(python);
            command.args(["-u", "-c", include_str!("ytdlp_worker.py"), program]);
            command
        };
        let mut child = command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| CommandError::Unavailable)?;
        let stdin = child.stdin.take().ok_or(CommandError::Failed)?;
        let stdout = BufReader::new(child.stdout.take().ok_or(CommandError::Failed)?);
        let mut worker = Self {
            _child: child,
            stdin,
            stdout,
            program: program.into(),
            requests: 0,
            native,
            supports_video: false,
            supports_surround: false,
        };
        let ready = read_json_line(&mut worker.stdout).await?;
        if ready.get("ready").and_then(|v| v.as_bool()) != Some(true) {
            return Err(CommandError::Failed);
        }
        worker.supports_video = native && has_capability(&ready, "video");
        worker.supports_surround = native && has_capability(&ready, "surround");
        Ok(worker)
    }

    async fn exchange(&mut self, request: serde_json::Value) -> Result<serde_json::Value, WorkerErr> {
        let line = format!("{request}\n");
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|_| WorkerErr::Broken)?;
        self.stdin.flush().await.map_err(|_| WorkerErr::Broken)?;
        read_json_line(&mut self.stdout)
            .await
            .map_err(|_| WorkerErr::Broken)
    }

    async fn resolve(&mut self, id: &str) -> Result<Vec<u8>, WorkerErr> {
        let response = self.exchange(serde_json::json!({"id": id})).await?;
        self.requests = self.requests.saturating_add(1);
        parse_audio_response(id, &response).map_err(|_| WorkerErr::VideoFailed)
    }

    async fn surround(&mut self, id: &str) -> Result<u8, WorkerErr> {
        if !self.supports_surround {
            return Err(WorkerErr::Unavailable);
        }
        let response = self
            .exchange(serde_json::json!({"id": id, "kind": "surround"}))
            .await?;
        self.requests = self.requests.saturating_add(1);
        parse_surround_response(id, &response).map_err(|_| WorkerErr::VideoFailed)
    }

    async fn resolve_video(&mut self, id: &str, max_height: u32) -> Result<ResolvedVideo, WorkerErr> {
        if !self.supports_video {
            return Err(WorkerErr::Unavailable);
        }
        let response = self
            .exchange(serde_json::json!({"id": id, "kind": "video", "max_height": max_height}))
            .await?;
        self.requests = self.requests.saturating_add(1);
        parse_video_response(id, &response).map_err(|_| WorkerErr::VideoFailed)
    }
}

pub async fn resolve(program: &str, id: &str) -> Result<Vec<u8>, CommandError> {
    if let Ok(Some(client)) = get_multiplex().await {
        let response = client.call(serde_json::json!({"id": id})).await?;
        return parse_audio_response(id, &response);
    }
    let slots = pool();
    let start = NEXT.fetch_add(1, Ordering::Relaxed) % slots.len();
    let mut slot = available_slot(slots, start).await;
    // Move ownership out before awaiting: cancellation or timeout must kill
    // the legacy process, otherwise a later song could consume an old response.
    let mut worker = match slot.take() {
        Some(worker) if (worker.native || worker.program == program) && !recycle(worker.native, worker.requests) => worker,
        _ => Worker::start(program).await?,
    };
    let result = worker.resolve(id).await;
    if !matches!(result, Err(WorkerErr::Broken)) {
        *slot = Some(worker);
    }
    result.map_err(Into::into)
}

pub async fn resolve_video(
    program: &str,
    id: &str,
    max_height: u32,
) -> Result<ResolvedVideo, CommandError> {
    if let Ok(Some(client)) = get_multiplex().await {
        if !client.supports_video {
            return Err(CommandError::Unavailable);
        }
        let response = client
            .call(serde_json::json!({"id": id, "kind": "video", "max_height": max_height}))
            .await?;
        return parse_video_response(id, &response);
    }
    let slots = pool();
    let start = NEXT.fetch_add(1, Ordering::Relaxed) % slots.len();
    let mut slot = available_slot(slots, start).await;
    let mut worker = match slot.take() {
        Some(worker) if (worker.native || worker.program == program) && !recycle(worker.native, worker.requests) => worker,
        _ => Worker::start(program).await?,
    };
    let result = worker.resolve_video(id, max_height).await;
    if !matches!(result, Err(WorkerErr::Broken)) {
        *slot = Some(worker);
    }
    result.map_err(Into::into)
}

/// Surround check through the warm r-dlp client/pool. `Unavailable`: no r-dlp,
/// or one too old to know the `surround` kind.
pub async fn surround(id: &str) -> Result<u8, CommandError> {
    if rdlp_path().is_none() || !enabled() {
        return Err(CommandError::Unavailable);
    }
    if let Ok(Some(client)) = get_multiplex().await {
        if !client.supports_surround {
            return Err(CommandError::Unavailable);
        }
        let response = client
            .call(serde_json::json!({"id": id, "kind": "surround"}))
            .await?;
        return parse_surround_response(id, &response);
    }
    let slots = pool();
    let start = NEXT.fetch_add(1, Ordering::Relaxed) % slots.len();
    let mut slot = available_slot(slots, start).await;
    let mut worker = match slot.take() {
        Some(worker) if worker.native => worker,
        Some(worker) => {
            *slot = Some(worker);
            return Err(CommandError::Unavailable);
        }
        None => Worker::start("yt-dlp").await?,
    };
    let result = worker.surround(id).await;
    if !matches!(result, Err(WorkerErr::Broken)) {
        *slot = Some(worker);
    }
    result.map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queued_request_uses_whichever_worker_finishes_first() {
        let slots: [Slot; 2] = std::array::from_fn(|_| Mutex::new(None));
        let first = slots[0].lock().await;
        let second = slots[1].lock().await;
        let request = available_slot(&slots, 0);
        tokio::pin!(request);
        assert!(futures::poll!(&mut request).is_pending());
        drop(second);
        let selected = tokio::time::timeout(std::time::Duration::from_secs(1), request)
            .await
            .unwrap();
        assert!(slots[1].try_lock().is_err());
        drop(selected);
        drop(first);
        assert!(slots.iter().all(|slot| slot.try_lock().is_ok()));
    }

    #[tokio::test]
    async fn cancelling_waiter_does_not_reserve_a_worker() {
        let slots: [Slot; 2] = std::array::from_fn(|_| Mutex::new(None));
        let first = slots[0].lock().await;
        let second = slots[1].lock().await;
        {
            let request = available_slot(&slots, 0);
            tokio::pin!(request);
            assert!(futures::poll!(&mut request).is_pending());
        }
        drop(first);
        drop(second);
        assert!(slots.iter().all(|slot| slot.try_lock().is_ok()));
    }
}

pub fn warm(program: String) {
    if !enabled() {
        return;
    }
    if let Ok(mut last) = LAST_PROGRAM.get_or_init(Default::default).lock() {
        *last = Some(program.clone());
    }
    if rdlp_path().is_some() {
        tokio::spawn(async move {
            let started = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                get_multiplex(),
            )
            .await;
            if matches!(started, Ok(Ok(Some(_)))) {
                return;
            }
            // Older r-dlp without multiplex: warm remaining slot-pool workers.
            for slot in pool() {
                let program = program.clone();
                tokio::spawn(async move {
                    let Ok(mut slot) = slot.try_lock() else { return };
                    if slot.is_none() {
                        if let Ok(Ok(worker)) = tokio::time::timeout(
                            std::time::Duration::from_secs(10),
                            Worker::start(&program),
                        )
                        .await
                        {
                            *slot = Some(worker);
                        }
                    }
                });
            }
        });
        return;
    }
    for slot in pool() {
        let program = program.clone();
        tokio::spawn(async move {
            let Ok(mut slot) = slot.try_lock() else { return };
            if slot.is_none() {
                if let Ok(Ok(worker)) = tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    Worker::start(&program),
                )
                .await
                {
                    *slot = Some(worker);
                }
            }
        });
    }
}

/// Management-only reload after a verified resolver update. Drops existing
/// workers and re-warms in the background so subsequent requests stay hot.
pub async fn reload() {
    *multiplex_slot().lock().await = MultiplexSlot::Unchecked;
    for slot in pool() {
        slot.lock().await.take();
    }
    if let Some(program) = LAST_PROGRAM
        .get_or_init(Default::default)
        .lock()
        .ok()
        .and_then(|g| g.clone())
    {
        warm(program);
    }
}
