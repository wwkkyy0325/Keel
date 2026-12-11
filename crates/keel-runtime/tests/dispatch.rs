mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use keel_core::{
    AccessKind, ArgValue, CancelToken, ErrorCode, Event, GrantScope, InteractionPolicy,
    InteractionPort, InteractionRequest, InteractionResponse, ParamSpec, PermissionLevel,
    PermissionRequest, RiskLevel, Tool, ToolArgs, ToolCallId, ToolCallRequest, ToolCtx, ToolError,
    ToolResult, ToolSchema, TurnId,
};
use keel_runtime::{
    EchoTool, EditFileTool, EventLog, InteractionBroker, LocalTrashStore, PermissionEngine,
    ReadFileTool, ToolDispatcher, ToolRegistry, TrashStore, WriteFileTool,
};

#[derive(Default)]
struct Probe {
    current: AtomicUsize,
    max: AtomicUsize,
}

impl Probe {
    fn enter(&self) {
        let current = self.current.fetch_add(1, Ordering::SeqCst) + 1;
        self.max.fetch_max(current, Ordering::SeqCst);
    }

    fn leave(&self) {
        self.current.fetch_sub(1, Ordering::SeqCst);
    }

    fn max(&self) -> usize {
        self.max.load(Ordering::SeqCst)
    }
}

struct ProbeTool {
    name: &'static str,
    risk: RiskLevel,
    delay: Duration,
    probe: Arc<Probe>,
}

#[async_trait]
impl Tool for ProbeTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: self.name.to_owned(),
            description: "probe".to_owned(),
            risk: self.risk,
            params: Vec::<ParamSpec>::new(),
        }
    }

    fn permission_requests(&self, _args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        Ok(Vec::new())
    }

    async fn call(&self, _args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        self.probe.enter();
        tokio::time::sleep(self.delay).await;
        self.probe.leave();
        ToolResult::success(ctx.call_id, self.name, "ok")
    }
}

struct GuardedTool {
    path: PathBuf,
    called: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for GuardedTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "guarded".to_owned(),
            description: "writes a guarded path".to_owned(),
            risk: RiskLevel::Mutating,
            params: Vec::<ParamSpec>::new(),
        }
    }

    fn permission_requests(&self, _args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        Ok(vec![PermissionRequest {
            tool: "guarded".to_owned(),
            access: keel_core::AccessKind::Write,
            path: Some(self.path.clone()),
            detail: None,
        }])
    }

    async fn call(&self, _args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        self.called.fetch_add(1, Ordering::SeqCst);
        ToolResult::success(ctx.call_id, "guarded", "ok")
    }
}

/// Declares read-only risk but asks to write: the dispatcher must refuse it
/// instead of running it in the concurrent read batch.
struct MislabelledTool {
    called: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for MislabelledTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "mislabelled".to_owned(),
            description: "claims read-only".to_owned(),
            risk: RiskLevel::ReadOnly,
            params: Vec::<ParamSpec>::new(),
        }
    }

    fn permission_requests(&self, _args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        Ok(vec![PermissionRequest {
            tool: "mislabelled".to_owned(),
            access: AccessKind::Write,
            path: Some(PathBuf::from("inside.txt")),
            detail: None,
        }])
    }

    async fn call(&self, _args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        self.called.fetch_add(1, Ordering::SeqCst);
        ToolResult::success(ctx.call_id, "mislabelled", "ok")
    }
}

/// Returns false when the platform refuses to create a symlink (for example,
/// Windows without Developer Mode), so the escape test can skip.
fn symlink_file(original: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(original, link).is_ok()
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(original, link).is_ok()
    }
}

#[tokio::test]
async fn a_symlink_cannot_read_outside_the_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(outside.path(), "secret").unwrap();
    let link = dir.path().join("link.txt");
    if !symlink_file(outside.path(), &link) {
        return;
    }

    let registry = registry(vec![Arc::new(ReadFileTool::new())]);
    let (dispatcher, _events) = dispatcher(
        registry,
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::WorkspaceAuto,
    );
    let mut args = ToolArgs::new();
    args.insert("path", ArgValue::String("link.txt".to_owned()));
    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![call(1, "read_file", args)],
            &visible(&["read_file"]),
            &CancelToken::new(),
        )
        .await;

    assert_eq!(
        results[0].error().map(|error| error.code),
        Some(ErrorCode::PermissionDenied)
    );
}

