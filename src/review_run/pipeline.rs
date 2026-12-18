use std::{collections::BTreeSet, fs, path::Path, time::Duration};

use anyhow::Result;
use futures_util::future::join_all;
use serde_json::{Value, json};

use super::*;

pub(super) const PROMPT_VERSION: &str = concat!(
    include_str!("../../prompts/quality-review.md"),
    "\n",
    include_str!("../../prompts/review-method.md"),
    "\n",
    include_str!("../../prompts/finding-evidence.md"),
    "\n",
    include_str!("../../prompts/comment-style.md"),
);

pub(super) const EVALUATION_RULES: &str = "评测约束：只审查冻结的 base/head 和工作树。不得读取该 PR \
    的评论、review、自动审查报告、当前描述或比冻结 head 更新的代码，这些可能泄露后续答案。使用下方冻结描述和已提供的检查记录。\
    其他必要调查限于固定版本的只读代码证据。";

pub(super) fn shared_pr_prefix(
    snapshot: &ReviewSnapshot,
    worktree: &Path,
    history: &str,
) -> String {
    let mut prefix = format!(
        "{PROMPT_VERSION}\n\nPR: {}\nDescription:\n{}\nBase: {}\nHead: {}\n工作树: {}\n已有验证:\n{}\n{}",
        snapshot.pr.title,
        snapshot.pr.body.as_deref().unwrap_or(""),
        snapshot.base_sha,
        snapshot.pr.head_ref_oid,
        worktree.display(),
        format_verification_items(&snapshot.checks),
        history_block(history),
    );
    if !snapshot.request.is_empty() {
        prefix.push_str(&format!("本次审查要求：{}\n", snapshot.request));
    }
    prefix
}

