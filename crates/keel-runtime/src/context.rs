use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use keel_core::{
    estimate_tokens, BuildCtx, CancelToken, ContextRecipe, ContextStage, Fact, Fragment,
    KernelError, Message, MessageRole,
};

/// Result of one context assembly pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltContext {
    pub fragments: Vec<Fragment>,
    pub stages: Vec<String>,
    pub estimated_tokens: u32,
    pub budget_tokens: u32,
}

/// Ordered registry of context stages plus deterministic budget enforcement.
pub struct ContextBuilder {
    stages: Vec<Arc<dyn ContextStage>>,
}

impl ContextBuilder {
    pub fn new(stages: Vec<Arc<dyn ContextStage>>) -> Self {
        Self { stages }
    }

    pub fn stage_names(&self) -> Vec<&'static str> {
        self.stages.iter().map(|stage| stage.name()).collect()
    }

    /// Builds the context for one turn.
    ///
    /// Stages run in priority order; equal priorities keep recipe order. A
    /// fragment that does not fit the budget is truncated at the remaining
    /// token allowance, and later stages are dropped. The result is
    /// deterministic for identical inputs.
    pub async fn build(
        &self,
        ctx: &BuildCtx<'_>,
        recipe: &ContextRecipe,
        cancel: &CancelToken,
    ) -> Result<BuiltContext, KernelError> {
        if recipe.budget_tokens == 0 {
            return Err(KernelError::InvalidConfig {
                message: "context budget must be positive".to_owned(),
            });
        }

        let mut seen = BTreeSet::new();
        for name in &recipe.stages {
            if !seen.insert(name.clone()) {
                return Err(KernelError::InvalidConfig {
                    message: format!("duplicate context stage `{name}`"),
                });
            }
        }

        let mut selected: Vec<(usize, Arc<dyn ContextStage>)> = Vec::new();
        for (index, name) in recipe.stages.iter().enumerate() {
            let stage = self
                .stages
                .iter()
                .find(|stage| stage.name() == name)
                .cloned()
                .ok_or_else(|| KernelError::InvalidConfig {
                    message: format!("unknown context stage `{name}`"),
                })?;
            selected.push((index, stage));
        }
        selected.sort_by_key(|(index, stage)| (stage.priority(), *index));

        let mut fragments = Vec::new();
        let mut stages = Vec::new();
        let mut used = 0u32;

        'stages: for (_, stage) in selected {
            let stage_ctx = ctx.with_budget(recipe.budget_tokens.saturating_sub(used));
            let built = tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(KernelError::Cancelled { stage: "context" });
                }
                built = stage.build(&stage_ctx) => built,
            };
            let Some(built) = built else {
                continue;
            };
            if built.is_empty() {
                continue;
            }

            let mut emitted = false;
            for fragment in built {
                let tokens = fragment.estimated_tokens();
                if used.saturating_add(tokens) <= recipe.budget_tokens {
                    used = used.saturating_add(tokens);
                    fragments.push(fragment);
                    emitted = true;
                    continue;
                }

                let remaining = recipe.budget_tokens.saturating_sub(used);
                if remaining == 0 {
                    break 'stages;
                }
                let keep = (remaining as usize).saturating_mul(4);
                let text: String = fragment.text.chars().take(keep).collect();
                if text.is_empty() {
                    break 'stages;
                }
                used = recipe.budget_tokens;
                fragments.push(Fragment {
                    role: fragment.role,
                    text,
                });
                stages.push(stage.name().to_owned());
                break 'stages;
            }
            if emitted {
                stages.push(stage.name().to_owned());
            }
        }

        Ok(BuiltContext {
            fragments,
            stages,
            estimated_tokens: used,
            budget_tokens: recipe.budget_tokens,
        })
    }
}

/// Produces the system prompt fragment.
pub struct SystemStage;

impl SystemStage {
    pub fn new() -> Self {
        Self
    }
}

impl Default for SystemStage {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ContextStage for SystemStage {
    fn name(&self) -> &'static str {
        "system"
    }

    fn priority(&self) -> i32 {
        0
    }

    async fn build(&self, ctx: &BuildCtx<'_>) -> Option<Vec<Fragment>> {
        if ctx.system_prompt.trim().is_empty() {
            return None;
        }
        Some(vec![Fragment {
            role: MessageRole::System,
            text: ctx.system_prompt.to_owned(),
        }])
    }
}

/// Produces the latest user message fragment.
pub struct LatestStage;