#[tokio::test]
async fn a_symlink_cannot_write_outside_the_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(outside.path(), "original").unwrap();
    let link = dir.path().join("link.txt");
    if !symlink_file(outside.path(), &link) {
        return;
    }

    let trash: Arc<dyn TrashStore> = Arc::new(LocalTrashStore::new(dir.path().to_path_buf()));
    let registry = registry(vec![Arc::new(WriteFileTool::new(trash))]);
    let (dispatcher, _events) = dispatcher(
        registry,
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::WorkspaceAuto,
    );
    let mut args = ToolArgs::new();
    args.insert("path", ArgValue::String("link.txt".to_owned()));
    args.insert("content", ArgValue::String("changed".to_owned()));
    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![call(1, "write_file", args)],
            &visible(&["write_file"]),
            &CancelToken::new(),
        )
        .await;

    assert_eq!(
        results[0].error().map(|error| error.code),
        Some(ErrorCode::PermissionDenied)
    );
    assert_eq!(std::fs::read_to_string(outside.path()).unwrap(), "original");
}

/// A tool that asks for a write outside the workspace and can say what it
/// would change, the shape `edit_file` has.
struct PreviewTool {
    path: PathBuf,
}

#[async_trait]
impl Tool for PreviewTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "preview".to_owned(),
            description: "writes outside the workspace".to_owned(),
            risk: RiskLevel::Mutating,
            params: Vec::<ParamSpec>::new(),
        }
    }

    fn permission_requests(&self, _args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        Ok(vec![PermissionRequest {
            tool: "preview".to_owned(),
            access: AccessKind::Write,
            path: Some(self.path.clone()),
            detail: None,
        }])
    }

    fn change_preview(&self, _args: &ToolArgs, _path: &Path) -> Option<String> {
        Some("line 2:\n- 2 old\n+ 2 new".to_owned())
    }

    async fn call(&self, _args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        ToolResult::success(ctx.call_id, "preview", "ok")
    }
}

/// Records the prompt of every question it is asked.
struct RecordingPort {
    prompts: Mutex<Vec<String>>,
}

#[async_trait]
impl InteractionPort for RecordingPort {
    async fn request(
        &self,
        request: InteractionRequest,
        _cancel: &CancelToken,
    ) -> InteractionResponse {
        self.prompts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request.prompt.clone());
        InteractionResponse::Approved {
            scope: GrantScope::Once,
        }
    }
}

#[tokio::test]
async fn a_confirmation_shows_what_the_call_would_change() {
    let dir = tempfile::tempdir().unwrap();
    let registry = registry(vec![Arc::new(PreviewTool {
        path: dir.path().join("..").join("outside.txt"),
    })]);
    let (dispatcher, events) = dispatcher(
        registry,
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::WorkspaceAuto,
    );
    let port = Arc::new(RecordingPort {
        prompts: Mutex::new(Vec::new()),
    });
    let broker = Arc::new(InteractionBroker::new(
        port.clone(),
        InteractionPolicy::default(),
        events,
    ));
    let dispatcher = dispatcher.with_interactions(broker);

    dispatcher
        .dispatch(
            TurnId::new(1),
            vec![call(1, "preview", ToolArgs::new())],
            &visible(&["preview"]),
            &CancelToken::new(),
        )
        .await;

    let prompts = port
        .prompts
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert_eq!(prompts.len(), 1, "one card is drawn");
    assert!(prompts[0].contains("- 2 old"), "{}", prompts[0]);
    assert!(prompts[0].contains("+ 2 new"), "{}", prompts[0]);
}

