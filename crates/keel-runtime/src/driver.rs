use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use keel_core::{
    detect_secret, estimate_tokens, redact_secrets, AcceptanceItem, Answer, ArgValue, BuildCtx,
    CancelToken, CommitCtx, CommitDecision, ContextMessage, ContextSnapshot, ErrorCode, Event,
    EventSink, InteractionId, InteractionRequest, InteractionResponse, KernelError, Message,
    MessageRole, ModelChunk, ModelError, ModelProvider, ModelRequest, ModelRole, ModelRoute,
    OnTimeout, Policy, ReasoningLevel, RiskLevel, SecretKind, SegmentRecord, Session,
    SessionSnapshot, TodoList, TodoState, TodoStatus, ToolArgs, ToolCallId, ToolCallRequest,
    ToolError, ToolOutcome, ToolResult, TurnEvent, TurnRecord, TurnState, VerificationMode,
    VerificationReport,
};

use crate::background::BackgroundTasks;
use crate::context::{render_covered_index, ContextBuilder};
use crate::dispatch::ToolDispatcher;
use crate::event_log::EventLog;
use crate::fsm::TurnFsm;
use crate::governor::{ContextGovernor, PressureLevel};
use crate::interaction::InteractionBroker;
use crate::interjection::{InterjectionPush, InterjectionQueue};
use crate::permission::PermissionEngine;
use crate::registry::ToolRegistry;
use crate::summarizer::{
    clip_to_tokens, memo_budget, split_segment_memo, transcript_text, trim_to_budget, Summarizer,
    MEMO_BUDGET_MIN_TOKENS, MIN_TRANSCRIPT_TOKENS, SUMMARY_INPUT_MARGIN,
};
use crate::summary::{compact_args, summarize_output};
use crate::verification::AcceptanceVerifier;

/// How long a model call may stay silent (connect, or between chunks).
const MODEL_CALL_TIMEOUT: Duration = Duration::from_secs(300);
const SUMMARY_TIMEOUT: Duration = Duration::from_secs(30);
/// Rewrite the rolling summary at most once every this many seals unless the
/// pressure demands it. Every rewrite changes the history prefix, so a seal
/// streak otherwise pays a cache miss per turn and discards recent topics.
const SUMMARY_EVERY_SEALS: u32 = 3;
/// Bounds how many times one turn restarts itself because the model stopped
/// while its task list still had unfinished items.
const MAX_CONTINUATIONS: u32 = 6;
/// One retry for a transient model-output failure such as malformed tool JSON.
const MAX_MODEL_RETRIES: u32 = 1;
use crate::TurnLimits;

/// Host-side mechanism switches used by ablations.
///
/// Defaults keep every mechanism on. These are evaluation controls, not
/// variant policy: they exist so one mechanism can be removed while the
/// prompt, model and workload stay fixed.
#[derive(Debug, Clone, Copy)]
pub struct KernelOptions {
    pub recall: bool,
    pub memo: bool,
    /// Bound live tool results with the same head/tail summary used for history.
    pub bounded_tools: bool,
    /// Keep the turn-start message list in the outcome. Off by default: the
    /// snapshot is large and only a host that persists it needs the copy.
    pub capture_context: bool,
    /// Rewrite the rolling summary at most once per this many seals, unless
    /// pressure reaches Amber. The records of skipped seals stay in context.
    pub summary_every_seals: u32,
}

impl Default for KernelOptions {
    fn default() -> Self {
        Self {
            recall: true,
            memo: true,
            bounded_tools: true,
            capture_context: false,
            summary_every_seals: SUMMARY_EVERY_SEALS,
        }
    }
}

/// Host configuration that is not one of the seven policy questions.
pub struct TurnDriverConfig {
    pub events: Arc<EventLog>,
    pub permissions: Arc<PermissionEngine>,
    pub interactions: Arc<InteractionBroker>,
    pub system_prompt: String,
    pub max_output_tokens: u32,
    /// Model hard capacity; `context.budget_tokens` is the working set.
    pub context_window: u32,
    pub limits: TurnLimits,
    /// Kernel-owned task list. The host seeds it and the `todo` tool edits it.
    pub todos: Option<Arc<Mutex<TodoList>>>,
    /// Host-owned background commands; their results enter at a safe point.
    pub background: Option<Arc<dyn BackgroundTasks>>,
    pub options: KernelOptions,
}

const WRAP_UP: &str = "Context is nearly exhausted. Do not start new work. \
Finish the step in flight, then report: goal, done, pending, artifacts, decisions.";

const FINAL_CALL: &str = "This is the last model call for this turn and tools \
are disabled. Report what you completed, what is still pending, and the files \
or commands you changed. Do not claim a check ran unless you saw its output.";

/// Tools whose success can change the workspace. A shell call that only runs
/// tests is not counted, so it cannot trigger a second verification run.
const WORKSPACE_MUTATING_TOOLS: &[&str] = &[
    "write_file",
    "edit_file",
    "multi_edit",
    "apply_edits",
    "move_file",
    "delete_file",
    "make_dir",
    "restore_file",
];

fn mutates_workspace(name: &str) -> bool {
    WORKSPACE_MUTATING_TOOLS.contains(&name)
}

/// A shell call is invisible to the file tools; the model can mark a command
/// that writes to the workspace with `mutates: true`.
fn call_mutates_workspace(call: &ToolCallRequest) -> bool {
    mutates_workspace(&call.name)
        || (call.name == "shell"
            && matches!(call.args.get("mutates"), Some(ArgValue::Boolean(true))))
}

/// The workspace paths a successful mutating call touched. A shell call is
/// not listed, so a selector falls back when only shell ran.
fn changed_paths(call: &ToolCallRequest) -> Vec<PathBuf> {
    let path = |key: &str| match call.args.get(key) {
        Some(ArgValue::String(value)) => Some(PathBuf::from(value)),
        _ => None,
    };
    match call.name.as_str() {
        "move_file" => ["from", "to"].into_iter().filter_map(path).collect(),
        "apply_edits" => match call.args.get("paths") {
            Some(ArgValue::StringList(values)) => values
                .iter()
                .map(|value| PathBuf::from(value.as_str()))
                .collect(),
            _ => Vec::new(),
        },
        "write_file" | "edit_file" | "multi_edit" | "delete_file" | "make_dir" | "restore_file" => {
            path("path").into_iter().collect()
        }
        _ => Vec::new(),
    }
}

/// Chooses acceptance items from the paths a turn changed. The host decides
/// which checks apply; the kernel only reports the paths.
pub type AcceptanceSelector = Arc<dyn Fn(&[PathBuf]) -> Vec<AcceptanceItem> + Send + Sync>;

#[derive(Default)]
struct TurnStats {
    model_calls: u32,
    tool_calls: u32,
    interactions: u32,
    deferred: Vec<InteractionId>,
    usage: keel_core::TokenUsage,
    reasoning: ReasoningLevel,
    consecutive_tool_failures: u32,
    empty_rounds: u32,
    previous_failed_call: Option<(String, ToolArgs)>,
    verification_reprompts: u32,
    continuations: u32,
    verification: Option<VerificationReport>,
    /// At least one workspace-changing tool call succeeded this turn.
    workspace_changed: bool,
    /// Paths the successful mutating calls touched, as written by the model.
    changed_paths: Vec<PathBuf>,
    awaiting_wrap_up: bool,
    wrap_up_report: Option<String>,
    answer: Answer,
    tool_summaries: Vec<keel_core::ToolSummary>,
    context: Option<ContextSnapshot>,
}

struct AcceptancePlan {
    items: Vec<AcceptanceItem>,
    selector: Option<AcceptanceSelector>,
    max_reprompts: u32,
    /// Skip the checks on a turn that did not change the workspace.
    only_after_changes: bool,
}

/// Terminal result of one turn.
#[derive(Debug, Clone)]
pub struct TurnOutcome {
    pub turn_id: keel_core::TurnId,
    pub state: TurnState,
    pub text: String,
    pub error: Option<KernelError>,
    pub deferred_interactions: Vec<InteractionId>,
    /// User messages that arrived too late for a safe point. The host shows
    /// them so they are not silently lost.
    pub late_interjections: Vec<String>,
    /// Secret-like input seen at turn start. The turn still runs; the host
    /// surfaces the notice with this turn's result.
    pub secret_warning: Option<SecretKind>,
    /// Model calls spent in this turn, including the final answer call and any
    /// summary call.
    pub model_calls: u32,
    /// Token usage summed over model calls in this turn.
    pub usage: keel_core::TokenUsage,
    /// Wall-clock duration of the turn.
    pub duration_ms: u64,
    /// Final kernel-owned reasoning level for this turn.
    pub reasoning_level: ReasoningLevel,
    /// Last acceptance report, when the host supplied a checklist.
    pub verification: Option<VerificationReport>,
    /// The turn-start message list, when `capture_context` is enabled.
    pub context: Option<ContextSnapshot>,
    /// Model text produced after the context wrap-up instruction, kept for
    /// the segment record. It is not a substitute for the final answer.
    pub wrap_up_report: Option<String>,
    /// User-visible result of the turn, separate from the transcript in
    /// `text`.
    pub answer: Answer,
}

impl TurnOutcome {
    pub fn is_done(&self) -> bool {
        self.state == TurnState::Done
    }

    pub fn is_cancelled(&self) -> bool {
        self.state == TurnState::Cancelled
    }
}

