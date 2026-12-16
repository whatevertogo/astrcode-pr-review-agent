//! Native async HTTP + SSE client for the AstrCode daemon, backed by `daemon.lock` +
//! `endpoint.json` liveness discovery.

use std::{
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use fs2::FileExt;
use futures_util::StreamExt;
use reqwest::{Client, Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::{astrcode_dir, path_str};

const DAEMON_SCHEMA_VERSION: u32 = 1;
const DAEMON_SCOPE_HEX_LEN: usize = 16;
const DAEMON_LOCK_FILE: &str = "daemon.lock";
const ENDPOINT_FILE: &str = "endpoint.json";
const RUNTIME_DIR_ENV: &str = "ASTRCODE_RUNTIME_DIR";
const SERVER_URL_ENV: &str = "ASTRCODE_SERVER_URL";
const IDLE_WITHOUT_ASSISTANT_TIMEOUT: Duration = Duration::from_secs(30);
const SSE_POLL_FALLBACK_INTERVAL: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DaemonEndpoint {
    schema_version: u32,
    addr: String,
    port: u16,
}

/// Shared async HTTP/SSE client targeting a live AstrCode daemon instance.
#[derive(Debug, Clone)]
pub struct HostClient {
    base_url: String,
    http: Client,
}

#[derive(Debug, Default, Clone)]
struct AssistantBaseline {
    cursor_seq: u64,
    last_id: Option<String>,
    count: usize,
}

impl HostClient {
    pub fn with_base_url(base_url: impl Into<String>) -> Result<Self> {
        let base_url = base_url.into().trim_end_matches('/').to_owned();
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(60))
            .no_proxy()
            .build()
            .context("build AstrCode HTTP client")?;
        Ok(Self { base_url, http })
    }

    /// Connect to an already-running AstrCode daemon without attempting to start one.
    pub fn connect() -> Result<Self> {
        if let Some(explicit) = std::env::var_os(SERVER_URL_ENV)
            .and_then(|raw| raw.into_string().ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
        {
            return Self::with_base_url(explicit);
        }
        let runtime_dir = daemon_runtime_dir()?;
        let base_url = probe_live_base_url(&runtime_dir).with_context(|| {
            format!(
                "probe live AstrCode daemon in {}; is `astrcode server` running?",
                runtime_dir.display()
            )
        })?;
        Self::with_base_url(base_url)
    }

    /// Connect to a live AstrCode daemon, attempting to start `astrcode.service` on Unix when no
    /// live daemon holds `daemon.lock`.
    pub async fn connect_or_start() -> Result<Self> {
        if let Ok(client) = Self::connect() {
            return Ok(client);
        }

        #[cfg(unix)]
        {
            let _ = std::process::Command::new("systemctl")
                .args(["--user", "start", "astrcode.service"])
                .status();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if let Ok(client) = Self::connect() {
                    return Ok(client);
                }
            }
        }

        Self::connect()
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub async fn create_session(&self, working_dir: &Path) -> Result<String> {
        let response = self
            .request_json(
                Method::POST,
                "/api/sessions",
                Some(&json!({ "workingDir": path_str(working_dir)? })),
            )
            .await?;
        response
            .get("sessionId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .context("create session response missing sessionId")
    }

    pub async fn delete_session(&self, session_id: &str) -> Result<()> {
        let _ = self
            .request_json(Method::DELETE, &format!("/api/sessions/{session_id}"), None)
            .await?;
        Ok(())
    }

    /// Best-effort abort of a running session turn; ignores 404/409 when already settled or gone.
    pub async fn abort_session(&self, session_id: &str) -> Result<()> {
        let url = format!("{}/api/sessions/{session_id}/abort", self.base_url);
        let response = self
            .http
            .post(&url)
            .timeout(Duration::from_secs(30))
            .json(&json!({}))
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        let status = response.status();
        if status.is_success() || status == StatusCode::NOT_FOUND || status == StatusCode::CONFLICT
        {
            return Ok(());
        }
        let body = response.text().await.unwrap_or_default();
        anyhow::bail!("POST {url} failed with HTTP {status}: {body}")
    }

    pub async fn current_model(&self) -> Result<Value> {
        self.request_json(Method::GET, "/api/models/current", None)
            .await
    }

    pub async fn conversation_state(&self, session_id: &str) -> Result<Value> {
        self.request_json(
            Method::GET,
            &format!("/api/sessions/{session_id}/conversation/state"),
            None,
        )
        .await
    }

    pub async fn conversation_items(&self, session_id: &str) -> Result<Value> {
        self.request_json(
            Method::GET,
            &format!("/api/sessions/{session_id}/conversation/items?limit=200"),
            None,
        )
        .await
    }

    pub async fn submit_prompt(&self, session_id: &str, prompt: &str) -> Result<()> {
        let _ = self
            .request_json(
                Method::POST,
                &format!("/api/sessions/{session_id}/prompt"),
                Some(&json!({ "text": prompt, "attachments": [] })),
            )
            .await?;
        Ok(())
    }

    /// Submit a prompt and wait for the session turn to settle and produce a new assistant message.
    ///
    /// Connects to `GET /api/sessions/{id}/stream?cursor=...` *before* submitting the prompt so:
    /// 1. The daemon holds an active `DaemonLeaseGuard` for the entire review turn (preventing
    ///    `ManagedByLeases` daemons from idle-draining mid-review);
    /// 2. Turn settlement events (`updateControlState` -> `idle` / `error`) wake the waiter
    ///    immediately without multi-second polling latency, while seamlessly falling back to
    ///    `/conversation/state` + `/conversation/items` polling if the SSE stream drops.
    pub async fn submit_prompt_and_wait(
        &self,
        session_id: &str,
        prompt: &str,
        timeout: Duration,
    ) -> Result<String> {
        let baseline = self.capture_baseline(session_id).await;
        let stream_url = format!(
            "{}/api/sessions/{session_id}/stream?cursor={}",
            self.base_url, baseline.cursor_seq
        );
        let sse_response = self
            .http
            .get(&stream_url)
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .send()
            .await
            .ok()
            .filter(|resp| resp.status().is_success());

        self.submit_prompt(session_id, prompt).await?;
        self.wait_for_assistant_reply(session_id, timeout, &baseline, sse_response)
            .await
    }

    async fn capture_baseline(&self, session_id: &str) -> AssistantBaseline {
        let cursor_seq = self
            .conversation_state(session_id)
            .await
            .ok()
            .and_then(|state| parse_cursor_seq(&state))
            .unwrap_or(0);
        let (last_id, count) = self
            .conversation_items(session_id)
            .await
            .ok()
            .map(|page| assistant_baseline_from_items(&page))
            .unwrap_or((None, 0));
        AssistantBaseline {
            cursor_seq,
            last_id,
            count,
        }
    }

    async fn wait_for_assistant_reply(
        &self,
        session_id: &str,
        timeout: Duration,
        baseline: &AssistantBaseline,
        sse_response: Option<reqwest::Response>,
    ) -> Result<String> {
        let deadline = Instant::now() + timeout;
        let mut last_phase = String::from("unknown");
        let mut idle_without_assistant_since: Option<Instant> = None;
        let mut sse_stream = sse_response.map(reqwest::Response::bytes_stream);
        let mut sse_buffer = Vec::new();

        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline - now;

            let mut check_now = false;
            if let Some(stream) = sse_stream.as_mut() {
                let wait_window = remaining.min(SSE_POLL_FALLBACK_INTERVAL);
                match tokio::time::timeout(wait_window, stream.next()).await {
                    Ok(Some(Ok(chunk))) => {
                        sse_buffer.extend_from_slice(&chunk);
                        while let Some(newline) = sse_buffer.iter().position(|&b| b == b'\n') {
                            let mut line_bytes = sse_buffer[..newline].to_vec();
                            sse_buffer.drain(..=newline);
                            if line_bytes.last() == Some(&b'\r') {
                                line_bytes.pop();
                            }
                            let line = String::from_utf8_lossy(&line_bytes);
                            if let Some(data) = line.strip_prefix("data:")
                                && let Ok(envelope) = serde_json::from_str::<Value>(data.trim())
                                && let Some(phase) = sse_control_phase(&envelope)
                            {
                                last_phase = phase;
                                if matches!(
                                    last_phase.to_ascii_lowercase().as_str(),
                                    "idle" | "error"
                                ) {
                                    check_now = true;
                                } else {
                                    idle_without_assistant_since = None;
                                }
                            }
                        }
                    }
                    Ok(Some(Err(_))) | Ok(None) => {
                        sse_stream = None;
                        check_now = true;
                    }
                    Err(_) => {
                        check_now = true;
                    }
                }
            } else {
                check_now = true;
            }

            if !check_now {
                continue;
            }

            let state = self.conversation_state(session_id).await?;
            last_phase = state
                .get("control")
                .and_then(|control| control.get("phase"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned();

            match last_phase.to_ascii_lowercase().as_str() {
                "idle" => {
                    let items_page = self.conversation_items(session_id).await?;
                    if let Some(text) = extract_new_assistant_text(&items_page, baseline) {
                        return Ok(text);
                    }
                    let idle_since = idle_without_assistant_since.get_or_insert_with(Instant::now);
                    if idle_since.elapsed() >= IDLE_WITHOUT_ASSISTANT_TIMEOUT {
                        let detail = latest_session_error_message(session_id).unwrap_or_else(|| {
                            "review session became idle without producing a new assistant response"
                                .into()
                        });
                        anyhow::bail!(
                            "review session became idle without producing a new assistant \
                             response; latest session error: {detail}"
                        );
                    }
                    if sse_stream.is_none() {
                        tokio::time::sleep(
                            Duration::from_secs(1)
                                .min(deadline.saturating_duration_since(Instant::now())),
                        )
                        .await;
                    }
                }
                "error" => {
                    let detail = latest_session_error_message(session_id);
                    match detail {
                        Some(detail) => {
                            anyhow::bail!("review session entered error phase: {detail}")
                        }
                        None => anyhow::bail!("review session entered error phase"),
                    }
                }
                _ => {
                    idle_without_assistant_since = None;
                    if sse_stream.is_none() {
                        tokio::time::sleep(
                            Duration::from_secs(2)
                                .min(deadline.saturating_duration_since(Instant::now())),
                        )
                        .await;
                    }
                }
            }
        }

        anyhow::bail!("review session timed out; last phase={last_phase}")
    }

    async fn request_json(
        &self,
        method: Method,
        path: &str,
        payload: Option<&Value>,
    ) -> Result<Value> {
        let url = format!("{}{path}", self.base_url);
        let mut builder = self
            .http
            .request(method.clone(), &url)
            .timeout(Duration::from_secs(60));
        if let Some(payload) = payload {
            builder = builder.json(payload);
        }
        let response = builder
            .send()
            .await
            .with_context(|| format!("{method} {url}"))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .with_context(|| format!("read response body from {method} {url}"))?;
        if !status.is_success() {
            let body = String::from_utf8_lossy(&bytes);
            anyhow::bail!("{method} {url} failed with HTTP {status}: {body}");
        }
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&bytes)
            .with_context(|| format!("parse JSON response from {method} {url}"))
    }
}

fn parse_cursor_seq(state: &Value) -> Option<u64> {
    state
        .get("cursor")
        .and_then(|c| c.get("value"))
        .and_then(Value::as_str)
        .and_then(|raw| raw.parse::<u64>().ok())
}

fn sse_control_phase(envelope: &Value) -> Option<String> {
    let delta = envelope.get("delta")?;
    if delta.get("kind").and_then(Value::as_str) != Some("updateControlState") {
        return None;
    }
    delta
        .get("control")
        .and_then(|c| c.get("phase"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn timeline_items(page: &Value) -> Option<&Vec<Value>> {
    page.get("items")
        .or_else(|| page.get("blocks"))
        .and_then(Value::as_array)
}

fn is_completed_assistant_item(item: &Value) -> Option<&str> {
    if item.get("kind").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    if item.get("status").and_then(Value::as_str) == Some("streaming") {
        return None;
    }
    let text = item.get("text").and_then(Value::as_str)?.trim();
    (!text.is_empty()).then_some(text)
}

fn assistant_baseline_from_items(page: &Value) -> (Option<String>, usize) {
    let Some(items) = timeline_items(page) else {
        return (None, 0);
    };
    let mut last_id = None;
    let mut count = 0usize;
    for item in items {
        if is_completed_assistant_item(item).is_some() {
            count += 1;
            if let Some(id) = item.get("id").and_then(Value::as_str) {
                last_id = Some(id.to_owned());
            }
        }
    }
    (last_id, count)
}

fn extract_new_assistant_text(page: &Value, baseline: &AssistantBaseline) -> Option<String> {
    let items = timeline_items(page)?;
    let total_completed = items
        .iter()
        .filter(|item| is_completed_assistant_item(item).is_some())
        .count();

    for item in items.iter().rev() {
        let Some(text) = is_completed_assistant_item(item) else {
            continue;
        };
        if let Some(seq) = item.get("storageSeq").and_then(Value::as_u64) {
            if seq > baseline.cursor_seq {
                return Some(text.to_owned());
            }
            return None;
        }
        let id = item.get("id").and_then(Value::as_str);
        if total_completed > baseline.count || (id.is_some() && id != baseline.last_id.as_deref()) {
            return Some(text.to_owned());
        }
        return None;
    }
    None
}

// ── Daemon Runtime Discovery (`daemon.lock` + `endpoint.json`) ──────────

pub(crate) fn daemon_runtime_dir() -> Result<PathBuf> {
    if let Some(override_dir) = std::env::var_os(RUNTIME_DIR_ENV).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(override_dir));
    }
    let data_dir = astrcode_dir()?;
    Ok(os_runtime_base_dir().join(daemon_scope_id(&data_dir)))
}

/// Probe `<runtime_dir>` for a live AstrCode daemon holding `daemon.lock` and return its HTTP
/// base URL (`http://127.0.0.1:<port>`).
pub(crate) fn probe_live_base_url(runtime_dir: &Path) -> Result<String> {
    let lock_path = runtime_dir.join(DAEMON_LOCK_FILE);
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("open {}", lock_path.display()))?;

    // Liveness invariant: a live AstrCode daemon holds an exclusive lock on `daemon.lock` from
    // startup until exit. If `try_lock_exclusive` succeeds, no daemon is alive.
    if lock_file.try_lock_exclusive().is_ok() {
        let _ = lock_file.unlock();
        anyhow::bail!("no active AstrCode daemon holds {}", lock_path.display());
    }

    let endpoint_path = runtime_dir.join(ENDPOINT_FILE);
    let raw = fs::read_to_string(&endpoint_path)
        .with_context(|| format!("read {}", endpoint_path.display()))?;
    let endpoint: DaemonEndpoint =
        serde_json::from_str(&raw).with_context(|| format!("parse {}", endpoint_path.display()))?;
    anyhow::ensure!(
        endpoint.schema_version == DAEMON_SCHEMA_VERSION,
        "unsupported endpoint.json schemaVersion {} in {}",
        endpoint.schema_version,
        endpoint_path.display()
    );
    let authority = if endpoint.addr.trim().is_empty() {
        format!("127.0.0.1:{}", endpoint.port)
    } else {
        endpoint.addr
    };
    Ok(format!("http://{authority}"))
}

pub(crate) fn daemon_scope_id(data_dir: &Path) -> String {
    let normalized = normalize_scope_path(data_dir);
    let digest = Sha256::digest(normalized.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    hex[..DAEMON_SCOPE_HEX_LEN].to_owned()
}

fn os_runtime_base_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        dirs::data_local_dir()
            .unwrap_or_else(|| {
                crate::config::home_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join("AppData")
                    .join("Local")
            })
            .join("astrcode")
            .join("run")
    }
    #[cfg(target_os = "macos")]
    {
        std::env::temp_dir().join("astrcode-run")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        dirs::runtime_dir()
            .map(|dir| dir.join("astrcode"))
            .unwrap_or_else(|| {
                // SAFETY: `geteuid` has no preconditions and always returns the effective UID.
                let uid = unsafe { libc::geteuid() };
                std::env::temp_dir().join(format!("astrcode-run-{uid}"))
            })
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        std::env::temp_dir().join("astrcode-run")
    }
}

fn normalize_scope_path(path: &Path) -> String {
    let resolved = canonicalize_existing_prefix(path);
    let raw = resolved.to_string_lossy();
    let stripped = strip_windows_verbatim_prefix(&raw);
    let mut normalized = stripped.replace('\\', "/");
    while normalized.len() > 1 && normalized.ends_with('/') {
        #[cfg(target_os = "windows")]
        if normalized.len() == 3 && normalized.as_bytes()[1] == b':' {
            break;
        }
        normalized.pop();
    }
    #[cfg(target_os = "windows")]
    {
        normalized.make_ascii_lowercase();
    }
    normalized
}

fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
    let absolute = if path.is_relative() {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => path.to_path_buf(),
        }
    } else {
        path.to_path_buf()
    };

    if let Ok(canonical) = fs::canonicalize(&absolute) {
        return canonical;
    }
    let mut current = absolute.clone();
    let mut tail = Vec::new();
    while let Some(name) = current.file_name().map(std::ffi::OsStr::to_os_string) {
        let Some(parent) = current.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        tail.push(name);
        current = parent.to_path_buf();
        if let Ok(mut canonical) = fs::canonicalize(&current) {
            for component in tail.into_iter().rev() {
                canonical.push(component);
            }
            return canonical;
        }
    }
    absolute
}