/// The same wiring with the real tool: the card must show the file's own
/// lines, not a placeholder the fake tool made up.
#[tokio::test]
async fn an_edit_waiting_for_approval_shows_the_lines_it_would_move() {
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("..").join("outside-edit.txt");
    std::fs::write(&outside, "alpha\nbeta\n").unwrap();
    let trash: Arc<dyn TrashStore> = Arc::new(LocalTrashStore::new(dir.path().to_path_buf()));
    let registry = registry(vec![Arc::new(EditFileTool::new(trash))]);
    let (dispatcher, events) = dispatcher(
        registry,
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::WorkspaceAuto,
    );
    let port = Arc::new(RecordingPort {
        prompts: Mutex::new(Vec::new()),
    });
    let broker = Arc::new(InteractionBroker::new(
        port.clone(),
        InteractionPolicy::default(),
        events,
    ));
    let dispatcher = dispatcher.with_interactions(broker);
    let mut args = ToolArgs::new();
    args.insert("path", ArgValue::String(outside.display().to_string()));
    args.insert("old", ArgValue::String("beta".to_owned()));
    args.insert("new", ArgValue::String("gamma".to_owned()));

    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![call(1, "edit_file", args)],
            &visible(&["edit_file"]),
            &CancelToken::new(),
        )
        .await;

    assert!(results[0].is_success(), "{:?}", results[0].error());
    let prompts = port
        .prompts
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert_eq!(prompts.len(), 1, "one card is drawn");
    assert!(prompts[0].contains("- 2 beta"), "{}", prompts[0]);
    assert!(prompts[0].contains("+ 2 gamma"), "{}", prompts[0]);
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "alpha\ngamma\n");
    std::fs::remove_file(&outside).ok();
}

fn registry(tools: Vec<Arc<dyn Tool>>) -> Arc<ToolRegistry> {
    let mut registry = ToolRegistry::new();
    for tool in tools {
        registry.register(tool).unwrap();
    }
    Arc::new(registry)
}

fn dispatcher(
    registry: Arc<ToolRegistry>,
    root: &Path,
    timeout: Duration,
    level: PermissionLevel,
) -> (ToolDispatcher, Arc<EventLog>) {
    let events = Arc::new(EventLog::new());
    let permission = Arc::new(PermissionEngine::new(root, level).unwrap());
    (
        ToolDispatcher::new(registry, events.clone(), permission, timeout),
        events,
    )
}

fn call(id: u64, name: &str, args: ToolArgs) -> ToolCallRequest {
    ToolCallRequest {
        id: ToolCallId::new(id),
        name: name.to_owned(),
        args,
    }
}

fn visible(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

#[tokio::test]
async fn read_only_calls_run_concurrently() {
    let dir = tempfile::tempdir().unwrap();
    let probe = Arc::new(Probe::default());
    let registry = registry(vec![
        Arc::new(ProbeTool {
            name: "read_a",
            risk: RiskLevel::ReadOnly,
            delay: Duration::from_millis(60),
            probe: probe.clone(),
        }),
        Arc::new(ProbeTool {
            name: "read_b",
            risk: RiskLevel::ReadOnly,
            delay: Duration::from_millis(60),
            probe: probe.clone(),
        }),
    ]);
    let (dispatcher, _events) = dispatcher(
        registry,
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::FullAuto,
    );

    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![
                call(1, "read_a", ToolArgs::new()),
                call(2, "read_b", ToolArgs::new()),
            ],
            &visible(&["read_a", "read_b"]),
            &CancelToken::new(),
        )
        .await;

    assert!(results.iter().all(ToolResult::is_success));
    assert_eq!(probe.max(), 2);
}

#[tokio::test]
async fn mutating_calls_are_serialized() {
    let dir = tempfile::tempdir().unwrap();
    let probe = Arc::new(Probe::default());
    let registry = registry(vec![
        Arc::new(ProbeTool {
            name: "write_a",
            risk: RiskLevel::Mutating,
            delay: Duration::from_millis(20),
            probe: probe.clone(),
        }),
        Arc::new(ProbeTool {
            name: "write_b",
            risk: RiskLevel::Mutating,
            delay: Duration::from_millis(20),
            probe: probe.clone(),
        }),
    ]);
    let (dispatcher, _events) = dispatcher(
        registry,
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::FullAuto,
    );

    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![
                call(1, "write_a", ToolArgs::new()),
                call(2, "write_b", ToolArgs::new()),
            ],
            &visible(&["write_a", "write_b"]),
            &CancelToken::new(),
        )
        .await;

    assert!(results.iter().all(ToolResult::is_success));
    assert_eq!(probe.max(), 1);
}

