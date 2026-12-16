//! Status rendering, durable state persistence, and per-repository memory path layout.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    Config, STATE_VERSION, STATUS_FAILED, STATUS_PENDING, STATUS_RUNNING, State, agent_dir,
    mention, state_path, verification_summary,
};

pub fn status_text(config: &Config) -> Result<String> {
    ensure_layout(config)?;
    let state = load_state()?;
    let processed = state.processed_comments.len();
    let auto_reviews = state.auto_pr_reviews.len();
    let seen_open_prs = state.seen_open_prs.len();
    let baselined_repos = state.auto_review_baselined_repos.len();
    let queued_events = state
        .event_queue
        .iter()
        .filter(|event| event.status == STATUS_PENDING)
        .count();
    let last_delivery = state
        .webhook_deliveries
        .values()
        .next_back()
        .map(|delivery| {
            format!(
                "{} {} {:?}: {}",
                delivery.delivery_id, delivery.event, delivery.action, delivery.status
            )
        })
        .unwrap_or_else(|| "none".into());
    let deterministic = if state.last_deterministic_checks.is_empty() {
        "none".into()
    } else {
        verification_summary(&state.last_deterministic_checks)
    };
    let running = state
        .processed_comments
        .values()
        .filter(|entry| entry.status == STATUS_RUNNING)
        .count()
        + state
            .auto_pr_reviews
            .values()
            .filter(|entry| entry.status == STATUS_RUNNING)
            .count();
    let pending = state
        .processed_comments
        .values()
        .filter(|entry| entry.status == STATUS_PENDING)
        .count()
        + state
            .auto_pr_reviews
            .values()
            .filter(|entry| entry.status == STATUS_PENDING)
            .count();
    let oldest_pending = state
        .processed_comments
        .values()
        .filter(|r| r.status == STATUS_PENDING)
        .min_by_key(|r| r.started_at)
        .map(|r| {
            format!(
                "{}#{} comment={} received_at={}",
                r.repo, r.pr_number, r.comment_id, r.started_at
            )
        })
        .unwrap_or_else(|| "none".into());
    let failed = state
        .processed_comments
        .values()
        .filter(|entry| entry.status == STATUS_FAILED)
        .count()
        + state
            .auto_pr_reviews
            .values()
            .filter(|entry| entry.status == STATUS_FAILED)
            .count();
    let last = state
        .last_run
        .map(|run| format!("{}: {}", run.status, run.message))
        .unwrap_or_else(|| "no runs yet".into());
    Ok(format!(
        "astrcode-pr-review-agent\nrepos: {}\nmention: {}\nwebhook: {} {}\nwebhook queue: \
         {queued_events}\nlast delivery: {last_delivery}\nprocessed comments: {processed}\nauto \
         PR reviews: {auto_reviews}\nseen open PRs: {seen_open_prs}\nauto baseline repos: \
         {baselined_repos}\ntracked PR sessions: {}\npending: {pending}\noldest pending: \
         {oldest_pending}\nrunning: {running}\nfailed: {failed}\nlast run: {last}\nlast \
         deterministic checks: {deterministic}\nmemory: {}\nworktrees: {}\n{}",
        config.repos.join(", "),
        config.mention,
        if config.webhook_enabled {
            "enabled"
        } else {
            "disabled"
        },
        config.webhook_listen_addr,
        state.pr_sessions.len(),
        config.memory_dir_path()?.display(),
        config.worktree_dir_path()?.display(),
        mention::status()?,
    ))
}

pub(crate) fn status_json(config: &Config) -> Result<Value> {
    ensure_layout(config)?;
    let state = load_state()?;
    let pending = state
        .processed_comments
        .values()
        .filter(|entry| entry.status == STATUS_PENDING)
        .count()
        + state
            .auto_pr_reviews
            .values()
            .filter(|entry| entry.status == STATUS_PENDING)
            .count();
    let running = state
        .processed_comments
        .values()
        .filter(|entry| entry.status == STATUS_RUNNING)
        .count()
        + state
            .auto_pr_reviews
            .values()
            .filter(|entry| entry.status == STATUS_RUNNING)
            .count();
    let failed = state
        .processed_comments
        .values()
        .filter(|entry| entry.status == STATUS_FAILED)
        .count()
        + state
            .auto_pr_reviews
            .values()
            .filter(|entry| entry.status == STATUS_FAILED)
            .count();
    Ok(json!({
        "githubUser": config.github_user,
        "repos": config.repos,
        "mention": config.mention,
        "reviewPipeline": config.review_pipeline,
        "maxConcurrentShards": config.max_concurrent_shards,
        "webhookEnabled": config.webhook_enabled,
        "webhookListenAddr": config.webhook_listen_addr,
        "processedComments": state.processed_comments.len(),
        "autoPrReviews": state.auto_pr_reviews.len(),
        "trackedSessions": state.pr_sessions.len(),
        "pending": pending,
        "running": running,
        "failed": failed,
        "lastRun": state.last_run,
        "summaryText": status_text(config)?,
    }))
}

pub(crate) fn ensure_layout(config: &Config) -> Result<()> {
    fs::create_dir_all(agent_dir()?)?;
    fs::create_dir_all(config.memory_dir_path()?)?;
    fs::create_dir_all(config.worktree_dir_path()?)?;
    if !state_path()?.exists() {
        save_state(&State {
            version: STATE_VERSION,
            ..State::default()
        })?;
    }
    Ok(())
}

pub(crate) fn load_state() -> Result<State> {
    let path = state_path()?;
    if !path.exists() {
        return Ok(State {
            version: STATE_VERSION,
            ..State::default()
        });
    }
    let raw = fs::read_to_string(&path)?;
    let mut state: State = serde_json::from_str(&raw).with_context(|| {
        format!(
            "invalid review state {}; refusing to reset deduplication history",
            path.display()
        )
    })?;
    if state.version == 0 {
        state.version = STATE_VERSION;
    }
    Ok(state)
}

pub(crate) fn save_state(state: &State) -> Result<()> {
    let path = state_path()?;
    write_json_pretty(&path, state)
}

pub(crate) fn write_json_pretty<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let serialized = serde_json::to_string_pretty(value)?;
    astrcode_extension_sdk::hostpaths::write_file_atomic(path, &serialized)
        .with_context(|| format!("write {}", path.display()))
}

pub(crate) fn processed_key(repo: &str, pr_number: u64, comment_id: u64) -> String {
    format!("{}:{comment_id}", pr_key(repo, pr_number))
}

pub(crate) fn pr_key(repo: &str, pr_number: u64) -> String {
    format!("{repo}#{pr_number}")
}

pub(crate) fn pr_memory_path(config: &Config, repo: &str, pr_number: u64) -> Result<PathBuf> {
    Ok(config
        .memory_dir_path()?
        .join("repos")
        .join(repo_key(repo))
        .join(format!("pr-{pr_number}.md")))
}

pub(crate) fn repo_memory_index_path(config: &Config, repo: &str) -> Result<PathBuf> {
    Ok(config
        .memory_dir_path()?
        .join("repos")
        .join(repo_key(repo))
        .join("index.md"))
}

pub(crate) fn repo_related_memory_path(config: &Config, repo: &str) -> Result<PathBuf> {
    Ok(config
        .memory_dir_path()?
        .join("repos")
        .join(repo_key(repo))
        .join("related.md"))
}

pub(crate) fn repo_key(repo: &str) -> String {
    repo.replace('/', "__")
}
