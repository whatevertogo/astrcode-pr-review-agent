//! Async, cancellation-aware GitHub webhook HTTP listener with raw-body HMAC-SHA256 verification.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result};
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
};
use tokio_util::sync::CancellationToken;

use crate::{
    Config, QueuedWebhookEvent, STATUS_COMMENTED, STATUS_FAILED, STATUS_PENDING, State,
    WebhookDelivery, is_repo_allowlisted, mention, now_epoch, pr_key,
};

pub(crate) type HmacSha256 = Hmac<Sha256>;

const MAX_CONCURRENT_WEBHOOK_CONNECTIONS: usize = 32;
const WEBHOOK_IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_WEBHOOK_REQUEST_BYTES: usize = 2_000_000;

/// Bind the configured GitHub webhook listener if `webhook_enabled` and a webhook secret is
/// available. Binding happens during `Extension::start` so address conflicts fail activation
/// deterministically.
pub(crate) async fn prepare_webhook_listener(
    config: &Config,
) -> Result<Option<(TcpListener, Arc<String>)>> {
    if !config.webhook_enabled {
        return Ok(None);
    }
    let Some(secret) = config.resolved_webhook_secret() else {
        eprintln!(
            "astrcode-pr-review-agent webhook disabled: neither inline webhookSecret nor {} is set",
            config.webhook_secret_env
        );
        return Ok(None);
    };
    let listener = TcpListener::bind(&config.webhook_listen_addr)
        .await
        .with_context(|| format!("bind webhook listener {}", config.webhook_listen_addr))?;
    Ok(Some((listener, Arc::new(secret))))
}

/// Serve incoming GitHub webhook connections until `cancel` is triggered (e.g., on extension
/// reload or shutdown), releasing the bound TCP socket immediately upon exit.
pub(crate) async fn serve_webhook_listener(
    listener: TcpListener,
    config: Config,
    secret: Arc<String>,
    cancel: CancellationToken,
) {
    let config = Arc::new(config);
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_WEBHOOK_CONNECTIONS));

    loop {
        let accepted = tokio::select! {
            () = cancel.cancelled() => break,
            accepted = listener.accept() => accepted,
        };
        let (stream, _) = match accepted {
            Ok(pair) => pair,
            Err(error) => {
                eprintln!("astrcode-pr-review-agent webhook accept failed: {error}");
                continue;
            }
        };
        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
            eprintln!(
                "astrcode-pr-review-agent webhook dropping connection: concurrency limit reached"
            );
            continue;
        };
        let config = Arc::clone(&config);
        let secret = Arc::clone(&secret);
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = handle_webhook_connection(stream, config, secret).await {
                eprintln!("astrcode-pr-review-agent webhook request failed: {error:#}");
            }
        });
    }
}

async fn handle_webhook_connection(
    mut stream: TcpStream,
    config: Arc<Config>,
    secret: Arc<String>,
) -> Result<()> {
    let request = tokio::time::timeout(WEBHOOK_IO_TIMEOUT, read_http_request(&mut stream))
        .await
        .context("webhook request read timed out")??;

    let response = tokio::task::spawn_blocking(move || {
        match enqueue_webhook_request(&config, &secret, &request) {
            Ok(message) => http_response(202, "Accepted", &message),
            Err(error) => http_response(error.status, error.reason, &error.message),
        }
    })
    .await
    .context("webhook request worker panicked")?;

    tokio::time::timeout(WEBHOOK_IO_TIMEOUT, stream.write_all(response.as_bytes()))
        .await
        .context("webhook response write timed out")??;
    Ok(())
}

async fn read_http_request(stream: &mut TcpStream) -> Result<HttpRequest> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if header_end.is_none() {
            header_end = find_header_end(&buffer);
        }
        if let Some(end) = header_end {
            let headers = parse_headers(&buffer[..end]);
            let content_length = headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.parse::<usize>().ok())
                .unwrap_or(0);
            if end + 4 + content_length > MAX_WEBHOOK_REQUEST_BYTES {
                anyhow::bail!("webhook request exceeds 2MB");
            }
            if buffer.len() >= end + 4 + content_length {
                let body = buffer[end + 4..end + 4 + content_length].to_vec();
                let first_line = String::from_utf8_lossy(&buffer[..end])
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                return Ok(HttpRequest {
                    first_line,
                    headers,
                    body,
                });
            }
        }
        if buffer.len() > MAX_WEBHOOK_REQUEST_BYTES {
            anyhow::bail!("webhook request exceeds 2MB");
        }
    }
    anyhow::bail!("incomplete webhook request")
}