fn strip_windows_verbatim_prefix(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.to_owned()
    }
}

// ── Session Event Log Inspection ────────────────────────────────────────

pub(crate) fn latest_session_error_message(session_id: &str) -> Option<String> {
    let projects_dir = astrcode_dir().ok()?.join("projects");
    let log_name = format!("session-{session_id}.jsonl");
    let log_path = find_file_named(&projects_dir, &log_name, 6)?;
    latest_error_from_session_log(&log_path)
}

pub(crate) fn find_file_named(root: &Path, file_name: &str, max_depth: usize) -> Option<PathBuf> {
    if max_depth == 0 {
        return None;
    }
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.file_name().and_then(|name| name.to_str()) == Some(file_name) {
            return Some(path);
        }
        if path.is_dir()
            && let Some(found) = find_file_named(&path, file_name, max_depth - 1)
        {
            return Some(found);
        }
    }
    None
}

pub(crate) fn latest_error_from_session_log(path: &Path) -> Option<String> {
    let contents = fs::read_to_string(path).ok()?;
    contents
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|event| {
            let payload = event.get("payload")?;
            match payload.get("type").and_then(Value::as_str) {
                Some("error_occurred") => Some(
                    payload
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown session error")
                        .to_owned(),
                ),
                Some("assistant_message" | "assistant_attempt_settled")
                    if payload["outcome"]["type"].as_str() == Some("failed") =>
                {
                    payload["outcome"]["error"].as_str().map(str::to_owned)
                }
                Some("turn_ended") if payload["reason"]["type"].as_str() == Some("failed") => {
                    payload["reason"]["error"].as_str().map(str::to_owned)
                }
                _ => None,
            }
        })
        .next_back()
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    #[test]
    fn probe_live_base_url_rejects_unlocked_stale_endpoint_and_accepts_locked_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join(DAEMON_LOCK_FILE);
        let endpoint_path = dir.path().join(ENDPOINT_FILE);
        fs::write(
            &endpoint_path,
            serde_json::to_vec(&json!({
                "schemaVersion": 1,
                "instanceId": "inst-1",
                "pid": 1234,
                "addr": "127.0.0.1:4123",
                "port": 4123,
                "protocolVersion": 1,
                "appVersion": "0.5.1",
                "mode": "pinned",
                "startedAt": "2026-12-16T00:00:00Z"
            }))
            .unwrap(),
        )
        .unwrap();
        let lock_file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();

        // Without holding `daemon.lock`, `endpoint.json` must be rejected as stale.
        assert!(probe_live_base_url(dir.path()).is_err());

        // Holding `daemon.lock` simulates a live daemon.
        lock_file.try_lock_exclusive().unwrap();
        assert_eq!(
            probe_live_base_url(dir.path()).unwrap(),
            "http://127.0.0.1:4123"
        );
        lock_file.unlock().unwrap();
    }

    #[tokio::test]
    async fn submit_prompt_and_wait_wakes_immediately_on_sse_settlement_and_reads_split_routes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let prompt_submitted = Arc::new(AtomicUsize::new(0));
        let prompt_flag = Arc::clone(&prompt_submitted);

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let prompt_flag = Arc::clone(&prompt_flag);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or_default();
                    let (status, content_type, body) = match first_line {
                        "GET /api/sessions/s1/conversation/state HTTP/1.1" => {
                            let submitted = prompt_flag.load(Ordering::SeqCst) > 0;
                            let cursor = if submitted { "5" } else { "2" };
                            (
                                "200 OK",
                                "application/json",
                                json!({
                                    "sessionId": "s1",
                                    "sessionTitle": "review",
                                    "cursor": { "value": cursor },
                                    "control": { "phase": "idle", "canSubmitPrompt": true, "canRequestCompact": false },
                                    "transientBlocks": [],
                                    "agentSessions": []
                                })
                                .to_string(),
                            )
                        }
                        "GET /api/sessions/s1/conversation/items?limit=200 HTTP/1.1" => {
                            let submitted = prompt_flag.load(Ordering::SeqCst) > 0;
                            let items = if submitted {
                                json!([
                                    { "kind": "assistant", "id": "m1", "text": "old reply", "storageSeq": 2, "status": "complete" },
                                    { "kind": "assistant", "id": "m2", "text": "{\"files_reviewed\":[\"src/lib.rs\"]}", "storageSeq": 5, "status": "complete" }
                                ])
                            } else {
                                json!([
                                    { "kind": "assistant", "id": "m1", "text": "old reply", "storageSeq": 2, "status": "complete" }
                                ])
                            };
                            (
                                "200 OK",
                                "application/json",
                                json!({
                                    "items": items,
                                    "hasOlder": false,
                                    "snapshotCursor": { "value": if submitted { "5" } else { "2" } }
                                })
                                .to_string(),
                            )
                        }
                        "GET /api/sessions/s1/stream?cursor=2 HTTP/1.1" => {
                            let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\r\n";
                            let _ = socket.write_all(headers.as_bytes()).await;
                            while prompt_flag.load(Ordering::SeqCst) == 0 {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                            let running = json!({
                                "sessionId": "s1",
                                "cursor": { "value": "3" },
                                "delta": { "kind": "updateControlState", "control": { "phase": "thinking", "canSubmitPrompt": false, "canRequestCompact": false } }
                            });
                            let settled = json!({
                                "sessionId": "s1",
                                "cursor": { "value": "5" },
                                "delta": { "kind": "updateControlState", "control": { "phase": "idle", "canSubmitPrompt": true, "canRequestCompact": false } }
                            });
                            let payload = format!("data: {running}\n\ndata: {settled}\n\n");
                            let _ = socket.write_all(payload.as_bytes()).await;
                            return;
                        }
                        "POST /api/sessions/s1/prompt HTTP/1.1" => {
                            prompt_flag.fetch_add(1, Ordering::SeqCst);
                            (
                                "200 OK",
                                "application/json",
                                json!({ "kind": "accepted", "sessionId": "s1", "turnId": "t1" })
                                    .to_string(),
                            )
                        }
                        _ => ("404 Not Found", "application/json", "{}".to_owned()),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });

        let client = HostClient::with_base_url(format!("http://{addr}")).unwrap();
        let started = Instant::now();
        let text = client
            .submit_prompt_and_wait("s1", "review this PR", Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(text, "{\"files_reviewed\":[\"src/lib.rs\"]}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "SSE wakeup should settle in milliseconds, took {:?}",
            started.elapsed()
        );
        server.abort();
    }
}