/// Drives one turn through Observe -> Solve -> Act -> Verify -> Converge.
pub struct TurnDriver<M> {
    model: M,
    tools: Arc<ToolRegistry>,
    context: ContextBuilder,
    policy: Arc<dyn Policy>,
    events: Arc<EventLog>,
    interactions: Arc<InteractionBroker>,
    dispatcher: ToolDispatcher,
    system_prompt: String,
    max_output_tokens: u32,
    limits: TurnLimits,
    workspace_root: PathBuf,
    acceptance: Option<AcceptancePlan>,
    session: Mutex<Session>,
    context_window: u32,
    output_reserve: u32,
    /// The profile's base budget until a real signal raises it. Monotonic for
    /// the engine's lifetime, so the history prefix (and its cache) stays
    /// stable across turns.
    context_budget: AtomicU32,
    /// Escalation ceiling: the profile's maximum, bounded by the model
    /// capacity after the output reserve.
    context_cap: u32,
    /// Measured difference between reported input tokens and the kernel
    /// estimate: tool schemas and provider template overhead.
    overhead: AtomicU64,
    summarizer: Option<Arc<dyn Summarizer>>,
    /// Where long tool outputs are spilled. `None` uses
    /// `<workspace>/.keel/outputs`.
    outputs_dir: Option<PathBuf>,
    todos: Option<Arc<Mutex<TodoList>>>,
    /// The list revision this turn opened with. A model edit moves it, which is
    /// how `unfinished_todos` tells an inherited list from one this turn is
    /// working (ADR 0076).
    todo_revision_at_start: AtomicU32,
    background: Option<Arc<dyn BackgroundTasks>>,
    options: KernelOptions,
    /// Pressure read on the previous turn; the summary update happens before
    /// this turn's context is assembled, so this is the freshest signal.
    last_level: Mutex<PressureLevel>,
    /// Seals since the last summary rewrite. Rewriting on every seal breaks
    /// the cached prefix and drops still-recent topics; the index and the
    /// uncovered records cover the gap between rewrites.
    seals_since_summary: AtomicU32,
    next_turn: AtomicU64,
    /// User messages that arrived mid-turn, delivered at safe points.
    interjections: InterjectionQueue,
    /// The running turn id, or 0 when idle. Used to stamp queued events.
    active_turn: AtomicU64,
}

impl<M: ModelProvider> TurnDriver<M> {
    pub fn new(
        model: M,
        tools: Arc<ToolRegistry>,
        context: ContextBuilder,
        policy: Arc<dyn Policy>,
        config: TurnDriverConfig,
    ) -> Self {
        let dispatcher = ToolDispatcher::new(
            tools.clone(),
            config.events.clone(),
            config.permissions.clone(),
            config.limits.call_deadline,
        )
        .with_interactions(config.interactions.clone());
        let recipe = policy.context_recipe();
        let base = recipe.budget_tokens.max(1);
        let capacity = config
            .context_window
            .saturating_sub(config.max_output_tokens);
        // Never below the base: a model smaller than the profile is a host
        // configuration problem, not a reason to shrink the ladder below it.
        let context_cap = recipe.max_budget_tokens.max(base).min(capacity.max(base));
        Self {
            model,
            tools,
            context,
            policy,
            events: config.events,
            interactions: config.interactions,
            dispatcher,
            system_prompt: config.system_prompt,
            max_output_tokens: config.max_output_tokens,
            limits: config.limits,
            workspace_root: config.permissions.root().to_path_buf(),
            acceptance: None,
            session: Mutex::new(Session::new()),
            context_window: config.context_window,
            output_reserve: config.max_output_tokens,
            context_budget: AtomicU32::new(base),
            context_cap,
            overhead: AtomicU64::new(0),
            summarizer: None,
            outputs_dir: None,
            todos: config.todos,
            todo_revision_at_start: AtomicU32::new(0),
            background: config.background,
            options: config.options,
            last_level: Mutex::new(PressureLevel::Green),
            seals_since_summary: AtomicU32::new(0),
            next_turn: AtomicU64::new(1),
            interjections: InterjectionQueue::default(),
            active_turn: AtomicU64::new(0),
        }
    }

    /// Enables model-written summaries for large sealed segments.
    pub fn with_summarizer(mut self, summarizer: Arc<dyn Summarizer>) -> Self {
        self.summarizer = Some(summarizer);
        self
    }

    /// Rewrites the summary every this many seals (at least one) unless the
    /// pressure reaches Amber. The default is three.
    pub fn with_summary_cadence(mut self, every_seals: u32) -> Self {
        self.options.summary_every_seals = every_seals.max(1);
        self
    }

    /// Whether this seal should rewrite the rolling summary.
    ///
    /// Called once per seal: Amber pressure (or worse) rewrites immediately;
    /// otherwise every third seal does. A skipped seal leaves its record
    /// uncovered, so the structured record carries it until the next rewrite.
    fn summary_due(&self) -> bool {
        let pressure = *self
            .last_level
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let seals = self
            .seals_since_summary
            .load(Ordering::Relaxed)
            .saturating_add(1);
        let due =
            pressure >= PressureLevel::Amber || seals >= self.options.summary_every_seals.max(1);
        self.seals_since_summary
            .store(if due { 0 } else { seals }, Ordering::Relaxed);
        due
    }

