mod common;

use std::path::{Path, PathBuf};

use keel_core::{KernelError, PermissionLevel, Policy, RiskLevel, VerificationMode};
use keel_runtime::{from_profile_str, load_profile, validate_config};

const MINIMAL: &str = r#"
[profile]
name = "test"

[model]
provider = "mock"
model = "mock-test"
thinking_budget = 0
max_output_tokens = 64

[context]
stages = ["system", "latest"]
budget_tokens = 128

[tools]
visible = []
budget = 0

[verification]
mode = "none"

[permission]
level = "workspace_auto"

[persona]
system = "system.md"
"#;

fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("system.md"), "system prompt").unwrap();
    dir
}

fn parse(raw: &str) -> Result<keel_runtime::RuntimeConfig, KernelError> {
    let dir = workspace();
    from_profile_str(raw, dir.path())
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn coding_profile_loads() {
    let config = load_profile(&repo_root().join("variants/coding/profile.toml")).unwrap();
    assert_eq!(config.profile_name, "coding");
    assert!(config.visible_tool_names.iter().any(|name| name == "echo"));
    assert_eq!(config.permission_level, PermissionLevel::WorkspaceAuto);
    assert_eq!(
        config.context.stages,
        vec![
            "system".to_owned(),
            "memory".to_owned(),
            "history".to_owned(),
            "latest".to_owned()
        ]
    );
    assert_eq!(config.verification, VerificationMode::None);
}

#[test]
fn verification_idle_window_defaults_to_a_minute_and_follows_the_profile() {
    let config = parse(MINIMAL).unwrap();
    assert_eq!(
        config.verification_idle_window,
        std::time::Duration::from_secs(60),
        "a profile that says nothing gets the kernel default"
    );

    let widened = MINIMAL.replace(
        "[verification]\nmode = \"none\"",
        "[verification]\nmode = \"none\"\nidle_window_ms = 180000",
    );
    let config = parse(&widened).unwrap();
    assert_eq!(
        config.verification_idle_window,
        std::time::Duration::from_secs(180)
    );
}

#[test]
fn openai_profile_loads_and_validates() {
    let config = load_profile(&repo_root().join("variants/coding/profile.openai.toml")).unwrap();
    assert_eq!(config.profile_name, "coding-openai");
    assert_eq!(config.model_route.provider, "openai-compatible");
    assert_eq!(config.model_route.model, "gpt-4o-mini");
    assert_eq!(
        config.model_base_url.as_deref(),
        Some("https://api.openai.com/v1")
    );
    assert_eq!(config.api_key_env.as_deref(), Some("OPENAI_API_KEY"));
    assert!(!config.supports_reasoning);
    validate_config(
        &config,
        &common::standard_registry(&repo_root()),
        &common::standard_context(),
    )
    .unwrap();
}

#[test]
fn deepseek_profile_loads_and_validates() {
    let config = load_profile(&repo_root().join("variants/coding/profile.deepseek.toml")).unwrap();
    assert_eq!(config.profile_name, "coding-deepseek");
    assert_eq!(config.model_route.provider, "openai-compatible");
    assert_eq!(config.model_route.model, "deepseek-flash");
    assert_eq!(
        config.model_base_url.as_deref(),
        Some("https://api.deepseek.com")
    );
    assert_eq!(config.api_key_env.as_deref(), Some("DEEPSEEK_API_KEY"));
    assert!(config.supports_reasoning);
    validate_config(
        &config,
        &common::standard_registry(&repo_root()),
        &common::standard_context(),
    )
    .unwrap();
}

#[test]
fn anthropic_profile_loads_and_validates() {
    let config = load_profile(&repo_root().join("variants/coding/profile.anthropic.toml")).unwrap();
    assert_eq!(config.profile_name, "coding-anthropic");
    assert_eq!(config.model_route.provider, "anthropic-compatible");
    assert_eq!(config.model_route.model, "claude-sonnet-5-5");
    assert_eq!(
        config.model_base_url.as_deref(),
        Some("https://api.anthropic.com")
    );
    assert_eq!(config.api_key_env.as_deref(), Some("ANTHROPIC_API_KEY"));
    assert_eq!(config.api_key_keyring.as_deref(), Some("keel:anthropic"));
    validate_config(
        &config,
        &common::standard_registry(&repo_root()),
        &common::standard_context(),
    )
    .unwrap();
}

#[test]
fn companion_profile_loads() {
    let config = load_profile(&repo_root().join("variants/companion/profile.toml")).unwrap();
    assert_eq!(config.profile_name, "companion");
    assert!(config.visible_tool_names.is_empty());
    assert_eq!(config.permission_level, PermissionLevel::WorkspaceAuto);
    assert_eq!(config.tool_budget, 0);
}

#[test]
fn both_variants_validate_against_the_standard_plugins() {
    let registry = common::standard_registry(&repo_root());
    let context = common::standard_context();
    for name in ["coding", "companion"] {
        let config =
            load_profile(&repo_root().join(format!("variants/{name}/profile.toml"))).unwrap();
        validate_config(&config, &registry, &context).unwrap();
    }
}

#[test]
fn unknown_fields_are_rejected() {
    let raw = format!("{MINIMAL}\n[extra]\nvalue = 1\n");
    assert!(parse(&raw).is_err());
}

#[test]
fn an_extends_that_names_no_file_is_rejected() {
    let raw = MINIMAL.replace("name = \"test\"", "name = \"test\"\nextends = \"default\"");
    let error = parse(&raw).expect_err("a parent that is not there is an error");

    assert!(
        error.to_string().contains("parent profile"),
        "the message should name what is missing: {error}"
    );
}

#[test]
fn unknown_permission_level_is_rejected() {
    let raw = MINIMAL.replace("level = \"workspace_auto\"", "level = \"root\"");
    assert!(parse(&raw).is_err());
}

#[test]
fn removed_permission_levels_are_rejected() {
    for legacy in ["read_only", "manual", "semi_auto"] {
        let raw = MINIMAL.replace(
            "level = \"workspace_auto\"",
            &format!("level = \"{legacy}\""),
        );
        assert!(parse(&raw).is_err(), "{legacy} must be rejected");
    }
}

#[test]
fn unknown_compaction_step_is_rejected() {
    let raw = MINIMAL.replace(
        "budget_tokens = 128",
        "budget_tokens = 128\ncompaction = [\"teleport\"]",
    );
    assert!(parse(&raw).is_err());
}

#[test]
fn visible_tools_must_be_registered() {
    let raw = MINIMAL.replace("visible = []", "visible = [\"missing\"]");
    let config = parse(&raw).unwrap();
    let error = validate_config(
        &config,
        &common::standard_registry(&repo_root()),
        &common::standard_context(),
    )
    .unwrap_err();
    assert!(matches!(error, KernelError::InvalidConfig { .. }));
}

#[test]
fn context_stages_must_be_registered() {
    let raw = MINIMAL.replace(
        "stages = [\"system\", \"latest\"]",
        "stages = [\"system\", \"missing\"]",
    );
    let config = parse(&raw).unwrap();
    let error = validate_config(
        &config,
        &common::standard_registry(&repo_root()),
        &common::standard_context(),
    )
    .unwrap_err();
    assert!(matches!(error, KernelError::InvalidConfig { .. }));
}

#[test]
fn tests_verification_requires_a_test_tool() {
    let raw = MINIMAL.replace("mode = \"none\"", "mode = \"tests\"");
    let config = parse(&raw).unwrap();
    let error = validate_config(
        &config,
        &common::standard_registry(&repo_root()),
        &common::standard_context(),
    )
    .unwrap_err();
    assert!(matches!(error, KernelError::InvalidConfig { .. }));
}

#[test]
fn plan_mode_hides_mutating_tools() {
    let registry = common::standard_registry(&repo_root());
    let mut config = common::runtime_config(
        &["echo", "read_file", "write_file"],
        4,
        PermissionLevel::WorkspaceAuto,
    );
    config.plan_mode = true;

    let visible = config.visible_tools(&registry.schemas());
    assert!(visible
        .iter()
        .all(|schema| schema.risk == RiskLevel::ReadOnly));
    assert!(visible.iter().any(|schema| schema.name == "echo"));
    assert!(!visible.iter().any(|schema| schema.name == "write_file"));
}

#[test]
fn plan_mode_profile_flag_parses() {
    let raw = MINIMAL.replace(
        "[tools]\nvisible = []\nbudget = 0",
        "[tools]\nvisible = []\nbudget = 0\nplan_mode = true",
    );
    let config = parse(&raw).unwrap();
    assert!(config.plan_mode);
}

#[test]
fn missing_persona_prompt_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let error = from_profile_str(MINIMAL, dir.path()).unwrap_err();
    assert!(matches!(error, KernelError::InvalidProfile { .. }));
}