impl LatestStage {
    pub fn new() -> Self {
        Self
    }
}

impl Default for LatestStage {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ContextStage for LatestStage {
    fn name(&self) -> &'static str {
        "latest"
    }

    fn priority(&self) -> i32 {
        10
    }

    async fn build(&self, ctx: &BuildCtx<'_>) -> Option<Vec<Fragment>> {
        if ctx.input.is_empty() {
            return None;
        }
        Some(vec![Fragment {
            role: MessageRole::User,
            text: ctx.input.to_owned(),
        }])
    }
}

/// Produces the pinned task list.
///
/// Task state is not history: it is not summarized, recalled or folded. It
/// stays visible until the host or the model changes it.
pub struct TaskStateStage;

impl TaskStateStage {
    pub fn new() -> Self {
        Self
    }
}

impl Default for TaskStateStage {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ContextStage for TaskStateStage {
    fn name(&self) -> &'static str {
        "task_state"
    }

    fn priority(&self) -> i32 {
        6
    }

    async fn build(&self, ctx: &BuildCtx<'_>) -> Option<Vec<Fragment>> {
        let todos = ctx.todos?;
        if todos.items.is_empty() {
            return None;
        }
        Some(vec![Fragment {
            role: MessageRole::System,
            text: todos.render(),
        }])
    }
}

/// Room kept for the tool results of the current turn.
///
/// History is assembled before any tool runs. A round of bounded results is
/// roughly 1,000–2,000 tokens, so history must not consume the whole working
/// set: the first tool round would overflow before the model could answer.
/// The floor keeps small windows usable and the cap keeps large windows from
/// reserving more than a round needs.
fn tool_headroom(budget_tokens: u32) -> u32 {
    if budget_tokens < 2048 {
        return 0;
    }
    (budget_tokens / 6).clamp(512, 4096)
}

/// Emits recorded history, keeping the newest messages that fit.
///
/// History runs before `latest`, so it leaves room for the current input.
/// Only user and assistant text is emitted; tool-call structure is not
/// replayed from earlier turns.
pub struct HistoryStage;

impl HistoryStage {
    pub fn new() -> Self {
        Self
    }
}

impl Default for HistoryStage {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ContextStage for HistoryStage {
    fn name(&self) -> &'static str {
        "history"
    }

    fn priority(&self) -> i32 {
        9
    }