    /// Sets where long tool outputs spill. The host should allow reads on this
    /// directory through the permission engine so the model can follow the
    /// marker.
    pub fn with_outputs_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.outputs_dir = Some(dir.into());
        self
    }

    /// Enables host-provided acceptance checks at the `Verify` phase.
    pub fn with_acceptance(mut self, items: Vec<AcceptanceItem>, max_reprompts: u32) -> Self {
        self.acceptance = Some(AcceptancePlan {
            items,
            selector: None,
            max_reprompts,
            only_after_changes: false,
        });
        self
    }

    /// Acceptance checks that only run when the turn changed the workspace.
    /// A conversational turn costs no test command.
    pub fn with_acceptance_after_changes(
        mut self,
        items: Vec<AcceptanceItem>,
        max_reprompts: u32,
    ) -> Self {
        self.acceptance = Some(AcceptancePlan {
            items,
            selector: None,
            max_reprompts,
            only_after_changes: true,
        });
        self
    }

    /// Acceptance checks chosen from the paths the turn changed. The selector
    /// runs once, after the model stops; an empty list finishes without a
    /// check. A conversational turn never calls the selector.
    pub fn with_acceptance_selector(
        mut self,
        selector: AcceptanceSelector,
        max_reprompts: u32,
    ) -> Self {
        self.acceptance = Some(AcceptancePlan {
            items: Vec::new(),
            selector: Some(selector),
            max_reprompts,
            only_after_changes: true,
        });
        self
    }

    /// Captures the session for a host store. The kernel stays unaware of the
    /// backend; the host decides where the snapshot lives.
    pub fn session_snapshot(&self) -> SessionSnapshot {
        self.session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .snapshot()
    }

    /// Host-facing permission mode switch. A UI can offer `full_auto` without
    /// waiting for a tool to ask; the grant still expires with `ttl`.
    pub fn escalate_full_auto(&self, ttl: Duration) {
        self.dispatcher.escalate_full_auto(ttl);
        self.events.append(Event::PermissionGranted {
            turn_id: keel_core::TurnId::new(0),
            scope: "full_auto".to_owned(),
            path: None,
            access: None,
            ttl_ms: Some(ttl.as_millis().min(u128::from(u64::MAX)) as u64),
        });
    }

    /// Drops session grants and returns to the profile's base level.
    pub fn revoke_permission_grants(&self) {
        self.dispatcher.revoke_grants();
        self.events.append(Event::PermissionRevoked {
            turn_id: keel_core::TurnId::new(0),
            scope: "all".to_owned(),
        });
    }

    /// Switches the permission level for the rest of the session. Session
    /// grants are dropped, so a downgrade takes effect immediately.
    pub fn set_permission_level(&self, level: keel_core::PermissionLevel) {
        self.dispatcher.set_permission_level(level);
        self.revoke_permission_grants();
    }

    /// The effective level, including an active full-auto grant.
    pub fn permission_level(&self) -> keel_core::PermissionLevel {
        self.dispatcher.permission_level()
    }

    /// The configured level, without a session grant.
    pub fn base_permission_level(&self) -> keel_core::PermissionLevel {
        self.dispatcher.base_permission_level()
    }

    /// Adds a scope for the rest of the session. Unlike a grant, it survives a
    /// full-auto toggle and lives until the process exits.
    pub fn add_root(
        &self,
        path: impl AsRef<std::path::Path>,
        access: keel_core::AccessKind,
    ) -> Result<crate::permission::RootScope, keel_core::KernelError> {
        let scope = self.dispatcher.add_root(path, access)?;
        self.events.append(Event::PermissionGranted {
            turn_id: keel_core::TurnId::new(0),
            scope: "path".to_owned(),
            path: Some(scope.path.display().to_string()),
            access: Some(scope.access),
            ttl_ms: None,
        });
        Ok(scope)
    }

    /// Continues a stored session instead of starting an empty one.
    pub fn with_session(mut self, session: Session) -> Self {
        self.session = Mutex::new(session);
        self
    }

    /// Queues a user message for the running turn. It is delivered at the next
    /// safe point; the host reports `Full` or `Duplicate` to the user.
    pub fn interject(&self, text: &str) -> InterjectionPush {
        let outcome = self.interjections.push(text);
        let active = self.active_turn.load(Ordering::Relaxed);
        if let InterjectionPush::Queued(id) = outcome {
            if active != 0 {
                self.events.append(Event::InterjectionQueued {
                    turn_id: keel_core::TurnId::new(active),
                    id,
                    text: text.trim().to_owned(),
                });
            }
        }
        outcome
    }

    /// Runs one turn. The returned state is always terminal.
    pub async fn run(&self, input: &str, cancel: CancelToken) -> TurnOutcome {
        let started = std::time::Instant::now();
        let turn_id = keel_core::TurnId::new(self.next_turn.fetch_add(1, Ordering::Relaxed));
        self.active_turn.store(turn_id.get(), Ordering::Relaxed);
        let mut fsm = TurnFsm::new();
        let mut text = String::new();
        self.events.append(Event::TurnStarted {
            turn_id,
            input: input.to_owned(),
        });
        let secret_warning = detect_secret(input);
        if let Some(kind) = secret_warning {
            self.events.append(Event::SecretWarning {
                turn_id,
                kind: kind.as_str().to_owned(),
            });
        }

        // A list that closed with the previous turn recorded a finished task;
        // the next user input is new work and gets a fresh list. A host lock
        // is never cleared here.
        if let Some(todos) = &self.todos {
            let (reset, revision) = {
                let mut todos = todos
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if todos.state.is_closed() && !todos.locked {
                    todos.reset();
                    (
                        Some((todos.revision, todos.state.as_str().to_owned())),
                        todos.revision,
                    )
                } else {
                    (None, todos.revision)
                }
            };
            // Items an earlier turn left open are context, not work. The
            // revision this turn opens with is what marks them untouched: a
            // model that takes one up edits the list and moves it.
            self.todo_revision_at_start
                .store(revision, Ordering::Relaxed);
            if let Some((revision, state)) = reset {
                self.events.append(Event::TodoUpdated {
                    turn_id,
                    revision,
                    items: 0,
                    in_progress: None,
                    state,
                });
            }
        }

        let deadline = tokio::time::Instant::now() + self.limits.turn_timeout;
        let mut stats = TurnStats::default();
        let result = self
            .run_inner(
                turn_id, input, &cancel, deadline, &mut fsm, &mut text, &mut stats,
            )
            .await;

        let mut error = None;
        if let Err(failure) = result {
            if matches!(failure, KernelError::Cancelled { .. }) {
                let _ = self.step(&mut fsm, turn_id, TurnEvent::Cancel);
            } else {
                error = Some(failure);
                let _ = self.step(&mut fsm, turn_id, TurnEvent::Fail);
            }
        }

        if !fsm.state().is_terminal() {
            error = Some(KernelError::Internal {
                message: format!("turn ended in non-terminal state {}", fsm.state()),
            });
            let _ = self.step(&mut fsm, turn_id, TurnEvent::Fail);
        }

        // Anything still queued missed the last safe point; report it rather
        // than silently dropping it.
        let mut late_interjections = Vec::new();
        for item in self.interjections.drain() {
            self.events.append(Event::InterjectionDropped {
                turn_id,
                id: item.id,
                text: item.text.clone(),
                reason: "turn ended before a safe point".to_owned(),
            });
            late_interjections.push(item.text);
        }
        self.active_turn.store(0, Ordering::Relaxed);

        let state = fsm.state();
        if state == TurnState::Cancelled {
            self.events.append(Event::TurnCancelled { turn_id, state });
        } else {
            self.events.append(Event::TurnFinished {
                turn_id,
                state,
                text: text.clone(),
            });
        }

        self.events.append(Event::TurnReport {
            turn_id,
            state,
            tool_calls: stats.tool_calls,
            interactions: stats.interactions,
            deferred: stats.deferred.len(),
        });

        if let Some(report) = &stats.wrap_up_report {
            stats.answer.notes = Some(report.clone());
        }
        for interaction in &stats.deferred {
            stats
                .answer
                .record_pending(format!("interaction {} was deferred", interaction.get()));
        }
        stats.answer.verification = stats.verification.clone();
        // A turn that was cancelled or failed after streaming keeps that
        // text, so the view does not lose it and the record shows where the
        // turn stopped.
        if (state == TurnState::Cancelled || error.is_some())
            && stats.answer.body.trim().is_empty()
            && !text.trim().is_empty()
        {
            stats.answer.set_body(text.trim());
        }
        if stats.answer.body.trim().is_empty() {
            if let Some(report) = &stats.wrap_up_report {
                stats.answer.set_body(report);
            }
        }
        stats.answer.missing = stats.answer.body.trim().is_empty();

        let artifacts: Vec<String> = stats
            .answer
            .changes
            .iter()
            .map(|change| change.path.clone())
            .collect();
        let pending: Vec<String> = stats
            .answer
            .pending
            .iter()
            .map(|item| item.description.clone())
            .collect();
        let verified = stats
            .verification
            .as_ref()
            .map(|report| report.passed())
            .unwrap_or(false);
        // An interrupted turn stays in the history: the user's input (and any
        // streamed answer) is what the next message is continuing from. The
        // marker keeps the model from treating a partial answer as complete.
        let cancelled_body;
        let body: &str = if state == TurnState::Cancelled {
            let partial = stats.answer.body.trim();
            cancelled_body = if partial.is_empty() {
                String::new()
            } else {
                format!("{partial}\n\n[the user interrupted this turn; the answer is incomplete]")
            };
            &cancelled_body
        } else {
            &stats.answer.body
        };
        self.session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .record_turn(TurnRecord {
                input,
                text: body,
                tools: &stats.tool_summaries,
                artifacts: &artifacts,
                pending: &pending,
                verified,
            });

        // Whatever is still open belongs to the request that just ended. The
        // next question gets answered on its own terms, not as the remainder of
        // this one (ADR 0076).
        if let Some(todos) = &self.todos {
            todos
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .carry_leftovers();
        }

        TurnOutcome {
            turn_id,
            state,
            text,
            error,
            deferred_interactions: stats.deferred,
            late_interjections,
            secret_warning,
            model_calls: stats.model_calls,
            usage: stats.usage,
            duration_ms: started.elapsed().as_millis() as u64,
            reasoning_level: stats.reasoning,
            verification: stats.verification,
            context: stats.context,
            wrap_up_report: stats.wrap_up_report,
            answer: stats.answer,
        }
    }

    fn deliver_interjections(&self, turn_id: keel_core::TurnId, messages: &mut Vec<Arc<Message>>) {
        for item in self.interjections.drain() {
            self.events.append(Event::InterjectionDelivered {
                turn_id,
                id: item.id,
                text: item.text.clone(),
            });
            messages.push(Arc::new(Message::user(format!(
                "[user interjection] {}",
                item.text
            ))));
        }
    }

    fn current_context_budget(&self) -> u32 {
        self.context_budget.load(Ordering::Relaxed)
    }

    /// The working set in force, including any ladder escalation. Hosts use
    /// this for status displays; the base lives in the policy recipe.
    pub fn working_set(&self) -> u32 {
        self.current_context_budget()
    }

    /// Raises the working set when the content genuinely does not fit, up to
    /// the profile's maximum and the model capacity. Monotonic for the
    /// engine's lifetime so the history prefix stays cache-friendly.
    fn escalate_context(&self, turn_id: keel_core::TurnId, reason: &str) -> bool {
        let from = self.current_context_budget();
        if from >= self.context_cap {
            return false;
        }
        let to = from.saturating_mul(2).min(self.context_cap);
        if to <= from {
            return false;
        }
        self.context_budget.store(to, Ordering::Relaxed);
        self.events.append(Event::ContextEscalated {
            turn_id,
            from,
            to,
            reason: reason.to_owned(),
        });
        true
    }

    fn escalate_reasoning(&self, turn_id: keel_core::TurnId, stats: &mut TurnStats, reason: &str) {
        let from = stats.reasoning;
        let to = from.next();
        if to == from {
            return;
        }
        stats.reasoning = to;
        stats.consecutive_tool_failures = 0;
        stats.empty_rounds = 0;
        self.events.append(Event::ReasoningEscalated {
            turn_id,
            from: from.as_str().to_owned(),
            to: to.as_str().to_owned(),
            reason: reason.to_owned(),
        });
    }

    // The FSM, text buffer and stats are separate borrows by design; bundling
    // them into one struct would hide which part of the turn is being mutated.
    #[allow(clippy::too_many_arguments)]
    async fn run_inner(
        &self,
        turn_id: keel_core::TurnId,
        input: &str,
        cancel: &CancelToken,
        deadline: tokio::time::Instant,
        fsm: &mut TurnFsm,
        text: &mut String,
        stats: &mut TurnStats,
    ) -> Result<(), KernelError> {
        self.step(fsm, turn_id, TurnEvent::Ready)?;
        if cancel.is_cancelled() {
            return Err(KernelError::Cancelled { stage: "observe" });
        }

        // Tool schemas and provider framing are invisible to the estimate;
        // after the first call their measured cost is reserved up front.
        let overhead = self
            .overhead
            .load(Ordering::Relaxed)
            .min(u64::from(u32::MAX)) as u32;
        let mut recipe = self.policy.context_recipe();
        // The profile's budget is the base; the ladder may have raised it.
        let mut working_set = self.current_context_budget().saturating_sub(overhead);
        recipe.budget_tokens = working_set;
        let mut governor =
            ContextGovernor::new(self.context_window, working_set, self.output_reserve);
        let (change, transcript, opened_topic, sealed_record, absorbable, previous_summary) = {
            let mut session = self
                .session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let change = session.begin_turn(input);
            let transcript = change.sealed.and_then(|id| session.sealed_transcript(id));
            let opened_topic = change.opened.and_then(|_| {
                session
                    .segments()
                    .last()
                    .map(|segment| segment.topic.clone())
            });
            let sealed_record = change.sealed.and_then(|id| session.record(id));
            let absorbable = session.absorbable_records(change.sealed);
            let previous_summary = session.summary().map(|summary| summary.text.clone());
            (
                change,
                transcript,
                opened_topic,
                sealed_record,
                absorbable,
                previous_summary,
            )
        };
        if let Some(segment_id) = change.sealed {
            self.events.append(Event::SegmentSealed {
                turn_id,
                segment_id,
                reason: change.reason.clone().unwrap_or_default(),
            });
        }
        if let Some(skip) = &change.skipped {
            self.events.append(Event::CompressionSkipped {
                turn_id,
                segment_id: skip.segment_id,
                missing: skip.missing.clone(),
            });
        }
        for key in &change.promoted {
            self.events.append(Event::FactPromoted {
                turn_id,
                key: key.clone(),
            });
        }
        for key in &change.forgotten {
            self.events.append(Event::FactForgotten {
                turn_id,
                key: key.clone(),
            });
        }
        for segment_id in &change.folded {
            self.events.append(Event::SegmentFolded {
                turn_id,
                segment_id: *segment_id,
            });
        }
        if let (Some(segment_id), Some(topic)) = (change.opened, opened_topic) {
            self.events.append(Event::SegmentOpened {
                turn_id,
                segment_id,
                topic,
            });
        }

        // A rewritten summary every third seal, or at Amber pressure. The
        // structured records stay the fallback when the call fails or the
        // rewrite is deferred, and open items are never absorbed.
        if self.options.memo && change.sealed.is_some() && self.summary_due() {
            if let (Some(summarizer), Some(segment_id), Some(record), Some(messages)) = (
                self.summarizer.as_ref(),
                change.sealed,
                sealed_record.as_ref(),
                transcript.as_ref(),
            ) {
                let compact = {
                    let level = *self
                        .last_level
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    level >= PressureLevel::Orange
                };
                let budget = if compact {
                    (memo_budget(recipe.budget_tokens) / 2).max(MEMO_BUDGET_MIN_TOKENS)
                } else {
                    memo_budget(recipe.budget_tokens)
                };
                let max_input = self
                    .context_window
                    .saturating_sub(budget)
                    .saturating_sub(SUMMARY_INPUT_MARGIN);

                let mut input_text = String::from("[previous summary]\n");
                match &previous_summary {
                    Some(text) => input_text.push_str(text),
                    None => input_text.push_str("(none)"),
                }
                input_text.push_str("\n\n[newest segment record]\n");
                input_text.push_str(&render_summary_record(segment_id, record));

                let mut lines: Vec<String> = Vec::new();
                let mut included: Vec<u32> = Vec::new();
                let mut fixed_tokens = estimate_tokens(&input_text);
                for (id, older) in absorbable.iter().rev() {
                    let line = render_summary_record(*id, older);
                    let tokens = estimate_tokens(&line);
                    if fixed_tokens
                        .saturating_add(tokens)
                        .saturating_add(MIN_TRANSCRIPT_TOKENS)
                        > max_input
                    {
                        break;
                    }
                    fixed_tokens = fixed_tokens.saturating_add(tokens);
                    lines.push(line);
                    included.push(*id);
                }
                lines.reverse();
                included.reverse();
                input_text.push_str("\n[older finished segments]\n");
                for line in &lines {
                    input_text.push_str(line);
                }

                let transcript_budget = max_input
                    .saturating_sub(fixed_tokens)
                    .max(MIN_TRANSCRIPT_TOKENS);
                let transcript_body = transcript_text(messages);
                let transcript_body = clip_to_tokens(&transcript_body, transcript_budget);
                input_text.push_str("\n[newest segment transcript]\n");
                input_text.push_str(&transcript_body);
                input_text.push('\n');

                let mut covers = Vec::new();
                if record.pending.is_empty() {
                    covers.push(segment_id);
                }
                covers.extend(included.iter().copied());

                if !covers.is_empty() {
                    let result = tokio::select! {
                        _ = cancel.cancelled() => None,
                        result = tokio::time::timeout(
                            SUMMARY_TIMEOUT,
                            summarizer.summarize(&input_text, budget, cancel),
                        ) => Some(result),
                    };
                    match result {
                        Some(Ok(Ok(summary))) => {
                            // The same call carries a short memo of the
                            // segment it sealed; recall returns it later.
                            let (memo, summary_text) = split_segment_memo(&summary.text);
                            let mut session = self
                                .session
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            if let Some(memo) = memo {
                                session.set_segment_memo(segment_id, &memo);
                            }
                            let revision = session.set_summary(&summary_text, &covers, budget);
                            drop(session);
                            if let Some(revision) = revision {
                                stats.usage.input_tokens = stats
                                    .usage
                                    .input_tokens
                                    .saturating_add(summary.usage.input_tokens);
                                stats.usage.output_tokens = stats
                                    .usage
                                    .output_tokens
                                    .saturating_add(summary.usage.output_tokens);
                                stats.usage.cached_input_tokens = stats
                                    .usage
                                    .cached_input_tokens
                                    .saturating_add(summary.usage.cached_input_tokens);
                                stats.model_calls = stats.model_calls.saturating_add(1);
                                self.events.append(Event::SummaryUpdated {
                                    turn_id,
                                    revision,
                                    covers,
                                    chars: summary_text.chars().count() as u32,
                                    budget,
                                    fallback: false,
                                });
                            }
                        }
                        Some(Ok(Err(error))) => {
                            self.apply_fallback_summary(
                                turn_id,
                                segment_id,
                                record,
                                &absorbable,
                                &covers,
                                previous_summary.as_deref(),
                                budget,
                            );
                            let mut session = self
                                .session
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            session.mark_summary_missing();
                            drop(session);
                            self.events.append(Event::SummaryFailed {
                                turn_id,
                                reason: format!("{error:?}"),
                            });
                        }
                        Some(Err(_)) => {
                            self.apply_fallback_summary(
                                turn_id,
                                segment_id,
                                record,
                                &absorbable,
                                &covers,
                                previous_summary.as_deref(),
                                budget,
                            );
                            let mut session = self
                                .session
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            session.mark_summary_missing();
                            drop(session);
                            self.events.append(Event::SummaryFailed {
                                turn_id,
                                reason: "timeout".to_owned(),
                            });
                        }
                        None => {}
                    }
                }
            }
        }

        let (history, records, facts, summary, recalled, session_growth, covered_index) = {
            let session = self
                .session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                session.history(),
                session.records(),
                session.all_facts(),
                session.summary().cloned(),
                if self.options.recall {
                    session.recall(input)
                } else {
                    Vec::new()
                },
                session.last_turn_tokens(),
                render_covered_index(&session.covered_index()),
            )
        };
        // The summary is a rewrite and can drop a topic; the index keeps the
        // covered segments discoverable next to it.
        let summary_view = summary.map(|summary| {
            let mut text = summary.text;
            if !covered_index.trim().is_empty() {
                text.push_str("\n\n[covered segments]\n");
                text.push_str(&covered_index);
            }
            keel_core::SessionSummary { text, ..summary }
        });
        let used = estimate_tokens(&self.system_prompt)
            .saturating_add(history.iter().fold(0u32, |total, message| {
                total.saturating_add(message.estimated_tokens())
            }))
            .saturating_add(estimate_tokens(input));
        // The first turn has no measured growth; a large first input is not
        // evidence that the session grows that fast per call.
        let growth = session_growth;
        let pressure = governor.pressure(used, growth);
        self.events.append(Event::ContextPressure {
            turn_id,
            used,
            ceiling: pressure.ceiling,
            growth,
            headroom_calls: pressure.headroom_calls,
            level: pressure.level.as_str().to_owned(),
        });
        let todos = self.todo_snapshot();
        let build_ctx = BuildCtx {
            turn_id,
            input,
            history: &history,
            records: &records,
            summary: if self.options.memo {
                summary_view.as_ref()
            } else {
                None
            },
            recalled: &recalled,
            todos: todos.as_ref(),
            facts: &facts,
            system_prompt: &self.system_prompt,
            budget_tokens: recipe.budget_tokens,
            detail_share: pressure.level.detail_share(),
            events: Some(self.events.as_ref() as &dyn EventSink),
        };
        let built = self.context.build(&build_ctx, &recipe, cancel).await?;
        let context_stages = built.stages.clone();
        let context_estimate = built.estimated_tokens;
        let context_budget = built.budget_tokens;
        self.events.append(Event::ContextBuilt {
            turn_id,
            stages: context_stages.clone(),
            tokens: context_estimate,
            budget: context_budget,
        });
        self.step(fsm, turn_id, TurnEvent::Ready)?;

        let visible = self.policy.visible_tools(&self.tools.schemas());
        let visible_names: BTreeSet<String> =
            visible.iter().map(|schema| schema.name.clone()).collect();
        let mut messages: Vec<Arc<Message>> = built
            .fragments
            .into_iter()
            .map(|fragment| Arc::new(Message::new(fragment.role, fragment.text)))
            .collect();
        if self.options.capture_context {
            stats.context = Some(ContextSnapshot {
                estimate: context_estimate,
                budget: context_budget,
                stages: context_stages,
                messages: messages
                    .iter()
                    .map(|message| ContextMessage {
                        role: match message.role {
                            MessageRole::System => "system",
                            MessageRole::User => "user",
                            MessageRole::Assistant => "assistant",
                            MessageRole::Tool => "tool",
                        }
                        .to_owned(),
                        content: redact_secrets(&message.content),
                    })
                    .collect(),
            });
        }

        let mut model_calls = 0u32;
        let mut previous_used: Option<u32> = None;
        let mut wrapped_up = false;
        let mut final_call_announced = false;
        let mut budget_exhausted = false;

        'turn: loop {
            if cancel.is_cancelled() {
                return Err(KernelError::Cancelled { stage: "turn" });
            }
            if model_calls >= self.limits.max_model_calls {
                self.step(fsm, turn_id, TurnEvent::TurnsExhausted)?;
                break 'turn;
            }
            if tokio::time::Instant::now() >= deadline {
                self.step(fsm, turn_id, TurnEvent::WallClockLow)?;
                break 'turn;
            }

            // Safe point: before the next model call is built. This is also
            // before the reserved final call, so a late constraint can still
            // shape the answer. Never inside a stream or a tool round.
            self.deliver_interjections(turn_id, &mut messages);
            if let Some(tasks) = &self.background {
                for result in tasks.drain() {
                    self.events.append(Event::BackgroundResult {
                        turn_id,
                        id: result.id.clone(),
                        program: result.program.clone(),
                        output_path: result.output_path.display().to_string(),
                        exit_code: result.exit_code,
                        duration_ms: result.duration_ms,
                        stopped: result.stopped,
                    });
                    let exit = result
                        .exit_code
                        .map(|code| code.to_string())
                        .unwrap_or_else(|| "terminated".to_owned());
                    // A stop is a decision, not a failure: saying so keeps the
                    // model from retrying what the user cancelled.
                    let head = if result.stopped {
                        format!("[background {} stopped by the user]", result.id)
                    } else {
                        format!("[background {} finished]", result.id)
                    };
                    messages.push(Arc::new(Message::user(format!(
                        "{head} {} exit code {exit} after {} ms; output: {}
{}",
                        result.program,
                        result.duration_ms,
                        result.output_path.display(),
                        result.tail
                    ))));
                }
            }

            let mut estimated_tokens = messages.iter().fold(0u32, |total, message| {
                total.saturating_add(message.estimated_tokens())
            });

            // The turn's cost budget is spent: the next call is the answer.
            // The model is not told a number; it sees the same final-call
            // instruction a call-count limit would produce.
            if !budget_exhausted
                && u64::from(stats.usage.input_tokens) >= self.limits.max_turn_input_tokens
            {
                budget_exhausted = true;
                self.events.append(Event::TurnBudgetExhausted {
                    turn_id,
                    input_tokens: stats.usage.input_tokens,
                });
            }

            // The last call is reserved for the answer, never for new work.
            let final_call = budget_exhausted || model_calls + 1 == self.limits.max_model_calls;
            if final_call && !final_call_announced {
                final_call_announced = true;
                self.events.append(Event::FinalCallForced { turn_id });
                if estimated_tokens.saturating_add(estimate_tokens(FINAL_CALL))
                    <= recipe.budget_tokens
                {
                    messages.push(Arc::new(Message::system(FINAL_CALL)));
                    estimated_tokens = estimated_tokens.saturating_add(estimate_tokens(FINAL_CALL));
                }
            }

            let call_growth = match previous_used {
                Some(previous) => estimated_tokens.saturating_sub(previous).max(1),
                None => growth.max(1),
            };
            previous_used = Some(estimated_tokens);
            let pressure = governor.pressure(estimated_tokens, call_growth);
            *self
                .last_level
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = pressure.level;
            self.events.append(Event::ContextPressure {
                turn_id,
                used: estimated_tokens,
                ceiling: pressure.ceiling,
                growth: call_growth,
                headroom_calls: pressure.headroom_calls,
                level: pressure.level.as_str().to_owned(),
            });
            let wrap_up_fits =
                estimated_tokens.saturating_add(estimate_tokens(WRAP_UP)) <= recipe.budget_tokens;
            if pressure.level == PressureLevel::Red && !wrapped_up {
                // A larger working set beats asking the model to wrap up: try
                // the ladder first, and only condense when it is at the cap.
                if self.escalate_context(turn_id, "pressure") {
                    working_set = self.current_context_budget().saturating_sub(overhead);
                    recipe.budget_tokens = working_set;
                    governor =
                        ContextGovernor::new(self.context_window, working_set, self.output_reserve);
                    continue 'turn;
                }
                if wrap_up_fits {
                    wrapped_up = true;
                    stats.awaiting_wrap_up = true;
                    messages.push(Arc::new(Message::system(WRAP_UP)));
                    self.events.append(Event::WrapUpInjected {
                        turn_id,
                        used: estimated_tokens,
                        ceiling: pressure.ceiling,
                    });
                    continue 'turn;
                }
            }
            if estimated_tokens > recipe.budget_tokens {
                // The content no longer fits: raise the working set before
                // dropping older tool output.
                if self.escalate_context(turn_id, "overflow") {
                    working_set = self.current_context_budget().saturating_sub(overhead);
                    recipe.budget_tokens = working_set;
                    governor =
                        ContextGovernor::new(self.context_window, working_set, self.output_reserve);
                    continue 'turn;
                }
                let before = estimated_tokens;
                let elided = elide_old_tool_results(&mut messages);
                if elided > 0 {
                    estimated_tokens = messages.iter().fold(0u32, |total, message| {
                        total.saturating_add(message.estimated_tokens())
                    });
                    self.events.append(Event::ContextElided {
                        turn_id,
                        messages: elided,
                        before,
                        after: estimated_tokens,
                    });
                }
            }
            if estimated_tokens > recipe.budget_tokens {
                self.step(fsm, turn_id, TurnEvent::Overflow)?;
                return Err(KernelError::ContextOverflow {
                    used: estimated_tokens,
                    budget: recipe.budget_tokens,
                });
            }
            model_calls += 1;
            stats.model_calls = stats.model_calls.saturating_add(1);

            let route = self.policy.model_route(ModelRole::Main);
            let mut request = ModelRequest {
                messages: messages.clone(),
                tools: if final_call {
                    Vec::new()
                } else {
                    visible.clone()
                },
                control_tool: !final_call,
                thinking_budget: self.policy.thinking_budget(),
                max_output_tokens: self.max_output_tokens,
                route: route.clone(),
                reasoning: stats.reasoning,
            };
            let mut attempt = 0;
            // Calls whose arguments were not valid JSON. They are shown to
            // the model as failed calls (so it can correct them) but never
            // reach the dispatcher.
            let mut malformed_errors: HashMap<ToolCallId, String> = HashMap::new();
            let (
                round_text,
                round_reasoning,
                round_signature,
                round_thought,
                mut calls,
                mut pending_interactions,
            ) = 'attempt: loop {
                let model_started = tokio::time::Instant::now();
                self.events.append(Event::ModelStarted {
                    turn_id,
                    provider: route.provider.clone(),
                    model: route.model.clone(),
                });

                let call_deadline = deadline.min(tokio::time::Instant::now() + MODEL_CALL_TIMEOUT);
                let stream_result = tokio::select! {
                    _ = cancel.cancelled() => {
                        return Err(KernelError::Cancelled { stage: "model" });
                    }
                    result = tokio::time::timeout_at(call_deadline, self.model.stream(request.clone(), cancel)) => result,
                };

                let mut stream = match stream_result {
                    Ok(Ok(stream)) => stream,
                    Ok(Err(failure)) => {
                        if failure.retryable
                            && failure.code == ErrorCode::InvalidResponse
                            && attempt < MAX_MODEL_RETRIES
                        {
                            // A verbatim resend at the same context usually
                            // repeats a malformed tool call. Say what was
                            // wrong so the retry can correct it.
                            if let Some(note) = invalid_tool_arguments_note(&failure) {
                                let note = Arc::new(Message::user(note));
                                request.messages.push(note.clone());
                                messages.push(note);
                            }
                            attempt += 1;
                            continue 'attempt;
                        }
                        let event = if failure.code == ErrorCode::ContextOverflow {
                            TurnEvent::Overflow
                        } else {
                            TurnEvent::StreamFailure
                        };
                        self.step(fsm, turn_id, event)?;
                        self.record_model_failure(
                            turn_id,
                            &route,
                            model_started,
                            failure.code,
                            &failure.message,
                        );
                        return Err(KernelError::Model(failure));
                    }
                    Err(_) => {
                        if text.is_empty() {
                            self.record_model_failure(
                                turn_id,
                                &route,
                                model_started,
                                ErrorCode::Timeout,
                                "the model call did not start before its deadline",
                            );
                            return Err(KernelError::Timeout {
                                stage: "model",
                                limit_ms: self.timeout_ms(),
                            });
                        }
                        self.step(fsm, turn_id, TurnEvent::WallClockLow)?;
                        break 'turn;
                    }
                };

                let mut round_text = String::new();
                let mut round_reasoning = String::new();
                let mut round_signature: Option<String> = None;
                // A thinking provider may return an empty reasoning string; the
                // wire still has to echo the field on the tool-call message.
                let mut round_thought = false;
                let mut calls = Vec::new();
                let mut malformed: Vec<(String, String)> = Vec::new();
                let mut pending_interactions: Vec<InteractionRequest> = Vec::new();

                // A stream that keeps delivering chunks is alive, however long
                // the answer takes; only a silent stream hits the window.
                let text_before = text.len();
                let mut chunk_deadline = call_deadline;
                let usage = loop {
                    let chunk = tokio::select! {
                        _ = cancel.cancelled() => {
                            return Err(KernelError::Cancelled { stage: "model stream" });
                        }
                        result = tokio::time::timeout_at(chunk_deadline, stream.recv()) => result,
                    };
                    chunk_deadline = deadline.min(tokio::time::Instant::now() + MODEL_CALL_TIMEOUT);

                    match chunk {
                        Err(_) => {
                            if text.is_empty() {
                                return Err(KernelError::Timeout {
                                    stage: "model stream",
                                    limit_ms: self.timeout_ms(),
                                });
                            }
                            self.step(fsm, turn_id, TurnEvent::WallClockLow)?;
                            break 'turn;
                        }
                        Ok(None) => {
                            let failure =
                                ModelError::stream_cut("model stream ended without a finish chunk");
                            if resend_worthwhile(&failure, &round_text, &round_reasoning, attempt) {
                                attempt += 1;
                                self.record_model_failure(
                                    turn_id,
                                    &route,
                                    model_started,
                                    failure.code,
                                    &failure.message,
                                );
                                text.truncate(text_before);
                                continue 'attempt;
                            }
                            self.step(fsm, turn_id, TurnEvent::StreamFailure)?;
                            self.record_model_failure(
                                turn_id,
                                &route,
                                model_started,
                                failure.code,
                                &failure.message,
                            );
                            return Err(KernelError::Model(failure));
                        }
                        Ok(Some(Err(failure))) => {
                            if resend_worthwhile(&failure, &round_text, &round_reasoning, attempt) {
                                if let Some(note) = invalid_tool_arguments_note(&failure) {
                                    let note = Arc::new(Message::user(note));
                                    request.messages.push(note.clone());
                                    messages.push(note);
                                }
                                attempt += 1;
                                self.record_model_failure(
                                    turn_id,
                                    &route,
                                    model_started,
                                    failure.code,
                                    &failure.message,
                                );
                                text.truncate(text_before);
                                continue 'attempt;
                            }
                            let event = if failure.code == ErrorCode::ContextOverflow {
                                TurnEvent::Overflow
                            } else {
                                TurnEvent::StreamFailure
                            };
                            self.step(fsm, turn_id, event)?;
                            self.record_model_failure(
                                turn_id,
                                &route,
                                model_started,
                                failure.code,
                                &failure.message,
                            );
                            return Err(KernelError::Model(failure));
                        }
                        Ok(Some(Ok(ModelChunk::TextDelta(delta)))) => {
                            text.push_str(&delta);
                            round_text.push_str(&delta);
                        }
                        Ok(Some(Ok(ModelChunk::ThinkingDelta(delta)))) => {
                            round_thought = true;
                            round_reasoning.push_str(&delta);
                        }
                        Ok(Some(Ok(ModelChunk::ThinkingSignature(signature)))) => {
                            round_thought = true;
                            round_signature = Some(signature);
                        }
                        Ok(Some(Ok(ModelChunk::ToolCall(call)))) => calls.push(call),
                        Ok(Some(Ok(ModelChunk::MalformedToolCall { name, message }))) => {
                            malformed.push((name, message));
                        }
                        Ok(Some(Ok(ModelChunk::Interaction(request)))) => {
                            pending_interactions.push(request);
                        }
                        Ok(Some(Ok(ModelChunk::Finished { usage: reported }))) => {
                            break reported;
                        }
                    }
                };

                let observed_overhead = usage.input_tokens.saturating_sub(estimated_tokens);
                self.overhead
                    .fetch_max(u64::from(observed_overhead), Ordering::Relaxed);
                stats.usage.input_tokens =
                    stats.usage.input_tokens.saturating_add(usage.input_tokens);
                stats.usage.output_tokens = stats
                    .usage
                    .output_tokens
                    .saturating_add(usage.output_tokens);
                stats.usage.cached_input_tokens = stats
                    .usage
                    .cached_input_tokens
                    .saturating_add(usage.cached_input_tokens);
                self.events.append(Event::ModelFinished {
                    turn_id,
                    tool_calls: calls.len(),
                    usage,
                    duration_ms: model_started
                        .elapsed()
                        .as_millis()
                        .min(u128::from(u64::MAX)) as u64,
                });

                // A response that both asks for a decision and calls a tool is
                // ambiguous; a second response usually separates them. Treat it
                // like any other malformed model output: retry once. On the
                // final call the caller clears tools anyway, so let it through.
                if !final_call
                    && ((!calls.is_empty() && !pending_interactions.is_empty())
                        || pending_interactions.len() > 1)
                {
                    let message = if pending_interactions.len() > 1 {
                        "model returned more than one interaction in one response"
                    } else {
                        "model returned tool calls and an interaction in one response"
                    };
                    let failure = ModelError::new(ErrorCode::InvalidResponse, message, true);
                    if attempt < MAX_MODEL_RETRIES {
                        attempt += 1;
                        text.truncate(text_before);
                        continue 'attempt;
                    }
                    self.step(fsm, turn_id, TurnEvent::StreamFailure)?;
                    self.record_model_failure(
                        turn_id,
                        &route,
                        model_started,
                        failure.code,
                        &failure.message,
                    );
                    return Err(KernelError::Model(failure));
                }

                // A call with invalid JSON still becomes a tool call in the
                // transcript: the assistant message carries it with empty
                // arguments, and the result is a failure the model can correct
                // on its next call. Nothing malformed is executed.
                for (name, message) in malformed {
                    let call = ToolCallRequest {
                        id: ToolCallId::next(),
                        name: if name.is_empty() {
                            "unknown".to_owned()
                        } else {
                            name
                        },
                        args: ToolArgs::new(),
                    };
                    malformed_errors.insert(call.id, message);
                    calls.push(call);
                }

                break (
                    round_text,
                    round_reasoning,
                    round_signature,
                    round_thought,
                    calls,
                    pending_interactions,
                );
            };

            // The first text after the wrap-up instruction is the report. It
            // stays ordinary assistant text, and is also kept separately so
            // the session can use it when the segment is sealed.
            if stats.awaiting_wrap_up && !round_text.trim().is_empty() {
                stats.wrap_up_report = Some(round_text.clone());
                stats.awaiting_wrap_up = false;
            }

            // Every round of the turn is the answer, not only the last one. A
            // round that goes on to call a tool reported what it had found
            // before that call; keeping only the final round threw those
            // findings away, and a turn that ended on a tool call kept no
            // answer at all (ADR 0089). The flag tells a host which rounds
            // were written on the way to more work, so it can show those
            // beside the tool rows instead of in front of the answer
            // (ADR 0091).
            stats.answer.append_round(&round_text, !calls.is_empty());

            // Tools were disabled for the final call. If the model asked for
            // one anyway, ignore it and keep any text it produced.
            if final_call && (!calls.is_empty() || !pending_interactions.is_empty()) {
                calls.clear();
                pending_interactions.clear();
                if round_text.trim().is_empty() {
                    self.step(fsm, turn_id, TurnEvent::TurnsExhausted)?;
                    return Err(KernelError::Model(ModelError::internal(
                        "model requested tools on the final call and produced no answer",
                    )));
                }
            }

            if !pending_interactions.is_empty() {
                let Some(mut request) = pending_interactions.pop() else {
                    return Err(KernelError::Internal {
                        message: "interaction queue was empty".to_owned(),
                    });
                };
                request.turn_id = turn_id;
                request.id = InteractionId::next();
                request.timeout_ms = None;
                stats.interactions = stats.interactions.saturating_add(1);
                if stats.interactions > self.interactions.policy().max_per_turn {
                    self.step(fsm, turn_id, TurnEvent::StreamFailure)?;
                    return Err(KernelError::InvalidConfig {
                        message: "interaction budget exceeded".to_owned(),
                    });
                }

                self.step(fsm, turn_id, TurnEvent::InteractionPending)?;
                let response = self.interactions.request(request.clone(), cancel).await;
                match response {
                    InteractionResponse::Approved { .. } => {
                        messages.push(Arc::new(Message::user(format!(
                            "[interaction {}] approved",
                            request.id
                        ))));
                        self.step(fsm, turn_id, TurnEvent::InteractionResolved)?;
                        continue 'turn;
                    }
                    InteractionResponse::Selected { option } => {
                        messages.push(Arc::new(Message::user(format!(
                            "[interaction {}] selected: {option}",
                            request.id
                        ))));
                        self.step(fsm, turn_id, TurnEvent::InteractionResolved)?;
                        continue 'turn;
                    }
                    InteractionResponse::Freeform { text } => {
                        messages.push(Arc::new(Message::user(format!(
                            "[interaction {}] answer: {text}",
                            request.id
                        ))));
                        self.step(fsm, turn_id, TurnEvent::InteractionResolved)?;
                        continue 'turn;
                    }
                    InteractionResponse::Rejected { reason } => {
                        messages.push(Arc::new(Message::user(format!(
                            "[interaction {}] rejected: {reason}",
                            request.id
                        ))));
                        self.step(fsm, turn_id, TurnEvent::InteractionResolved)?;
                        continue 'turn;
                    }
                    InteractionResponse::Deferred => {
                        stats.deferred.push(request.id);
                        messages.push(Arc::new(Message::system(format!(
                            "[interaction {}] deferred; do not assume an answer. Continue with independent work and list deferred items in the final report.",
                            request.id
                        ))));
                        if self.interactions.policy().on_timeout == OnTimeout::EndTurn {
                            self.step(fsm, turn_id, TurnEvent::InteractionEndTurn)?;
                            break 'turn;
                        }
                        self.step(fsm, turn_id, TurnEvent::InteractionDeferred)?;
                        continue 'turn;
                    }
                    InteractionResponse::TimedOut => {
                        if self.interactions.policy().on_timeout == OnTimeout::Fail {
                            return Err(KernelError::Timeout {
                                stage: "interaction",
                                limit_ms: self.timeout_ms(),
                            });
                        }
                        stats.deferred.push(request.id);
                        messages.push(Arc::new(Message::system(format!(
                            "[interaction {}] timed out; do not assume an answer. Continue with independent work and list deferred items in the final report.",
                            request.id
                        ))));
                        if self.interactions.policy().on_timeout == OnTimeout::EndTurn {
                            self.step(fsm, turn_id, TurnEvent::InteractionEndTurn)?;
                            break 'turn;
                        }
                        self.step(fsm, turn_id, TurnEvent::InteractionDeferred)?;
                        continue 'turn;
                    }
                    InteractionResponse::Cancelled => {
                        return Err(KernelError::Cancelled {
                            stage: "interaction",
                        });
                    }
                }
            }

            if !calls.is_empty() {
                self.step(fsm, turn_id, TurnEvent::ToolCalls)?;
                stats.tool_calls = stats.tool_calls.saturating_add(calls.len() as u32);
                if stats.tool_calls > self.limits.max_tool_calls {
                    self.step(fsm, turn_id, TurnEvent::TurnsExhausted)?;
                    break 'turn;
                }

                let mut tool_call_message = Message::assistant_tool_calls(calls.clone());
                tool_call_message.content = round_text;
                if round_thought {
                    tool_call_message = tool_call_message.with_reasoning(round_reasoning.clone());
                    if let Some(signature) = round_signature.clone() {
                        tool_call_message = tool_call_message.with_thinking_signature(signature);
                    }
                }
                messages.push(Arc::new(tool_call_message));

                let calls_for_audit = calls.clone();
                for call in &calls {
                    let Some(message) = malformed_errors.get(&call.id) else {
                        continue;
                    };
                    self.events.append(Event::ToolStarted {
                        turn_id,
                        call_id: call.id,
                        tool: call.name.clone(),
                        risk: RiskLevel::Dangerous,
                        args_preview: Some("arguments were not valid JSON".to_owned()),
                    });
                    self.events.append(Event::ToolFinished {
                        turn_id,
                        call_id: call.id,
                        tool: call.name.clone(),
                        ok: false,
                        error: Some(ErrorCode::InvalidResponse),
                        duration_ms: 0,
                        reused: false,
                        output_preview: Some(message.clone()),
                    });
                }
                let todo_before = self.todo_revision();
                let todo_state_before = self.todo_state();
                // A malformed call never reaches the dispatcher; it already
                // has its failure result. The rest keep their order.
                let executable: Vec<ToolCallRequest> = if malformed_errors.is_empty() {
                    calls.clone()
                } else {
                    calls
                        .iter()
                        .filter(|call| !malformed_errors.contains_key(&call.id))
                        .cloned()
                        .collect()
                };
                let dispatched = self
                    .dispatcher
                    .dispatch(turn_id, executable, &visible_names, cancel)
                    .await;
                let mut by_id: HashMap<ToolCallId, ToolResult> = dispatched
                    .into_iter()
                    .map(|result| (result.call_id, result))
                    .collect();
                let results: Vec<ToolResult> = calls
                    .iter()
                    .map(|call| {
                        if let Some(message) = malformed_errors.get(&call.id) {
                            ToolResult::failure(
                                call.id,
                                call.name.clone(),
                                ToolError::invalid_arguments(message.clone()),
                            )
                        } else {
                            by_id.remove(&call.id).unwrap_or_else(|| {
                                ToolResult::failure(
                                    call.id,
                                    call.name.clone(),
                                    ToolError::new(
                                        ErrorCode::Internal,
                                        "tool call produced no result",
                                        false,
                                    ),
                                )
                            })
                        }
                    })
                    .collect();
                if cancel.is_cancelled() {
                    return Err(KernelError::Cancelled { stage: "tools" });
                }
                let todo_after = self.todo_revision();
                if todo_after != todo_before {
                    let (items, in_progress, state, completed, failed) = self.todo_summary();
                    self.events.append(Event::TodoUpdated {
                        turn_id,
                        revision: todo_after,
                        items,
                        in_progress,
                        state: state.as_str().to_owned(),
                    });
                    if !todo_state_before.is_closed() && state.is_closed() {
                        self.events.append(Event::TodoClosed {
                            turn_id,
                            outcome: state.as_str().to_owned(),
                            completed,
                            failed,
                            total: items,
                        });
                    }
                }
                for (index, (call, result)) in
                    calls_for_audit.iter().zip(results.iter()).enumerate()
                {
                    let content = match &result.outcome {
                        ToolOutcome::Success { content } => content.clone(),
                        ToolOutcome::Failure { error } => {
                            format!("error {}: {}", error.code.as_str(), error.message)
                        }
                    };
                    // The live result is bounded exactly like the recorded
                    // summary. A large read_file must not push the current
                    // turn over the context budget; the spill path is carried
                    // in the marker so the model can re-read a region.
                    let outputs = self
                        .outputs_dir
                        .clone()
                        .unwrap_or_else(|| self.workspace_root.join(".keel").join("outputs"));
                    let output = summarize_output(&outputs, turn_id.get(), index, &content).await;
                    let live = if self.options.bounded_tools {
                        output.clone()
                    } else {
                        content
                    };
                    let mut tool_message = Message::tool_result(result.call_id, &result.tool, live);
                    // A screenshot rides with the tool message so the next
                    // model call can see it. The text projection is unchanged.
                    if !result.images.is_empty() {
                        tool_message = tool_message.with_images(result.images.clone());
                    }
                    messages.push(Arc::new(tool_message));

                    if matches!(&result.outcome, ToolOutcome::Success { .. })
                        && call_mutates_workspace(call)
                    {
                        stats.workspace_changed = true;
                        stats.changed_paths.extend(changed_paths(call));
                    }

                    let status = match &result.outcome {
                        ToolOutcome::Success { .. } => "ok".to_owned(),
                        ToolOutcome::Failure { error } => {
                            format!("error {}", error.code.as_str())
                        }
                    };
                    stats.tool_summaries.push(keel_core::ToolSummary {
                        name: call.name.clone(),
                        args: redact_secrets(&compact_args(&call.args)),
                        status,
                        output,
                    });
                }

                for result in &results {
                    if let Some(usage) = result.usage {
                        stats.usage.input_tokens =
                            stats.usage.input_tokens.saturating_add(usage.input_tokens);
                        stats.usage.output_tokens = stats
                            .usage
                            .output_tokens
                            .saturating_add(usage.output_tokens);
                        stats.usage.cached_input_tokens = stats
                            .usage
                            .cached_input_tokens
                            .saturating_add(usage.cached_input_tokens);
                    }
                }

                let mut failures = 0u32;
                let mut repeated = false;
                for (call, result) in calls_for_audit.iter().zip(results.iter()) {
                    if call.name == "write_file"
                        && matches!(&result.outcome, ToolOutcome::Success { .. })
                    {
                        if let Some(ArgValue::String(path)) = call.args.get("path") {
                            stats.answer.record_change(path.clone());
                        }
                    }
                    let reasoning_failure = match &result.outcome {
                        ToolOutcome::Failure { error } => {
                            matches!(error.code, ErrorCode::InvalidArguments)
                        }
                        ToolOutcome::Success { .. } => false,
                    };
                    if !reasoning_failure {
                        continue;
                    }
                    failures = failures.saturating_add(1);
                    if let Some((name, args)) = &stats.previous_failed_call {
                        if name == &call.name && args == &call.args {
                            repeated = true;
                        }
                    }
                    stats.previous_failed_call = Some((call.name.clone(), call.args.clone()));
                }
                if failures == 0 {
                    stats.consecutive_tool_failures = 0;
                    stats.previous_failed_call = None;
                } else {
                    stats.consecutive_tool_failures =
                        stats.consecutive_tool_failures.saturating_add(failures);
                    if repeated || stats.consecutive_tool_failures >= 2 {
                        self.escalate_reasoning(turn_id, stats, "tool failures");
                    }
                }
                stats.empty_rounds = 0;

                self.step(fsm, turn_id, TurnEvent::Ready)?;
                continue 'turn;
            }

            if round_text.is_empty() {
                stats.empty_rounds = stats.empty_rounds.saturating_add(1);
                if stats.empty_rounds >= 2 {
                    self.escalate_reasoning(turn_id, stats, "no progress");
                }
                self.step(fsm, turn_id, TurnEvent::ThinkingOnly)?;
                continue 'turn;
            }

            // A model may report a partial result while its own task list
            // still has unfinished items. Continue the same turn instead of
            // making the user type "continue"; the cap bounds a model that
            // never closes the list, and a wrap-up or the reserved final call
            // is never overridden.
            if !wrapped_up && !final_call_announced && stats.continuations < MAX_CONTINUATIONS {
                if let Some((remaining, prompt)) = self.unfinished_todos() {
                    stats.continuations = stats.continuations.saturating_add(1);
                    let mut answer = Message::assistant(round_text.clone());
                    if round_thought {
                        answer = answer.with_reasoning(round_reasoning.clone());
                        if let Some(signature) = round_signature.clone() {
                            answer = answer.with_thinking_signature(signature);
                        }
                    }
                    messages.push(Arc::new(answer));
                    messages.push(Arc::new(Message::user(prompt)));
                    self.events
                        .append(Event::TurnContinued { turn_id, remaining });
                    self.step(fsm, turn_id, TurnEvent::Continued)?;
                    continue 'turn;
                }
            }

            // The body already holds this round: it was appended above, with
            // every round before it (ADR 0089).
            self.step(fsm, turn_id, TurnEvent::DoneSignal)?;
            let should_verify = self
                .acceptance
                .as_ref()
                .is_some_and(|plan| !plan.only_after_changes || stats.workspace_changed);
            if let Some(plan) = &self.acceptance {
                if !should_verify {
                    // A conversational turn did not touch the workspace; no
                    // test command and no acceptance event.
                    self.step(fsm, turn_id, TurnEvent::DoneSignal)?;
                } else {
                    let items = match &plan.selector {
                        Some(selector) => selector(&stats.changed_paths),
                        None => plan.items.clone(),
                    };
                    if items.is_empty() {
                        stats.verification = Some(VerificationReport {
                            evidence: Vec::new(),
                            required_failed: Vec::new(),
                            required_unverified: Vec::new(),
                            optional_failed: Vec::new(),
                        });
                        self.events.append(Event::VerificationFinished {
                            turn_id,
                            passed: true,
                            required_failed: Vec::new(),
                            required_unverified: Vec::new(),
                        });
                        self.step(fsm, turn_id, TurnEvent::DoneSignal)?;
                    } else {
                        // The answer is written; the checks may run for a
                        // while, and a host shows a waiting state from here.
                        self.events.append(Event::VerificationStarted {
                            turn_id,
                            checks: items.len() as u32,
                        });
                        let verifier = AcceptanceVerifier::new(&self.workspace_root)
                            .with_idle_window(self.policy.verification_idle_window());
                        let report = verifier.verify(&items, cancel).await;
                        if cancel.is_cancelled() {
                            return Err(KernelError::Cancelled { stage: "verify" });
                        }
                        let failures = verification_failures(&report);
                        self.events.append(Event::VerificationFinished {
                            turn_id,
                            passed: report.passed(),
                            required_failed: report.required_failed.clone(),
                            required_unverified: report.required_unverified.clone(),
                        });
                        stats.verification = Some(report.clone());
                        if report.passed() {
                            self.step(fsm, turn_id, TurnEvent::DoneSignal)?;
                        } else {
                            self.escalate_reasoning(turn_id, stats, "verification failed");
                            if stats.verification_reprompts < plan.max_reprompts {
                                stats.verification_reprompts =
                                    stats.verification_reprompts.saturating_add(1);
                                self.step(fsm, turn_id, TurnEvent::UnverifiedHard)?;
                                messages.push(Arc::new(Message::system(format!(
                                    "[verification] required items did not pass: {}. Fix the workspace and report the real result; do not claim a check ran unless it did.",
                                    failures.join(", ")
                                ))));
                                self.step(fsm, turn_id, TurnEvent::Ready)?;
                                continue 'turn;
                            }
                            self.step(fsm, turn_id, TurnEvent::UnverifiedHard)?;
                            return Err(KernelError::VerificationFailed { failures });
                        }
                    }
                }
            } else {
                match self.policy.verification_mode() {
                    VerificationMode::None => {
                        self.step(fsm, turn_id, TurnEvent::DoneSignal)?;
                    }
                    other => {
                        return Err(KernelError::Unsupported {
                            feature: format!("verification mode {other:?}"),
                        });
                    }
                }
            }
            break 'turn;
        }

        let should_verify = self
            .acceptance
            .as_ref()
            .is_some_and(|plan| !plan.only_after_changes || stats.workspace_changed);
        if fsm.state() == TurnState::Converge && should_verify {
            let failures = match &stats.verification {
                Some(report) if report.passed() => Vec::new(),
                Some(report) => verification_failures(report),
                None => vec!["verification did not run".to_owned()],
            };
            if !failures.is_empty() {
                return Err(KernelError::VerificationFailed { failures });
            }
        }

        if fsm.state() == TurnState::Converge {
            match self.policy.before_commit(&CommitCtx {
                text: text.as_str(),
                tool_rounds: stats.tool_calls,
            }) {
                CommitDecision::Commit => {
                    self.step(fsm, turn_id, TurnEvent::DoneSignal)?;
                }
                other => {
                    return Err(KernelError::Unsupported {
                        feature: format!("commit decision {other:?}"),
                    });
                }
            }
        }

        Ok(())
    }

    /// Records a failed or timed-out model call. Every failure exit goes
    /// through here so the event stream can measure failure rate and latency.
    fn record_model_failure(
        &self,
        turn_id: keel_core::TurnId,
        route: &ModelRoute,
        started: tokio::time::Instant,
        code: ErrorCode,
        message: &str,
    ) {
        self.events.append(Event::ModelFailed {
            turn_id,
            provider: route.provider.clone(),
            model: route.model.clone(),
            code,
            message: message.to_owned(),
            duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
        });
    }

    fn step(
        &self,
        fsm: &mut TurnFsm,
        turn_id: keel_core::TurnId,
        event: TurnEvent,
    ) -> Result<TurnState, KernelError> {
        let from = fsm.state();
        let to = fsm.apply(event)?;
        self.events.append(Event::StateChanged {
            turn_id,
            from,
            to,
            event,
        });
        Ok(to)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_fallback_summary(
        &self,
        turn_id: keel_core::TurnId,
        segment_id: u32,
        record: &SegmentRecord,
        absorbable: &[(u32, SegmentRecord)],
        covers: &[u32],
        previous: Option<&str>,
        budget: u32,
    ) {
        let Some((text, used)) =
            fallback_memo(previous, segment_id, record, absorbable, covers, budget)
        else {
            return;
        };
        let mut session = self
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let revision = session.set_summary(&text, &used, budget);
        drop(session);
        if let Some(revision) = revision {
            self.events.append(Event::SummaryUpdated {
                turn_id,
                revision,
                covers: used,
                chars: text.chars().count() as u32,
                budget,
                fallback: true,
            });
        }
    }

    fn todo_snapshot(&self) -> Option<TodoList> {
        self.todos.as_ref().map(|handle| {
            handle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        })
    }

    fn todo_revision(&self) -> u32 {
        self.todos
            .as_ref()
            .map(|handle| {
                handle
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .revision
            })
            .unwrap_or(0)
    }

    fn todo_state(&self) -> TodoState {
        self.todos
            .as_ref()
            .map(|handle| {
                handle
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .state
            })
            .unwrap_or(TodoState::Active)
    }

    /// The prompt that restarts a turn whose model stopped early, or `None`
    /// when the task list is closed, has nothing left to do, or holds only what
    /// an earlier turn left open.
    fn unfinished_todos(&self) -> Option<(u32, String)> {
        let handle = self.todos.as_ref()?;
        let list = handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if list.state != TodoState::Active {
            return None;
        }
        // A list carried in from a finished turn is not this turn's work. It is
        // still pinned in the context, so the model can read it and take an
        // item up — that edit moves the revision, and the driver resumes
        // driving the list on the next round.
        if list.carried && list.revision == self.todo_revision_at_start.load(Ordering::Relaxed) {
            return None;
        }
        let pending: Vec<_> = list
            .items
            .iter()
            .filter(|item| matches!(item.status, TodoStatus::Pending | TodoStatus::InProgress))
            .collect();
        if pending.is_empty() {
            return None;
        }
        let mut prompt = String::from("The task list still has unfinished items:\n");
        for item in pending.iter().take(20) {
            prompt.push_str(&format!(
                "- #{} [{}] {}\n",
                item.id,
                item.status.as_str(),
                item.text
            ));
        }
        prompt.push_str(
            "Continue with the next item now, in this same turn. Do not stop to summarize \
             what you plan to do. Stop only if you need a decision from the user, and state \
             exactly what you need.",
        );
        Some((pending.len() as u32, prompt))
    }

    fn todo_summary(&self) -> (u32, Option<u32>, TodoState, u32, u32) {
        self.todos
            .as_ref()
            .map(|handle| {
                let list = handle
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                (
                    list.items.len() as u32,
                    list.current().map(|item| item.id),
                    list.state,
                    list.completed() as u32,
                    list.failed() as u32,
                )
            })
            .unwrap_or((0, None, TodoState::Active, 0, 0))
    }

    fn timeout_ms(&self) -> u64 {
        self.limits
            .turn_timeout
            .as_millis()
            .min(u128::from(u64::MAX)) as u64
    }
}