#[test]
fn profile_relative_prompt_path_is_resolved() {
    let dir = workspace();
    std::fs::create_dir_all(dir.path().join("prompts")).unwrap();
    std::fs::write(dir.path().join("prompts/style.md"), "style prompt").unwrap();
    let raw = MINIMAL.replace("system = \"system.md\"", "system = \"prompts/style.md\"");
    let config = from_profile_str(&raw, dir.path()).unwrap();
    assert_eq!(config.system_prompt, "style prompt");
}

#[test]
fn absolute_prompt_path_is_resolved() {
    let dir = workspace();
    let prompt: &Path = &dir.path().join("system.md");
    let raw = MINIMAL.replace(
        "system = \"system.md\"",
        &format!("system = '{}'", prompt.display()),
    );
    let config = from_profile_str(&raw, Path::new("")).unwrap();
    assert_eq!(config.system_prompt, "system prompt");
}

#[test]
fn a_window_below_the_supported_floor_is_rejected() {
    let raw = MINIMAL.replace(
        "max_output_tokens = 64",
        "max_output_tokens = 64\ncontext_window = 4096",
    );
    assert!(parse(&raw).is_err());
}

#[test]
fn a_budget_that_does_not_fit_the_window_is_rejected() {
    let raw = MINIMAL
        .replace(
            "max_output_tokens = 64",
            "max_output_tokens = 64\ncontext_window = 16384",
        )
        .replace("budget_tokens = 128", "budget_tokens = 16384");
    assert!(parse(&raw).is_err());
}

