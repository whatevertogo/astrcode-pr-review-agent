//! Host-managed extension configuration (`[extensions.astrcode-pr-review-agent]` in
//! `~/.astrcode/config.toml`), S5R `config_api_v1` view/update hooks, and cross-platform
//! runtime paths.

use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use astrcode_extension_sdk::{
    config::{
        apply_secret_pair, apply_string_list_field, apply_trimmed_string_field,
        merge_serializable_patch, redact_secret_in_object, resolve_secret_value, take_object_map,
    },
    extension::{ExtensionConfig, ExtensionConfigUpdate, ExtensionError},
    hostpaths::{astrcode_dir as sdk_astrcode_dir, user_home_dir as sdk_user_home_dir},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub const EXTENSION_ID: &str = "astrcode-pr-review-agent";
pub const DEFAULT_MARKER: &str = "<!-- astrcode-auto-review -->";
pub const DEFAULT_WEBHOOK_SECRET_ENV: &str = "ASTRCODE_PR_REVIEW_AGENT_WEBHOOK_SECRET";
pub const DATA_DIR_ENV: &str = "ASTRCODE_PR_REVIEW_AGENT_DATA_DIR";

tokio::task_local! {
    pub(crate) static RUN_DATA_DIR: PathBuf;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    #[serde(alias = "github_user")]
    pub github_user: String,
    pub repos: Vec<String>,
    /// `None` inherits `repos`; an explicit empty list grants no repository-wide mention access.
    #[serde(alias = "mention_repos", skip_serializing_if = "Option::is_none")]
    pub mention_repos: Option<Vec<String>>,
    #[serde(alias = "trusted_comment_authors")]
    pub trusted_comment_authors: Vec<String>,
    #[serde(alias = "mention_search_limit")]
    pub mention_search_limit: usize,
    pub mention: String,
    #[serde(alias = "comment_marker")]
    pub comment_marker: String,
    #[serde(alias = "webhook_enabled")]
    pub webhook_enabled: bool,
    #[serde(alias = "webhook_listen_addr")]
    pub webhook_listen_addr: String,
    #[serde(alias = "webhook_path")]
    pub webhook_path: String,
    #[serde(alias = "webhook_secret", skip_serializing_if = "Option::is_none")]
    pub webhook_secret: Option<String>,
    #[serde(alias = "webhook_secret_env")]
    pub webhook_secret_env: String,
    #[serde(alias = "poll_interval_seconds")]
    pub poll_interval_seconds: u64,
    #[serde(alias = "poll_fallback_seconds")]
    pub poll_fallback_seconds: u64,
    #[serde(alias = "review_timeout_seconds")]
    pub review_timeout_seconds: u64,
    #[serde(alias = "auto_review_new_prs")]
    pub auto_review_new_prs: bool,
    #[serde(alias = "auto_review_bootstrap_existing_open_prs")]
    pub auto_review_bootstrap_existing_open_prs: bool,
    #[serde(alias = "auto_review_start_comment")]
    pub auto_review_start_comment: bool,
    #[serde(alias = "auto_review_failure_comment")]
    pub auto_review_failure_comment: bool,
    #[serde(alias = "worktree_cleanup_delay_seconds")]
    pub worktree_cleanup_delay_seconds: u64,
    #[serde(alias = "session_cleanup_delay_seconds")]
    pub session_cleanup_delay_seconds: u64,
    #[serde(alias = "max_inline_comments")]
    pub max_inline_comments: usize,
    #[serde(alias = "max_advisory_inline_comments")]
    pub max_advisory_inline_comments: usize,
    #[serde(alias = "max_p3_inline_comments")]
    pub max_p3_inline_comments: usize,
    #[serde(alias = "inline_confidence_min")]
    pub inline_confidence_min: String,
    #[serde(alias = "publish_observations_in_summary")]
    pub publish_observations_in_summary: bool,
    #[serde(alias = "review_context_max_bytes")]
    pub review_context_max_bytes: usize,
    #[serde(alias = "json_repair_attempts")]
    pub json_repair_attempts: usize,
    #[serde(alias = "review_pipeline")]
    pub review_pipeline: String,
    #[serde(alias = "review_shard_max_bytes")]
    pub review_shard_max_bytes: usize,
    #[serde(alias = "max_files_per_shard")]
    pub max_files_per_shard: usize,
    #[serde(alias = "max_concurrent_shards")]
    pub max_concurrent_shards: usize,
    #[serde(alias = "max_review_passes_per_pr")]
    pub max_review_passes_per_pr: usize,
    #[serde(alias = "publish_no_findings_summary")]
    pub publish_no_findings_summary: bool,
    #[serde(alias = "inline_priority_max")]
    pub inline_priority_max: String,
    #[serde(alias = "nitpick_inline_priority_max")]
    pub nitpick_inline_priority_max: String,
    #[serde(alias = "max_nitpick_inline_comments")]
    pub max_nitpick_inline_comments: usize,
    #[serde(alias = "instruction_context_max_bytes")]
    pub instruction_context_max_bytes: usize,
    #[serde(alias = "deterministic_checks_enabled")]
    pub deterministic_checks_enabled: bool,
    #[serde(alias = "full_tests_require_trigger_keyword")]
    pub full_tests_require_trigger_keyword: bool,
    #[serde(alias = "auto_review_on_synchronize")]
    pub auto_review_on_synchronize: bool,
    #[serde(alias = "memory_dir")]
    pub memory_dir: String,
    #[serde(alias = "worktree_dir")]
    pub worktree_dir: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            github_user: "whatevertogo".into(),
            repos: vec!["VitaDynamics/Vvbot".into(), "whatevertogo/astrcodey".into()],
            mention_repos: None,
            trusted_comment_authors: [
                "whatevertogo",
                "catDforD",
                "letr007",
                "united-pooh",
                "Soulter",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            mention_search_limit: 100,
            mention: "@whatevertogo".into(),
            comment_marker: DEFAULT_MARKER.into(),
            webhook_enabled: false,
            webhook_listen_addr: "127.0.0.1:3978".into(),
            webhook_path: "/github/webhook".into(),
            webhook_secret: None,
            webhook_secret_env: DEFAULT_WEBHOOK_SECRET_ENV.into(),
            poll_interval_seconds: 5,
            poll_fallback_seconds: 5,
            review_timeout_seconds: 1800,
            auto_review_new_prs: true,
            auto_review_bootstrap_existing_open_prs: false,
            auto_review_start_comment: true,
            auto_review_failure_comment: true,
            worktree_cleanup_delay_seconds: 600,
            session_cleanup_delay_seconds: 3 * 24 * 60 * 60,
            max_inline_comments: 12,
            max_advisory_inline_comments: 5,
            max_p3_inline_comments: 4,
            inline_confidence_min: "medium".into(),
            publish_observations_in_summary: true,
            review_context_max_bytes: 180_000,
            json_repair_attempts: 1,
            review_pipeline: "quality_first".into(),
            review_shard_max_bytes: 60_000,
            max_files_per_shard: 4,
            max_concurrent_shards: 3,
            max_review_passes_per_pr: 16,
            publish_no_findings_summary: true,
            inline_priority_max: "P2".into(),
            nitpick_inline_priority_max: "P3".into(),
            max_nitpick_inline_comments: 4,
            instruction_context_max_bytes: 24_000,
            deterministic_checks_enabled: true,
            full_tests_require_trigger_keyword: true,
            auto_review_on_synchronize: false,
            memory_dir: "~/.astrcode/pr-review-agent/memory".into(),
            worktree_dir: "~/.astrcode/pr-review-agent/worktrees".into(),
        }
    }
}

