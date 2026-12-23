//! The real coverage runner: missing tools fail, and the union floor judges only measured source.
#![cfg(unix)]
use std::{fs, path::Path, process::Command};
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

/// Runs `coverage.sh --report` with a stub `cargo` whose union measured `covered` of `count` lines.
fn report(count: u64, covered: u64) -> std::process::Output {
    let percent = if count == 0 {
        0.0
    } else {
        covered as f64 * 100.0 / count as f64
    };
    let summary = serde_json::json!({
        "type": "llvm.coverage.json.export",
        "version": "2.0.1",
        "data": [{"files": [], "totals": {
            "lines": {"count": count, "covered": covered, "percent": percent},
            "functions": {"count": 0, "covered": 0, "percent": 0},
        }}],
    });
    report_with_table(&summary.to_string(), 0, 0)
}

/// Runs `coverage.sh --report` with a stub `cargo` whose JSON summary prints `summary` and exits `status`.
fn report_from(summary: &str, status: i32) -> std::process::Output {
    report_with_table(summary, status, 0)
}

/// As `report_from`, with the stub's human-readable table exiting `table_status`.
fn report_with_table(summary: &str, status: i32, table_status: i32) -> std::process::Output {
    let temp = tempfile::tempdir().unwrap();
    let bin = temp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    fs::create_dir(temp.path().join("target")).unwrap();
    fs::write(temp.path().join("target/coverage-ran"), "").unwrap();
    fs::write(temp.path().join("summary.json"), summary).unwrap();
    fs::write(temp.path().join("summary.status"), status.to_string()).unwrap();
    fs::write(temp.path().join("table.status"), table_status.to_string()).unwrap();
    let stub = bin.join("cargo");
    fs::write(
        &stub,
        "#!/bin/bash\n\
         case \"$*\" in\n\
         'llvm-cov report --summary-only --json') printf '%s\\n' \"$(<summary.json)\"; exit \"$(<summary.status)\" ;;\n\
         'llvm-cov report --summary-only') echo 'TOTAL table'; exit \"$(<table.status)\" ;;\n\
         *) echo \"unexpected cargo $*\" >&2; exit 99 ;;\n\
         esac\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o700)).unwrap();
    let python = [
        "/usr/bin/python3",
        "/usr/local/bin/python3",
        "/opt/homebrew/bin/python3",
    ]
    .into_iter()
    .find(|path| Path::new(path).exists())
    .expect("python3 is installed");
    std::os::unix::fs::symlink(python, bin.join("python3")).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/coverage.sh");
    Command::new("/bin/bash")
        .arg(script)
        .arg("--report")
        .current_dir(temp.path())
        .env("PATH", bin)
        .output()
        .unwrap()
}

#[test]
fn a_selection_that_measured_no_source_passes_and_says_so() {
    let output = report(0, 0);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("measured no source"), "{output:?}");
}

#[test]
fn source_below_the_floor_fails_with_the_table_and_shortfall() {
    let output = report(1000, 949);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("TOTAL table"), "{error}");
    assert!(error.contains("949/1000 (94.90%)"), "{error}");
    assert!(error.contains("below the 95% floor"), "{error}");
}

#[test]
fn a_failed_table_is_reported_and_the_floor_still_fails() {
    let summary = r#"{"data": [{"totals": {"lines": {"count": 1000, "covered": 949}}}]}"#;
    let output = report_with_table(summary, 0, 1);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("could not print the uncovered-lines table"),
        "{error}"
    );
    assert!(error.contains("rerun --report"), "{error}");
    assert!(error.contains("949/1000 (94.90%)"), "{error}");
}

#[test]
fn source_at_the_floor_passes_quietly() {
    let output = report(1000, 950);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        output.stdout.is_empty() && output.stderr.is_empty(),
        "{output:?}"
    );
}

#[test]
fn a_failed_summary_names_the_recovery() {
    let output = report_from("error: no profile data", 1);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("could not summarize the measured union"),
        "{error}"
    );
    assert!(error.contains("--clear and remeasure"), "{error}");
}

#[test]
fn an_unreadable_summary_names_the_recovery() {
    let output = report_from("not json", 0);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("could not read cargo llvm-cov's JSON summary"),
        "{error}"
    );
    assert!(error.contains("retry"), "{error}");
}

#[test]
fn malformed_line_totals_are_rejected_not_floored() {
    for lines in [
        r#"{"count": "1000", "covered": 950}"#,
        r#"{"count": 1000, "covered": 1001}"#,
        r#"{"count": 1000, "covered": -1}"#,
    ] {
        let summary = format!(r#"{{"data": [{{"totals": {{"lines": {lines}}}}}]}}"#);
        let output = report_from(&summary, 0);
        assert_eq!(output.status.code(), Some(1), "{lines}: {output:?}");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("0 <= covered <= count"), "{lines}: {error}");
        assert!(
            error.contains("could not read cargo llvm-cov's JSON summary"),
            "{error}"
        );
    }
}