    async fn build(&self, ctx: &BuildCtx<'_>) -> Option<Vec<Fragment>> {
        if ctx.history.is_empty()
            && ctx.records.is_empty()
            && ctx.summary.is_none()
            && ctx.recalled.is_empty()
        {
            return None;
        }
        // Never spend the room the current input needs, and keep room for the
        // tool results the turn will append. Without the second reserve a large
        // prior turn can fill the working set and the first tool round
        // overflows before the model can answer.
        let reserved = estimate_tokens(ctx.input).saturating_add(tool_headroom(ctx.budget_tokens));
        let available = ctx.budget_tokens.checked_sub(reserved)?;
        if available == 0 {
            return None;
        }

        let mut fragments = Vec::new();
        let mut summary_tokens = 0u32;
        if let Some(summary) = ctx.summary {
            let text = format!(
                "[conversation summary, revision {}]\n{}",
                summary.revision, summary.text
            );
            summary_tokens = estimate_tokens(&text);
            fragments.push(Fragment {
                role: MessageRole::System,
                text,
            });
        }

        // Absorbed segments matched by the input. The budget scales with the
        // remaining space; a fixed 400-token cap silently dropped chapter-sized
        // hits. Two hits are bounded by their excerpts, so no ceiling is needed.
        let remaining = available.saturating_sub(summary_tokens);
        let recall_cap = (remaining / 4).max(400);
        let recall_candidates: Vec<String> = ctx.recalled.iter().map(render_recalled).collect();
        let recall_candidate_tokens: u32 = recall_candidates.iter().fold(0u32, |total, line| {
            total.saturating_add(estimate_tokens(line))
        });
        let mut recall_lines: Vec<String> = Vec::new();
        let mut recall_tokens = 0u32;
        for line in recall_candidates {
            let tokens = estimate_tokens(&line);
            // A single oversized hit must not bypass the cap; try the next
            // hit instead.
            if recall_tokens.saturating_add(tokens) > recall_cap {
                continue;
            }
            recall_tokens = recall_tokens.saturating_add(tokens);
            recall_lines.push(line);
        }
        if !recall_lines.is_empty() {
            let mut text = String::from("[recalled earlier segments]\n");
            for line in &recall_lines {
                text.push_str(line);
                text.push('\n');
            }
            fragments.push(Fragment {
                role: MessageRole::System,
                text,
            });
        }

        // Records not yet in the summary are a fallback, not the main view.
        // They get at most a quarter of what remains; older ones are dropped.
        let record_cap = (remaining.saturating_sub(recall_tokens) / 4).max(1);
        let mut record_lines: Vec<String> = Vec::new();
        let mut record_tokens = 0u32;
        if remaining > recall_tokens {
            for record in ctx.records.iter().rev() {
                let line = render_record(record);
                let tokens = estimate_tokens(&line);
                if record_tokens.saturating_add(tokens) > record_cap && !record_lines.is_empty() {
                    break;
                }
                record_tokens = record_tokens.saturating_add(tokens);
                record_lines.push(line);
            }
        }
        record_lines.reverse();

        if !record_lines.is_empty() {
            let mut text = String::from("[earlier segments]\n");
            for line in &record_lines {
                text.push_str(line);
                text.push('\n');
            }
            fragments.push(Fragment {
                role: MessageRole::System,
                text,
            });
        }

        let share = ctx.detail_share.clamp(0.0, 1.0);
        let budget = remaining
            .saturating_sub(recall_tokens)
            .saturating_sub(record_tokens);
        let mut detail_turns = 0u32;
        let mut digest_turns = 0u32;
        let mut dropped = 0u32;
        let mut message_tokens = 0u32;
        let mut message_detail_tokens = 0u32;
        let mut message_digest_tokens = 0u32;
        if !ctx.history.is_empty() && budget > 0 {
            if let Some(assembly) = assemble(ctx.history, budget, share) {
                if !assembly.digests.is_empty() {
                    let mut text = String::from("[earlier turns, compressed]\n");
                    for digest in &assembly.digests {
                        text.push_str(digest);
                    }
                    fragments.push(Fragment {
                        role: MessageRole::System,
                        text,
                    });
                }
                fragments.extend(assembly.detail);
                detail_turns = assembly.detail_turns;
                digest_turns = assembly.digest_turns;
                dropped = assembly.dropped;
                message_tokens = assembly.tokens;
                message_detail_tokens = assembly.detail_tokens;
                message_digest_tokens = assembly.digest_tokens;
            }
        }

        if fragments.is_empty() {
            return None;
        }

        if let Some(events) = ctx.events {
            if !recall_lines.is_empty() {
                let top = ctx.recalled.first();
                events.emit(keel_core::Event::HistoryRecalled {
                    turn_id: ctx.turn_id,
                    candidates: ctx.recalled.len() as u32,
                    segments: ctx
                        .recalled
                        .iter()
                        .take(recall_lines.len())
                        .map(|recalled| recalled.segment_id)
                        .collect(),
                    tokens: recall_tokens,
                    score_bp: top.map(|recalled| recalled.score_bp).unwrap_or(0),
                    matched: top.map(|recalled| recalled.matched).unwrap_or(0),
                    query_terms: top.map(|recalled| recalled.query_terms).unwrap_or(0),
                    known_terms: top.map(|recalled| recalled.known_terms).unwrap_or(0),
                });
            }
            events.emit(keel_core::Event::HistoryAssembled {
                turn_id: ctx.turn_id,
                detail_percent: (share * 100.0).round() as u32,
                detail_turns,
                digest_turns,
                dropped_turns: dropped,
                summary_tokens,
                recall_candidates: ctx.recalled.len() as u32,
                recall_candidate_tokens,
                recall_segments: recall_lines.len() as u32,
                recall_tokens,
                record_candidates: ctx.records.len() as u32,
                record_segments: record_lines.len() as u32,
                record_tokens,
                detail_tokens: message_detail_tokens,
                digest_tokens: message_digest_tokens,
                tokens: summary_tokens
                    .saturating_add(recall_tokens)
                    .saturating_add(record_tokens)
                    .saturating_add(message_tokens),
            });
        }

        Some(fragments)
    }
}

struct Assembly {
    digests: Vec<String>,
    detail: Vec<Fragment>,
    detail_turns: u32,
    digest_turns: u32,
    dropped: u32,
    detail_tokens: u32,
    digest_tokens: u32,
    tokens: u32,
}