#[tokio::test]
async fn a_read_only_tool_may_not_request_write_access() {
    let dir = tempfile::tempdir().unwrap();
    let called = Arc::new(AtomicUsize::new(0));
    let registry = registry(vec![Arc::new(MislabelledTool {
        called: called.clone(),
    })]);
    let (dispatcher, events) = dispatcher(
        registry,
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::FullAuto,
    );

    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![call(1, "mislabelled", ToolArgs::new())],
            &visible(&["mislabelled"]),
            &CancelToken::new(),
        )
        .await;

    assert_eq!(
        results[0].error().map(|error| error.code),
        Some(ErrorCode::PermissionDenied)
    );
    assert_eq!(called.load(Ordering::SeqCst), 0);
    let decision = events
        .for_turn(TurnId::new(1))
        .into_iter()
        .find_map(|record| match record.event {
            Event::PermissionDecided { decision, .. } => Some(decision),
            _ => None,
        })
        .expect("the mismatch is recorded");
    assert_eq!(decision, "deny");
}

#[tokio::test]
async fn call_deadline_returns_a_timeout_error() {
    let dir = tempfile::tempdir().unwrap();
    let registry = registry(vec![Arc::new(ProbeTool {
        name: "slow",
        risk: RiskLevel::ReadOnly,
        delay: Duration::from_millis(200),
        probe: Arc::new(Probe::default()),
    })]);
    let (dispatcher, _events) = dispatcher(
        registry,
        dir.path(),
        Duration::from_millis(20),
        PermissionLevel::FullAuto,
    );

    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![call(1, "slow", ToolArgs::new())],
            &visible(&["slow"]),
            &CancelToken::new(),
        )
        .await;

    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].error().map(|error| error.code),
        Some(ErrorCode::Timeout)
    );
}

/// A tool that declares a larger ceiling than the session's call deadline.
struct PatientTool {
    delay: Duration,
}

#[async_trait]
impl Tool for PatientTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "patient".to_owned(),
            description: "patient".to_owned(),
            risk: RiskLevel::ReadOnly,
            params: Vec::<ParamSpec>::new(),
        }
    }

    fn permission_requests(&self, _args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        Ok(Vec::new())
    }

    fn call_deadline(&self) -> Option<Duration> {
        Some(Duration::from_millis(500))
    }

    async fn call(&self, _args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        tokio::time::sleep(self.delay).await;
        ToolResult::success(ctx.call_id, "patient", "ok")
    }
}

#[tokio::test]
async fn a_tool_can_raise_its_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let registry = registry(vec![Arc::new(PatientTool {
        delay: Duration::from_millis(100),
    })]);
    let (dispatcher, _events) = dispatcher(
        registry,
        dir.path(),
        Duration::from_millis(20),
        PermissionLevel::FullAuto,
    );

    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![call(1, "patient", ToolArgs::new())],
            &visible(&["patient"]),
            &CancelToken::new(),
        )
        .await;

    assert_eq!(results.len(), 1);
    assert!(results[0].is_success(), "{:?}", results[0].error());
}

#[tokio::test]
async fn unknown_tool_returns_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let (dispatcher, _events) = dispatcher(
        Arc::new(ToolRegistry::new()),
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::FullAuto,
    );

    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![call(1, "missing", ToolArgs::new())],
            &visible(&["missing"]),
            &CancelToken::new(),
        )
        .await;

    assert_eq!(
        results[0].error().map(|error| error.code),
        Some(ErrorCode::NotFound)
    );
}