pub(crate) fn enqueue_webhook_request(
    config: &Config,
    secret: &str,
    request: &HttpRequest,
) -> std::result::Result<String, WebhookHttpError> {
    let mut parts = request.first_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or_default();
    if method != "POST" || path != config.webhook_path {
        return Err(WebhookHttpError::new(
            404,
            "Not Found",
            "unknown webhook path",
        ));
    }
    let event = request
        .header("x-github-event")
        .ok_or_else(|| WebhookHttpError::new(400, "Bad Request", "missing X-GitHub-Event"))?;
    let delivery_id = request
        .header("x-github-delivery")
        .ok_or_else(|| WebhookHttpError::new(400, "Bad Request", "missing X-GitHub-Delivery"))?;
    let signature = request
        .header("x-hub-signature-256")
        .ok_or_else(|| WebhookHttpError::new(401, "Unauthorized", "missing signature"))?;
    if !verify_webhook_signature(secret, &request.body, signature) {
        return Err(WebhookHttpError::new(
            401,
            "Unauthorized",
            "invalid signature",
        ));
    }
    let payload: Value = serde_json::from_slice(&request.body)
        .map_err(|error| WebhookHttpError::new(400, "Bad Request", format!("{error}")))?;
    enqueue_webhook_payload(config, event, delivery_id, &payload)
        .map_err(|error| WebhookHttpError::new(500, "Internal Server Error", error.to_string()))
}

pub(crate) fn enqueue_webhook_payload(
    config: &Config,
    event: &str,
    delivery_id: &str,
    payload: &Value,
) -> Result<String> {
    mention::persist_webhook(event, delivery_id, payload)?;
    if event == "issue_comment"
        && matches!(payload["action"].as_str(), Some("created" | "edited"))
        && !payload["issue"]["pull_request"].is_null()
    {
        let target = mention::Target {
            repo: payload["repository"]["full_name"]
                .as_str()
                .context("missing repository")?
                .into(),
            pr: payload["issue"]["number"]
                .as_u64()
                .context("missing PR number")?,
            comment: payload["comment"]["id"]
                .as_u64()
                .context("missing comment ID")?,
        };
        return Ok(mention::receive(config, &target, "webhook", false)?.to_string());
    }
    Ok("queued in durable webhook inbox".into())
}

pub(crate) fn enqueue_webhook_payload_into_state(
    config: &Config,
    state: &mut State,
    event: &str,
    delivery_id: &str,
    payload: &Value,
) -> Result<String> {
    if state.webhook_deliveries.contains_key(delivery_id) {
        return Ok("duplicate delivery ignored".into());
    }
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    state.webhook_deliveries.insert(
        delivery_id.to_owned(),
        WebhookDelivery {
            delivery_id: delivery_id.to_owned(),
            event: event.to_owned(),
            action: if action.is_empty() {
                None
            } else {
                Some(action.clone())
            },
            status: STATUS_PENDING.into(),
            received_at: now_epoch(),
            processed_at: None,
            message: None,
        },
    );

    let queued = match event {
        "pull_request" if matches!(action.as_str(), "opened" | "reopened" | "synchronize") => {
            enqueue_pull_request_webhook(config, state, delivery_id, event, &action, payload)?
        }
        "issue_comment" if matches!(action.as_str(), "created" | "edited") => {
            enqueue_issue_comment_webhook(config, state, delivery_id, event, &action, payload)?
        }
        "ping" => {
            mark_delivery_done(state, delivery_id, "ping accepted".into());
            false
        }
        _ => {
            mark_delivery_done(
                state,
                delivery_id,
                format!("ignored event={event} action={action}"),
            );
            false
        }
    };
    Ok(if queued {
        "queued".into()
    } else {
        "accepted".into()
    })
}

pub(crate) fn import_spooled_webhook_events(config: &Config, state: &mut State) -> Result<usize> {
    mention::import_webhooks(config, state)
}

