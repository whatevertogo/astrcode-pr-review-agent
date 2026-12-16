# Astrcode PR Review Agent

Astrcode PR Review Agent is an external s5r extension for Astrcodey. It watches
GitHub pull requests, runs staged Astrcode reviews, and publishes structured
review results back to GitHub. A standalone CLI can analyze a fixed PR without
the polling queue or GitHub writes.

The plugin is designed for the Astrcodey extension architecture: Astrcodey starts
the s5r worker from `extension.json`, while the worker performs lightweight
polling, queues PR review work, and uses Astrcode sessions for the actual
analysis.

## Features

- Runs the serial model queue every 5 seconds by default; independent discovery workers keep receiving comments during long reviews.
- Connects to live AstrCode daemons via `daemon.lock` + `endpoint.json`, drives turns through pooled async HTTP + SSE `/api/sessions/{id}/stream` (holding a daemon lease on `ManagedByLeases` servers and waking immediately on turn settlement).
- Reacts to PR comments that mention the configured account, for example
  `@whatevertogo review it`.
- Automatically reviews newly discovered open PRs once, without replaying all
  existing PRs on first startup.
- Uses isolated sessions for review stages, sharing at most 8 KB of source-anchored contracts and prior candidates instead of investigation histories; ordinary PR conversations retain their persistent session.
- Defaults new configurations to a quality-first pipeline: byte-identical shared PR prompt prefix across shards and global adjudication for LLM prompt cache hits, a single-shard unified review/adjudication fast-path, wave-bounded concurrent shard execution (`maxConcurrentShards`, default `3`), and a deterministic report.
- Preserves `coverage_first` for existing configurations and paired baseline evaluation (skipping the extra orientation pass on live single-shard reviews).
- Embeds review instructions from `prompts/` at compile time; no separate remote
  `reviewnow` skill directory is required.
- Validates findings against GitHub diff lines and posts inline review comments
  through GitHub's Pull Request Review API.
- Stores per-repository and per-PR review memory to reduce duplicate findings.

## Runtime Modes

```bash
astrcode-pr-review-agent s5r
astrcode-pr-review-agent poll
astrcode-pr-review-agent status
```

- `s5r` starts the Astrcode extension worker and background poll loop.
- `poll` runs one polling pass, useful for diagnostics.
- `status` prints the current configuration, queue state, failures, memory path,
  and recent run status.

## Install

Build the binary and copy it with `extension.json` into Astrcode's extension
directory:

```bash
cargo build --release
mkdir -p ~/.astrcode/extensions/astrcode-pr-review-agent
cp target/release/astrcode-pr-review-agent ~/.astrcode/extensions/astrcode-pr-review-agent/
cp extension.json ~/.astrcode/extensions/astrcode-pr-review-agent/
```

`extension.json` starts the worker as:

```json
{
  "extension_id": "astrcode-pr-review-agent",
  "protocol": { "s5r": "3.0" },
  "command": ["./astrcode-pr-review-agent", "s5r"]
}
```

Activate updates through the host extension reload endpoint (`POST /api/extensions/reload`) during an idle window. No host framework upgrade is required.

## Configuration

Configure the extension under `[extensions.astrcode-pr-review-agent]` in
`~/.astrcode/config.toml` (or through the host configuration endpoints
`GET/POST /api/extensions/astrcode-pr-review-agent/config`, which redact inline
webhook secrets). Existing deployments without that section fall back read-only
to `~/.astrcode/pr-review-agent/config.json`, and snake_case field aliases remain
accepted.

Important defaults:

```toml
[extensions.astrcode-pr-review-agent]
githubUser = "whatevertogo"
repos = ["VitaDynamics/Vvbot", "whatevertogo/astrcodey"]
mentionRepos = ["VitaDynamics/Vvbot", "whatevertogo/astrcodey"]
trustedCommentAuthors = ["whatevertogo", "catDforD", "letr007", "united-pooh", "Soulter"]
mention = "@whatevertogo"
pollIntervalSeconds = 5
webhookEnabled = false
webhookBind = "127.0.0.1:4190"
webhookSecretEnv = "ASTRCODE_PR_REVIEW_WEBHOOK_SECRET"
autoReviewNewPrs = true
autoReviewBootstrapExistingOpenPrs = false
reviewPipeline = "quality_first"
maxReviewPassesPerPr = 16
maxConcurrentShards = 3
maxInlineComments = 12
inlinePriorityMax = "P2"
nitpickInlinePriorityMax = "P3"
memoryDir = "~/.astrcode/pr-review-agent/memory"
worktreeDir = "~/.astrcode/pr-review-agent/worktrees"
```

