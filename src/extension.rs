//! Standard AstrCode SDK [`Extension`] implementation for `astrcode-pr-review-agent`.

use std::sync::Arc;

use astrcode_extension_sdk::{
    builder::{command, command_handler, http_handler, manifest, tool, tool_handler},
    extension::{
        Extension, ExtensionCapability, ExtensionCommandResult, ExtensionConfig,
        ExtensionConfigUpdate, ExtensionError, ExtensionHttpMethod, ExtensionHttpResponse,
        ExtensionHttpRoute, ExtensionManifest, ExtensionStartContext, ExtensionStopContext,
        HttpContext, PreToolUseContext, Registrar, ToolHookTarget, ToolInputTransformHandler,
        ToolInputTransformResult,
    },
    tool::{ToolPlan, ToolResult},
};
use parking_lot::{Mutex, RwLock};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    config::{self, Config, EXTENSION_ID},
    git_isolation,
    mention::enqueue_with_config,
    poll_forever, status_json, status_text,
    webhook::{prepare_webhook_listener, serve_webhook_listener},
};

/// Set to skip starting the GitHub poll loop on activation (conformance probes, isolated tests).
pub const DISABLE_POLL_ENV: &str = "ASTRCODE_PR_REVIEW_AGENT_DISABLE_POLL";

pub struct PrReviewExtension {
    config: Arc<RwLock<Config>>,
    shutdown: Arc<Mutex<Option<CancellationToken>>>,
}

impl Default for PrReviewExtension {
    fn default() -> Self {
        Self::new()
    }
}