impl Config {
    /// Load and validate from S5R host `ExtensionConfig`.
    ///
    /// When the host has no `[extensions.astrcode-pr-review-agent]` block yet (empty object)
    /// and a legacy `<agent_dir>/config.json` exists, falls back to reading that legacy file so
    /// existing deployments and isolated staging tests continue to work without data loss.
    pub fn from_extension_config(ext_config: &ExtensionConfig) -> Result<Self, ExtensionError> {
        if ext_config.is_empty()
            && let Ok(dir) = agent_dir()
        {
            let legacy_path = dir.join("config.json");
            if legacy_path.is_file() {
                let raw = fs::read_to_string(&legacy_path).map_err(|error| {
                    invalid_config(format!(
                        "read legacy config {}: {error}",
                        legacy_path.display()
                    ))
                })?;
                let config: Self = serde_json::from_str(&raw).map_err(|error| {
                    invalid_config(format!(
                        "parse legacy config {}: {error}",
                        legacy_path.display()
                    ))
                })?;
                config.validate()?;
                return Ok(config);
            }
        }
        let config = ext_config.deserialize_or_default::<Self>()?;
        config.validate()?;
        Ok(config)
    }

    /// Load configuration for standalone CLI modes (`poll`, `discover`, `status`, `enqueue`,
    /// `review`).
    ///
    /// Resolution priority:
    /// 1. Explicit `ASTRCODE_PR_REVIEW_AGENT_DATA_DIR/config.json` override when present (used by
    ///    isolated evaluation harnesses such as `compare_binaries.py`).
    /// 2. `[extensions.astrcode-pr-review-agent]` in `~/.astrcode/config.toml`.
    /// 3. Read-only fallback to legacy `~/.astrcode/pr-review-agent/config.json` if present.
    /// 4. `Config::default()`.
    pub fn load() -> Result<Self> {
        if let Some(override_dir) = std::env::var_os(DATA_DIR_ENV).map(PathBuf::from) {
            let override_cfg = override_dir.join("config.json");
            if override_cfg.is_file() {
                let config: Self = serde_json::from_str(&fs::read_to_string(&override_cfg)?)
                    .with_context(|| format!("parse {}", override_cfg.display()))?;
                config
                    .validate()
                    .map_err(|error| anyhow::anyhow!("{error}"))?;
                return Ok(config);
            }
        }

        let host_config_path = astrcode_dir()?.join("config.toml");
        if host_config_path.is_file() {
            let text = fs::read_to_string(&host_config_path)
                .with_context(|| format!("read {}", host_config_path.display()))?;
            let root: toml::Value = toml::from_str(&text)
                .with_context(|| format!("parse {}", host_config_path.display()))?;
            if let Some(section) = root
                .get("extensions")
                .and_then(toml::Value::as_table)
                .and_then(|extensions| extensions.get(EXTENSION_ID))
            {
                let json_value = serde_json::to_value(section)
                    .context("convert TOML extension section to JSON")?;
                let config: Self = serde_json::from_value(json_value).with_context(|| {
                    format!(
                        "parse [extensions.{EXTENSION_ID}] in {}",
                        host_config_path.display()
                    )
                })?;
                config
                    .validate()
                    .map_err(|error| anyhow::anyhow!("{error}"))?;
                return Ok(config);
            }
        }

        let legacy_path = agent_dir()?.join("config.json");
        if legacy_path.is_file() {
            let config: Self = serde_json::from_str(&fs::read_to_string(&legacy_path)?)
                .with_context(|| format!("parse {}", legacy_path.display()))?;
            config
                .validate()
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            return Ok(config);
        }

        Ok(Self::default())
    }