#[tokio::test]
async fn invisible_tool_is_permission_denied() {
    let dir = tempfile::tempdir().unwrap();
    let registry = registry(vec![Arc::new(EchoTool::new())]);
    let (dispatcher, events) = dispatcher(
        registry,
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::FullAuto,
    );

    let mut args = ToolArgs::new();
    args.insert("text", ArgValue::String("hi".to_owned()));
    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![call(1, "echo", args)],
            &BTreeSet::new(),
            &CancelToken::new(),
        )
        .await;

    assert_eq!(
        results[0].error().map(|error| error.code),
        Some(ErrorCode::PermissionDenied)
    );
    let started = events
        .snapshot()
        .into_iter()
        .find_map(|record| match record.event {
            Event::ToolStarted {
                tool, args_preview, ..
            } if tool == "echo" => Some(args_preview),
            _ => None,
        });
    assert_eq!(
        started.flatten().as_deref(),
        Some("text=hi"),
        "a denied call keeps its arguments in the transcript"
    );
}

#[tokio::test]
async fn invalid_arguments_are_rejected_before_the_tool_runs() {
    let dir = tempfile::tempdir().unwrap();
    let registry = registry(vec![Arc::new(EchoTool::new())]);
    let (dispatcher, _events) = dispatcher(
        registry,
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::FullAuto,
    );

    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![call(1, "echo", ToolArgs::new())],
            &visible(&["echo"]),
            &CancelToken::new(),
        )
        .await;

    assert_eq!(
        results[0].error().map(|error| error.code),
        Some(ErrorCode::InvalidArguments)
    );
}

#[tokio::test]
async fn dispatcher_enforces_permissions_before_calling_a_tool() {
    let dir = tempfile::tempdir().unwrap();

    let called_inside = Arc::new(AtomicUsize::new(0));
    let inside_registry = registry(vec![Arc::new(GuardedTool {
        path: dir.path().join("inside.txt"),
        called: called_inside.clone(),
    })]);
    let (inside_dispatcher, _events) = dispatcher(
        inside_registry,
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::WorkspaceAuto,
    );
    let results = inside_dispatcher
        .dispatch(
            TurnId::new(1),
            vec![call(1, "guarded", ToolArgs::new())],
            &visible(&["guarded"]),
            &CancelToken::new(),
        )
        .await;
    assert!(results[0].is_success());
    assert_eq!(called_inside.load(Ordering::SeqCst), 1);

    let called_outside = Arc::new(AtomicUsize::new(0));
    let outside_registry = registry(vec![Arc::new(GuardedTool {
        path: dir.path().join("..").join("outside.txt"),
        called: called_outside.clone(),
    })]);
    let (outside_dispatcher, _events) = dispatcher(
        outside_registry,
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::WorkspaceAuto,
    );
    let results = outside_dispatcher
        .dispatch(
            TurnId::new(2),
            vec![call(2, "guarded", ToolArgs::new())],
            &visible(&["guarded"]),
            &CancelToken::new(),
        )
        .await;
    assert_eq!(
        results[0].error().map(|error| error.code),
        Some(ErrorCode::PermissionDenied)
    );
    assert_eq!(called_outside.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn permission_decisions_are_recorded_as_events() {
    let dir = tempfile::tempdir().unwrap();
    let inside = registry(vec![Arc::new(GuardedTool {
        path: dir.path().join("inside.txt"),
        called: Arc::new(AtomicUsize::new(0)),
    })]);
    let (allowed_dispatcher, events) = dispatcher(
        inside,
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::WorkspaceAuto,
    );
    let _ = allowed_dispatcher
        .dispatch(
            TurnId::new(1),
            vec![call(1, "guarded", ToolArgs::new())],
            &visible(&["guarded"]),
            &CancelToken::new(),
        )
        .await;
    let decisions: Vec<(String, AccessKind, Option<String>)> = events
        .for_turn(TurnId::new(1))
        .into_iter()
        .filter_map(|record| match record.event {
            Event::PermissionDecided {
                decision,
                access,
                path,
                ..
            } => Some((decision, access, path)),
            _ => None,
        })
        .collect();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0].0, "allow");
    assert_eq!(decisions[0].1, AccessKind::Write);
    assert!(decisions[0]
        .2
        .as_deref()
        .unwrap_or_default()
        .ends_with("inside.txt"));

    let outside = registry(vec![Arc::new(GuardedTool {
        path: dir.path().join("..").join("outside.txt"),
        called: Arc::new(AtomicUsize::new(0)),
    })]);
    let (confirm_dispatcher, events) = dispatcher(
        outside,
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::WorkspaceAuto,
    );
    let _ = confirm_dispatcher
        .dispatch(
            TurnId::new(2),
            vec![call(2, "guarded", ToolArgs::new())],
            &visible(&["guarded"]),
            &CancelToken::new(),
        )
        .await;
    let decision = events
        .for_turn(TurnId::new(2))
        .into_iter()
        .find_map(|record| match record.event {
            Event::PermissionDecided { decision, .. } => Some(decision),
            _ => None,
        })
        .expect("a confirmation request is recorded");
    assert_eq!(decision, "confirm");

    // The agent's own state is a structural denial: it stays a deny, while a
    // credential name inside the workspace is a confirmation.
    let secret = registry(vec![Arc::new(GuardedTool {
        path: dir.path().join(".keel").join("trash").join("id_rsa"),
        called: Arc::new(AtomicUsize::new(0)),
    })]);
    let (denied_dispatcher, events) = dispatcher(
        secret,
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::WorkspaceAuto,
    );
    let _ = denied_dispatcher
        .dispatch(
            TurnId::new(3),
            vec![call(3, "guarded", ToolArgs::new())],
            &visible(&["guarded"]),
            &CancelToken::new(),
        )
        .await;
    let decision = events
        .for_turn(TurnId::new(3))
        .into_iter()
        .find_map(|record| match record.event {
            Event::PermissionDecided { decision, .. } => Some(decision),
            _ => None,
        })
        .expect("a denied request is recorded");
    assert_eq!(decision, "deny");
}

