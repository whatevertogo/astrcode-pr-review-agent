//! Domain, GitHub API, and persisted review state types.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    deserialize_contract_notes, deserialize_observations, pr_key, processed_key, review_behavior,
    review_global, review_revision::ReviewRevision,
};

pub const AGENT_LINE: &str = "我是 whatevertogo 的替身。";
pub(crate) const COMMENT_STYLE_PROMPT: &str = include_str!("../prompts/comment-style.md");
pub(crate) const PR_REVIEW_BOT_PROMPT: &str = concat!(
    include_str!("../prompts/pr-review-bot.md"),
    "\n",
    include_str!("../prompts/review-method.md"),
    "\n",
    include_str!("../prompts/finding-evidence.md"),
    "\n",
    include_str!("../prompts/comment-style.md"),
);
pub(crate) const PR_REVIEW_FEW_SHOTS_PROMPT: &str = include_str!("../prompts/few-shots.md");
pub(crate) const ORIENTATION_REVIEW_PROMPT: &str = include_str!("../prompts/orientation-review.md");
pub(crate) const FILE_REVIEW_PROMPT: &str = include_str!("../prompts/file-review.md");
pub(crate) const GLOBAL_REVIEW_PROMPT: &str = include_str!("../prompts/global-review.md");
pub(crate) const STATE_VERSION: u32 = 1;
pub(crate) const STATUS_PENDING: &str = "pending";
pub(crate) const STATUS_RUNNING: &str = "running";
pub(crate) const STATUS_COMMENTED: &str = "commented";
pub(crate) const STATUS_FAILED: &str = "failed";
pub(crate) const STATUS_ABORTED: &str = "aborted";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct State {
    #[serde(default = "default_state_version")]
    pub(crate) version: u32,
    #[serde(default)]
    pub(crate) processed_comments: BTreeMap<String, ProcessedComment>,
    #[serde(default)]
    pub(crate) seen_open_prs: BTreeMap<String, SeenOpenPr>,
    #[serde(default)]
    pub(crate) auto_pr_reviews: BTreeMap<String, AutoPrReview>,
    #[serde(default)]
    pub(crate) auto_review_baselined_repos: BTreeMap<String, u64>,
    #[serde(default)]
    pub(crate) pr_sessions: BTreeMap<String, PrSession>,
    #[serde(default)]
    pub(crate) webhook_deliveries: BTreeMap<String, WebhookDelivery>,
    #[serde(default)]
    pub(crate) event_queue: Vec<QueuedWebhookEvent>,
    #[serde(default)]
    pub(crate) pr_review_memory: BTreeMap<String, PrReviewMemory>,
    #[serde(default)]
    pub(crate) last_reconciliation_at: Option<u64>,
    #[serde(default)]
    pub(crate) last_deterministic_checks: Vec<VerificationItem>,
    #[serde(default)]
    pub(crate) last_run: Option<RunStatus>,
}

