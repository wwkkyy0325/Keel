#![allow(dead_code)]

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use keel_core::{
    CancelToken, CompactionStep, ContextRecipe, Event, InteractionPolicy, InteractionPort,
    InteractionRequest, InteractionResponse, MemoryMode, MemoryPolicy, ModelProvider, ModelRoute,
    PermissionLevel, PermissionRequest, Policy, PromotionMode, RiskLevel, TokenUsage, Tool,
    ToolArgs, ToolCtx, ToolError, ToolResult, ToolSchema, TurnId, TurnState, VerificationMode,
};
use keel_runtime::{
    validate_config, CodeSearchTool, ContextBuilder, DeferAllInteractionPort, DeleteFileTool,
    EchoTool, EditFileTool, EventLog, HistoryStage, InteractionBroker, LatestStage, ListDirTool,
    LocalTrashStore, MakeDirTool, MemoryStage, MoveFileTool, PermissionEngine, ReadFileTool,
    RuntimeConfig, SystemStage, ToolRegistry, TurnDriver, TurnDriverConfig, TurnLimits,
    WriteFileTool,
};

pub fn runtime_config(
    visible: &[&str],
    tool_budget: u32,
    permission_level: PermissionLevel,
) -> RuntimeConfig {
    RuntimeConfig {
        profile_name: "test".to_owned(),
        system_prompt: "You are a test agent.".to_owned(),
        visible_tool_names: visible.iter().map(|name| (*name).to_owned()).collect(),
        plan_mode: false,
        tool_budget,
        context: ContextRecipe {
            stages: vec!["system".to_owned(), "latest".to_owned()],
            budget_tokens: 4096,
            max_budget_tokens: 4096,
            compaction: Vec::<CompactionStep>::new(),
        },
        thinking_budget: 0,
        verification: VerificationMode::None,
        verification_idle_window: Duration::from_secs(60),
        memory: MemoryPolicy {
            mode: MemoryMode::Off,
            promotion: PromotionMode::Strict,
            recall_limit: 8,
        },
        permission_level,
        model_route: ModelRoute {
            provider: "mock".to_owned(),
            model: "mock-test".to_owned(),
            sampling: Default::default(),
        },
        model_base_url: None,
        api_key_env: None,
        api_key_keyring: None,
        supports_reasoning: false,
        max_output_tokens: 1024,
        context_window: 128_000,
        interaction: InteractionPolicy::default(),
    }
}

/// A tool that returns an image, standing in for a screenshot capture.
pub struct ImageProbeTool;

#[async_trait]
impl Tool for ImageProbeTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "image_probe".to_owned(),
            description: "Returns a tiny PNG.".to_owned(),
            risk: RiskLevel::ReadOnly,
            params: Vec::new(),
        }
    }

    fn permission_requests(&self, _args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        Ok(Vec::new())
    }

    async fn call(&self, _args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        ToolResult::success(ctx.call_id, "image_probe", "captured")
            .with_images(vec![keel_core::ImagePart::png(vec![1, 2, 3])])
    }
}

pub fn standard_registry(root: &Path) -> Arc<ToolRegistry> {
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(EchoTool::new())).unwrap();
    registry.register(Arc::new(ImageProbeTool)).unwrap();
    registry.register(Arc::new(ReadFileTool::new())).unwrap();
    registry.register(Arc::new(ListDirTool::new())).unwrap();
    registry.register(Arc::new(MakeDirTool::new())).unwrap();
    registry.register(Arc::new(CodeSearchTool::new())).unwrap();
    registry
        .register(Arc::new(keel_runtime::ShellTool::coding_defaults()))
        .unwrap();
    let trash: Arc<dyn keel_runtime::TrashStore> =
        Arc::new(LocalTrashStore::new(root.to_path_buf()));
    registry
        .register(Arc::new(WriteFileTool::new(trash.clone())))
        .unwrap();
    registry
        .register(Arc::new(EditFileTool::new(trash.clone())))
        .unwrap();
    registry
        .register(Arc::new(MoveFileTool::new(trash.clone())))
        .unwrap();
    registry
        .register(Arc::new(DeleteFileTool::new(trash.clone())))
        .unwrap();
    registry
        .register(Arc::new(keel_runtime::ListTrashTool::new(trash.clone())))
        .unwrap();
    registry
        .register(Arc::new(keel_runtime::RestoreFileTool::new(trash)))
        .unwrap();
    let todos = Arc::new(Mutex::new(keel_core::TodoList::new()));
    registry
        .register(Arc::new(keel_runtime::TodoTool::new(todos)))
        .unwrap();
    registry.register(Arc::new(UsageTool)).unwrap();
    Arc::new(registry)
}

pub fn standard_context() -> ContextBuilder {
    ContextBuilder::new(vec![
        Arc::new(SystemStage::new()),
        Arc::new(MemoryStage::new()),
        Arc::new(HistoryStage::new()),
        Arc::new(LatestStage::new()),
    ])
}

pub fn test_limits() -> TurnLimits {
    TurnLimits {
        max_model_calls: 8,
        max_tool_calls: 8,
        call_deadline: Duration::from_millis(200),
        turn_timeout: Duration::from_secs(2),
        max_turn_input_tokens: u64::MAX,
    }
}