/// Keeps the newest turns verbatim and compresses older ones into digests.
fn assemble(history: &[Arc<Message>], budget: u32, share: f32) -> Option<Assembly> {
    // A turn starts at a user message. Keep or drop whole turns so an
    // assistant message never appears without the request it answered.
    let mut turns: Vec<&[Arc<Message>]> = Vec::new();
    let mut start = 0usize;
    for (index, message) in history.iter().enumerate() {
        if index > 0 && message.role == MessageRole::User {
            turns.push(&history[start..index]);
            start = index;
        }
    }
    turns.push(&history[start..]);

    let detail_budget = ((budget as f32) * share).ceil() as u32;

    // Newest turns stay verbatim. The first two are a floor: they may use the
    // whole history allowance, but never more than it.
    let mut detail: Vec<&[Arc<Message>]> = Vec::new();
    let mut detail_tokens = 0u32;
    for turn in turns.iter().rev() {
        let tokens = turn_tokens(turn);
        if detail.is_empty() {
            if tokens > budget {
                return None;
            }
        } else if detail.len() < 2 {
            if detail_tokens.saturating_add(tokens) > budget {
                break;
            }
        } else if detail_tokens.saturating_add(tokens) > detail_budget {
            break;
        }
        detail_tokens = detail_tokens.saturating_add(tokens);
        detail.push(turn);
    }
    if detail.is_empty() {
        return None;
    }

    // Everything older is compressed into one digest block, newest first
    // until the digest allowance runs out.
    let older = turns.len().saturating_sub(detail.len());
    let digest_budget = budget.saturating_sub(detail_tokens);
    let mut digests: Vec<String> = Vec::new();
    let mut digest_tokens = 0u32;
    let mut dropped = 0u32;
    for turn in turns[..older].iter().rev() {
        let text = digest(turn);
        let tokens = estimate_tokens(&text);
        if tokens > digest_budget.saturating_sub(digest_tokens) {
            dropped = older as u32 - digests.len() as u32;
            break;
        }
        digest_tokens = digest_tokens.saturating_add(tokens);
        digests.push(text);
    }
    digests.reverse();

    let mut fragments = Vec::new();
    for turn in detail.iter().rev() {
        for message in turn.iter() {
            if matches!(message.role, MessageRole::User | MessageRole::Assistant)
                && !message.content.trim().is_empty()
            {
                fragments.push(Fragment {
                    role: message.role,
                    text: message.content.clone(),
                });
            }
        }
    }

    let digest_turns = digests.len() as u32;
    Some(Assembly {
        digests,
        detail: fragments,
        detail_turns: detail.len() as u32,
        digest_turns,
        dropped,
        detail_tokens,
        digest_tokens,
        tokens: detail_tokens.saturating_add(digest_tokens),
    })
}

fn render_record(record: &keel_core::SegmentRecord) -> String {
    let body = record.result.clone();
    let mut line = format!("- \"{}\" ({} turns): {}", record.goal, record.turns, body);
    if !record.changes.is_empty() {
        line.push_str("; changed: ");
        line.push_str(&record.changes.join(", "));
    }
    if record.verified {
        line.push_str("; verified");
    }
    if !record.pending.is_empty() {
        line.push_str(&format!("; pending: {}", record.pending.len()));
    }
    line
}

/// One line per segment the rolling summary already covers.
///
/// The summary is rewritten from scratch and drops topics; this index keeps
/// each covered segment's goal, result and files in view for a few dozen
/// tokens, so an old topic stays discoverable. Bounded to roughly 600 tokens.
pub fn render_covered_index(records: &[(u32, keel_core::SegmentRecord)]) -> String {
    let mut text = String::new();
    let cap = 600u32;
    for (id, record) in records {
        let goal = clip(&record.goal, 80);
        let result = clip(&record.result, 120);
        let mut line = format!("#{id} {goal} -> {result}");
        if !record.changes.is_empty() {
            let files: Vec<String> = record.changes.iter().take(4).cloned().collect();
            line.push_str(" [");
            line.push_str(&files.join(", "));
            line.push(']');
        }
        if estimate_tokens(&text).saturating_add(estimate_tokens(&line)) > cap {
            break;
        }
        text.push_str(&line);
        text.push('\n');
    }
    text
}

fn render_recalled(recalled: &keel_core::RecalledSegment) -> String {
    let mut line = render_record(&recalled.record);
    // A memo is the compact record of what the segment decided; the raw
    // excerpt is the fallback when the summarizer never wrote one.
    if let Some(memo) = &recalled.record.memo {
        line.push_str("\n  memo: ");
        line.push_str(&memo.replace('\n', "\n  "));
    } else if let Some(excerpt) = &recalled.excerpt {
        line.push_str("\n  excerpt: ");
        line.push_str(&excerpt.replace('\n', "\n  "));
    }
    line
}

