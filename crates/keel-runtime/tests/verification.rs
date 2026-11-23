use std::path::PathBuf;

use keel_core::{AcceptanceItem, CancelToken, EvidenceOutcome, VerifySpec};
use keel_runtime::AcceptanceVerifier;

fn item(id: &str, required: bool, verify: VerifySpec) -> AcceptanceItem {
    AcceptanceItem {
        id: id.to_owned(),
        description: format!("check {id}"),
        required,
        verify,
    }
}

#[tokio::test]
async fn compute_items_pass_or_fail_on_real_arithmetic() {
    let dir = tempfile::tempdir().unwrap();
    let verifier = AcceptanceVerifier::new(dir.path());
    let items = vec![
        item(
            "sum",
            true,
            VerifySpec::Compute {
                expression: "(2 + 3) * 4".to_owned(),
                expected: "20".to_owned(),
            },
        ),
        item(
            "wrong",
            true,
            VerifySpec::Compute {
                expression: "2 + 2".to_owned(),
                expected: "5".to_owned(),
            },
        ),
    ];

    let report = verifier.verify(&items, &CancelToken::new()).await;

    assert!(!report.passed());
    assert_eq!(report.required_failed, vec!["wrong".to_owned()]);
    assert_eq!(report.evidence[0].outcome, EvidenceOutcome::Passed);
    assert_eq!(report.evidence[1].outcome, EvidenceOutcome::Failed);
}

#[tokio::test]
async fn file_hash_checks_the_real_file_contents() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hello.txt"), "hello").unwrap();
    let verifier = AcceptanceVerifier::new(dir.path());
    let items = vec![
        item(
            "hash-ok",
            true,
            VerifySpec::FileHash {
                path: PathBuf::from("hello.txt"),
                sha256: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
                    .to_owned(),
            },
        ),
        item(
            "hash-bad",
            true,
            VerifySpec::FileHash {
                path: PathBuf::from("hello.txt"),
                sha256: "00".repeat(32),
            },
        ),
    ];

    let report = verifier.verify(&items, &CancelToken::new()).await;

    assert_eq!(report.required_failed, vec!["hash-bad".to_owned()]);
    assert_eq!(report.evidence[0].outcome, EvidenceOutcome::Passed);
    assert_eq!(report.evidence[1].outcome, EvidenceOutcome::Failed);
}

#[tokio::test]
async fn file_hash_paths_may_not_escape_the_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let verifier = AcceptanceVerifier::new(dir.path());
    let items = vec![item(
        "escape",
        true,
        VerifySpec::FileHash {
            path: PathBuf::from("../outside.txt"),
            sha256: "00".repeat(32),
        },
    )];

    let report = verifier.verify(&items, &CancelToken::new()).await;

    assert!(!report.passed());
    assert_eq!(report.required_unverified.len(), 0);
    assert_eq!(report.required_failed, vec!["escape".to_owned()]);
}

#[tokio::test]
async fn optional_failures_do_not_block_the_report() {
    let dir = tempfile::tempdir().unwrap();
    let verifier = AcceptanceVerifier::new(dir.path());
    let items = vec![item(
        "nice-to-have",
        false,
        VerifySpec::Compute {
            expression: "1 + 1".to_owned(),
            expected: "3".to_owned(),
        },
    )];

    let report = verifier.verify(&items, &CancelToken::new()).await;

    assert!(report.passed());
    assert_eq!(report.optional_failed, vec!["nice-to-have".to_owned()]);
}

#[tokio::test]
async fn a_cancelled_turn_skips_the_checks() {
    let dir = tempfile::tempdir().unwrap();
    let verifier = AcceptanceVerifier::new(dir.path());
    let items = vec![item(
        "version",
        true,
        VerifySpec::Command {
            program: "rustc".to_owned(),
            args: vec!["--version".to_owned()],
            expected_exit: 0,
        },
    )];
    let cancel = CancelToken::new();
    cancel.cancel();

    let report = verifier.verify(&items, &cancel).await;

    assert_eq!(report.evidence[0].outcome, EvidenceOutcome::Unverified);
    assert!(report.evidence[0].detail.contains("cancelled"));
    assert_eq!(report.required_unverified, vec!["version".to_owned()]);
}

#[tokio::test]
async fn command_and_test_items_run_allowlisted_programs() {
    let dir = tempfile::tempdir().unwrap();
    let verifier = AcceptanceVerifier::new(dir.path());
    let items = vec![
        item(
            "command",
            true,
            VerifySpec::Command {
                program: "rustc".to_owned(),
                args: vec!["--version".to_owned()],
                expected_exit: 0,
            },
        ),
        item(
            "test",
            true,
            VerifySpec::Test {
                program: "rustc".to_owned(),
                args: vec!["--version".to_owned()],
            },
        ),
        item(
            "wrong-exit",
            true,
            VerifySpec::Command {
                program: "rustc".to_owned(),
                args: vec!["--version".to_owned()],
                expected_exit: 1,
            },
        ),
    ];

    let report = verifier.verify(&items, &CancelToken::new()).await;

    assert_eq!(report.evidence[0].outcome, EvidenceOutcome::Passed);
    assert_eq!(report.evidence[1].outcome, EvidenceOutcome::Passed);
    assert_eq!(report.evidence[2].outcome, EvidenceOutcome::Failed);
    assert_eq!(report.required_failed, vec!["wrong-exit".to_owned()]);
    for evidence in &report.evidence {
        assert!(
            evidence.detail.contains("[duration: "),
            "{}",
            evidence.detail
        );
    }
}