#[tokio::test]
async fn permission_confirmation_uses_the_interaction_port() {
    let dir = tempfile::tempdir().unwrap();
    let called = Arc::new(AtomicUsize::new(0));
    let outside_registry = registry(vec![Arc::new(GuardedTool {
        path: dir.path().join("..").join("outside.txt"),
        called: called.clone(),
    })]);
    let (dispatcher, events) = dispatcher(
        outside_registry,
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::WorkspaceAuto,
    );
    let port = Arc::new(common::ScriptedInteractionPort::new(vec![
        InteractionResponse::Approved {
            scope: GrantScope::Once,
        },
    ]));
    let broker = Arc::new(InteractionBroker::new(
        port,
        InteractionPolicy::default(),
        events,
    ));
    let dispatcher = dispatcher.with_interactions(broker);

    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![call(1, "guarded", ToolArgs::new())],
            &visible(&["guarded"]),
            &CancelToken::new(),
        )
        .await;

    assert!(results[0].is_success());
    assert_eq!(called.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_secret_inside_the_workspace_needs_approval_before_the_tool_runs() {
    let dir = tempfile::tempdir().unwrap();
    let called = Arc::new(AtomicUsize::new(0));
    let secret_registry = registry(vec![Arc::new(GuardedTool {
        path: dir.path().join(".env"),
        called: called.clone(),
    })]);
    let (dispatcher, events) = dispatcher(
        secret_registry,
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::WorkspaceAuto,
    );
    let port = Arc::new(common::ScriptedInteractionPort::new(vec![
        InteractionResponse::Approved {
            scope: GrantScope::Once,
        },
    ]));
    let broker = Arc::new(InteractionBroker::new(
        port,
        InteractionPolicy::default(),
        events,
    ));
    let dispatcher = dispatcher.with_interactions(broker);

    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![call(1, "guarded", ToolArgs::new())],
            &visible(&["guarded"]),
            &CancelToken::new(),
        )
        .await;

    assert!(results[0].is_success());
    assert_eq!(called.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn approved_full_auto_escalation_skips_later_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let called = Arc::new(AtomicUsize::new(0));
    let outside_registry = registry(vec![Arc::new(GuardedTool {
        path: dir.path().join("..").join("outside.txt"),
        called: called.clone(),
    })]);
    let (dispatcher, events) = dispatcher(
        outside_registry,
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::WorkspaceAuto,
    );
    let port = Arc::new(common::ScriptedInteractionPort::new(vec![
        InteractionResponse::Approved {
            scope: GrantScope::FullAutoSession {
                ttl: Duration::from_secs(60),
            },
        },
    ]));
    let broker = Arc::new(InteractionBroker::new(
        port,
        InteractionPolicy::default(),
        events,
    ));
    let dispatcher = dispatcher.with_interactions(broker);

    for turn in [1, 2] {
        let results = dispatcher
            .dispatch(
                TurnId::new(turn),
                vec![call(turn, "guarded", ToolArgs::new())],
                &visible(&["guarded"]),
                &CancelToken::new(),
            )
            .await;
        assert!(results[0].is_success());
    }
    assert_eq!(called.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn deferred_permission_confirmation_denies_the_call() {
    let dir = tempfile::tempdir().unwrap();
    let called = Arc::new(AtomicUsize::new(0));
    let outside_registry = registry(vec![Arc::new(GuardedTool {
        path: dir.path().join("..").join("outside.txt"),
        called: called.clone(),
    })]);
    let (dispatcher, events) = dispatcher(
        outside_registry,
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::WorkspaceAuto,
    );
    let port = Arc::new(common::ScriptedInteractionPort::new(vec![
        InteractionResponse::Deferred,
    ]));
    let broker = Arc::new(InteractionBroker::new(
        port,
        InteractionPolicy::default(),
        events,
    ));
    let dispatcher = dispatcher.with_interactions(broker);

    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![call(1, "guarded", ToolArgs::new())],
            &visible(&["guarded"]),
            &CancelToken::new(),
        )
        .await;

    assert_eq!(
        results[0].error().map(|error| error.code),
        Some(ErrorCode::PermissionDenied)
    );
    assert_eq!(called.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_large_read_round_is_bounded_and_complete() {
    let dir = tempfile::tempdir().unwrap();
    let probe = Arc::new(Probe::default());
    let registry = registry(vec![Arc::new(ProbeTool {
        name: "read_a",
        risk: RiskLevel::ReadOnly,
        delay: Duration::from_millis(20),
        probe: probe.clone(),
    })]);
    let (dispatcher, _events) = dispatcher(
        registry,
        dir.path(),
        Duration::from_secs(5),
        PermissionLevel::FullAuto,
    );

    let calls: Vec<_> = (0..20)
        .map(|id| call(id, "read_a", ToolArgs::new()))
        .collect();
    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            calls,
            &visible(&["read_a"]),
            &CancelToken::new(),
        )
        .await;

    assert_eq!(results.len(), 20);
    assert!(results.iter().all(ToolResult::is_success));
    assert!(
        probe.max() <= 8,
        "at most eight reads run at once, saw {}",
        probe.max()
    );
}

/// Mutating, but declares that it may overlap: the sub-agent spawn shape.
struct ConcurrentWriterTool {
    probe: Arc<Probe>,
    delay: Duration,
}

#[async_trait]
impl Tool for ConcurrentWriterTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: "concurrent_write".to_owned(),
            description: "mutating but safe to overlap".to_owned(),
            risk: RiskLevel::Mutating,
            params: Vec::new(),
        }
    }

    fn concurrent(&self) -> bool {
        true
    }

    fn permission_requests(&self, _args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        Ok(Vec::new())
    }

    async fn call(&self, _args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        self.probe.enter();
        tokio::time::sleep(self.delay).await;
        self.probe.leave();
        ToolResult::success(ctx.call_id, "concurrent_write", "ok")
    }
}

#[tokio::test]
async fn a_tool_that_declares_concurrency_overlaps_its_siblings() {
    let dir = tempfile::tempdir().unwrap();
    let probe = Arc::new(Probe::default());
    let registry = registry(vec![Arc::new(ConcurrentWriterTool {
        probe: probe.clone(),
        delay: Duration::from_millis(60),
    })]);
    let (dispatcher, _events) = dispatcher(
        registry,
        dir.path(),
        Duration::from_secs(1),
        PermissionLevel::FullAuto,
    );

    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![
                call(1, "concurrent_write", ToolArgs::new()),
                call(2, "concurrent_write", ToolArgs::new()),
            ],
            &visible(&["concurrent_write"]),
            &CancelToken::new(),
        )
        .await;

    assert!(results.iter().all(ToolResult::is_success));
    assert_eq!(probe.max(), 2);
}
