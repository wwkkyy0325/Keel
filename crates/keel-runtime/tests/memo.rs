//! A turn's memo: an identical repeatable call is answered from the first one
//! until something may have written (ADR 0070).

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use keel_core::{
    ArgValue, CancelToken, Event, ParamKind, ParamSpec, PermissionLevel, PermissionRequest,
    RiskLevel, Tool, ToolArgs, ToolCallId, ToolCallRequest, ToolCtx, ToolError, ToolResult,
    ToolSchema, TurnId,
};
use keel_runtime::{EventLog, PermissionEngine, ShellTool, ToolDispatcher, ToolRegistry};

/// Counts how often it really ran and answers with the run number, so a reused
/// answer is visible in the content.
struct CountingTool {
    name: &'static str,
    repeatable: bool,
    runs: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for CountingTool {
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: self.name.to_owned(),
            description: "counts runs".to_owned(),
            risk: RiskLevel::Mutating,
            params: vec![ParamSpec {
                name: "detail".to_owned(),
                kind: ParamKind::String,
                required: false,
            }],
        }
    }

    fn permission_requests(&self, _args: &ToolArgs) -> Result<Vec<PermissionRequest>, ToolError> {
        Ok(Vec::new())
    }

    fn repeatable(&self, _args: &ToolArgs) -> bool {
        self.repeatable
    }

    async fn call(&self, _args: ToolArgs, ctx: &ToolCtx) -> ToolResult {
        let run = self.runs.fetch_add(1, Ordering::SeqCst) + 1;
        ToolResult::success(ctx.call_id, self.name, run.to_string())
    }
}

fn registry(tools: Vec<Arc<dyn Tool>>) -> Arc<ToolRegistry> {
    let mut registry = ToolRegistry::new();
    for tool in tools {
        registry.register(tool).unwrap();
    }
    Arc::new(registry)
}

fn dispatcher(registry: Arc<ToolRegistry>, root: &Path) -> (ToolDispatcher, Arc<EventLog>) {
    let events = Arc::new(EventLog::new());
    let permission = Arc::new(PermissionEngine::new(root, PermissionLevel::FullAuto).unwrap());
    (
        ToolDispatcher::new(registry, events.clone(), permission, Duration::from_secs(5)),
        events,
    )
}

fn call(id: u64, name: &str, detail: &str) -> ToolCallRequest {
    let mut args = ToolArgs::new();
    args.insert("detail", ArgValue::String(detail.to_owned()));
    ToolCallRequest {
        id: ToolCallId::new(id),
        name: name.to_owned(),
        args,
    }
}