fn turn_tokens(turn: &[Arc<Message>]) -> u32 {
    turn.iter().fold(0u32, |total, message| {
        total.saturating_add(message.estimated_tokens())
    })
}

/// One line per older turn, keeping the request and the result.
fn digest(turn: &[Arc<Message>]) -> String {
    let mut user = String::new();
    let mut assistant = String::new();
    for message in turn {
        match message.role {
            MessageRole::User if user.is_empty() => user = clip(&message.content, 240),
            MessageRole::Assistant if assistant.is_empty() => {
                assistant = clip(&message.content, 400);
            }
            _ => {}
        }
    }
    if user.is_empty() {
        user = "(no input)".to_owned();
    }
    if assistant.is_empty() {
        assistant = "(no reply)".to_owned();
    }
    format!("- user: {user}\n  assistant: {assistant}\n")
}

fn clip(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        return flat;
    }
    let mut out: String = flat.chars().take(max_chars).collect();
    out.push_str("...");
    out
}

/// Emits global and session facts as one bounded block.
pub struct MemoryStage;

impl MemoryStage {
    pub fn new() -> Self {
        Self
    }
}

impl Default for MemoryStage {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ContextStage for MemoryStage {
    fn name(&self) -> &'static str {
        "memory"
    }

    fn priority(&self) -> i32 {
        5
    }

    async fn build(&self, ctx: &BuildCtx<'_>) -> Option<Vec<Fragment>> {
        if ctx.facts.is_empty() {
            return None;
        }
        let mut text = String::from("[memory]\n");
        let mut used = estimate_tokens(&text);
        // Memory never takes more than a quarter of the allowance.
        let budget = (ctx.budget_tokens / 4).max(50);
        // The allowance is finite and the list is not, so the order decides
        // what survives. Durable first (a preference outlives this
        // conversation), then confirmed, then the newest: a statement the user
        // made a minute ago is worth more than one from three days ago, and a
        // fact that is neither durable nor recent is the cheapest to drop.
        let mut ordered: Vec<&Fact> = ctx.facts.iter().collect();
        ordered.sort_by(|a, b| {
            scope_rank(a.scope)
                .cmp(&scope_rank(b.scope))
                .then_with(|| b.confirmed.cmp(&a.confirmed))
                .then_with(|| b.segment_id.cmp(&a.segment_id))
                .then_with(|| a.key.cmp(&b.key))
        });
        let mut kept = 0u32;
        let mut skipped = 0u32;
        // A line that does not fit does not end the block: the list is
        // ordered, not sorted by size, so one long statement must not hide the
        // shorter ones behind it.
        for fact in ordered {
            let scope = match fact.scope {
                keel_core::FactScope::Global => "global",
                keel_core::FactScope::Workspace => "workspace",
                keel_core::FactScope::Session => "session",
            };
            let line = format!("- {} ({scope})\n", fact.statement);
            let tokens = estimate_tokens(&line);
            if used.saturating_add(tokens) > budget {
                skipped = skipped.saturating_add(1);
                continue;
            }
            used = used.saturating_add(tokens);
            kept = kept.saturating_add(1);
            text.push_str(&line);
        }
        if kept == 0 {
            return None;
        }
        if skipped > 0 {
            // The model is the reader that can act on a partial memory: told
            // nothing, it answers "you never said that" instead of checking.
            text.push_str(&format!(
                "({skipped} older entries were left out of this block)\n"
            ));
            if let Some(events) = ctx.events {
                events.emit(keel_core::Event::FactsClipped {
                    turn_id: ctx.turn_id,
                    kept,
                    skipped,
                });
            }
        }
        Some(vec![Fragment {
            role: MessageRole::System,
            text,
        }])
    }
}

/// Lower value survives longer: a global preference outlives the workspace it
/// was stated in, which outlives the conversation.
fn scope_rank(scope: keel_core::FactScope) -> u8 {
    match scope {
        keel_core::FactScope::Global => 0,
        keel_core::FactScope::Workspace => 1,
        keel_core::FactScope::Session => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_headroom_scales_and_stays_bounded() {
        assert_eq!(tool_headroom(1_000), 0);
        assert_eq!(tool_headroom(8_192), 1_365);
        assert_eq!(tool_headroom(24_576), 4_096);
        assert_eq!(tool_headroom(200_000), 4_096);
    }
}