    pub fn validate(&self) -> Result<(), ExtensionError> {
        if self.github_user.trim().is_empty() {
            return Err(invalid_config("githubUser cannot be empty"));
        }
        if !self.mention.trim().starts_with('@') || self.mention.trim().len() < 2 {
            return Err(invalid_config("mention must start with '@'"));
        }
        if self.poll_interval_seconds == 0 {
            return Err(invalid_config(
                "pollIntervalSeconds must be greater than zero",
            ));
        }
        if self.review_timeout_seconds == 0 {
            return Err(invalid_config(
                "reviewTimeoutSeconds must be greater than zero",
            ));
        }
        if self.max_review_passes_per_pr < 2 {
            return Err(invalid_config(
                "maxReviewPassesPerPr must be at least 2 (one file pass + global adjudication)",
            ));
        }
        if self.max_files_per_shard == 0 {
            return Err(invalid_config("maxFilesPerShard must be greater than zero"));
        }
        if self.review_shard_max_bytes == 0 {
            return Err(invalid_config(
                "reviewShardMaxBytes must be greater than zero",
            ));
        }
        if self.max_concurrent_shards == 0 {
            return Err(invalid_config(
                "maxConcurrentShards must be greater than zero",
            ));
        }
        if !matches!(
            self.review_pipeline.as_str(),
            "quality_first" | "coverage_first"
        ) {
            return Err(invalid_config(
                "reviewPipeline must be 'quality_first' or 'coverage_first'",
            ));
        }
        if !self.webhook_path.starts_with('/') {
            return Err(invalid_config("webhookPath must start with '/'"));
        }
        Ok(())
    }