pub(crate) fn enqueue_pull_request_webhook(
    config: &Config,
    state: &mut State,
    delivery_id: &str,
    event: &str,
    action: &str,
    payload: &Value,
) -> Result<bool> {
    let Some(pr) = payload.get("pull_request") else {
        mark_delivery_failed(state, delivery_id, "missing pull_request".into());
        return Ok(false);
    };
    let repo = payload
        .get("repository")
        .and_then(|repo| repo.get("full_name"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !is_repo_allowlisted(config, repo) {
        mark_delivery_done(
            state,
            delivery_id,
            format!("repo {repo} is not allowlisted"),
        );
        return Ok(false);
    }
    let Some(pr_number) = pr.get("number").and_then(Value::as_u64) else {
        mark_delivery_failed(state, delivery_id, "missing PR number".into());
        return Ok(false);
    };
    let event = queued_webhook_event_from_pr(delivery_id, event, action, repo, pr_number, pr)?;
    if action == "synchronize" && !config.auto_review_on_synchronize {
        update_synchronize_memory(state, &event);
        mark_delivery_done(
            state,
            delivery_id,
            format!("recorded synchronize for {repo}#{pr_number}"),
        );
        return Ok(false);
    }
    push_webhook_event(state, event);
    Ok(true)
}

fn enqueue_issue_comment_webhook(
    config: &Config,
    state: &mut State,
    delivery_id: &str,
    _event: &str,
    _action: &str,
    payload: &Value,
) -> Result<bool> {
    if payload["issue"]["pull_request"].is_null() {
        mark_delivery_done(state, delivery_id, "issue comment is not on a PR".into());
        return Ok(false);
    }
    let target = mention::Target {
        repo: payload["repository"]["full_name"]
            .as_str()
            .context("missing repository")?
            .into(),
        pr: payload["issue"]["number"]
            .as_u64()
            .context("missing PR number")?,
        comment: payload["comment"]["id"]
            .as_u64()
            .context("missing comment ID")?,
    };
    let receipt = mention::receive(config, &target, "webhook", false)?;
    mark_delivery_done(state, delivery_id, receipt.to_string());
    Ok(false)
}

fn queued_webhook_event_from_pr(
    delivery_id: &str,
    event: &str,
    action: &str,
    repo: &str,
    pr_number: u64,
    pr: &Value,
) -> Result<QueuedWebhookEvent> {
    Ok(QueuedWebhookEvent {
        id: format!("{delivery_id}:pull_request:{pr_number}"),
        delivery_id: delivery_id.to_owned(),
        event: event.to_owned(),
        action: action.to_owned(),
        repo: repo.to_owned(),
        pr_number,
        head_sha: pr
            .get("head")
            .and_then(|head| head.get("sha"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        base_ref_name: pr
            .get("base")
            .and_then(|base| base.get("ref"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        pr_title: pr
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        pr_url: pr
            .get("html_url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        pr_body: pr
            .get("body")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        comment_id: None,
        comment_body: None,
        comment_author: None,
        comment_url: None,
        status: STATUS_PENDING.into(),
        queued_at: now_epoch(),
        processed_at: None,
        error: None,
    })
}

fn push_webhook_event(state: &mut State, event: QueuedWebhookEvent) {
    if state.event_queue.iter().any(|queued| queued.id == event.id) {
        mark_delivery_done(
            state,
            &event.delivery_id,
            format!("event {} already queued", event.id),
        );
        return;
    }
    mark_delivery_done(state, &event.delivery_id, format!("queued {}", event.id));
    state.event_queue.push(event);
}

fn update_synchronize_memory(state: &mut State, event: &QueuedWebhookEvent) {
    let key = pr_key(&event.repo, event.pr_number);
    let memory = state.pr_review_memory.entry(key).or_default();
    memory.last_head_sha = Some(event.head_sha.clone());
}

fn mark_delivery_done(state: &mut State, delivery_id: &str, message: String) {
    if let Some(delivery) = state.webhook_deliveries.get_mut(delivery_id) {
        delivery.status = STATUS_COMMENTED.into();
        delivery.processed_at = Some(now_epoch());
        delivery.message = Some(message);
    }
}

fn mark_delivery_failed(state: &mut State, delivery_id: &str, message: String) {
    if let Some(delivery) = state.webhook_deliveries.get_mut(delivery_id) {
        delivery.status = STATUS_FAILED.into();
        delivery.processed_at = Some(now_epoch());
        delivery.message = Some(message);
    }
}

pub(crate) fn verify_webhook_signature(secret: &str, body: &[u8], signature: &str) -> bool {
    let Some(hex) = signature.trim().strip_prefix("sha256=") else {
        return false;
    };
    let Ok(expected) = decode_hex(hex) else {
        return false;
    };
    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}

fn decode_hex(input: &str) -> Result<Vec<u8>> {
    if !input.len().is_multiple_of(2) {
        anyhow::bail!("hex input has odd length");
    }
    let mut output = Vec::with_capacity(input.len() / 2);
    for pair in input.as_bytes().chunks(2) {
        let high = hex_value(pair[0])?;
        let low = hex_value(pair[1])?;
        output.push((high << 4) | low);
    }
    Ok(output)
}

fn hex_value(byte: u8) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => anyhow::bail!("invalid hex byte"),
    }
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

fn parse_headers(bytes: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(bytes);
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_owned(), value.trim().to_owned()))
        })
        .collect()
}

fn http_response(status: u16, reason: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; \
         charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

pub(crate) struct HttpRequest {
    pub(crate) first_line: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

#[derive(Debug)]
pub(crate) struct WebhookHttpError {
    pub(crate) status: u16,
    pub(crate) reason: &'static str,
    pub(crate) message: String,
}

impl WebhookHttpError {
    fn new(status: u16, reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            reason,
            message: message.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn webhook_listener_releases_port_immediately_on_cancellation() {
        let config = Config {
            webhook_enabled: true,
            webhook_listen_addr: "127.0.0.1:0".into(),
            webhook_secret: Some("test-webhook-secret-12345".into()),
            ..Config::default()
        };
        let (listener, secret) = prepare_webhook_listener(&config).await.unwrap().unwrap();
        let addr = listener.local_addr().unwrap();
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            serve_webhook_listener(listener, config, secret, task_cancel).await;
        });

        cancel.cancel();
        handle.await.unwrap();

        // Port must be re-bindable immediately after cancellation (clean reload invariant).
        let rebound = TcpListener::bind(addr).await;
        assert!(rebound.is_ok(), "port {addr} was not released on cancel");
    }
}