When `webhookSecret` is set inline (including `"env:<VAR>"`) it takes precedence
over `webhookSecretEnv`. The extension also exposes authenticated HTTP management
routes on the AstrCode server:

- `GET /api/extensions/astrcode-pr-review-agent/status`
- `POST /api/extensions/astrcode-pr-review-agent/enqueue` (`{"commentUrl": "...", "dryRun": false}`)

The quality-first pipeline publishes only confirmed, high-confidence P0–P2
findings. Advisory, lower-confidence, and overflow findings remain in the folded
summary with their evidence. `max_inline_comments` limits inline comments (zero
means no inline comments in this pipeline). Existing explicit pipeline choices
are not migrated automatically.

## Review prompts and comment presentation

Review stages share pinned base/head/merge-base SHAs, not local branch names from
the shared bare cache. The paginated PR file manifest is checked against GitHub's
file count and the local diff. Retargeting, force pushes or an altered merge base
prevent publishing an obsolete review; unrelated base-tip advances are allowed.
The overall GitHub diff endpoint is not required, so its large-diff line limit
does not prevent file discovery. Literal JSON/code objects inside tagged evidence
are not accepted as empty review results.

The s5r tool-input hook targets `shell` and `bash` calls from sessions rooted
under the configured PR worktree directory and wraps them (`bash` on POSIX/WSL,
`pwsh` on Windows via `astrcode_extension_sdk::shell::resolve_shell()`) with a
fresh temporary Git global config.
Existing host settings are included for reads; ordinary `git config --global`
writes cannot persist across tool calls or change the host config. Explicit
`--global` reads need `--includes` to inspect inherited values. Normal sessions
are untouched. This guards accidental test writes, not malicious commands,
explicit `--file` writes, or credential/network access; it is not a sandbox.

The `coverage_first` orientation pass can propose behavior chains: changed files,
related unchanged consumers, and concrete questions to investigate. The plugin
validates those optional hints before grouping files; unusable paths are dropped
individually, overlapping chains are merged, unassigned files keep the ordinary
plan, and malformed or over-budget hints do not invalidate findings. Large mixed
groups keep a separate docs-consumer pass.
Every shard carries its chain's questions and related paths, not just a filename
list. The final pass receives the accepted plan plus investigation evidence.
`behavior-plan.json` records assignments and fallback reasons; a proposed path is
never credited as reviewed. If grouping would worsen coverage under the pass
budget, the original complete-patch plan wins.

Within a group or when no valid hints are supplied, a complete diff is preferred when it
fits `review_context_max_bytes` after prompt/instruction overhead. Otherwise,
`review_shard_max_bytes` bounds each request's diff allowance. These are conservative
UTF-8 byte budgets, not measurements of model tokens; output/context headroom must
still be allowed in host model configuration. Same-kind PRs stay together when they
fit. Mixed PRs larger than `max_files_per_shard` separate code/configuration from
documentation/skills before byte packing: context capacity is not a guarantee of
attention to operational consumers. This setting is a small-PR grouping hint in
this pipeline, not a hard file count per shard. Large files split at hunk boundaries (or whole
annotated lines for a large hunk); no patch tail is discarded. A file counts as
reviewed only when every assigned part has a successful file-stage declaration.
An indivisible over-budget line fails planning visibly rather than pretending it
was reviewed. Source whitespace is preserved.

Review memory contains bounded current-PR history and up to three prior reviews
mentioning an exact changed path, not a dump of recent repository reviews. Recall
also reads the findings already persisted in `State.pr_review_memory`
(`posted_findings`/`summary_findings`), matching their stored paths against the
current PR's changed files. Existing records therefore remain useful without a
retained session, and the persistence format is unchanged. The prompt block for a
related PR includes its title and URL when available; the summary text is not asked
to carry a truncated path list. Both pipelines inject the bounded memory into their
file/global prompts; the quality-first path previously wrote memory without reading
it. The full memory index remains available for targeted tool searches. Existing
repo/path instructions, the four review lenses, configured P3 publication and the
persistent PR session remain unchanged. The final global pass explicitly checks each
candidate's trigger, attribution and counterevidence before the plugin publishes
comments.