    /// Resolve the webhook HMAC secret from inline `webhookSecret` (including `env:<VAR>`)
    /// or `webhookSecretEnv`.
    pub fn resolved_webhook_secret(&self) -> Option<String> {
        let trimmed = self.webhook_secret_env.trim();
        let env_name = if trimmed.is_empty() {
            DEFAULT_WEBHOOK_SECRET_ENV
        } else {
            trimmed
        };
        resolve_secret_value(self.webhook_secret.as_deref(), Some(env_name))
    }

    /// Return a clone stripped of inline secrets for deterministic cache digests and debug logs.
    pub fn without_secrets(&self) -> Self {
        let mut copy = self.clone();
        copy.webhook_secret = None;
        copy
    }

    pub(crate) fn memory_dir_path(&self) -> Result<PathBuf> {
        expand_home(&self.memory_dir)
    }

    pub(crate) fn worktree_dir_path(&self) -> Result<PathBuf> {
        expand_home(&self.worktree_dir)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct ConfigPatch {
    #[serde(skip_serializing)]
    enabled: Option<bool>,
    #[serde(skip_serializing)]
    github_user: Option<String>,
    #[serde(skip_serializing)]
    repos: Option<Vec<String>>,
    #[serde(skip_serializing)]
    mention_repos: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    clear_mention_repos: Option<bool>,
    #[serde(skip_serializing)]
    trusted_comment_authors: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mention_search_limit: Option<usize>,
    #[serde(skip_serializing)]
    mention: Option<String>,
    #[serde(skip_serializing)]
    comment_marker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    webhook_enabled: Option<bool>,
    #[serde(skip_serializing)]
    webhook_listen_addr: Option<String>,
    #[serde(skip_serializing)]
    webhook_path: Option<String>,
    #[serde(skip_serializing)]
    webhook_secret: Option<String>,
    #[serde(default, skip_serializing)]
    clear_webhook_secret: bool,
    #[serde(skip_serializing)]
    webhook_secret_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    poll_interval_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    poll_fallback_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    review_timeout_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auto_review_new_prs: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auto_review_bootstrap_existing_open_prs: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auto_review_start_comment: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auto_review_failure_comment: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    worktree_cleanup_delay_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_cleanup_delay_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_inline_comments: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_advisory_inline_comments: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_p3_inline_comments: Option<usize>,
    #[serde(skip_serializing)]
    inline_confidence_min: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    publish_observations_in_summary: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    review_context_max_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    json_repair_attempts: Option<usize>,
    #[serde(skip_serializing)]
    review_pipeline: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    review_shard_max_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_files_per_shard: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_concurrent_shards: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_review_passes_per_pr: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    publish_no_findings_summary: Option<bool>,
    #[serde(skip_serializing)]
    inline_priority_max: Option<String>,
    #[serde(skip_serializing)]
    nitpick_inline_priority_max: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_nitpick_inline_comments: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    instruction_context_max_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    deterministic_checks_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    full_tests_require_trigger_keyword: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    auto_review_on_synchronize: Option<bool>,
    #[serde(skip_serializing)]
    memory_dir: Option<String>,
    #[serde(skip_serializing)]
    worktree_dir: Option<String>,
}

/// Build a redacted configuration view for S5R `config_api_v1` (`GET /api/extensions/<id>/config`).
pub fn config_view(raw: &Value, enabled: bool) -> Value {
    let effective = serde_json::from_value::<Config>(raw.clone()).unwrap_or_default();
    let mut view = match serde_json::to_value(&effective) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    redact_secret_in_object(
        &mut view,
        "webhookSecret",
        "webhookSecretEnv",
        "hasWebhookSecret",
        Some(DEFAULT_WEBHOOK_SECRET_ENV),
    );
    view.insert("enabled".into(), Value::Bool(enabled));
    Value::Object(view)
}

/// Apply and validate a partial configuration patch for S5R `config_api_v1`
/// (`POST /api/extensions/<id>/config`).
pub fn apply_config_update(
    current: &mut Value,
    patch: &Value,
    _currently_enabled: bool,
) -> Result<ExtensionConfigUpdate, ExtensionError> {
    let parsed: ConfigPatch = serde_json::from_value(patch.clone())
        .map_err(|error| invalid_config(format!("invalid config patch: {error}")))?;

    let mut root = take_object_map(current);
    // Normalize legacy snake_case keys if upgrading an older raw map in place.
    let normalized_existing: Config = serde_json::from_value(Value::Object(root.clone()))
        .map_err(|error| invalid_config(format!("invalid existing config: {error}")))?;
    if let Ok(Value::Object(clean_map)) = serde_json::to_value(&normalized_existing) {
        root = clean_map;
    }

    merge_serializable_patch(&mut root, &parsed)
        .map_err(|error| ExtensionError::Internal(error.to_string()))?;
    root.remove("clearMentionRepos");

    apply_trimmed_string_field(&mut root, "githubUser", parsed.github_user.as_deref());
    apply_trimmed_string_field(&mut root, "mention", parsed.mention.as_deref());
    apply_trimmed_string_field(&mut root, "commentMarker", parsed.comment_marker.as_deref());
    apply_trimmed_string_field(
        &mut root,
        "webhookListenAddr",
        parsed.webhook_listen_addr.as_deref(),
    );
    apply_trimmed_string_field(&mut root, "webhookPath", parsed.webhook_path.as_deref());
    apply_trimmed_string_field(
        &mut root,
        "inlineConfidenceMin",
        parsed.inline_confidence_min.as_deref(),
    );
    apply_trimmed_string_field(
        &mut root,
        "reviewPipeline",
        parsed.review_pipeline.as_deref(),
    );
    apply_trimmed_string_field(
        &mut root,
        "inlinePriorityMax",
        parsed.inline_priority_max.as_deref(),
    );
    apply_trimmed_string_field(
        &mut root,
        "nitpickInlinePriorityMax",
        parsed.nitpick_inline_priority_max.as_deref(),
    );
    apply_trimmed_string_field(&mut root, "memoryDir", parsed.memory_dir.as_deref());
    apply_trimmed_string_field(&mut root, "worktreeDir", parsed.worktree_dir.as_deref());

    apply_string_list_field(&mut root, "repos", parsed.repos);
    if parsed.clear_mention_repos == Some(true) {
        root.remove("mentionRepos");
    } else if let Some(mention_repos) = parsed.mention_repos {
        let cleaned: Vec<String> = mention_repos
            .into_iter()
            .map(|repo| repo.trim().to_owned())
            .filter(|repo| !repo.is_empty())
            .collect();
        root.insert("mentionRepos".into(), json!(cleaned));
    }
    apply_string_list_field(
        &mut root,
        "trustedCommentAuthors",
        parsed.trusted_comment_authors,
    );
    apply_secret_pair(
        &mut root,
        "webhookSecret",
        "webhookSecretEnv",
        parsed.webhook_secret.as_deref(),
        parsed.clear_webhook_secret,
        parsed.webhook_secret_env.as_deref(),
    );

    let candidate_value = Value::Object(root);
    let validated: Config = serde_json::from_value(candidate_value.clone())
        .map_err(|error| invalid_config(format!("updated config failed validation: {error}")))?;
    validated.validate()?;

    *current = candidate_value;
    Ok(ExtensionConfigUpdate {
        enabled: parsed.enabled,
        warning: None,
    })
}

pub fn invalid_config(message: impl Into<String>) -> ExtensionError {
    ExtensionError::invalid_input(
        message,
        format!("check [extensions.{EXTENSION_ID}] in config.toml"),
    )
}

pub(crate) fn home_dir() -> Result<PathBuf> {
    if let Some(home) = std::env::var_os("ASTRCODE_HOME_DIR").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(home));
    }
    Ok(sdk_user_home_dir())
}

