//! End-to-end CLI surface checks against the compiled binary.

use std::process::Command;

fn binary() -> Command {
    Command::new(env!("CARGO_BIN_EXE_lmhub-runner"))
}

#[test]
fn arena_help_lists_every_command() {
    let output = binary().args(["arena", "--help"]).output().unwrap();
    assert!(
        output.status.success(),
        "arena --help failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let help = String::from_utf8(output.stdout).unwrap();
    for name in [
        "serve", "worker", "create", "status", "cancel", "retry", "export", "reindex",
    ] {
        assert!(
            help.contains(name),
            "arena --help is missing {name}:\n{help}"
        );
    }
}

#[test]
fn top_level_help_exposes_the_arena_subcommand() {
    let output = binary().arg("--help").output().unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("arena"), "{help}");
}

#[test]
fn create_help_documents_optional_name() {
    let output = binary()
        .args(["arena", "create", "--help"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("--name"), "{help}");
    assert!(help.contains("--task"), "{help}");
    assert!(help.contains("--model"), "{help}");
}

#[test]
fn api_commands_exit_nonzero_without_configuration() {
    let output = binary()
        .args(["arena", "reindex"])
        .env_remove("ARENA_URL")
        .env_remove("ARENA_TOKEN")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("ARENA_URL"), "{stderr}");
    assert!(stderr.contains("arena client"), "{stderr}");
}

#[test]
fn export_exits_nonzero_instead_of_pretending_to_succeed() {
    let output = binary()
        .args(["arena", "export", "abc"])
        .env_remove("ARENA_URL")
        .env_remove("ARENA_TOKEN")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not available over the HTTP API"),
        "{stderr}"
    );
    assert!(stderr.contains("reindex"), "{stderr}");
}
