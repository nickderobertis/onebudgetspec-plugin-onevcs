//! The real coverage runner: missing tools fail, and the union floor judges only measured source.
#![cfg(unix)]
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use tempfile::TempDir;
#[test]
fn missing_coverage_plugin_reports_the_cause_and_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let bin = temp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink(env!("CARGO"), bin.join("cargo")).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/coverage.sh");
    let output = Command::new("/bin/bash")
        .arg(script)
        .arg("repo-checks")
        .current_dir(temp.path())
        .env("PATH", bin)
        .env("CARGO_HOME", temp.path().join("cargo-home"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("no such command"), "{error}");
    assert!(error.contains("could not read instrumentation environment"));
    assert!(error.contains("retry"));
}

/// Runs `coverage.sh` in `workspace`, free of the instrumentation this test may itself run under.
fn coverage(workspace: &Path, argument: &str) -> Output {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/coverage.sh");
    let mut command = Command::new("/bin/bash");
    command.arg(script).arg(argument).current_dir(workspace);
    for (name, _) in std::env::vars_os() {
        let text = name.to_string_lossy();
        if text.contains("CARGO_LLVM_COV")
            || ["LLVM_PROFILE_FILE", "RUSTC_WRAPPER", "CARGO_TARGET_DIR"].contains(&&*text)
        {
            command.env_remove(&name);
        }
    }
    command.output().unwrap()
}

/// Measures a synthetic crate through the real runner: `source` is its library, if it has one.
fn measured_crate(source: Option<&str>, test_body: &str) -> TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"synthetic\"\nedition = \"2024\"\n",
    )
    .unwrap();
    if let Some(source) = source {
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), source).unwrap();
    }
    fs::create_dir(root.join("tests")).unwrap();
    fs::write(
        root.join("tests/journey.rs"),
        format!("#[test]\nfn journey() {{ {test_body} }}\n"),
    )
    .unwrap();
    let lock = Command::new(env!("CARGO"))
        .args(["generate-lockfile", "--offline"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(lock.status.success(), "{lock:?}");
    let measured = coverage(root, "synthetic");
    assert!(measured.status.success(), "{measured:?}");
    temp
}

/// Measures a crate of twenty one-line functions whose test calls the first `called` of them.
fn measured_twenty_lines(called: usize) -> TempDir {
    let source: String = (0..20).map(|n| format!("pub fn f{n}() {{}}\n")).collect();
    let calls: String = (0..called).map(|n| format!("synthetic::f{n}();")).collect();
    measured_crate(Some(&source), &calls)
}

#[test]
fn a_selection_that_measured_no_source_passes_and_says_so() {
    let workspace = measured_crate(None, "");
    let output = coverage(workspace.path(), "--report");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("measured no source"), "{output:?}");
}

#[test]
fn source_below_the_floor_fails_with_the_table() {
    let workspace = measured_twenty_lines(18);
    let output = coverage(workspace.path(), "--report");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("90.00%"), "{output:?}");
}

#[test]
fn source_at_the_floor_passes() {
    let workspace = measured_twenty_lines(19);
    let output = coverage(workspace.path(), "--report");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("95.00%"), "{output:?}");
}

#[test]
fn an_unreadable_line_count_fails_with_the_cause_and_recovery() {
    let workspace = measured_crate(None, "");
    fs::remove_dir_all(workspace.path().join("target/llvm-cov-target")).unwrap();
    let output = coverage(workspace.path(), "--report");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("profraw"), "{error}");
    assert!(!error.contains("Traceback"), "{error}");
    assert!(error.contains("could not read the measured line count"));
    assert!(error.contains("--clear and remeasure"), "{error}");
}
