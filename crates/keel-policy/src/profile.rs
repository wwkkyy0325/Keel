use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::Duration;

use keel_core::{
    CompactionStep, ContextRecipe, InteractionPolicy, KernelError, MemoryMode, MemoryPolicy,
    ModelRoute, OnTimeout, PermissionLevel, PromotionMode, Sampling, VerificationMode,
};
use serde::Deserialize;

use crate::RuntimeConfig;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileFile {
    profile: ProfileSection,
    model: ModelSection,
    context: ContextSection,
    tools: ToolsSection,
    verification: VerificationSection,
    permission: PermissionSection,
    persona: PersonaSection,
    #[serde(default)]
    interaction: InteractionSection,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileSection {
    name: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelSection {
    provider: String,
    model: String,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    api_key_env: Option<String>,
    #[serde(default)]
    api_key_keyring: Option<String>,
    #[serde(default)]
    supports_reasoning: bool,
    thinking_budget: u32,
    #[serde(default = "default_max_output_tokens")]
    max_output_tokens: u32,
    #[serde(default = "default_context_window")]
    context_window: u32,
    /// Sampling knobs. Absent means the provider's own default, and nothing is
    /// written into the request body.
    #[serde(default)]
    temperature: Option<f64>,
    #[serde(default)]
    top_p: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextSection {
    stages: Vec<String>,
    budget_tokens: u32,
    /// Ceiling for the in-session context ladder. Absent means no escalation.
    #[serde(default)]
    max_budget_tokens: Option<u32>,
    #[serde(default)]
    compaction: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolsSection {
    visible: Vec<String>,
    budget: u32,
    #[serde(default)]
    plan_mode: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VerificationSection {
    mode: String,
    /// Inactivity window for one verification command, in milliseconds. Absent
    /// means the kernel default of sixty seconds. The old name,
    /// `command_timeout_ms`, still loads: it never was a wall clock, and a rig
    /// file written for the old name should not stop resolving.
    #[serde(default = "default_verification_idle_window_ms")]
    #[serde(alias = "command_timeout_ms")]
    idle_window_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PermissionSection {
    level: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PersonaSection {
    system: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InteractionSection {
    #[serde(default = "default_interaction_timeout_ms")]
    timeout_ms: u64,
    #[serde(default = "default_on_timeout")]
    on_timeout: String,
    #[serde(default = "default_max_interactions")]
    max_per_turn: u32,
}

impl Default for InteractionSection {
    fn default() -> Self {
        Self {
            timeout_ms: default_interaction_timeout_ms(),
            on_timeout: default_on_timeout(),
            max_per_turn: default_max_interactions(),
        }
    }
}

fn default_max_output_tokens() -> u32 {
    4096
}

fn default_context_window() -> u32 {
    128_000
}

fn default_verification_idle_window_ms() -> u64 {
    60_000
}

fn default_interaction_timeout_ms() -> u64 {
    300_000
}

fn default_on_timeout() -> String {
    "defer_and_continue".to_owned()
}

fn default_max_interactions() -> u32 {
    4
}

/// Loads a profile file and resolves its persona prompt relative to the
/// profile directory.
pub fn load_profile(path: &Path) -> Result<RuntimeConfig, KernelError> {
    let raw = fs::read_to_string(path).map_err(|error| KernelError::InvalidProfile {
        message: format!("cannot read profile `{}`: {error}", path.display()),
    })?;
    let base_dir = path.parent().unwrap_or_else(|| Path::new(""));
    from_profile_str(&raw, base_dir)
}

/// Resolves `[profile] extends` into one document.
///
/// The parent is read the same way, so a chain of any depth works. Field by
/// field: the child wins on every key it writes, tables merge key by key, and
/// arrays and scalars replace wholesale. A child that writes `visible` in
/// `[tools]` therefore states the whole list, not an addition to the parent's.
fn resolve_extends(raw: &str, base_dir: &Path) -> Result<toml::Value, KernelError> {
    let mut visited = Vec::new();
    inherit(raw, base_dir, &mut visited)
}

fn inherit(
    raw: &str,
    base_dir: &Path,
    visited: &mut Vec<std::path::PathBuf>,
) -> Result<toml::Value, KernelError> {
    let mut document: toml::Value =
        toml::from_str(raw).map_err(|error| KernelError::InvalidProfile {
            message: error.to_string(),
        })?;
    let Some(name) = document
        .get("profile")
        .and_then(|profile| profile.get("extends"))
        .and_then(toml::Value::as_str)
        .map(str::to_owned)
    else {
        return Ok(document);
    };
    let path = base_dir.join(&name);
    let canonical = fs::canonicalize(&path).map_err(|error| KernelError::InvalidProfile {
        message: format!("cannot read parent profile `{}`: {error}", path.display()),
    })?;
    if visited.contains(&canonical) {
        return Err(KernelError::InvalidProfile {
            message: format!("profile inheritance is cyclic at `{}`", path.display()),
        });
    }
    if visited.len() >= MAX_INHERITANCE_DEPTH {
        return Err(KernelError::InvalidProfile {
            message: format!("profile inheritance is deeper than {MAX_INHERITANCE_DEPTH}"),
        });
    }
    let parent_raw =
        fs::read_to_string(&canonical).map_err(|error| KernelError::InvalidProfile {
            message: format!("cannot read parent profile `{}`: {error}", path.display()),
        })?;
    let parent_dir = canonical.parent().unwrap_or(base_dir).to_path_buf();
    visited.push(canonical);
    let parent = inherit(&parent_raw, &parent_dir, visited)?;
    visited.pop();
    // The key is where the parent came from, not a profile field. A resolved
    // document must not carry it.
    if let Some(table) = document
        .get_mut("profile")
        .and_then(toml::Value::as_table_mut)
    {
        table.remove("extends");
    }
    Ok(merge(parent, document))
}

/// Merges two documents, the child winning. Tables merge key by key; every
/// other value is replaced.
fn merge(parent: toml::Value, child: toml::Value) -> toml::Value {
    match (parent, child) {
        (toml::Value::Table(mut merged), toml::Value::Table(child)) => {
            for (key, value) in child {
                let inherited = match merged.remove(&key) {
                    Some(parent) => merge(parent, value),
                    None => value,
                };
                merged.insert(key, inherited);
            }
            toml::Value::Table(merged)
        }
        (_, child) => child,
    }
}

/// The deepest chain of `extends` a profile may follow. A cycle is caught by
/// the visited list below; this limit stops a pathological acyclic chain.
const MAX_INHERITANCE_DEPTH: usize = 8;

/// Resolves a minimal M1 profile. Unknown TOML fields are errors.
pub fn from_profile_str(raw: &str, base_dir: &Path) -> Result<RuntimeConfig, KernelError> {
    let document = resolve_extends(raw, base_dir)?;
    let file: ProfileFile = document
        .try_into()
        .map_err(|error| KernelError::InvalidProfile {
            message: error.to_string(),
        })?;

    let mut seen_stages = BTreeSet::new();
    for stage in &file.context.stages {
        if !seen_stages.insert(stage.clone()) {
            return Err(KernelError::InvalidProfile {
                message: format!("duplicate context stage `{stage}`"),
            });
        }
    }
    if file.context.stages.is_empty() {
        return Err(KernelError::InvalidProfile {
            message: "context stages must not be empty".to_owned(),
        });
    }
    if file.context.budget_tokens == 0 {
        return Err(KernelError::InvalidProfile {
            message: "context budget must be positive".to_owned(),
        });
    }
    if file.model.context_window == 0 {
        return Err(KernelError::InvalidProfile {
            message: "context window must be positive".to_owned(),
        });
    }
    let window_floor = if file.tools.visible.is_empty() {
        8_192
    } else {
        16_384
    };
    if file.model.context_window < window_floor {
        return Err(KernelError::InvalidProfile {
            message: format!(
                "context window {} is below the supported floor of {window_floor}",
                file.model.context_window
            ),
        });
    }
    if file
        .context
        .budget_tokens
        .saturating_add(file.model.max_output_tokens)
        > file.model.context_window
    {
        return Err(KernelError::InvalidProfile {
            message: format!(
                "context budget {} plus output reserve {} exceeds the model window {}",
                file.context.budget_tokens, file.model.max_output_tokens, file.model.context_window
            ),
        });
    }
    if file.model.provider.is_empty() || file.model.model.is_empty() {
        return Err(KernelError::InvalidProfile {
            message: "model provider and model must not be empty".to_owned(),
        });
    }
    // A knob outside its range is a typo, not a request the provider would
    // refuse later with a number in the message. Reject it here, where the file
    // and the field are named.
    if let Some(temperature) = file.model.temperature {
        if !(0.0..=2.0).contains(&temperature) {
            return Err(KernelError::InvalidProfile {
                message: format!("temperature {temperature} is outside 0.0..=2.0"),
            });
        }
    }
    if let Some(top_p) = file.model.top_p {
        if !(0.0..=1.0).contains(&top_p) {
            return Err(KernelError::InvalidProfile {
                message: format!("top_p {top_p} is outside 0.0..=1.0"),
            });
        }
    }
    let sampling = Sampling {
        temperature: file.model.temperature,
        top_p: file.model.top_p,
    };

    let permission_level = parse_permission_level(&file.permission.level)?;
    let verification = parse_verification_mode(&file.verification.mode)?;
    let verification_idle_window = Duration::from_millis(file.verification.idle_window_ms.max(1));
    let compaction = parse_compaction(&file.context.compaction)?;
    let interaction = parse_interaction(&file.interaction)?;

    let prompt_path = base_dir.join(&file.persona.system);
    let system_prompt =
        fs::read_to_string(&prompt_path).map_err(|error| KernelError::InvalidProfile {
            message: format!(
                "cannot read persona prompt `{}`: {error}",
                prompt_path.display()
            ),
        })?;

    Ok(RuntimeConfig {
        profile_name: file.profile.name,
        system_prompt,
        visible_tool_names: file.tools.visible,
        plan_mode: file.tools.plan_mode,
        tool_budget: file.tools.budget,
        context: ContextRecipe {
            stages: file.context.stages,
            budget_tokens: file.context.budget_tokens,
            max_budget_tokens: file
                .context
                .max_budget_tokens
                .map(|max| max.max(file.context.budget_tokens))
                .unwrap_or(file.context.budget_tokens),
            compaction,
        },
        thinking_budget: file.model.thinking_budget,
        verification,
        memory: MemoryPolicy {
            mode: MemoryMode::Off,
            promotion: PromotionMode::Strict,
            recall_limit: 8,
        },
        permission_level,
        verification_idle_window,
        model_route: ModelRoute {
            provider: file.model.provider,
            model: file.model.model,
            sampling,
        },
        max_output_tokens: file.model.max_output_tokens,
        context_window: file.model.context_window,
        model_base_url: file.model.base_url,
        api_key_env: file.model.api_key_env,
        api_key_keyring: file.model.api_key_keyring,
        supports_reasoning: file.model.supports_reasoning,
        interaction,
    })
}

fn parse_permission_level(raw: &str) -> Result<PermissionLevel, KernelError> {
    match raw {
        "workspace_auto" => Ok(PermissionLevel::WorkspaceAuto),
        "full_auto" => Ok(PermissionLevel::FullAuto),
        other => Err(KernelError::InvalidProfile {
            message: format!("unknown permission level `{other}`"),
        }),
    }
}

fn parse_verification_mode(raw: &str) -> Result<VerificationMode, KernelError> {
    match raw {
        "none" => Ok(VerificationMode::None),
        "evidence" => Ok(VerificationMode::Evidence),
        "tests" => Ok(VerificationMode::Tests),
        "custom" => Ok(VerificationMode::Custom("custom".to_owned())),
        other => Err(KernelError::InvalidProfile {
            message: format!("unknown verification mode `{other}`"),
        }),
    }
}

fn parse_interaction(section: &InteractionSection) -> Result<InteractionPolicy, KernelError> {
    let on_timeout = match section.on_timeout.as_str() {
        "block" => OnTimeout::Block,
        "defer_and_continue" => OnTimeout::DeferAndContinue,
        "end_turn" => OnTimeout::EndTurn,
        "fail" => OnTimeout::Fail,
        other => {
            return Err(KernelError::InvalidProfile {
                message: format!("unknown interaction timeout policy `{other}`"),
            });
        }
    };
    Ok(InteractionPolicy {
        timeout: std::time::Duration::from_millis(section.timeout_ms),
        on_timeout,
        max_per_turn: section.max_per_turn,
    })
}

fn parse_compaction(raw: &[String]) -> Result<Vec<CompactionStep>, KernelError> {
    raw.iter()
        .map(|step| match step.as_str() {
            "trim" => Ok(CompactionStep::Trim),
            "rolling_summary" => Ok(CompactionStep::RollingSummary),
            "llm_compact" => Ok(CompactionStep::LlmCompact),
            "task_boundary" => Ok(CompactionStep::TaskBoundary),
            other => Err(KernelError::InvalidProfile {
                message: format!("unknown compaction step `{other}`"),
            }),
        })
        .collect()
}