History is always a lead, not current evidence. Prompts require checking the frozen
revision before treating an earlier comment or related PR as resolved; merged,
resolved or liked status is not proof. The final report leads with the structured
conclusion, then preserves the review stage's summary paragraphs and links, including
verified history feedback. Coverage/verification limits and residual risks stay
visible in the body; missing coverage is reported as unrecorded rather than assumed
complete, and failed checks are distinguished from checks that never ran. Candidate
accounting, coverage details and command output move to folds. See
`docs/review-report-examples.md` for fictional examples of first-review, re-review,
decision-needed and verification-limited reports; they are expression examples, not
measured results or protocol fixtures.

Design references (adapted, not copied wholesale): PR-Agent's
[full-diff-first packing](https://github.com/The-PR-Agent/pr-agent/blob/main/pr_agent/algo/pr_processing.py),
[review evidence criteria](https://github.com/The-PR-Agent/pr-agent/blob/main/pr_agent/settings/pr_reviewer_prompts.toml),
and Anthropic's [candidate validation](https://github.com/anthropics/claude-code/blob/main/plugins/code-review/commands/code-review.md).
We do not adopt blanket exclusion of conditional bugs or P3 findings.

The starter [quality corpus](evaluations/cases.json) pins a real defect before and
after its fix, plus an ignored-red-test control. Use `scripts/compare_binaries.py
--cases evaluations/cases.json` with explicit baseline/candidate binaries and a
fresh output root. Different heads of the same PR have separate snapshot paths.
Put remote experiment roots under the configured PR worktree directory so the
installed Git-isolation hook applies; the runner refuses to interrupt an active
resident review. Do not use production memory as historical ground truth.

`scripts/evaluate_reviews.py prepare --cases evaluations/cases.json --manifest
<root>/manifest.json --directory <blind-dir>` produces variant-blinded packets,
a separate key, and an unjudged annotation file. After source-backed adjudication,
run the same command with `score` and omit `--manifest`. Known-issue recall,
false positives, duplicates and before/after behavior are reported separately.
Missing runs, unchecked coverage and unresolved judgments cannot pass assessment.
No output auto-approves deployment; three frozen cases are not a broad quality claim.

Both pipelines compose the same small prompt blocks at compile time:

| Block | Responsibility |
|---|---|
| `review-method.md` | Behavior/causality, permissions, lifecycle/failure paths, and contracts/consumers; investigate only applicable questions, with no findings quota |
| `finding-evidence.md` | Trigger, introduced change, evidence, impact, counterexamples and a concrete action; distinguish absent evidence from proven absence |
| `comment-style.md` | Concise Chinese fields with visible conditions, impact, code evidence and a minimal fix direction |
| Stage and protocol files | Define each pass's task and retain the existing tagged-Markdown or JSON wire format |

Changing a shared block changes the composed prompt included in the review input
identity, so results from the old prompt are not reused. Model selection and
publication thresholds stay independent of review depth.

Both review pipelines require a final global pass, including single-shard and
zero-candidate reviews. The global pass returns the complete final result and an
explicit disposition for every prior finding/observation; omitted candidates,
invalid result references or a missing completion receipt fail validation. A
single bounded format repair is allowed. Failed global review never publishes
unreviewed findings as confirmed inline defects.
Global completion also requires recorded investigation evidence. When the response
already decodes and only its receipt is invalid, repair may change only the
completion flag and candidate dispositions; the program preserves all original
findings, observations and evidence instead of trusting a repair to reproduce them.

`max_review_passes_per_pr` includes the global pass (minimum 2); in coverage-first
mode it also includes orientation when the budget is at least 3. At budget 8 the
plan is orientation + up to 6 file passes + global, even when all 6 file passes
are used. Larger PRs need a larger budget; exhaustion remains explicitly partial.
Files start pending and only a successful file-stage declaration earns reviewed
coverage. Orientation/global reads never silently upgrade that coverage.

Coverage-first stage caches bind base/head, configuration, model identity, prompt
and input context. Old unbound records remain on disk but are not reused. Global
candidate dispositions and file coverage are persisted and the program adds a
review receipt to the GitHub overview.

Inline comments show the issue, impact, evidence and suggested action directly;
only supplementary context is folded. Unconfirmed advice is visibly marked.
The final-report prompt avoids mandatory merge verdicts and repeated sections.
The fallback report preserves saved evidence and missing-validation warnings;
publication receipts identify which findings actually became inline comments.
Session/trigger metadata is available in a fold below the result.

Re-render a saved result without running a model or contacting GitHub:

```bash
cargo run --example render_review -- path/to/result.json > preview.md
```

Presentation uses GitHub-supported Markdown: block evidence starts separately from
its label, populated detail groups include counts, and separate findings retain
their file/line and have visual dividers. Plain titles and table cells are escaped;
code paths with backticks use a matching longer delimiter. Usage tables use four
columns with line breaks inside cells so narrower comment panes stay readable.
No custom CSS or external badges are emitted in GitHub comments.

This changes presentation only; it does not repair or revalidate historical findings.

## Reliable comment receipt

Only open PR conversation comments are eligible. Every entry point checks the
canonical GitHub comment author, exact `@whatevertogo` mention, PR ownership and
open state. Trusted authors may trigger in any accessible repository; all authors
may trigger in `mention_repos`. Missing/null `mention_repos` inherits `repos`, while
an explicit empty list grants no repository-wide comment permission. AstrBot is
not a priority repository. New-PR automatic reviews still use only `repos`.
Agent-marked replies are ignored; a human mentioning their own account is allowed.

Independent discovery sources use no model calls:

- Priority repositories: direct comment reads every 60 seconds, complete pagination
  ordered by update time and a 10-minute overlap. The cursor advances only after
  successful receipt of all candidates.
- Trusted users: all available activity pages every 60 seconds, or the longer
  `X-Poll-Interval`, with per-page ETags (conditional response caching). Event order
  is not assumed. [GitHub activity](https://docs.github.com/en/rest/activity/events)
  can lag 30 seconds to 6 hours and exposes only 30 days / 300 events; other users'
  private activity can be invisible. Window gaps and API errors appear in status.
- Global mention search: paginated every 120 seconds, with visible warnings for
  incomplete results or GitHub's 1,000-result ceiling. The legacy
  `mention_search_limit` field remains loadable but no longer truncates this scan.

Each new source initially looks back 24 hours. Search retains this initial cutoff
so delayed indexing can still recover older candidates. Sources have separate
locks, checkpoints and backoff; a broken search cannot block direct receipt.

```bash
astrcode-pr-review-agent enqueue --comment-url 'https://github.com/OWNER/REPO/pull/123#issuecomment-456' --dry-run
astrcode-pr-review-agent enqueue --comment-url 'https://github.com/OWNER/REPO/pull/123#issuecomment-456'
astrcode-pr-review-agent status --comment-url 'https://github.com/OWNER/REPO/pull/123#issuecomment-456'
astrcode-pr-review-agent status
```

The link bypasses discovery indexes, never authorization. `--dry-run` does not
write files, react, or invoke a model. Receipt returns `queued`, `already_pending`,
`running`, `already_processed`, or a rejection/failure reason. Ordinary requests
such as explaining test failures retain their original text and conversation route.
The eyes reaction means **durably received**, not model started; a reaction failure
does not cancel or repeat the task. A processed comment is never rerun on edit.

`mention-inbox/` contains immutable atomic receipts. Only the executor writes
`state.json`, saving a pending task before deleting its receipt. Pending tasks are
consumed directly after restart and revalidated before execution; deleted comments,
removed mentions, revoked permission and closed PRs are recorded as aborted.
`mention-retries/` records validation backoff; `mention-discovery/` records per-source
success, errors, polling deadlines and upstream limitations. Corrupt review state
stops processing instead of silently resetting the deduplication ledger.

Webhook delivery envelopes are atomically saved in `webhook-inbox/`; the same live
comment checks apply across repositories. Legacy JSONL spools, including previously
claimed files, are migrated without discarding pending records. `discover` runs one
due discovery pass for diagnostics; `poll` performs discovery and one executor pass.

Before deployment, back up the binary, configuration and persistent data, check for
active tasks, then atomically replace the binary and reload extensions. Preserve
`coverage_first` and current host/model settings when deploying only trigger fixes.
For rollback, stop new discovery by unloading this worker, restore the old binary
and configuration, and reload. **Keep the newest state, inboxes and reply receipts**;
never restore the old state snapshot. The old worker cannot consume new inbox files:
retain them for replay by the fixed worker, and check status before manual recovery.

## Isolated single-run review

Run on the same machine as AstrCodey, using its existing model configuration:

```bash
astrcode-pr-review-agent review --repo OWNER/REPO --pr 123 --output-dir /absolute/path/run
```

This reads the installed configuration, but keeps checkout caches, stage results,
and review-agent state under the output directory. It does not start a poller,
restart AstrCodey, or publish to GitHub. A run directory is locked against concurrent
use. Model settings, base/head revisions, applicable instructions and prompts are
part of the cache identity; changed inputs invalidate stage reuse.

- `--prepare-only` freezes a `snapshot.json` including immutable base/head, code
  patches, path instructions and deterministic check receipts.
- `--snapshot PATH` reviews that frozen input, including closed historical PRs. Publication still requires the current base/head to match exactly; merged or closed PRs receive an explicit lifecycle note.
- `--head FULL_SHA` prepares a historical PR commit, deriving its merge base and
  immutable file manifest. The SHA must belong to that PR. Current descriptions
  are omitted because they may reveal later fixes. Historical results still
  cannot publish unless they match the current PR base/head.
- `--pipeline baseline` evaluates the original coverage-first analysis and final
  model report without publishing. Existing review answers are excluded from the
  collected snapshot; audit tool logs for accidental answer access during evaluation.
- `--publish` explicitly publishes the result to the requested PR. Both base
  and head must still match. Reusing the same run directory replays successful
  stages and reconciles GitHub markers before posting missing comments.

Artifacts are `result.json` (`ReviewRunResult`, schema version 4), `report.md`,
`stages.json`, prompts/responses, and archived session logs. Each stage receipt
includes its session, input identity, completion/failure and actual usage.
Failed/retried attempts remain accounted for. Provider usage, estimates, missing
usage, and unknown cache accounting are distinguished; reasoning output and cache
subsets are never added to totals twice. Dollar cost is not inferred from token
counts alone.

Older result records are revalidated from compatible cached stage outputs; their
rendered/placement decisions are not treated as current validation. Saved parse
failures can be recovered after a decoder update without another model request,
preserving their original usage and error. Original priorities and full evidence
survive summary-only placement. Global verification reconciles all shard
observations, including contradictory or superseded claims, before publication.

Large patches are split at hunk boundaries. Single hunks larger than the configured
budget, absent textual diffs, exhausted pass budgets and failed checks are reported
as incomplete. A global verification pass is reserved for multi-shard reviews or
candidate findings. Missing inline anchors never get moved to nearby lines.

Publication uses one owned summary comment plus a batch COMMENT review. It never
approves or requests changes. After ambiguous POST failures, GitHub is queried for
owned finding markers before an explicit retry. Local artifacts preserve the full
result even if a GitHub payload is too large or publication fails. Prompts direct
model tools to read-only investigation; this is not an OS sandbox.

For the fixed four-sample paired campaign:

```bash
python3 scripts/compare_reviews.py --binary /absolute/path/astrcode-pr-review-agent --root /absolute/path/evaluation
```

The campaign runs sequentially, alternates baseline/optimized order, and waits for
resident review sessions to become idle. It never publishes. Review findings must
be adjudicated against source before interpreting counts as precision or recall.

## Requirements

- Astrcodey `>= 0.5.1` (`s5r` 3.0 worker runtime, `daemon.lock` + `endpoint.json` discovery, Event Format v3).
- `gh` authenticated as the GitHub account that should publish reviews.
- Network access to GitHub and to the local Astrcode server.
- A working Rust toolchain (`rustc >= 1.89`, Rust 2024 edition) for building from source.

## Memory Layout

```text
~/.astrcode/
  config.toml                  # [extensions.astrcode-pr-review-agent]
  pr-review-agent/
    config.json                # optional legacy read-only fallback
    state.json
    run.lock
    memory/
      runs.jsonl
      repos/
        owner__repo/
          index.md
          pr-123.md
    worktrees/
```

Memory records session IDs, reviewed ranges, posted finding fingerprints,
summary observations, and final review URLs.

Repository checkout keeps one shared bare repo cache per configured GitHub repo,
fetches only the PR and its base branch, then creates lightweight PR worktrees
from that cache. Checkout commands retry transient failures up to three times
and have a 600-second timeout by default. Set
`ASTRCODE_PR_REVIEW_AGENT_CHECKOUT_COMMAND_TIMEOUT_SECONDS` to at least 30 to
override that timeout for unusual networks.

Deterministic Rust verification targets only crates containing changed Rust
files by default. Cargo manifest/lock/toolchain changes, changes spanning more
than four crates, or an explicit full-test trigger expand verification to the workspace.
The review passes still inspect cross-crate consumers independently of this
build scope; a passing targeted check is evidence, not proof that the whole PR
is correct.

## Development

```bash
cargo fmt
cargo test
cargo check
```

The crate depends on `astrcode-extension-sdk` from the Astrcodey repository.

Both review pipelines load the root review policy from the frozen base commit. A nonempty regular `REVIEW.md` takes precedence over `review.md`. Changes to the policy apply after they reach the base branch.