fn verification_failures(report: &VerificationReport) -> Vec<String> {
    report
        .required_failed
        .iter()
        .chain(report.required_unverified.iter())
        .map(|item_id| {
            let detail = report
                .evidence
                .iter()
                .find(|evidence| evidence.item_id == *item_id)
                .map(|evidence| evidence.detail.trim())
                .filter(|detail| !detail.is_empty());
            match detail {
                Some(detail) => {
                    let short: String = detail.chars().take(300).collect();
                    format!("{item_id}: {short}")
                }
                None => item_id.clone(),
            }
        })
        .collect()
}

/// Builds a deterministic memo from structured records when the model summary
/// fails. Only records that fit the budget are covered; the rest stay visible.
#[allow(clippy::too_many_arguments)]
fn fallback_memo(
    previous: Option<&str>,
    new_id: u32,
    new_record: &SegmentRecord,
    absorbable: &[(u32, SegmentRecord)],
    covers: &[u32],
    budget: u32,
) -> Option<(String, Vec<u32>)> {
    if !covers.contains(&new_id) {
        return None;
    }
    let mut text = String::from("[structured fallback summary]\n");
    text.push_str(&render_summary_record(new_id, new_record));
    if let Some(previous) = previous {
        text.push_str(previous);
        text.push('\n');
    }
    let mut used = vec![new_id];
    let mut tokens = estimate_tokens(&text);
    let mut lines: Vec<String> = Vec::new();
    for (id, record) in absorbable.iter().rev() {
        if !covers.contains(id) {
            continue;
        }
        let line = render_summary_record(*id, record);
        let line_tokens = estimate_tokens(&line);
        if tokens.saturating_add(line_tokens) > budget {
            continue;
        }
        tokens = tokens.saturating_add(line_tokens);
        lines.push(line);
        used.push(*id);
    }
    lines.reverse();
    for line in lines {
        text.push_str(&line);
    }
    Some((trim_to_budget(&text, budget), used))
}