pub(crate) fn astrcode_dir() -> Result<PathBuf> {
    if std::env::var_os("ASTRCODE_HOME_DIR").is_some_and(|v| !v.is_empty()) {
        return Ok(sdk_astrcode_dir());
    }
    Ok(home_dir()?.join(".astrcode"))
}

pub(crate) fn agent_dir() -> Result<PathBuf> {
    if let Ok(path) = RUN_DATA_DIR.try_with(Clone::clone) {
        return Ok(path);
    }
    if let Some(path) = std::env::var_os(DATA_DIR_ENV).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    Ok(astrcode_dir()?.join("pr-review-agent"))
}

pub(crate) fn state_path() -> Result<PathBuf> {
    Ok(agent_dir()?.join("state.json"))
}

pub(crate) fn webhook_spool_path() -> Result<PathBuf> {
    Ok(agent_dir()?.join("webhook-events.jsonl"))
}

pub(crate) fn expand_home(input: &str) -> Result<PathBuf> {
    if input == "~" {
        return home_dir();
    }
    if let Some(rest) = input
        .strip_prefix("~/")
        .or_else(|| input.strip_prefix("~\\"))
    {
        return Ok(home_dir()?.join(rest));
    }
    Ok(PathBuf::from(input))
}

pub(crate) fn path_str(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("path is not valid UTF-8: {}", path.display()))
}