impl PrReviewExtension {
    pub fn new() -> Self {
        Self {
            config: Arc::new(RwLock::new(Config::default())),
            shutdown: Arc::new(Mutex::new(None)),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EnqueueHttpRequest {
    comment_url: String,
    #[serde(default)]
    dry_run: bool,
}

struct GitIsolationTransform {
    config: Arc<RwLock<Config>>,
}

#[async_trait::async_trait]
impl ToolInputTransformHandler for GitIsolationTransform {
    async fn transform(
        &self,
        ctx: PreToolUseContext,
    ) -> Result<ToolInputTransformResult, ExtensionError> {
        let config = self.config.read().clone();
        let working_dir = ctx.working_dir().to_string_lossy();
        let transformed =
            git_isolation::transform(&config, &working_dir, ctx.tool_name(), ctx.tool_input())
                .map_err(|error| {
                    ExtensionError::invalid_input(
                        format!("isolate PR Git config: {error:#}"),
                        Some(
                            "verify worktreeDir in [extensions.astrcode-pr-review-agent]"
                                .to_owned(),
                        ),
                    )
                })?;
        Ok(match transformed {
            Some(tool_input) => ToolInputTransformResult::Replace { tool_input },
            None => ToolInputTransformResult::Unchanged,
        })
    }
}

#[async_trait::async_trait]
impl Extension for PrReviewExtension {
    fn manifest(&self) -> ExtensionManifest {
        manifest(EXTENSION_ID)
            .version(env!("CARGO_PKG_VERSION"))
            .description(env!("CARGO_PKG_DESCRIPTION"))
            .capability(ExtensionCapability::ToolIntercept)
            .capability(ExtensionCapability::AuthenticatedHttp)
            .build()
    }

    fn validate_config(&self, config: &ExtensionConfig) -> Result<(), ExtensionError> {
        Config::from_extension_config(config).map(|_| ())
    }

    async fn config_view(&self, raw: &Value, enabled: bool) -> Option<Value> {
        Some(config::config_view(raw, enabled))
    }

    async fn apply_config_update(
        &self,
        current: &mut Value,
        patch: &Value,
        currently_enabled: bool,
    ) -> Option<Result<ExtensionConfigUpdate, ExtensionError>> {
        Some(config::apply_config_update(
            current,
            patch,
            currently_enabled,
        ))
    }

    fn register(&self, registrar: &mut Registrar) {
        registrar.on_tool_input_transform_for(
            ToolHookTarget::names(["shell", "bash"]),
            0,
            Arc::new(GitIsolationTransform {
                config: Arc::clone(&self.config),
            }),
        );

        let tool_config = Arc::clone(&self.config);
        registrar.tool(
            tool("pr_review_agent_status")
                .description("Show GitHub PR review agent status")
                .parameters(json!({ "type": "object", "properties": {} }))
                .build(),
            tool_handler(
                |_ctx| async move { Ok(ToolPlan::default()) },
                move |_ctx| {
                    let config = tool_config.read().clone();
                    async move { Ok(ToolResult::success(render_status_for_worker(&config))) }
                },
            ),
        );

        let cmd_config = Arc::clone(&self.config);
        registrar.command(
            command("pr-review-agent")
                .description("Show GitHub PR review agent status")
                .build(),
            command_handler(move |_ctx| {
                let config = cmd_config.read().clone();
                async move {
                    Ok(ExtensionCommandResult::display(
                        render_status_for_worker(&config),
                        false,
                    ))
                }
            }),
        );

        let status_route_config = Arc::clone(&self.config);
        registrar.http_route(
            ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Get, "/status")
                .description("Inspect PR review agent configuration, queue counters, and last run"),
            http_handler(move |_ctx: HttpContext| {
                let config = status_route_config.read().clone();
                async move {
                    match status_json(&config) {
                        Ok(payload) => Ok(ExtensionHttpResponse::json(200, payload)),
                        Err(error) => Ok(ExtensionHttpResponse::error(
                            500,
                            "status_failed",
                            format!("{error:#}"),
                        )),
                    }
                }
            }),
        );

        let enqueue_route_config = Arc::clone(&self.config);
        registrar.http_route(
            ExtensionHttpRoute::authenticated(ExtensionHttpMethod::Post, "/enqueue")
                .description("Enqueue a GitHub PR discussion comment URL for review"),
            http_handler(move |ctx: HttpContext| {
                let config = enqueue_route_config.read().clone();
                async move {
                    let request: EnqueueHttpRequest = ctx.json()?;
                    let comment_url = request.comment_url;
                    let dry_run = request.dry_run;
                    let result = tokio::task::spawn_blocking(move || {
                        enqueue_with_config(&config, &comment_url, dry_run)
                    })
                    .await
                    .map_err(|error| ExtensionError::Internal(error.to_string()))?;
                    match result {
                        Ok(receipt) => Ok(ExtensionHttpResponse::json(202, receipt)),
                        Err(error) => Ok(ExtensionHttpResponse::error(
                            400,
                            "enqueue_failed",
                            format!("{error:#}"),
                        )),
                    }
                }
            }),
        );
    }

    async fn start(&self, ctx: ExtensionStartContext) -> Result<(), ExtensionError> {
        let loaded = Config::from_extension_config(ctx.config())?;
        *self.config.write() = loaded.clone();

        let cancel = CancellationToken::new();
        if let Some(previous) = self.shutdown.lock().replace(cancel.clone()) {
            previous.cancel();
        }

        if let Some((listener, secret)) =
            prepare_webhook_listener(&loaded).await.map_err(|error| {
                ExtensionError::Internal(format!(
                    "start pr review agent webhook receiver: {error:#}"
                ))
            })?
        {
            let webhook_config = loaded.clone();
            let webhook_cancel = cancel.clone();
            ctx.tasks().spawn("pr-review-webhook", async move {
                serve_webhook_listener(listener, webhook_config, secret, webhook_cancel).await;
            });
        }

        if std::env::var_os(DISABLE_POLL_ENV).is_none() {
            let poll_cancel = cancel;
            ctx.tasks().spawn("pr-review-poller", async move {
                poll_forever(loaded, poll_cancel).await;
            });
        }

        Ok(())
    }

    async fn stop(&self, _ctx: ExtensionStopContext) -> Result<(), ExtensionError> {
        if let Some(token) = self.shutdown.lock().take() {
            token.cancel();
        }
        Ok(())
    }
}

fn render_status_for_worker(config: &Config) -> String {
    match status_text(config) {
        Ok(text) => text,
        Err(error) => format!("astrcode-pr-review-agent status failed: {error:#}"),
    }
}

#[cfg(test)]
mod tests {
    use astrcode_extension_sdk::{
        extension::ExtensionHttpRequest,
        permission::ApprovalMode,
        testing::{
            CommandContextBuilder, HookContextBuilder, HttpContextBuilder, ToolContextBuilder,
        },
    };

    use super::*;
    use crate::config::RUN_DATA_DIR;

    #[tokio::test]
    async fn registration_validates_capabilities_redacts_secrets_and_dispatches_handlers() {
        let temp = tempfile::tempdir().unwrap();
        let worktrees = temp.path().join("worktrees");
        let pr_dir = worktrees.join("owner__repo/pr-1");
        std::fs::create_dir_all(&pr_dir).unwrap();

        let ext = PrReviewExtension::new();
        *ext.config.write() = Config {
            worktree_dir: worktrees.to_string_lossy().into_owned(),
            memory_dir: temp.path().join("memory").to_string_lossy().into_owned(),
            ..Config::default()
        };

        let mut registrar = Registrar::new();
        ext.register(&mut registrar);
        let (manifest, registrations) = registrar.finish(ext.manifest()).unwrap();
        assert_eq!(manifest.id(), EXTENSION_ID);
        assert_eq!(registrations.tool_input_transforms().len(), 1);
        assert_eq!(registrations.tools().len(), 1);
        assert_eq!(registrations.commands().len(), 1);
        assert_eq!(registrations.http_routes().len(), 2);

        let view = ext
            .config_view(
                &json!({
                    "githubUser": "octocat",
                    "webhookSecret": "top-secret-hmac-key"
                }),
                true,
            )
            .await
            .unwrap();
        assert_eq!(view["hasWebhookSecret"], json!(true));
        assert!(view.get("webhookSecret").is_none());
        assert!(!view.to_string().contains("top-secret-hmac-key"));

        let mut raw_cfg = json!({ "githubUser": "octocat" });
        let updated = ext
            .apply_config_update(
                &mut raw_cfg,
                &json!({
                    "maxConcurrentShards": 4,
                    "webhookSecret": "new-hmac-secret-1234"
                }),
                true,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.enabled, None);
        assert!(updated.warning.is_none());
        assert_eq!(raw_cfg["maxConcurrentShards"], json!(4));
        assert_eq!(raw_cfg["webhookSecret"], json!("new-hmac-secret-1234"));

        let hook_ctx = HookContextBuilder::new(EXTENSION_ID)
            .session("s-1", &pr_dir, None)
            .build_pre_tool_use(
                "call-1",
                "bash",
                json!({ "command": "git status" }),
                ApprovalMode::Manual,
                Vec::new(),
            );
        let transformed = registrations.tool_input_transforms()[0]
            .handler
            .transform(hook_ctx)
            .await
            .unwrap();
        assert!(matches!(
            transformed,
            ToolInputTransformResult::Replace { .. }
        ));

        RUN_DATA_DIR
            .scope(temp.path().to_path_buf(), async {
                let tool_ctx =
                    ToolContextBuilder::new(EXTENSION_ID, "pr_review_agent_status").build();
                let tool_exec = registrations.tools()[0]
                    .handler()
                    .execute(tool_ctx)
                    .await
                    .unwrap();
                assert!(!tool_exec.is_error);

                let cmd_ctx = CommandContextBuilder::new(EXTENSION_ID, "pr-review-agent").build();
                let cmd_res = registrations.commands()[0]
                    .1
                    .execute(cmd_ctx)
                    .await
                    .unwrap();
                assert!(matches!(
                    cmd_res,
                    ExtensionCommandResult::Display {
                        is_error: false,
                        ..
                    }
                ));

                let status_route = &registrations.http_routes()[0];
                let http_ctx = HttpContextBuilder::new(
                    EXTENSION_ID,
                    status_route.route.clone(),
                    ExtensionHttpRequest::new(ExtensionHttpMethod::Get, "/status"),
                )
                .build();
                let response = status_route.handler.handle(http_ctx).await.unwrap();
                assert_eq!(response.status, 200);
                assert_eq!(response.body["githubUser"], json!("whatevertogo"));
            })
            .await;
    }
}