/// Whether a model stream that stopped before finishing is asked again.
///
/// Two answers, both bounded by `MAX_MODEL_RETRIES`:
///
/// - A malformed answer is resent with a note naming what was wrong (ADR 0055),
///   whether or not it had streamed text: that text is rolled back with it.
/// - A stream that died on the wire is resent only while the round has shown the
///   user nothing (ADR 0075). Text already streamed stays on the screen while
///   the second request streams its own, and the reader would then see one
///   sentence twice. A round that had only reached its tool calls had dispatched
///   none of them — calls run after the round finishes — so nothing is lost.
///
/// The adapter cannot make this call for itself: its retries cover the request,
/// and by the time a chunk read fails the response body is already open.
fn resend_worthwhile(
    failure: &ModelError,
    round_text: &str,
    round_reasoning: &str,
    attempt: u32,
) -> bool {
    attempt < MAX_MODEL_RETRIES
        && failure.retryable
        && (failure.code == ErrorCode::InvalidResponse
            || (round_text.is_empty() && round_reasoning.is_empty()))
}

/// A retried model call gets a note when the previous answer's tool call had
/// invalid JSON. A verbatim resend at the same context usually repeats it.
fn invalid_tool_arguments_note(failure: &keel_core::ModelError) -> Option<String> {
    if failure.code != ErrorCode::InvalidResponse
        || !failure.message.starts_with("invalid tool arguments")
    {
        return None;
    }
    Some(format!(
        "Your previous tool call was rejected: {}. Re-issue the same call with complete, valid JSON.",
        failure.message
    ))
}

