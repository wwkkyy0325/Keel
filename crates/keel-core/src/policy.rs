use std::time::Duration;

use crate::tool::ToolSchema;

/// Model role used for routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelRole {
    Main,
    Compact,
    Subagent,
    Verifier,
    Commit,
}

/// Provider and model selected for a role, with the sampling knobs the
/// profile asked for.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelRoute {
    pub provider: String,
    pub model: String,
    pub sampling: Sampling,
}

/// Sampling parameters for a model call.
///
/// A knob left at `None` is not written into the request body, so the
/// provider's own default stands. An adapter that cannot carry a knob must
/// leave it out rather than substitute a value.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Sampling {
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
}

/// Compaction ladder steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionStep {
    Trim,
    RollingSummary,
    LlmCompact,
    TaskBoundary,
}

/// Resolved context recipe for one turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextRecipe {
    pub stages: Vec<String>,
    pub budget_tokens: u32,
    /// Ceiling for in-session budget escalation. Equal to `budget_tokens`
    /// when the profile does not ask for a ladder.
    pub max_budget_tokens: u32,
    pub compaction: Vec<CompactionStep>,
}

/// Kernel-owned reasoning effort for one turn.
///
/// The ladder is monotonic within a turn and starts at `Low`. The model cannot
/// choose the level; the driver escalates it on real failure signals. `None` is
/// for internal calls, such as session summaries, that must not spend the
/// output budget on reasoning.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReasoningLevel {
    None,
    #[default]
    Low,
    High,
    Max,
}

impl ReasoningLevel {
    pub fn next(self) -> Self {
        match self {
            Self::None => Self::Low,
            Self::Low => Self::High,
            Self::High | Self::Max => Self::Max,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Low => "low",
            Self::High => "high",
            Self::Max => "max",
        }
    }
}

/// Verification policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerificationMode {
    None,
    Evidence,
    Tests,
    Custom(String),
}

/// Memory mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryMode {
    Off,
    Facts,
    Episodic,
}

/// Memory promotion rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromotionMode {
    Strict,
    Soft,
}

/// Memory policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryPolicy {
    pub mode: MemoryMode,
    pub promotion: PromotionMode,
    pub recall_limit: usize,
}

/// Context passed to the commit decision.
pub struct CommitCtx<'a> {
    pub text: &'a str,
    pub tool_rounds: u32,
}

/// Decision returned before a turn converges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitDecision {
    Commit,
    Reprompt,
    Ask,
}

/// The only questions the kernel asks the middle layer at runtime.
pub trait Policy: Send + Sync {
    fn visible_tools(&self, all: &[ToolSchema]) -> Vec<ToolSchema>;
    fn context_recipe(&self) -> ContextRecipe;
    fn thinking_budget(&self) -> u32;
    fn verification_mode(&self) -> VerificationMode;
    /// Inactivity window for one command an acceptance check runs. It is not a
    /// wall-clock limit: a suite that keeps printing is never cut off, a silent
    /// hang is. A profile widens it for a repository whose own check is slow to
    /// start; the default of one minute is the verification default.
    fn verification_idle_window(&self) -> Duration {
        Duration::from_secs(60)
    }
    fn memory_policy(&self) -> MemoryPolicy;
    fn model_route(&self, role: ModelRole) -> ModelRoute;
    fn before_commit(&self, ctx: &CommitCtx<'_>) -> CommitDecision;
}