fn default_state_version() -> u32 {
    STATE_VERSION
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PrSession {
    pub(crate) repo: String,
    pub(crate) pr_number: u64,
    pub(crate) session_id: String,
    pub(crate) worktree: String,
    pub(crate) last_head_sha: String,
    pub(crate) created_at: u64,
    pub(crate) updated_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ProcessedComment {
    pub(crate) repo: String,
    pub(crate) pr_number: u64,
    pub(crate) comment_id: u64,
    pub(crate) head_sha: String,
    pub(crate) session_id: Option<String>,
    pub(crate) status: String,
    pub(crate) started_at: u64,
    pub(crate) finished_at: Option<u64>,
    pub(crate) review_comment_url: Option<String>,
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SeenOpenPr {
    pub(crate) repo: String,
    pub(crate) pr_number: u64,
    pub(crate) head_sha: String,
    pub(crate) first_seen_at: u64,
    pub(crate) last_seen_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AutoPrReview {
    pub(crate) repo: String,
    pub(crate) pr_number: u64,
    pub(crate) head_sha: String,
    pub(crate) session_id: Option<String>,
    pub(crate) status: String,
    pub(crate) started_at: u64,
    pub(crate) finished_at: Option<u64>,
    pub(crate) start_comment_url: Option<String>,
    pub(crate) review_comment_url: Option<String>,
    pub(crate) failure_comment_url: Option<String>,
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RunStatus {
    pub(crate) started_at: u64,
    pub(crate) finished_at: Option<u64>,
    pub(crate) status: String,
    pub(crate) message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct WebhookDelivery {
    pub(crate) delivery_id: String,
    pub(crate) event: String,
    pub(crate) action: Option<String>,
    pub(crate) status: String,
    pub(crate) received_at: u64,
    pub(crate) processed_at: Option<u64>,
    pub(crate) message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct QueuedWebhookEvent {
    pub(crate) id: String,
    pub(crate) delivery_id: String,
    pub(crate) event: String,
    pub(crate) action: String,
    pub(crate) repo: String,
    pub(crate) pr_number: u64,
    pub(crate) head_sha: String,
    pub(crate) base_ref_name: String,
    pub(crate) pr_title: String,
    pub(crate) pr_url: String,
    pub(crate) pr_body: Option<String>,
    pub(crate) comment_id: Option<u64>,
    pub(crate) comment_body: Option<String>,
    pub(crate) comment_author: Option<String>,
    pub(crate) comment_url: Option<String>,
    pub(crate) status: String,
    pub(crate) queued_at: u64,
    pub(crate) processed_at: Option<u64>,
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SpooledWebhookEvent {
    pub(crate) event: String,
    pub(crate) delivery_id: String,
    pub(crate) payload: Value,
    pub(crate) spooled_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct PrReviewMemory {
    #[serde(default)]
    pub(crate) reviewed_ranges: Vec<ReviewedRange>,
    #[serde(default)]
    pub(crate) posted_findings: BTreeMap<String, FindingMemory>,
    #[serde(default)]
    pub(crate) summary_findings: BTreeMap<String, FindingMemory>,
    #[serde(default)]
    pub(crate) observations: Vec<ObservationMemory>,
    #[serde(default)]
    pub(crate) last_head_sha: Option<String>,
    #[serde(default)]
    pub(crate) last_reviewed_at: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ReviewedRange {
    pub(crate) base_sha: String,
    pub(crate) head_sha: String,
    pub(crate) reviewed_at: u64,
    pub(crate) session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct FindingMemory {
    pub(crate) fingerprint: String,
    pub(crate) priority: String,
    #[serde(default)]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) confidence: String,
    pub(crate) title: String,
    pub(crate) path: Option<String>,
    pub(crate) line: Option<u64>,
    pub(crate) head_sha: String,
    pub(crate) status: String,
    pub(crate) posted_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ObservationMemory {
    pub(crate) confidence: String,
    pub(crate) category: String,
    pub(crate) title: String,
    pub(crate) path: Option<String>,
    pub(crate) line: Option<u64>,
    pub(crate) summary: String,
    pub(crate) head_sha: String,
    pub(crate) recorded_at: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PullRequest {
    pub(crate) number: u64,
    pub(crate) title: String,
    pub(crate) url: String,
    pub(crate) head_ref_oid: String,
    pub(crate) base_ref_name: String,
    #[serde(default)]
    pub(crate) body: Option<String>,
    #[serde(default)]
    pub(crate) files: Vec<PullRequestFile>,
    #[serde(default)]
    pub(crate) author: Option<GhUser>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(crate) struct PullRequestFile {
    pub(crate) path: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(crate) struct PullRequestApiFile {
    pub(crate) filename: String,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(default)]
    pub(crate) additions: u64,
    #[serde(default)]
    pub(crate) deletions: u64,
    #[serde(default)]
    pub(crate) changes: u64,
    #[serde(default)]
    pub(crate) patch: Option<String>,
    #[serde(default)]
    pub(crate) previous_filename: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ReviewContext {
    #[serde(default)]
    pub(crate) revision: Option<ReviewRevision>,
    pub(crate) text: String,
    pub(crate) commentable_lines: BTreeSet<CommentLineKey>,
    pub(crate) non_commentable_files: Vec<String>,
    pub(crate) truncated: bool,
    pub(crate) files: Vec<ReviewFileContext>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ReviewFileContext {
    pub(crate) path: String,
    pub(crate) status: String,
    pub(crate) additions: u64,
    pub(crate) deletions: u64,
    pub(crate) changes: u64,
    pub(crate) previous_filename: Option<String>,
    pub(crate) annotated_patch: String,
    pub(crate) kind: ReviewFileKind,
    pub(crate) bytes: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ReviewFileKind {
    Code,
    Docs,
    Generated,
    NoPatch,
    Oversized,
}

impl ReviewFileKind {
    pub(crate) fn coverage_status(self) -> CoverageStatus {
        match self {
            Self::Code | Self::Docs => CoverageStatus::Pending,
            Self::Generated => CoverageStatus::SkippedGenerated,
            Self::NoPatch => CoverageStatus::NoPatch,
            Self::Oversized => CoverageStatus::OversizedPartial,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Docs => "docs",
            Self::Generated => "generated",
            Self::NoPatch => "no_patch",
            Self::Oversized => "oversized",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ReviewShard {
    pub(crate) index: usize,
    pub(crate) files: Vec<ReviewFileContext>,
    pub(crate) bytes: usize,
    #[serde(default)]
    pub(crate) focus: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum CoverageStatus {
    Pending,
    Reviewed,
    NoPatch,
    SkippedGenerated,
    OversizedPartial,
    Failed,
}

impl CoverageStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Reviewed => "reviewed",
            Self::NoPatch => "no_patch",
            Self::SkippedGenerated => "skipped_generated",
            Self::OversizedPartial => "oversized_partial",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CoverageEntry {
    pub(crate) path: String,
    pub(crate) status: CoverageStatus,
    pub(crate) reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct ReviewCoverage {
    pub(crate) entries: BTreeMap<String, CoverageEntry>,
}

impl ReviewCoverage {
    pub(crate) fn mark(
        &mut self,
        path: impl Into<String>,
        status: CoverageStatus,
        reason: impl Into<String>,
    ) {
        let path = path.into();
        let replace = self
            .entries
            .get(&path)
            .map(|entry| entry.status != CoverageStatus::Reviewed)
            .unwrap_or(true);
        if replace {
            self.entries.insert(
                path.clone(),
                CoverageEntry {
                    path,
                    status,
                    reason: reason.into(),
                },
            );
        }
    }

    pub(crate) fn reviewed_count(&self) -> usize {
        self.entries
            .values()
            .filter(|entry| entry.status == CoverageStatus::Reviewed)
            .count()
    }

    pub(crate) fn total_count(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn incomplete_entries(&self) -> Vec<&CoverageEntry> {
        self.entries
            .values()
            .filter(|entry| entry.status != CoverageStatus::Reviewed)
            .collect()
    }

    pub(crate) fn summary_lines(&self) -> String {
        if self.entries.is_empty() {
            return "- No files in manifest".into();
        }
        self.entries
            .values()
            .map(|entry| {
                format!(
                    "- `{}`: {} ({})",
                    entry.path,
                    entry.status.as_str(),
                    entry.reason
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct CommentLineKey {
    pub(crate) path: String,
    pub(crate) side: CommentSide,
    pub(crate) line: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum CommentSide {
    Right,
    Left,
}

impl CommentSide {
    pub(crate) fn as_github(self) -> &'static str {
        match self {
            Self::Right => "RIGHT",
            Self::Left => "LEFT",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_uppercase().as_str() {
            "RIGHT" => Some(Self::Right),
            "LEFT" => Some(Self::Left),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct ReviewBotOutput {
    #[serde(default, deserialize_with = "review_behavior::deserialize_chains")]
    pub(crate) review_chains: Vec<review_behavior::ReviewChain>,
    #[serde(default)]
    pub(crate) global_review_complete: bool,
    #[serde(default)]
    pub(crate) candidate_checks: Vec<review_global::CandidateCheck>,
    #[serde(default)]
    pub(crate) confirmed_findings: Vec<ReviewFinding>,
    #[serde(default)]
    pub(crate) advisory_findings: Vec<ReviewFinding>,
    #[serde(default, deserialize_with = "deserialize_observations")]
    pub(crate) observations: Vec<ReviewObservation>,
    #[serde(default)]
    pub(crate) files_reviewed: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_contract_notes")]
    pub(crate) investigation_log: Vec<String>,
    #[serde(default, skip_deserializing)]
    pub(crate) verification: Vec<VerificationItem>,
    #[serde(default)]
    pub(crate) residual_risk: Vec<String>,
    #[serde(default)]
    pub(crate) summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct ReviewFinding {
    #[serde(default)]
    pub(crate) severity: Option<String>,
    #[serde(default)]
    pub(crate) confidence: Option<String>,
    #[serde(default)]
    pub(crate) category: Option<String>,
    #[serde(default)]
    pub(crate) path: Option<String>,
    #[serde(default)]
    pub(crate) side: Option<String>,
    #[serde(default)]
    pub(crate) line: Option<u64>,
    #[serde(default)]
    pub(crate) title: Option<String>,
    #[serde(default)]
    pub(crate) issue: Option<String>,
    #[serde(default)]
    pub(crate) evidence: Option<String>,
    #[serde(default)]
    pub(crate) project_context: Option<String>,
    #[serde(default)]
    pub(crate) impact: Option<String>,
    #[serde(default)]
    pub(crate) fix: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct ReviewObservation {
    #[serde(default)]
    pub(crate) confidence: Option<String>,
    #[serde(default)]
    pub(crate) category: Option<String>,
    #[serde(default)]
    pub(crate) path: Option<String>,
    #[serde(default)]
    pub(crate) line: Option<u64>,
    #[serde(default)]
    pub(crate) title: Option<String>,
    #[serde(default)]
    pub(crate) evidence: Option<String>,
    #[serde(default)]
    pub(crate) project_context: Option<String>,
    #[serde(default)]
    pub(crate) impact: Option<String>,
    #[serde(default)]
    pub(crate) next_step: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum FindingKind {
    Confirmed,
    Advisory,
}

impl FindingKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "Confirmed",
            Self::Advisory => "Advisory",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct FinalCommentOutput {
    #[serde(default)]
    pub(crate) report: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub(crate) struct VerificationItem {
    #[serde(default)]
    pub(crate) command: Option<String>,
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(default)]
    pub(crate) notes: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ValidatedFinding {
    pub(crate) priority: String,
    pub(crate) kind: FindingKind,
    pub(crate) confidence: String,
    pub(crate) category: String,
    pub(crate) path: String,
    pub(crate) side: CommentSide,
    pub(crate) line: u64,
    pub(crate) title: String,
    pub(crate) issue: String,
    pub(crate) evidence: String,
    pub(crate) project_context: String,
    pub(crate) impact: String,
    pub(crate) fix: String,
    pub(crate) original_index: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UnplacedFinding {
    pub(crate) priority: String,
    pub(crate) kind: String,
    pub(crate) confidence: String,
    pub(crate) title: String,
    pub(crate) path: Option<String>,
    pub(crate) side: Option<String>,
    pub(crate) line: Option<u64>,
    pub(crate) reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ValidatedReview {
    #[serde(default)]
    pub(crate) global_review_complete: bool,
    #[serde(default)]
    pub(crate) candidate_checks: Vec<review_global::CandidateCheck>,
    pub(crate) inline_findings: Vec<ValidatedFinding>,
    pub(crate) summary_findings: Vec<ValidatedFinding>,
    pub(crate) unplaced_findings: Vec<UnplacedFinding>,
    pub(crate) observations: Vec<ReviewObservation>,
    pub(crate) investigation_log: Vec<String>,
    pub(crate) verification: Vec<VerificationItem>,
    pub(crate) residual_risk: Vec<String>,
    pub(crate) summary: Option<String>,
    pub(crate) coverage: Option<ReviewCoverage>,
    pub(crate) debug_dir: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub(crate) struct PublishedReview {
    pub(crate) url: Option<String>,
    pub(crate) inline_review_url: Option<String>,
    pub(crate) inline_review_id: Option<u64>,
    pub(crate) summary_body: String,
    pub(crate) inline_comments_posted: usize,
    pub(crate) unplaced_findings_count: usize,
    pub(crate) highest_risk: Option<String>,
    pub(crate) verification: Vec<VerificationItem>,
    pub(crate) posted_findings: Vec<FindingMemory>,
}

#[derive(Debug, Clone)]
pub(crate) struct PostedPullReview {
    pub(crate) url: Option<String>,
    pub(crate) id: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(crate) struct GhUser {
    pub(crate) login: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct IssueComment {
    pub(crate) id: u64,
    pub(crate) body: Option<String>,
    pub(crate) user: Option<GhUser>,
    pub(crate) html_url: Option<String>,
    pub(crate) created_at: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ReviewTrigger {
    pub(crate) repo: String,
    pub(crate) pr: PullRequest,
    pub(crate) kind: ReviewTriggerKind,
}

#[derive(Debug, Clone)]
pub(crate) enum ReviewTriggerKind {
    MentionComment(IssueComment),
    NewPullRequest,
}

impl ReviewTrigger {
    pub(crate) fn comment(&self) -> Option<&IssueComment> {
        match &self.kind {
            ReviewTriggerKind::MentionComment(comment) => Some(comment),
            ReviewTriggerKind::NewPullRequest => None,
        }
    }

    pub(crate) fn is_auto_review(&self) -> bool {
        matches!(self.kind, ReviewTriggerKind::NewPullRequest)
    }

    pub(crate) fn state_key(&self) -> String {
        match self.comment() {
            Some(comment) => processed_key(&self.repo, self.pr.number, comment.id),
            None => pr_key(&self.repo, self.pr.number),
        }
    }

    pub(crate) fn trigger_kind_name(&self) -> &'static str {
        match self.kind {
            ReviewTriggerKind::MentionComment(_) => "mention_comment",
            ReviewTriggerKind::NewPullRequest => "new_pull_request",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PromptMemoryPaths {
    pub(crate) repo_index: PathBuf,
    pub(crate) pr_memory: PathBuf,
    pub(crate) runs_log: PathBuf,
}