pub fn build_driver<M: ModelProvider>(
    model: M,
    config: RuntimeConfig,
    events: Arc<EventLog>,
    root: &Path,
    limits: TurnLimits,
) -> TurnDriver<M> {
    build_driver_with_port(
        model,
        config,
        events,
        root,
        limits,
        Arc::new(DeferAllInteractionPort),
    )
}

pub fn build_driver_with_todos<M: ModelProvider>(
    model: M,
    config: RuntimeConfig,
    events: Arc<EventLog>,
    root: &Path,
    limits: TurnLimits,
    todos: Arc<Mutex<keel_core::TodoList>>,
) -> TurnDriver<M> {
    build_driver_full(
        model,
        config,
        events,
        root,
        limits,
        Arc::new(DeferAllInteractionPort),
        Some(todos),
        None,
    )
}

pub fn build_driver_with_port<M: ModelProvider>(
    model: M,
    config: RuntimeConfig,
    events: Arc<EventLog>,
    root: &Path,
    limits: TurnLimits,
    port: Arc<dyn InteractionPort>,
) -> TurnDriver<M> {
    build_driver_full(model, config, events, root, limits, port, None, None)
}

pub fn build_driver_with_background<M: ModelProvider>(
    model: M,
    config: RuntimeConfig,
    events: Arc<EventLog>,
    root: &Path,
    limits: TurnLimits,
    background: Arc<dyn keel_runtime::BackgroundTasks>,
) -> TurnDriver<M> {
    build_driver_full(
        model,
        config,
        events,
        root,
        limits,
        Arc::new(DeferAllInteractionPort),
        None,
        Some(background),
    )
}

#[allow(clippy::too_many_arguments)]
fn build_driver_full<M: ModelProvider>(
    model: M,
    config: RuntimeConfig,
    events: Arc<EventLog>,
    root: &Path,
    limits: TurnLimits,
    port: Arc<dyn InteractionPort>,
    todos: Option<Arc<Mutex<keel_core::TodoList>>>,
    background: Option<Arc<dyn keel_runtime::BackgroundTasks>>,
) -> TurnDriver<M> {
    let tools = standard_registry(root);
    let context = standard_context();
    validate_config(&config, &tools, &context).unwrap();

    let permissions = Arc::new(PermissionEngine::new(root, config.permission_level).unwrap());
    let interaction_policy = config.interaction;
    let interactions = Arc::new(InteractionBroker::new(
        port,
        interaction_policy,
        events.clone(),
    ));
    let system_prompt = config.system_prompt.clone();
    let max_output_tokens = config.max_output_tokens;
    let context_window = config.context_window;
    let policy: Arc<dyn Policy> = Arc::new(config);

    TurnDriver::new(
        model,
        tools,
        context,
        policy,
        TurnDriverConfig {
            events,
            permissions,
            interactions,
            system_prompt,
            max_output_tokens,
            context_window,
            limits,
            todos,
            background,
            options: keel_runtime::KernelOptions::default(),
        },
    )
}

/// Interaction port with a fixed response script.
pub struct ScriptedInteractionPort {
    responses: Mutex<VecDeque<InteractionResponse>>,
}

impl ScriptedInteractionPort {
    pub fn new(responses: Vec<InteractionResponse>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
        }
    }
}

#[async_trait]
impl InteractionPort for ScriptedInteractionPort {
    async fn request(
        &self,
        _request: InteractionRequest,
        _cancel: &CancelToken,
    ) -> InteractionResponse {
        self.responses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
            .unwrap_or(InteractionResponse::Deferred)
    }
}

/// Interaction port that never answers, for timeout tests.
pub struct HangingInteractionPort;

#[async_trait]
impl InteractionPort for HangingInteractionPort {
    async fn request(
        &self,
        _request: InteractionRequest,
        _cancel: &CancelToken,
    ) -> InteractionResponse {
        tokio::time::sleep(Duration::from_secs(3600)).await;
        InteractionResponse::Deferred
    }
}

pub fn states(events: &EventLog, turn_id: TurnId) -> Vec<TurnState> {
    events
        .for_turn(turn_id)
        .into_iter()
        .filter_map(|record| match record.event {
            Event::StateChanged { to, .. } => Some(to),
            _ => None,
        })
        .collect()
}

/// A tool that reports delegated token usage, the sub-agent shape.
pub struct UsageTool;

#[async_trait]
impl Tool for UsageTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "usage_tool".to_owned(),
            description: "reports delegated usage".to_owned(),
            risk: RiskLevel::ReadOnly,
            params: Vec::new(),
        }
    }

    fn permission_requests(
        &self,
        _args: &ToolArgs,
    ) -> Result<Vec<keel_core::PermissionRequest>, keel_core::ToolError> {
        Ok(Vec::new())
    }

    async fn call(&self, _args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        ToolResult::success(ctx.call_id, "usage_tool", "ok").with_usage(TokenUsage {
            input_tokens: 500,
            output_tokens: 40,
            cached_input_tokens: 0,
        })
    }
}