/// Replaces old tool-result bodies with a short marker, keeping the latest
/// tool-call round intact. Returns how many messages were elided.
fn elide_old_tool_results(messages: &mut [Arc<Message>]) -> u32 {
    let Some(last_calls) = messages.iter().rposition(|message| {
        message.role == MessageRole::Assistant && !message.tool_calls.is_empty()
    }) else {
        return 0;
    };
    let mut elided = 0;
    for message in messages[..last_calls].iter_mut() {
        if message.role != MessageRole::Tool {
            continue;
        }
        if message.content.contains("earlier tool result elided") {
            continue;
        }
        if message.content.chars().count() <= 64 {
            continue;
        }
        let call_id = message.tool_call_id.unwrap_or_else(|| ToolCallId::new(0));
        *message = Arc::new(Message::tool_result(
            call_id,
            "elided",
            "[earlier tool result elided to save context]",
        ));
        elided += 1;
    }
    elided
}

/// One structured line for the summary input. The model sees exact outcomes
/// even when the transcript is clipped.
fn render_summary_record(segment_id: u32, record: &SegmentRecord) -> String {
    let mut line = format!(
        "[segment {segment_id}] goal: {}; result: {}",
        record.goal, record.result
    );
    if !record.changes.is_empty() {
        line.push_str("; changes: ");
        line.push_str(&record.changes.join(", "));
    }
    if record.verified {
        line.push_str("; verified");
    }
    if !record.pending.is_empty() {
        line.push_str("; pending: ");
        line.push_str(&record.pending.join("; "));
    }
    line.push('\n');
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_edit_counts_as_a_workspace_change() {
        assert!(mutates_workspace("multi_edit"));
    }

    #[test]
    fn a_shell_mutation_hint_counts_as_a_workspace_change() {
        let mut args = ToolArgs::new();
        args.insert("mutates", ArgValue::Boolean(true));
        let marked = ToolCallRequest {
            id: ToolCallId::new(4),
            name: "shell".to_owned(),
            args,
        };
        let plain = ToolCallRequest {
            id: ToolCallId::new(5),
            name: "shell".to_owned(),
            args: ToolArgs::new(),
        };
        assert!(call_mutates_workspace(&marked));
        assert!(!call_mutates_workspace(&plain));
    }

    #[test]
    fn apply_edits_reports_every_path() {
        let mut args = ToolArgs::new();
        args.insert(
            "paths",
            ArgValue::StringList(vec!["a.rs".to_owned(), "b.rs".to_owned()]),
        );
        let call = ToolCallRequest {
            id: ToolCallId::new(6),
            name: "apply_edits".to_owned(),
            args,
        };
        assert!(call_mutates_workspace(&call));
        assert_eq!(
            changed_paths(&call),
            vec![PathBuf::from("a.rs"), PathBuf::from("b.rs")]
        );
    }

    #[test]
    fn a_write_reports_its_path() {
        let mut args = ToolArgs::new();
        args.insert("path", ArgValue::String("src/lib.rs".to_owned()));
        let call = ToolCallRequest {
            id: ToolCallId::new(1),
            name: "write_file".to_owned(),
            args,
        };
        assert_eq!(changed_paths(&call), vec![PathBuf::from("src/lib.rs")]);
    }

    #[test]
    fn a_move_reports_both_paths() {
        let mut args = ToolArgs::new();
        args.insert("from", ArgValue::String("a.txt".to_owned()));
        args.insert("to", ArgValue::String("b.txt".to_owned()));
        let call = ToolCallRequest {
            id: ToolCallId::new(2),
            name: "move_file".to_owned(),
            args,
        };
        assert_eq!(
            changed_paths(&call),
            vec![PathBuf::from("a.txt"), PathBuf::from("b.txt")]
        );
    }

    #[test]
    fn a_shell_call_reports_no_path() {
        let call = ToolCallRequest {
            id: ToolCallId::new(3),
            name: "shell".to_owned(),
            args: ToolArgs::new(),
        };
        assert!(changed_paths(&call).is_empty());
    }
}