pub(crate) fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_both_camel_case_toml_and_legacy_snake_case_json() {
        let legacy = json!({
            "github_user": "alice",
            "repos": ["owner/repo"],
            "mention": "@alice",
            "comment_marker": "<!-- marker -->",
            "webhook_enabled": true,
            "poll_interval_seconds": 10,
            "review_timeout_seconds": 600,
            "max_concurrent_shards": 4,
            "memory_dir": "~/.astrcode/pr-review-agent/memory",
            "worktree_dir": "~/.astrcode/pr-review-agent/worktrees"
        });
        let parsed_legacy: Config = serde_json::from_value(legacy).unwrap();
        parsed_legacy.validate().unwrap();
        assert_eq!(parsed_legacy.github_user, "alice");
        assert!(parsed_legacy.webhook_enabled);
        assert_eq!(parsed_legacy.max_concurrent_shards, 4);

        let toml_text = r#"
            [extensions.astrcode-pr-review-agent]
            githubUser = "bob"
            mention = "@bob"
            repos = ["org/service"]
            webhookEnabled = true
            webhookSecret = "top-secret-value-123"
            maxConcurrentShards = 2
        "#;
        let root: toml::Value = toml::from_str(toml_text).unwrap();
        let section = &root["extensions"][EXTENSION_ID];
        let parsed_toml: Config =
            serde_json::from_value(serde_json::to_value(section).unwrap()).unwrap();
        parsed_toml.validate().unwrap();
        assert_eq!(parsed_toml.github_user, "bob");
        assert_eq!(parsed_toml.max_concurrent_shards, 2);
        assert_eq!(
            parsed_toml.resolved_webhook_secret().as_deref(),
            Some("top-secret-value-123")
        );
        assert!(parsed_toml.without_secrets().webhook_secret.is_none());
    }

    #[test]
    fn config_view_and_patch_redact_secrets_and_validate_bounds() {
        let mut raw = json!({
            "githubUser": "whatevertogo",
            "mention": "@whatevertogo",
            "webhookSecret": "super-secret-webhook-key"
        });
        let view = config_view(&raw, true);
        assert!(view.get("webhookSecret").is_none());
        assert_eq!(view["hasWebhookSecret"], true);
        assert_eq!(view["enabled"], true);

        let update = apply_config_update(
            &mut raw,
            &json!({
                "maxConcurrentShards": 4,
                "repos": [" a/b ", "a/b", "c/d"],
                "enabled": false
            }),
            true,
        )
        .unwrap();
        assert_eq!(update.enabled, Some(false));
        assert_eq!(raw["maxConcurrentShards"], 4);
        assert_eq!(raw["repos"], json!(["a/b", "c/d"]));
        assert_eq!(raw["webhookSecret"], "super-secret-webhook-key");

        let invalid = apply_config_update(&mut raw, &json!({ "maxReviewPassesPerPr": 1 }), false);
        assert!(invalid.is_err());
    }
}