fn shard_instructions(snapshot: &ReviewSnapshot, shard: &ReviewShard) -> String {
    shard
        .files
        .iter()
        .filter_map(|file| snapshot.instructions.get(&file.path))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn build_file_shard_prompt(
    shared_prefix: &str,
    snapshot: &ReviewSnapshot,
    shard: &ReviewShard,
    prior_conclusions: &Value,
) -> String {
    let instructions = shard_instructions(snapshot, shard);
    let patches = shard
        .files
        .iter()
        .map(|file| file.annotated_patch.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "{shared_prefix}\n适用仓库规则:\n{instructions}\n先前分片的结构化结论（用于定位和复用背景，最终问题仍须复核）:\n{prior_conclusions}\n本轮文件（只检查这些变更，可读取相关消费者）:\n{patches}"
    )
}

pub(super) fn build_single_shard_global_prompt(
    shared_prefix: &str,
    snapshot: &ReviewSnapshot,
    shard: &ReviewShard,
    incomplete: &BTreeSet<String>,
) -> String {
    let instructions = shard_instructions(snapshot, shard);
    let patches = shard
        .files
        .iter()
        .map(|file| file.annotated_patch.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "{shared_prefix}\n适用仓库规则:\n{instructions}\n这是单分片完整审查与最终全局复核合一阶段。本 PR 全部可审查 diff 均在下方分片中：逐项检查全部分片变更并读取固定版本中的调用方、跨文件契约与失败路径，直接完成候选验证与去重；只有经源码核实成立的问题放入 confirmed_findings。若记忆包含上轮意见、相关 PR 或历史设计决定，先用当前固定版本核实是否仍然成立；未核实只标为线索。files_reviewed 填入本分片已完整检查全部变更的精确相对路径（无括注或说明）。summary 用一句话说明本次结论和仍需处理的点。\n未完整检查:\n{incomplete:?}\n本轮全部变更文件:\n{patches}\n{}\n必须逐条处置的候选：[]",
        review_global::CONTRACT
    )
}

pub(super) fn build_global_adjudication_prompt(
    shared_prefix: &str,
    snapshot: &ReviewSnapshot,
    incomplete: &BTreeSet<String>,
    candidates_context: &Value,
    candidate_list: &[Value],
) -> Result<String> {
    let instructions = snapshot
        .instructions
        .values()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    Ok(format!(
        "{shared_prefix}\n适用仓库规则:\n{instructions}\n这是最终全局复核阶段。逐条验证候选的触发条件、影响、调用方约束、反例及本次 diff 因果关系；删除不成立或重复的问题。检查跨文件契约及调用者，可读取固定版本代码。返回完整的最终发现集合（不是增量）；只有实际复核成立的问题放 confirmed_findings。同时核对观察与剩余风险：删除已被反证、与最终结论冲突或重复的条目，其余保留完整证据和影响。返回最终 observations 与 residual_risk，不会自动追加分片旧观察。无证据的猜测不得升级。\n\n若记忆或调查记录包含上轮意见、相关 PR 或历史设计决定，先用当前固定版本核实是否仍然成立；在 summary 或相关发现的 project_context 中说明已修复、仍有效或尚未核实，未核实只标为线索。合并、resolved、点赞或作者回复不证明问题已修复。summary 用一句话说明本次结论和仍需处理的点，不写内部流程或候选计数。\n文件清单:\n{}\n未完整检查:\n{incomplete:?}\n候选:\n{candidates_context}\n{}\n必须逐条处置的候选：{}",
        short_context_for_global_pass(&snapshot.context),
        review_global::CONTRACT,
        serde_json::to_string(candidate_list)?
    ))
}

pub(super) fn single_shard_fast_path_eligible(
    shards: &[ReviewShard],
    file_limit: usize,
    has_migration_context: bool,
) -> bool {
    !has_migration_context && file_limit >= 1 && shards.len() == 1
}

pub(super) async fn analyze(
    options: &Options,
    config: &Config,
    snapshot: &ReviewSnapshot,
    host: &HostClient,
    model: Value,
    input_key: String,
    history: &str,
) -> Result<ReviewRunResult> {
    let worktree = checkout_pr(config, &snapshot.repo, &snapshot.pr)?;
    context::pin_base(
        &worktree,
        &snapshot.pr.base_ref_name,
        &snapshot.base_sha,
        options.pin_remote_base,
    )?;
    let actual = run_command("git", &["rev-parse", "HEAD"], Some(&worktree))?;
    anyhow::ensure!(
        actual.trim() == snapshot.pr.head_ref_oid,
        "checkout is not the frozen head"
    );
    let receipts_path = options.output.join("stages.json");
    let mut stages: Vec<StageReceipt> = if receipts_path.exists() {
        read(&receipts_path)?
    } else {
        Vec::new()
    };
    let mut migration_context = None;
    let previous_result = options.output.join("result.json");
    if previous_result.exists() {
        let previous: ReviewRunResult = read(&previous_result)?;
        usage::restore_run_keys(
            &mut stages,
            &previous.stages,
            &previous.input_key,
            &input_key,
        );
        if previous.input_key == input_key && previous.schema_version < RESULT_SCHEMA_VERSION {
            migration_context = previous
                .stages
                .iter()
                .rev()
                .find(|stage| stage.label == "global" && stage.status == "complete")
                .and_then(|stage| stage.output.clone());
        }
    }
    let mut retryable_failures = false;
    let review = if options.baseline {
        baseline(
            options,
            config,
            snapshot,
            host,
            &worktree,
            &input_key,
            &mut stages,
        )
        .await?
    } else {
        retire_stale_running_stages(host, &mut stages, &receipts_path).await?;
        let (shards, mut incomplete) = context::shards(config, &snapshot.context);
        let maximum = config.max_review_passes_per_pr;
        review_global::file_budget(maximum)?;
        let file_limit = maximum.saturating_sub(1);
        let shared_prefix = shared_pr_prefix(snapshot, &worktree, history);

        let (mut output, adjudicated) =
            if single_shard_fast_path_eligible(&shards, file_limit, migration_context.is_some()) {
                let shard = &shards[0];
                let prompt =
                    build_single_shard_global_prompt(&shared_prefix, snapshot, shard, &incomplete);
                let empty_candidates: [Value; 0] = [];
                match pass(
                    options,
                    config,
                    host,
                    &model,
                    &worktree,
                    &input_key,
                    "global",
                    &prompt,
                    &mut stages,
                    Some(&empty_candidates),
                )
                .await
                {
                    Ok((mut final_output, receipt_index)) => {
                        verify_and_repair_shard_coverage(
                            options,
                            config,
                            host,
                            &model,
                            &worktree,
                            &input_key,
                            shard,
                            "global",
                            receipt_index,
                            &mut final_output,
                            &mut stages,
                            &mut incomplete,
                            &mut retryable_failures,
                            &receipts_path,
                        )
                        .await?;
                        (final_output, true)
                    }
                    Err(error) => {
                        retryable_failures = true;
                        if fatal(&error) {
                            return Err(error);
                        }
                        let mut fallback = ReviewBotOutput::default();
                        fallback
                            .residual_risk
                            .push(format!("单分片全局审查失败：{error:#}"));
                        incomplete.extend(shard.files.iter().map(|file| file.path.clone()));
                        (fallback, false)
                    }
                }
            } else {
                let mut outputs = Vec::new();
                let wave_width = config.max_concurrent_shards.max(1);
                let scheduled_shards: Vec<&ReviewShard> = shards.iter().take(file_limit).collect();

                for wave in scheduled_shards.chunks(wave_width) {
                    let prior = context::prior_conclusions(&outputs);
                    let wave_outcomes = run_shard_wave(
                        options,
                        config,
                        snapshot,
                        host,
                        &model,
                        &worktree,
                        &input_key,
                        &shared_prefix,
                        &prior,
                        wave,
                        &mut stages,
                        &receipts_path,
                    )
                    .await?;

                    for (shard, label, outcome) in wave_outcomes {
                        match outcome {
                            Ok((mut shard_output, receipt_index)) => {
                                verify_and_repair_shard_coverage(
                                    options,
                                    config,
                                    host,
                                    &model,
                                    &worktree,
                                    &input_key,
                                    shard,
                                    &label,
                                    receipt_index,
                                    &mut shard_output,
                                    &mut stages,
                                    &mut incomplete,
                                    &mut retryable_failures,
                                    &receipts_path,
                                )
                                .await?;
                                outputs.push(shard_output);
                            }
                            Err(error) => {
                                retryable_failures = true;
                                incomplete.extend(shard.files.iter().map(|file| file.path.clone()));
                                if fatal(&error) {
                                    return Err(error);
                                }
                            }
                        }
                    }
                }

                for shard in shards.iter().skip(file_limit) {
                    incomplete.extend(shard.files.iter().map(|file| file.path.clone()));
                }

                let mut merged = merge_review_outputs(&outputs);
                if let Some(previous) = migration_context {
                    merged = merge_review_outputs(&[merged, previous]);
                }
                let candidate_list = review_global::candidates(&merged);
                let candidates_ctx = context::adjudication_context(&merged, &outputs);
                let global_prompt = build_global_adjudication_prompt(
                    &shared_prefix,
                    snapshot,
                    &incomplete,
                    &candidates_ctx,
                    &candidate_list,
                )?;
                match pass(
                    options,
                    config,
                    host,
                    &model,
                    &worktree,
                    &input_key,
                    "global",
                    &global_prompt,
                    &mut stages,
                    Some(&candidate_list),
                )
                .await
                {
                    Ok((final_output, _)) => (final_output, true),
                    Err(error) => {
                        retryable_failures = true;
                        if fatal(&error) {
                            return Err(error);
                        }
                        merged
                            .residual_risk
                            .push(format!("全局复核失败：{error:#}"));
                        incomplete.extend(
                            snapshot
                                .context
                                .files
                                .iter()
                                .filter(|f| f.kind != ReviewFileKind::Generated)
                                .map(|f| f.path.clone()),
                        );
                        (merged, false)
                    }
                }
            };

        if !adjudicated {
            output
                .advisory_findings
                .append(&mut output.confirmed_findings);
        }
        output.verification = snapshot.checks.clone();
        let mut review = validation::validate(config, &output, &snapshot.context);
        let mut coverage = ReviewCoverage::default();
        for file in &snapshot.context.files {
            let (status, reason) = if incomplete.contains(&file.path) {
                (
                    CoverageStatus::Failed,
                    "未完整审查：阶段失败、缺少 patch 或达到预算",
                )
            } else if file.kind == ReviewFileKind::Generated {
                (CoverageStatus::SkippedGenerated, "生成物未逐行审查")
            } else {
                (CoverageStatus::Reviewed, "全部分片已审查")
            };
            coverage.entries.insert(
                file.path.clone(),
                CoverageEntry {
                    path: file.path.clone(),
                    status,
                    reason: reason.into(),
                },
            );
        }
        review
            .residual_risk
            .extend(incomplete.iter().map(|path| format!("未完整审查：{path}")));
        review.coverage = Some(coverage);
        review
    };

    let status = if !review.global_review_complete
        || retryable_failures
        || review.coverage.as_ref().is_some_and(|coverage| {
            coverage.entries.values().any(|entry| {
                !matches!(
                    entry.status,
                    CoverageStatus::Reviewed | CoverageStatus::SkippedGenerated
                )
            })
        })
        || review
            .verification
            .iter()
            .any(|check| check.status.as_deref() != Some("passed"))
    {
        "partial"
    } else {
        "complete"
    };
    save(&receipts_path, &stages)?;
    stages.retain(|stage| stage.run_key == input_key);
    Ok(ReviewRunResult {
        schema_version: RESULT_SCHEMA_VERSION,
        input_key,
        repo: snapshot.repo.clone(),
        pr_number: snapshot.pr.number,
        base_sha: snapshot.base_sha.clone(),
        head_sha: snapshot.pr.head_ref_oid.clone(),
        model,
        pipeline: if options.baseline {
            "baseline"
        } else {
            "quality_first"
        }
        .into(),
        status: status.into(),
        retryable_failures,
        review,
        stages,
        publication: github::PublicationReceipt::default(),
    })
}

#[allow(clippy::too_many_arguments)]
async fn verify_and_repair_shard_coverage(
    options: &Options,
    config: &Config,
    host: &HostClient,
    model: &Value,
    worktree: &Path,
    input_key: &str,
    shard: &ReviewShard,
    label: &str,
    receipt_index: usize,
    output: &mut ReviewBotOutput,
    stages: &mut Vec<StageReceipt>,
    incomplete: &mut BTreeSet<String>,
    retryable_failures: &mut bool,
    receipts_path: &Path,
) -> Result<()> {
    let paths: Vec<_> = shard.files.iter().map(|file| file.path.clone()).collect();
    let original = fs::read_to_string(options.output.join(format!("{label}-response.txt")));
    if coverage_has_decorated_paths(&paths, output)
        && config.json_repair_attempts > 0
        && original
            .as_ref()
            .is_ok_and(|text| parse_review_bot_output(text).is_ok())
    {
        let scope: Vec<_> = shard
            .files
            .iter()
            .map(|file| {
                json!({
                    "path": file.path,
                    "hunks": file
                        .annotated_patch
                        .lines()
                        .filter(|line| line.starts_with("@@ "))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let prompt = format!(
            "只修复审查输出的 files_reviewed 路径格式，不重新调查代码、不调用工具、不生成发现。已审范围指本分片提供的全部 diff \
             变更，不要求阅读整个文件；对照下方 hunk 区间，原声明的已读区间覆盖全部本片变更即可。只检查了部分变更则不能补报完整覆盖。\
             根据原声明，将确实已审的本分片路径原样填入 files_reviewed，路径不能带括注、行号或说明。不确定或明确未审完整的路径不要加入。\
             仅返回 JSON：{{\"files_reviewed\":[...]}}。\n本分片精确路径及变更区间：{}\n原声明：{}\n原结论：{}\n剩余风险：{}",
            json!(scope),
            json!(output.files_reviewed),
            json!(output.summary),
            json!(output.residual_risk)
        );
        let mut repair_config = config.clone();
        repair_config.json_repair_attempts = 0;
        match pass(
            options,
            &repair_config,
            host,
            model,
            worktree,
            input_key,
            &format!("{label}-coverage-format"),
            &prompt,
            stages,
            None,
        )
        .await
        {
            Ok((repaired, _)) => output.files_reviewed = repaired.files_reviewed,
            Err(error) if fatal(&error) => return Err(error),
            Err(_) => {}
        }
    }

    let mut omitted = Vec::new();
    for file in &shard.files {
        if !output.files_reviewed.contains(&file.path) {
            incomplete.insert(file.path.clone());
            omitted.push(file.path.clone());
        }
    }
    if !omitted.is_empty() {
        *retryable_failures = true;
        stages[receipt_index].status = "failed".into();
        stages[receipt_index].error = Some(format!(
            "files omitted from files_reviewed: {}",
            omitted.join(", ")
        ));
        save(receipts_path, stages)?;
    }
    Ok(())
}

enum WaveSlotPlan {
    Cached(ReviewBotOutput, usize),
    Execute {
        receipt_index: usize,
        session_id: String,
        started_at: u64,
        prompt: String,
    },
}

#[allow(clippy::too_many_arguments)]
async fn run_shard_wave<'a>(
    options: &Options,
    config: &Config,
    snapshot: &ReviewSnapshot,
    host: &HostClient,
    model: &Value,
    worktree: &Path,
    run_key: &str,
    shared_prefix: &str,
    prior: &Value,
    wave: &[&'a ReviewShard],
    stages: &mut Vec<StageReceipt>,
    receipts_path: &Path,
) -> Result<Vec<(&'a ReviewShard, String, Result<(ReviewBotOutput, usize)>)>> {
    anyhow::ensure!(
        &model_identity(host).await? == model,
        "model configuration changed during review"
    );

    let mut plans = Vec::with_capacity(wave.len());
    let mut dirty_stages = false;

    for &shard in wave {
        let label = format!("file-{:03}", shard.index);
        let mut prompt = build_file_shard_prompt(shared_prefix, snapshot, shard, prior);
        if let Some(frozen) = context::frozen_file_prompt(&options.output, stages, run_key, &label)
        {
            prompt = frozen;
        }
        let key = digest(format!("{run_key}\n{label}\n{prompt}"));

        if let Some((index, previous)) = stages
            .iter_mut()
            .enumerate()
            .rev()
            .find(|(_, stage)| stage.input_key == key && stage.status == "complete")
            && let Some(output) = &previous.output
        {
            previous.run_key = run_key.to_owned();
            plans.push((shard, label, WaveSlotPlan::Cached(output.clone(), index)));
            continue;
        }

        if let Some((index, previous)) = stages
            .iter_mut()
            .enumerate()
            .rev()
            .find(|(_, stage)| stage.label == label)
            && let Some(output) =
                context::recover_format_response(&options.output, previous, run_key, &prompt)
        {
            let session = previous.session_id.clone();
            save(receipts_path, stages)?;
            archive_session(options, host, &session).await?;
            plans.push((shard, label, WaveSlotPlan::Cached(output, index)));
            continue;
        }

        let session_id = host.create_session(worktree).await?;
        let started_at = now_epoch();
        stages.push(StageReceipt {
            label: label.clone(),
            run_key: run_key.into(),
            input_key: key,
            session_id: session_id.clone(),
            started_at,
            elapsed_seconds: 0,
            status: "running".into(),
            error: None,
            recovered_format_error: None,
            usage: usage::Usage::default(),
            output: None,
        });
        let receipt_index = stages.len() - 1;
        fs::write(options.output.join(format!("{label}-prompt.md")), &prompt)?;
        eprintln!("review stage {label}: session={session_id}");
        dirty_stages = true;
        plans.push((
            shard,
            label,
            WaveSlotPlan::Execute {
                receipt_index,
                session_id,
                started_at,
                prompt,
            },
        ));
    }

    if dirty_stages {
        save(receipts_path, stages)?;
    }

    // Run all uncached shard sessions in this wave concurrently without holding mutable state.
    let mut execution_futures = Vec::new();
    for (_, label, plan) in &plans {
        if let WaveSlotPlan::Execute {
            session_id, prompt, ..
        } = plan
        {
            let label = label.clone();
            let session_id = session_id.clone();
            let prompt = prompt.clone();
            execution_futures.push(async move {
                execute_stage_turn(
                    options,
                    config,
                    host,
                    model,
                    &label,
                    &session_id,
                    &prompt,
                    None,
                )
                .await
            });
        }
    }

    let mut executed_outcomes = join_all(execution_futures).await.into_iter();
    let mut results = Vec::with_capacity(plans.len());

    for (shard, label, plan) in plans {
        match plan {
            WaveSlotPlan::Cached(output, index) => {
                results.push((shard, label, Ok((output, index))));
            }
            WaveSlotPlan::Execute {
                receipt_index,
                session_id,
                started_at,
                ..
            } => {
                let outcome = executed_outcomes
                    .next()
                    .unwrap_or_else(|| Err(anyhow::anyhow!("missing concurrent shard result")));
                if outcome.is_err() {
                    let _ = host.abort_session(&session_id).await;
                }
                stages[receipt_index].elapsed_seconds = now_epoch().saturating_sub(started_at);
                stages[receipt_index].usage = usage::collect(&session_id)?;
                match &outcome {
                    Ok(output) => {
                        stages[receipt_index].status = "complete".into();
                        stages[receipt_index].output = Some(output.clone());
                    }
                    Err(error) => {
                        stages[receipt_index].status = "failed".into();
                        stages[receipt_index].error = Some(format!("{error:#}"));
                    }
                }
                save(receipts_path, stages)?;
                archive_session(options, host, &session_id).await?;
                results.push((shard, label, outcome.map(|output| (output, receipt_index))));
            }
        }
    }

    Ok(results)
}

#[allow(clippy::too_many_arguments)]
async fn execute_stage_turn(
    options: &Options,
    config: &Config,
    host: &HostClient,
    model: &Value,
    label: &str,
    session: &str,
    prompt: &str,
    candidates: Option<&[Value]>,
) -> Result<ReviewBotOutput> {
    let response = host
        .submit_prompt_and_wait(
            session,
            prompt,
            Duration::from_secs(config.review_timeout_seconds),
        )
        .await?;
    fs::write(
        options.output.join(format!("{label}-response.txt")),
        &response,
    )?;
    let output =
        parse_or_repair_checked_output(config, host, session, &response, candidates).await?;
    anyhow::ensure!(
        &model_identity(host).await? == model,
        "model configuration changed during review"
    );
    Ok(output)
}

async fn retire_stale_running_stages(
    host: &HostClient,
    stages: &mut Vec<StageReceipt>,
    receipts_path: &Path,
) -> Result<()> {
    let mut changed = false;
    for previous in stages.iter_mut().filter(|stage| stage.status == "running") {
        host.abort_session(&previous.session_id).await?;
        previous.usage = usage::collect(&previous.session_id)?;
        previous.elapsed_seconds = now_epoch().saturating_sub(previous.started_at);
        previous.status = "aborted".into();
        previous.error = Some("previous process stopped before recording stage completion".into());
        changed = true;
    }
    if changed {
        save(receipts_path, stages)?;
    }
    Ok(())
}

pub(super) fn history_block(history: &str) -> String {
    if history.trim().is_empty() {
        "相关审查记忆：本次未找到。\n".into()
    } else {
        format!(
            "相关审查记忆（只作线索；先用当前固定版本核实，未核实的历史不作为发现。若包含上轮意见或相关 PR，先核对当前代码；未复核不等于已修复，合并、resolved 或点赞不代替证据）：\n{}\n",
            history.trim()
        )
    }
}

fn fatal(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}").to_lowercase();
    text.contains("401")
        || text.contains("403")
        || text.contains("invalid api key")
        || text.contains("model configuration changed")
}

#[allow(clippy::too_many_arguments)]
async fn pass(
    options: &Options,
    config: &Config,
    host: &HostClient,
    model: &Value,
    worktree: &Path,
    run_key: &str,
    label: &str,
    prompt: &str,
    stages: &mut Vec<StageReceipt>,
    candidates: Option<&[Value]>,
) -> Result<(ReviewBotOutput, usize)> {
    anyhow::ensure!(
        &model_identity(host).await? == model,
        "model configuration changed during review"
    );
    let key = digest(format!("{run_key}\n{label}\n{prompt}"));
    if let Some((index, previous)) = stages
        .iter_mut()
        .enumerate()
        .rev()
        .find(|(_, stage)| stage.input_key == key && stage.status == "complete")
        && let Some(output) = &previous.output
    {
        if candidates.is_none_or(|items| review_global::validate(output, items).is_ok()) {
            previous.run_key = run_key.to_owned();
            return Ok((output.clone(), index));
        }
        previous.status = "failed".into();
        previous.error = Some("cached global review failed candidate accounting".into());
    }

    if let Some((index, previous)) = stages
        .iter_mut()
        .enumerate()
        .rev()
        .find(|(_, stage)| stage.label == label)
        && let Some(output) = candidates
            .is_none()
            .then(|| context::recover_format_response(&options.output, previous, run_key, prompt))
            .flatten()
    {
        let session = previous.session_id.clone();
        save(&options.output.join("stages.json"), stages)?;
        archive_session(options, host, &session).await?;
        return Ok((output, index));
    }

    let receipts_path = options.output.join("stages.json");
    retire_stale_running_stages(host, stages, &receipts_path).await?;

    let session = host.create_session(worktree).await?;
    let started_at = now_epoch();
    let mut receipt = StageReceipt {
        label: label.into(),
        run_key: run_key.into(),
        input_key: key,
        session_id: session.clone(),
        started_at,
        elapsed_seconds: 0,
        status: "running".into(),
        error: None,
        recovered_format_error: None,
        usage: usage::Usage::default(),
        output: None,
    };
    stages.push(receipt.clone());
    let index = stages.len() - 1;
    save(&receipts_path, stages)?;
    fs::write(options.output.join(format!("{label}-prompt.md")), prompt)?;
    eprintln!("review stage {label}: session={session}");

    let outcome = execute_stage_turn(
        options, config, host, model, label, &session, prompt, candidates,
    )
    .await;
    if outcome.is_err() {
        let _ = host.abort_session(&session).await;
    }
    receipt.elapsed_seconds = now_epoch().saturating_sub(started_at);
    receipt.usage = usage::collect(&session)?;
    match &outcome {
        Ok(output) => {
            receipt.status = "complete".into();
            receipt.output = Some(output.clone());
        }
        Err(error) => {
            receipt.status = "failed".into();
            receipt.error = Some(format!("{error:#}"));
        }
    }
    stages[index] = receipt;
    save(&receipts_path, stages)?;
    archive_session(options, host, &session).await?;
    outcome.map(|output| (output, index))
}

async fn archive_session(options: &Options, host: &HostClient, session: &str) -> Result<()> {
    if let Some(path) = usage::session_log(session)? {
        let directory = options.output.join("sessions");
        fs::create_dir_all(&directory)?;
        fs::copy(path, directory.join(format!("{session}.jsonl")))?;
        host.delete_session(session).await?;
    }
    Ok(())
}

async fn baseline(
    options: &Options,
    config: &Config,
    snapshot: &ReviewSnapshot,
    host: &HostClient,
    worktree: &Path,
    key: &str,
    stages: &mut Vec<StageReceipt>,
) -> Result<ValidatedReview> {
    let session = host.create_session(worktree).await?;
    let started_at = now_epoch();
    stages.push(StageReceipt {
        label: "baseline-all-passes".into(),
        run_key: key.into(),
        input_key: key.into(),
        session_id: session.clone(),
        started_at,
        elapsed_seconds: 0,
        status: "running".into(),
        error: None,
        recovered_format_error: None,
        usage: usage::Usage::default(),
        output: None,
    });
    let index = stages.len() - 1;
    save(&options.output.join("stages.json"), stages)?;
    let mut original = config.clone();
    original.deterministic_checks_enabled = false;
    let trigger = context::trigger(snapshot);
    let paths = PromptMemoryPaths {
        repo_index: options.output.join("memory/index.md"),
        pr_memory: options.output.join("memory/pr.md"),
        runs_log: options.output.join("memory/runs.jsonl"),
    };
    let memory = format!(
        "{EVALUATION_RULES}\n\n冻结描述：{}\n基准 SHA：{}\nHead SHA：{}",
        snapshot.pr.body.as_deref().unwrap_or(""),
        snapshot.base_sha,
        snapshot.pr.head_ref_oid
    );
    let initial_model = model_identity(host).await?;
    let outcome = async {
        let mut review = run_coverage_first_review(
            &original,
            host,
            &session,
            &trigger,
            worktree,
            &memory,
            &paths,
            false,
            &snapshot.context,
            Some(&snapshot.checks),
        )
        .await?;
        review.verification = snapshot.checks.clone();
        let published = PublishedReview {
            url: None,
            inline_review_url: None,
            inline_review_id: None,
            summary_body: String::new(),
            inline_comments_posted: 0,
            unplaced_findings_count: review.unplaced_findings.len(),
            highest_risk: None,
            verification: review.verification.clone(),
            posted_findings: Vec::new(),
        };
        let report =
            final_comment_report_pass(config, host, &session, &trigger, &review, &published, "")
                .await?;
        fs::write(options.output.join("baseline-model-report.md"), report)?;
        anyhow::ensure!(
            model_identity(host).await? == initial_model,
            "model configuration changed during review"
        );
        Ok::<_, anyhow::Error>(review)
    }
    .await;
    if outcome.is_err() {
        let _ = host.abort_session(&session).await;
    }
    stages[index].usage = usage::collect(&session)?;
    stages[index].elapsed_seconds = now_epoch().saturating_sub(started_at);
    stages[index].status = if outcome.is_ok() {
        "complete"
    } else {
        "failed"
    }
    .into();
    stages[index].error = outcome.as_ref().err().map(|e| format!("{e:#}"));
    save(&options.output.join("stages.json"), stages)?;
    archive_session(options, host, &session).await?;
    outcome
}

pub(super) fn coverage_has_decorated_paths(paths: &[String], output: &ReviewBotOutput) -> bool {
    let missing: Vec<_> = paths
        .iter()
        .filter(|path| !output.files_reviewed.contains(path))
        .collect();
    !missing.is_empty()
        && missing.iter().all(|path| {
            output.files_reviewed.iter().any(|entry| {
                entry.strip_prefix(path.as_str()).is_some_and(|suffix| {
                    (suffix.starts_with('（') && suffix.ends_with('）'))
                        || (suffix.starts_with(" (") && suffix.ends_with(')'))
                })
            })
        })
}