#[tokio::test]
async fn commands_outside_the_allowlist_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let verifier = AcceptanceVerifier::new(dir.path());
    let items = vec![item(
        "dangerous",
        true,
        VerifySpec::Command {
            program: "rm".to_owned(),
            args: vec!["-rf".to_owned(), ".".to_owned()],
            expected_exit: 0,
        },
    )];

    let report = verifier.verify(&items, &CancelToken::new()).await;

    assert_eq!(report.required_failed, vec!["dangerous".to_owned()]);
    assert!(report.evidence[0].detail.contains("not allowlisted"));
}

/// Paths used by the workspace-program tests. The copied test binary stands in
/// for a project interpreter: it exists, it is executable and `--help` exits 0.
fn interpreter_name() -> &'static str {
    if cfg!(windows) {
        "python.exe"
    } else {
        "python"
    }
}

#[tokio::test]
async fn a_workspace_program_path_runs_when_its_name_is_allowlisted() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join(interpreter_name());
    std::fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
    // The verifier root is canonical (`\\?\` on Windows) while the program
    // path is not; the containment check has to compare the resolved form.
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let verifier = AcceptanceVerifier::new(root);
    let items = vec![item(
        "venv",
        true,
        VerifySpec::Test {
            program: program.to_string_lossy().into_owned(),
            args: vec!["--help".to_owned()],
        },
    )];

    let report = verifier.verify(&items, &CancelToken::new()).await;

    assert_eq!(report.evidence[0].outcome, EvidenceOutcome::Passed);
    assert!(report.required_failed.is_empty());
}

#[tokio::test]
async fn a_program_path_outside_the_workspace_is_rejected() {
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let program = outside.path().join(interpreter_name());
    std::fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
    let verifier = AcceptanceVerifier::new(workspace.path());
    let items = vec![item(
        "escape",
        true,
        VerifySpec::Test {
            program: program.to_string_lossy().into_owned(),
            args: vec!["--help".to_owned()],
        },
    )];

    let report = verifier.verify(&items, &CancelToken::new()).await;

    assert_eq!(report.required_failed, vec!["escape".to_owned()]);
    assert!(report.evidence[0].detail.contains("not allowlisted"));
}

#[tokio::test]
async fn a_workspace_program_path_with_other_name_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir
        .path()
        .join(if cfg!(windows) { "ruby.exe" } else { "ruby" });
    std::fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
    let verifier = AcceptanceVerifier::new(dir.path());
    let items = vec![item(
        "unlisted",
        true,
        VerifySpec::Test {
            program: program.to_string_lossy().into_owned(),
            args: vec!["--help".to_owned()],
        },
    )];

    let report = verifier.verify(&items, &CancelToken::new()).await;

    assert_eq!(report.required_failed, vec!["unlisted".to_owned()]);
    assert!(report.evidence[0].detail.contains("not allowlisted"));
}

#[tokio::test]
async fn human_and_unverifiable_items_remain_unverified() {
    let dir = tempfile::tempdir().unwrap();
    let verifier = AcceptanceVerifier::new(dir.path());
    let items = vec![
        item(
            "human",
            true,
            VerifySpec::Human {
                prompt: "does it look right?".to_owned(),
            },
        ),
        item(
            "unknown",
            false,
            VerifySpec::Unverifiable {
                reason: "not checkable".to_owned(),
            },
        ),
    ];

    let report = verifier.verify(&items, &CancelToken::new()).await;

    assert!(!report.passed());
    assert_eq!(report.required_unverified, vec!["human".to_owned()]);
    assert_eq!(report.evidence[0].outcome, EvidenceOutcome::Unverified);
    assert_eq!(report.evidence[1].outcome, EvidenceOutcome::Unverified);
}

/// The sleeping side of `a_check_command_dies_at_the_profile_window`: the
/// verifier starts this binary as an allowlisted copy and stops it there.
#[test]
#[ignore = "started by the timeout probe, not by the suite"]
fn a_sleeping_check() {
    std::thread::sleep(std::time::Duration::from_secs(30));
}

#[tokio::test]
async fn a_check_command_dies_at_the_profile_window() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join(interpreter_name());
    std::fs::copy(std::env::current_exe().unwrap(), &program).unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let verifier =
        AcceptanceVerifier::new(root).with_idle_window(std::time::Duration::from_millis(300));
    let items = vec![item(
        "slow",
        true,
        VerifySpec::Test {
            program: program.to_string_lossy().into_owned(),
            args: vec![
                "--ignored".to_owned(),
                "--exact".to_owned(),
                "a_sleeping_check".to_owned(),
            ],
        },
    )];

    let started = std::time::Instant::now();
    let report = verifier.verify(&items, &CancelToken::new()).await;
    let elapsed = started.elapsed();

    assert_eq!(report.required_failed, vec!["slow".to_owned()]);
    assert_eq!(report.evidence[0].outcome, EvidenceOutcome::Failed);
    assert!(
        report.evidence[0].detail.contains("no output for 300 ms"),
        "{}",
        report.evidence[0].detail
    );
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "the window stopped the check: {elapsed:?}"
    );
}