#[test]
fn a_profile_with_a_valid_window_loads() {
    let raw = MINIMAL.replace(
        "max_output_tokens = 64",
        "max_output_tokens = 64\ncontext_window = 16384",
    );
    assert!(parse(&raw).is_ok());
}

#[test]
fn the_default_limits_fit_a_long_task() {
    let config = load_profile(&repo_root().join("variants/coding/profile.toml")).unwrap();
    let limits = config.limits();

    assert!(
        limits.max_model_calls >= 500,
        "one turn should not stop after a few rounds: {}",
        limits.max_model_calls
    );
    assert!(limits.turn_timeout >= std::time::Duration::from_secs(1800));
    assert!(limits.call_deadline >= std::time::Duration::from_secs(120));
    assert_eq!(limits.max_tool_calls, config.tool_budget);
    assert!(config.tool_budget >= 1000, "{}", config.tool_budget);
    assert!(
        limits.max_turn_input_tokens >= 1_000_000,
        "a turn needs a cost budget larger than one context: {}",
        limits.max_turn_input_tokens
    );
}

#[test]
fn a_profile_carries_its_sampling_knobs_into_the_route() {
    let raw = MINIMAL.replace("[model]", "[model]\ntemperature = 0.7\ntop_p = 0.9");
    let config = parse(&raw).expect("the knobs are in range");

    assert_eq!(config.model_route.sampling.temperature, Some(0.7));
    assert_eq!(config.model_route.sampling.top_p, Some(0.9));
}

#[test]
fn a_profile_without_sampling_knobs_asks_for_nothing() {
    let config = parse(MINIMAL).expect("no knobs is valid");

    assert_eq!(config.model_route.sampling, keel_core::Sampling::default());
}

#[test]
fn sampling_knobs_outside_their_range_are_rejected() {
    let hot = MINIMAL.replace("[model]", "[model]\ntemperature = 2.5");
    let narrow = MINIMAL.replace("[model]", "[model]\ntop_p = 1.5");

    assert!(parse(&hot).is_err(), "temperature 2.5 should be refused");
    assert!(parse(&narrow).is_err(), "top_p 1.5 should be refused");
}

const PARENT: &str = r#"
[model]
provider = "mock"
model = "mock-parent"
thinking_budget = 0
max_output_tokens = 64
temperature = 0.3

[context]
stages = ["system", "latest"]
budget_tokens = 128
"#;

/// A child that writes one field of `[model]` keeps the rest of its parent's
/// block, and one that writes none of `[context]` keeps all of it.
#[test]
fn a_child_profile_inherits_field_by_field() {
    let dir = workspace();
    std::fs::write(dir.path().join("base.toml"), PARENT).unwrap();
    let child = MINIMAL
        .replace("name = \"test\"", "name = \"child\"\nextends = \"base.toml\"")
        .replace(
            "[model]\nprovider = \"mock\"\nmodel = \"mock-test\"\nthinking_budget = 0\nmax_output_tokens = 64\n",
            "[model]\nmodel = \"mock-child\"\n",
        )
        .replace(
            "[context]\nstages = [\"system\", \"latest\"]\nbudget_tokens = 128\n",
            "",
        );
    let config = from_profile_str(&child, dir.path()).expect("the chain resolves");

    assert_eq!(config.profile_name, "child");
    assert_eq!(config.model_route.provider, "mock");
    assert_eq!(config.model_route.model, "mock-child");
    assert_eq!(config.model_route.sampling.temperature, Some(0.3));
    assert_eq!(config.context.budget_tokens, 128);
}

#[test]
fn an_array_in_a_child_replaces_its_parent_array() {
    let dir = workspace();
    std::fs::write(
        dir.path().join("base.toml"),
        format!("{PARENT}\n[tools]\nvisible = [\"read_file\", \"shell\"]\nbudget = 7\n"),
    )
    .unwrap();
    let child = MINIMAL
        .replace(
            "name = \"test\"",
            "name = \"child\"\nextends = \"base.toml\"",
        )
        .replace("visible = []", "visible = [\"echo\"]")
        .replace("budget = 0", "budget = 3");
    let config = from_profile_str(&child, dir.path()).expect("the chain resolves");

    assert_eq!(config.visible_tool_names, vec!["echo".to_owned()]);
    assert_eq!(config.tool_budget, 3);
}

#[test]
fn a_profile_that_extends_itself_is_refused() {
    let dir = workspace();
    std::fs::write(
        dir.path().join("loop.toml"),
        MINIMAL.replace(
            "name = \"test\"",
            "name = \"loop\"\nextends = \"loop.toml\"",
        ),
    )
    .unwrap();
    let raw = std::fs::read_to_string(dir.path().join("loop.toml")).unwrap();

    let error = from_profile_str(&raw, dir.path()).expect_err("a cycle is refused");

    assert!(
        error.to_string().contains("cyclic"),
        "the message should name the cycle: {error}"
    );
}