fn visible(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// Whether each `ToolFinished` for `tool` was a memo hit, in call order.
fn reused_flags(events: &EventLog, tool: &str) -> Vec<bool> {
    events
        .snapshot()
        .into_iter()
        .filter_map(|record| match record.event {
            Event::ToolFinished {
                tool: name, reused, ..
            } if name == tool => Some(reused),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn an_identical_repeatable_call_is_answered_from_the_first() {
    let dir = tempfile::tempdir().unwrap();
    let runs = Arc::new(AtomicUsize::new(0));
    let registry = registry(vec![Arc::new(CountingTool {
        name: "probe",
        repeatable: true,
        runs: runs.clone(),
    })]);
    let (dispatcher, events) = dispatcher(registry, dir.path());

    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![call(1, "probe", "same"), call(2, "probe", "same")],
            &visible(&["probe"]),
            &CancelToken::new(),
        )
        .await;

    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert_eq!(results[0].content(), Some("1"));
    // The second answer is the first run's, under its own call id.
    assert_eq!(results[1].content(), Some("1"));
    assert_eq!(results[1].call_id, ToolCallId::new(2));
    assert_eq!(reused_flags(&events, "probe"), vec![false, true]);
}

#[tokio::test]
async fn a_tool_that_does_not_ask_to_be_repeated_always_runs() {
    let dir = tempfile::tempdir().unwrap();
    let runs = Arc::new(AtomicUsize::new(0));
    let registry = registry(vec![Arc::new(CountingTool {
        name: "probe",
        repeatable: false,
        runs: runs.clone(),
    })]);
    let (dispatcher, events) = dispatcher(registry, dir.path());

    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![call(1, "probe", "same"), call(2, "probe", "same")],
            &visible(&["probe"]),
            &CancelToken::new(),
        )
        .await;

    assert_eq!(runs.load(Ordering::SeqCst), 2);
    assert_eq!(results[1].content(), Some("2"));
    assert_eq!(reused_flags(&events, "probe"), vec![false, false]);
}

#[tokio::test]
async fn a_write_between_two_identical_calls_forgets_the_answer() {
    let dir = tempfile::tempdir().unwrap();
    let runs = Arc::new(AtomicUsize::new(0));
    let writer = Arc::new(AtomicUsize::new(0));
    let registry = registry(vec![
        Arc::new(CountingTool {
            name: "probe",
            repeatable: true,
            runs: runs.clone(),
        }),
        Arc::new(CountingTool {
            name: "writer",
            repeatable: false,
            runs: writer.clone(),
        }),
    ]);
    let (dispatcher, events) = dispatcher(registry, dir.path());

    // The writer may have changed what the probe reads, so the probe must run
    // again even though the second call looks exactly like the first.
    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![
                call(1, "probe", "same"),
                call(2, "writer", "same"),
                call(3, "probe", "same"),
            ],
            &visible(&["probe", "writer"]),
            &CancelToken::new(),
        )
        .await;

    assert_eq!(runs.load(Ordering::SeqCst), 2);
    assert_eq!(results[0].content(), Some("1"));
    assert_eq!(results[2].content(), Some("2"));
    assert_eq!(reused_flags(&events, "probe"), vec![false, false]);
}

#[tokio::test]
async fn a_new_turn_starts_with_an_empty_memo() {
    let dir = tempfile::tempdir().unwrap();
    let runs = Arc::new(AtomicUsize::new(0));
    let registry = registry(vec![Arc::new(CountingTool {
        name: "probe",
        repeatable: true,
        runs: runs.clone(),
    })]);
    let (dispatcher, _events) = dispatcher(registry, dir.path());

    for turn in 1..=2 {
        let results = dispatcher
            .dispatch(
                TurnId::new(turn),
                vec![call(1, "probe", "same")],
                &visible(&["probe"]),
                &CancelToken::new(),
            )
            .await;
        assert!(results[0].is_success());
    }

    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_read_only_command_runs_once() {
    // `whoami` is a program the read-only classifier knows and every platform
    // ships. The fixture used to be `ls`, which is not a program on Windows: the
    // call failed with `program not found` and the memo was never reached.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "x").unwrap();
    let registry = registry(vec![Arc::new(ShellTool::new(vec!["whoami".to_owned()]))]);
    let (dispatcher, events) = dispatcher(registry, dir.path());

    let mut args = ToolArgs::new();
    args.insert("program", ArgValue::String("whoami".to_owned()));
    let listing = |id: u64| ToolCallRequest {
        id: ToolCallId::new(id),
        name: "shell".to_owned(),
        args: args.clone(),
    };

    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![listing(1), listing(2)],
            &visible(&["shell"]),
            &CancelToken::new(),
        )
        .await;

    assert!(
        results.iter().all(ToolResult::is_success),
        "{:?}",
        results
            .iter()
            .map(|result| result.error().map(|error| error.message.clone()))
            .collect::<Vec<_>>()
    );
    let first = results[0].content().unwrap_or_default();
    assert!(!first.trim().is_empty(), "{first}");
    assert_eq!(results[1].content(), Some(first));
    assert_eq!(reused_flags(&events, "shell"), vec![false, true]);
}

#[tokio::test]
async fn the_arguments_are_part_of_the_key() {
    let dir = tempfile::tempdir().unwrap();
    let runs = Arc::new(AtomicUsize::new(0));
    let registry = registry(vec![Arc::new(CountingTool {
        name: "probe",
        repeatable: true,
        runs: runs.clone(),
    })]);
    let (dispatcher, _events) = dispatcher(registry, dir.path());

    let results = dispatcher
        .dispatch(
            TurnId::new(1),
            vec![call(1, "probe", "one"), call(2, "probe", "two")],
            &visible(&["probe"]),
            &CancelToken::new(),
        )
        .await;

    assert_eq!(runs.load(Ordering::SeqCst), 2);
    assert_eq!(results[0].content(), Some("1"));
    assert_eq!(results[1].content(), Some("2"));
}
