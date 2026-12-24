//! The installed `history` verb, real onevcs and real git, with only GitHub's HTTP doubled.
#![cfg(unix)]
mod support;

use std::path::Path;

use onebudgetspec_core::comparison::{BudgetRun, ComparisonInput, RollingHistory};
use onebudgetspec_core::history::{
    Commit, HistoryPack, HistoryUpdate, ROLLING_ARTIFACT, pack_append,
};
use onebudgetspec_core::measured::MeasuredRun;
use serde_json::{Value, json};
use support::recorded::RecordedReads;
use support::twin::{Twin, results_id, rolling_id};
use support::{
    ARTIFACT, BASE_REF, HISTORY_ARTIFACT, HistoryAnswer, Host, PACK_FILE, REPOSITORY, ROLLING_FILE,
    RUN_FILE, Repository, Saved, UPDATE_FILE, archive, assert_conforms, budget_run,
    carried_forward, rolling, rolling_archive, run_time,
};

/// A base-branch job as the action runs it: read, carry forward, then upload unless the
/// upload is to fail. Run and artifact ids come from the commit's own order.
struct BaseJobs<'a> {
    host: &'a Host,
    repository: &'a Repository,
    rows: usize,
    next: std::cell::Cell<u64>,
}

impl<'a> BaseJobs<'a> {
    fn new(host: &'a Host, repository: &'a Repository, rows: usize) -> Self {
        Self {
            host,
            repository,
            rows,
            next: std::cell::Cell::new(1),
        }
    }

    fn id(&self) -> u64 {
        let id = self.next.get();
        self.next.set(id + 1);
        id
    }

    fn entry(&self, head: &str, run: u64, attempt: u32) -> BudgetRun {
        budget_run(head, run, attempt, self.rows, |row| {
            10.0 + (run as f64) + (row as f64) / 100.0
        })
    }

    /// Read what this commit's job would read, as it is before the job's own run exists.
    fn read(&self, head: &str) -> Option<RollingHistory> {
        let answer = self.host.history(self.repository.path(), head);
        answer.history.is_some().then(|| answer.parsed())
    }

    fn run(&self, head: &str, uploaded: bool) -> u64 {
        let previous = self.read(head);
        self.finish(head, previous, uploaded)
    }

    fn finish(&self, head: &str, previous: Option<RollingHistory>, uploaded: bool) -> u64 {
        let run = self.id();
        let history = carried_forward(previous, self.entry(head, run, 1));
        self.host.add_run(run, head, 1, run as u32);
        if uploaded {
            self.host
                .upload(run, 1000 + run, ARTIFACT, &rolling_archive(&history));
        }
        run
    }
}

fn answer_after(host: &Host, repository: &Repository, head: &str) -> HistoryAnswer {
    host.clear_requests();
    let answer = host.history(repository.path(), head);
    assert_eq!(
        answer.report["cost"]["rest_requests"].as_u64().unwrap() as usize,
        host.paths().len(),
        "QueryCost counts the requests the host saw: {}",
        answer.report
    );
    assert_eq!(answer.report["cost"]["graphql_points"], 0);
    answer
}

#[test]
fn twenty_commits_of_100_rows_conform_and_feed_real_core_comparison() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let jobs = BaseJobs::new(&host, &repository, 100);
    let mut heads = Vec::new();
    for _ in 0..22 {
        let head = repository.commit();
        jobs.run(&head, true);
        heads.push(head);
    }
    let base = repository.commit();

    let answer = answer_after(&host, &repository, &base);
    assert_eq!(answer.code, Some(0), "{}", answer.stderr);
    assert!(answer.stderr.is_empty(), "{}", answer.stderr);
    assert_eq!(
        answer.heads(),
        heads[2..],
        "the oldest two were trimmed, in ancestry order"
    );
    assert_eq!(
        answer.disclosed("lost"),
        Vec::<String>::new(),
        "trimmed is not lost"
    );
    let newest = heads.last().unwrap();
    assert_eq!(answer.report["status"], "available");
    assert_eq!(answer.report["selected"]["head_sha"], newest.as_str());
    assert_eq!(answer.report["selected"]["entries"], 20);
    let requests = host.rolling_paths();
    assert_eq!(
        requests.len(),
        3,
        "one listing, one artifact list, one download: {requests:?}"
    );
    assert!(
        requests[0].contains("/actions/workflows/42/runs?"),
        "{requests:?}"
    );
    assert!(requests[0].contains("branch=main&event=push&status=completed&per_page=20"));

    // The saved file is the authoritative contract, holding the ordinary rows unchanged.
    let history = answer.history.as_ref().unwrap();
    assert_conforms("rolling-history", history);
    let parsed = answer.parsed();
    assert_eq!(parsed.runs.len(), 20);
    assert!(parsed.runs.iter().all(|run| run.catalog.len() == 100));
    assert_eq!(parsed.runs[19], jobs.entry(newest, 22, 1));

    // Its actual output feeds real core with no rejected entry.
    let pull_head = repository.divergent_commit(&base);
    host.update(|state| state["head"] = json!(pull_head));
    let reported = host.report(&ComparisonInput {
        schema_version: 1,
        current: budget_run(&pull_head, 900, 1, 100, |row| 90.0 + row as f64 / 20.0),
        baseline: parsed.runs,
    });
    assert_eq!(reported.code, Some(0), "{}", reported.report);
    assert!(reported.delivered(), "{}", reported.diagnostics());
    let rows = reported.report["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 100);
    assert!(rows.iter().all(|row| row["baseline_n"] == 20));
    assert!(rows.iter().all(|row| row["flag"] == true), "{}", rows[0]);
    // Every one of the twenty entries is a baseline commit, and none is left out.
    let diagnostics = reported.report["diagnostics"].as_array().unwrap();
    assert!(
        diagnostics[0]
            .as_str()
            .unwrap()
            .starts_with("baseline: 20 base commits"),
        "{diagnostics:?}"
    );
    assert!(
        !diagnostics
            .iter()
            .any(|d| d.as_str().unwrap().contains("left out")),
        "{diagnostics:?}"
    );
    let body = host.comment_body(0);
    assert!(
        body.contains("| **budget-000** | 90.0 ms<br>+300.0% (+11.4 SD) vs last 20 commits"),
        "{body}"
    );
    assert!(body.contains("| Outside expected range |"), "{body}");
    assert!(
        !body.contains("provisional"),
        "twenty samples are not provisional"
    );
}

#[test]
fn a_failed_upload_leaves_the_prior_artifact_and_discloses_the_lost_entry() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let jobs = BaseJobs::new(&host, &repository, 1);
    let first = repository.commit();
    jobs.run(&first, true);
    let second = repository.commit();
    jobs.run(&second, true);
    let failed = repository.commit();
    jobs.run(&failed, false);
    let after = repository.commit();

    let answer = answer_after(&host, &repository, &after);
    assert_eq!(answer.code, Some(0), "{}", answer.stderr);
    assert_eq!(answer.heads(), [first.clone(), second.clone()]);
    assert_eq!(host.rolling_paths().len(), 4, "{:?}", host.rolling_paths());
    assert!(
        answer
            .reason_for("skipped", &failed)
            .contains("no artifact named")
    );
    assert!(
        answer
            .reason_for("lost", &failed)
            .contains("not in the selected history")
    );

    // The next job carries on past the loss, which later readers still see disclosed.
    jobs.run(&after, true);
    let later = repository.commit();
    let answer = answer_after(&host, &repository, &later);
    assert_eq!(answer.heads(), [first, second, after]);
    assert_eq!(answer.disclosed("lost"), [failed]);
    assert_eq!(answer.disclosed("skipped"), Vec::<String>::new());
    assert_eq!(host.rolling_paths().len(), 3);
}

#[test]
fn concurrent_pushes_pick_by_ancestry_never_merge_and_exclude_divergent_runs() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let jobs = BaseJobs::new(&host, &repository, 1);
    let root = repository.commit();
    jobs.run(&root, true);

    // Two pushes in quick succession both read the same earlier file.
    let middle = repository.commit();
    let newer = repository.commit();
    let previous_of_middle = jobs.read(&middle);
    let previous_of_newer = jobs.read(&newer);
    let newer_run = jobs.finish(&newer, previous_of_newer, true);
    // The older commit's job finishes last and is created later: timestamps must not win.
    let middle_run = jobs.finish(&middle, previous_of_middle, true);
    assert!(middle_run > newer_run);
    // A force-pushed line is the newest thing on the branch, and is no ancestor of the base.
    let forked = repository.divergent_commit(&root);
    let forked_run = jobs.id();
    host.add_run(forked_run, &forked, 1, 500);
    let unrelated = carried_forward(None, jobs.entry(&forked, forked_run, 1));
    host.upload(forked_run, 2000, ARTIFACT, &rolling_archive(&unrelated));

    let base = repository.commit();
    let answer = answer_after(&host, &repository, &base);
    assert_eq!(answer.code, Some(0), "{}", answer.stderr);
    assert_eq!(answer.report["selected"]["run_id"], newer_run.to_string());
    assert_eq!(
        answer.heads(),
        [root.clone(), newer.clone()],
        "the files are never merged"
    );
    assert!(
        answer
            .reason_for("lost", &middle)
            .contains("not in the selected history")
    );
    assert_eq!(answer.disclosed("lost"), [middle]);
    assert!(
        answer
            .reason_for("skipped", &forked)
            .contains("not reachable")
    );
    assert!(
        !host
            .rolling_paths()
            .iter()
            .any(|path| path.contains(&format!("/runs/{forked_run}/"))),
        "a divergent run's artifacts are never read: {:?}",
        host.rolling_paths()
    );
    assert_eq!(host.rolling_paths().len(), 3);

    // Read from the divergent line itself, the other lineage is what is unrelated.
    let answer = answer_after(&host, &repository, &forked);
    assert_eq!(answer.heads(), vec![forked.clone()]);
    assert!(
        answer
            .reason_for("skipped", &newer)
            .contains("not reachable")
    );
}

#[test]
fn reruns_use_the_latest_attempt_once_and_refuse_a_file_from_an_earlier_one() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let jobs = BaseJobs::new(&host, &repository, 1);
    let first = repository.commit();
    jobs.run(&first, true);
    let second = repository.commit();
    let previous = jobs.read(&second);
    let second_run = jobs.finish(&second, previous.clone(), true);
    let base = repository.commit();

    // Attempt 2 uploads another immutable artifact of the same name beside attempt 1's.
    host.rerun(second_run, 2);
    let rerun = carried_forward(previous.clone(), jobs.entry(&second, second_run, 2));
    host.upload(second_run, 1100, ARTIFACT, &rolling_archive(&rerun));
    let answer = answer_after(&host, &repository, &base);
    assert_eq!(answer.code, Some(0), "{}", answer.stderr);
    assert_eq!(answer.report["selected"]["artifact_id"], "1100");
    assert_eq!(answer.report["selected"]["attempt"], 2);
    let attempts: Vec<_> = answer.parsed().runs.iter().map(|run| run.attempt).collect();
    assert_eq!(attempts, [1, 2], "one entry per commit, the latest attempt");
    assert_eq!(answer.heads(), [first.clone(), second.clone()]);

    // Attempt 3 failed to upload: attempt 2's file no longer matches the host's latest attempt.
    host.rerun(second_run, 3);
    let answer = answer_after(&host, &repository, &base);
    assert_eq!(answer.code, Some(0), "{}", answer.stderr);
    assert_eq!(answer.heads(), vec![first.clone()]);
    assert!(
        answer
            .reason_for("skipped", &second)
            .contains("latest attempt 3")
    );
    assert!(
        answer
            .reason_for("lost", &second)
            .contains("not in the selected history")
    );

    // A rerun of a commit a newer file already carries: that file holds the older attempt,
    // so the newer attempt is disclosed rather than silently absent.
    let carried = repository.commit();
    let carried_run = jobs.run(&carried, true);
    let child = repository.commit();
    jobs.run(&child, true);
    host.rerun(carried_run, 2);
    let answer = answer_after(&host, &repository, &child);
    assert_eq!(
        answer.report["selected"]["head_sha"],
        child.as_str(),
        "{}",
        answer.report
    );
    assert!(
        answer
            .reason_for("lost", &carried)
            .contains("holds attempt 1 of this commit; attempt 2 did not reach it"),
        "{}",
        answer.report
    );

    // A later run re-executing a known commit under a new run id: its file wins, once, and
    // the earlier run of that commit is no loss.
    let third = repository.commit();
    let held = jobs.read(&third).unwrap();
    assert_eq!(held.runs.len(), 3);
    let third_run = jobs.finish(&third, Some(held.clone()), true);
    let again = jobs.finish(&third, Some(held), true);
    assert!(again > third_run);
    let answer = answer_after(&host, &repository, &repository.commit());
    assert_eq!(answer.report["selected"]["run_id"], again.to_string());
    assert_eq!(answer.heads(), [first, carried, child, third]);
    assert!(!answer.disclosed("lost").iter().any(|head| head == &base));
}

#[test]
fn wrong_branch_workflow_event_and_incomplete_runs_are_never_read() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let jobs = BaseJobs::new(&host, &repository, 1);
    let head = repository.commit();
    let good = jobs.run(&head, true);
    let base = repository.commit();

    let decoys = [
        json!({"head_branch": "feature"}),
        json!({"workflow_id": 7}),
        json!({"event": "pull_request"}),
        json!({"status": "in_progress", "conclusion": null}),
    ];
    for (index, facts) in decoys.iter().enumerate() {
        let id = 700 + index as u64;
        let mut run = facts.clone();
        run["id"] = json!(id);
        run["head_sha"] = json!(base);
        run["created_at"] = json!("2026-11-02T00:00:00Z");
        host.add_listed_run(run);
        let decoy = carried_forward(None, jobs.entry(&base, id, 1));
        host.upload(id, 3000 + id, ARTIFACT, &rolling_archive(&decoy));
    }

    let answer = answer_after(&host, &repository, &base);
    assert_eq!(answer.code, Some(0), "{}", answer.stderr);
    assert_eq!(answer.report["selected"]["run_id"], good.to_string());
    assert_eq!(answer.heads(), [head]);
    let paths = host.rolling_paths();
    assert!(
        !paths.iter().any(|path| path.contains("/runs/70")),
        "{paths:?}"
    );
    assert_eq!(paths.len(), 3);

    // With only decoys listed there is no history, and the reason says what was looked for.
    host.update(|state| {
        let runs = state["runs"].as_array_mut().unwrap();
        runs.retain(|run| run["id"].as_u64().unwrap() >= 700);
    });
    let answer = answer_after(&host, &repository, &base);
    assert_eq!(answer.code, Some(1));
    assert!(answer.history.is_none());
    assert!(
        answer
            .stderr
            .contains("0 completed push run(s) of workflow 42 on main"),
        "{}",
        answer.stderr
    );
    assert_eq!(answer.report["status"], "unavailable");
    assert_eq!(host.rolling_paths().len(), 1);
}

/// Every embedded commit and identity is checked; a bad newest file falls back to the
/// older good run rather than letting any part of it through.
#[test]
fn invalid_or_unrelated_files_are_refused_whole_and_nothing_unrelated_reaches_comparison() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let jobs = BaseJobs::new(&host, &repository, 1);
    let first = repository.commit();
    jobs.run(&first, true);
    let middle = repository.commit();
    jobs.run(&middle, true);
    let good_heads = [first.clone(), middle.clone()];
    let head = repository.commit();
    let run = 50;
    host.add_run(run, &head, 1, 400);
    let base = repository.commit();
    let fork = repository.divergent_commit(&first);
    let previous = jobs.read(&base).unwrap();

    let entry = || jobs.entry(&head, run, 1);
    let good = carried_forward(Some(previous.clone()), entry());
    let tampered = |change: &dyn Fn(&mut RollingHistory)| {
        let mut history = good.clone();
        change(&mut history);
        rolling_archive(&history)
    };
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        ("not an archive", b"not a zip".to_vec(), "not a readable archive"),
        ("no rolling member", archive(&[("budget-run.json", b"{}")]), "has no rolling-history.json"),
        ("not json", archive(&[(ROLLING_FILE, b"{")]), "not a rolling history"),
        (
            "unknown field",
            archive(&[(ROLLING_FILE, br#"{"schema_version":1,"repository":"owner/repo","base_ref":"main","runs":[],"extra":1}"#)]),
            "not a rolling history",
        ),
        ("empty", rolling_archive(&rolling(Vec::new())), "holds no runs"),
        ("schema version", tampered(&|h| h.schema_version = 2), "schema_version 1"),
        ("wrong repository", tampered(&|h| {
            h.repository = "other/repo".into();
            for run in &mut h.runs { run.repository = "other/repo".into(); }
        }), "names other/repo on main"),
        ("wrong branch", tampered(&|h| {
            h.base_ref = "feature".into();
            for run in &mut h.runs { run.base_ref = "feature".into(); }
        }), "names owner/repo on feature"),
        ("wrong run id", tampered(&|h| h.runs.last_mut().unwrap().run_id = "9999".into()), "not this run's latest attempt"),
        ("wrong attempt", tampered(&|h| h.runs.last_mut().unwrap().attempt = 2), "not this run's latest attempt"),
        ("wrong head", tampered(&|h| h.runs.last_mut().unwrap().head_sha = middle.clone()), "duplicate head"),
        ("incomplete run", tampered(&|h| h.runs[0].attempt = 0), "positive attempt"),
        ("duplicate commit", tampered(&|h| {
            let copy = h.runs[0].clone();
            h.runs.insert(1, copy);
        }), "duplicate head"),
        ("over twenty", tampered(&|h| {
            let template = h.runs[0].clone();
            for n in 0..20 {
                let mut extra = template.clone();
                extra.head_sha = format!("{n:040x}");
                h.runs.insert(0, extra);
            }
        }), "at most 20 runs"),
        ("abbreviated commit", tampered(&|h| h.runs[0].head_sha = "abc".into()), "embedded head_sha"),
        ("divergent commit", tampered(&|h| h.runs.insert(0, jobs.entry(&fork, 60, 1))), "not an ancestor"),
        ("unknown commit", tampered(&|h| {
                h.runs[0].head_sha = "1".repeat(40);
                h.runs[0].run_id = "61".into();
            }), "not an ancestor"),
        ("out of order", tampered(&|h| h.runs.swap(0, 1)), "not an ancestor"),
        ("contradicts the host", tampered(&|h| h.runs[0].head_sha = base.clone()), "contradicts the host"),
    ];
    for (name, bytes, why) in cases {
        let archive_id = 5000;
        host.update(|state| state["artifacts"][run.to_string()] = json!([]));
        host.upload(run, archive_id, ARTIFACT, &bytes);
        let answer = answer_after(&host, &repository, &base);
        assert_eq!(answer.code, Some(0), "{name}: {}", answer.stderr);
        assert_eq!(answer.heads(), good_heads, "{name}");
        let reason = answer.reason_for("skipped", &head);
        assert!(reason.contains(why), "{name}: {reason}");
        assert_eq!(answer.disclosed("lost"), vec![head.clone()], "{name}");
        assert_eq!(
            host.rolling_paths().len(),
            5,
            "{name}: {:?}",
            host.rolling_paths()
        );
    }

    // The same file, unaltered, is the control: it is accepted, so each refusal above is
    // the tampering's and not the fixture's.
    host.update(|state| state["artifacts"][run.to_string()] = json!([]));
    host.upload(run, 5001, ARTIFACT, &rolling_archive(&good));
    let accepted = answer_after(&host, &repository, &base);
    assert_eq!(accepted.heads(), [first, middle, head]);
}

#[test]
fn missing_expired_and_failed_reads_are_explicitly_unavailable_within_the_request_bound() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let jobs = BaseJobs::new(&host, &repository, 1);

    // First ever run, on a host that will not list the base pushes.
    let first = repository.commit();
    host.update(|state| state["named_status"] = json!({ARTIFACT: 500}));
    let answer = answer_after(&host, &repository, &first);
    assert_eq!(answer.code, Some(1));
    assert_eq!(answer.report["status"], "unavailable");
    assert!(answer.history.is_none());
    let reason = answer.report["reason"].as_str().unwrap();
    assert!(
        reason.contains("could not list the budget-results artifacts"),
        "{reason}"
    );
    host.update(|state| state["named_status"] = json!({}));
    assert_eq!(
        answer.report["reason"].as_str().unwrap(),
        answer
            .stderr
            .trim()
            .strip_prefix("error: history unavailable: ")
            .unwrap()
    );

    // An expired artifact is named as such and nothing is downloaded.
    let run = jobs.id();
    host.add_run(run, &first, 1, 1);
    host.attach(run, 6000, ARTIFACT, 10, true);
    let answer = answer_after(&host, &repository, &first);
    assert_eq!(answer.code, Some(1));
    assert!(
        answer.reason_for("skipped", &first).contains("has expired"),
        "{}",
        answer.report
    );
    assert_eq!(host.rolling_paths().len(), 2);

    // An artifact far too large is refused before it is downloaded.
    host.update(|state| state["artifacts"][run.to_string()] = json!([]));
    host.attach(run, 6001, ARTIFACT, 65 * 1024 * 1024, false);
    let answer = answer_after(&host, &repository, &first);
    assert!(
        answer.reason_for("skipped", &first).contains("byte limit"),
        "{}",
        answer.report
    );
    assert_eq!(host.rolling_paths().len(), 2);

    // Another artifact name is not this history.
    host.update(|state| state["artifacts"][run.to_string()] = json!([]));
    host.attach(run, 6002, "something-else", 10, false);
    let answer = answer_after(&host, &repository, &first);
    assert!(
        answer
            .reason_for("skipped", &first)
            .contains("no artifact named budget-results")
    );

    // A listed archive the host no longer serves.
    host.update(|state| state["artifacts"][run.to_string()] = json!([]));
    host.attach(run, 6003, ARTIFACT, 10, false);
    let answer = answer_after(&host, &repository, &first);
    assert_eq!(answer.code, Some(1));
    assert!(
        answer
            .reason_for("skipped", &first)
            .contains("could not download"),
        "{}",
        answer.report
    );

    // Three bad runs: the third is disclosed unread rather than walked toward.
    let mut heads = vec![first.clone()];
    for minute in 2..5 {
        let head = repository.commit();
        let id = jobs.id();
        host.add_run(id, &head, 1, minute);
        host.attach(id, 6100 + id, ARTIFACT, 10, false);
        heads.push(head);
    }
    let base = heads.last().unwrap().clone();
    let answer = answer_after(&host, &repository, &base);
    assert_eq!(answer.code, Some(1));
    assert_eq!(host.rolling_paths().len(), 5, "{:?}", host.rolling_paths());
    let downloads = host
        .rolling_paths()
        .iter()
        .filter(|p| p.ends_with("/zip"))
        .count();
    assert_eq!(downloads, 2);
    assert!(
        answer
            .reason_for("skipped", &heads[1])
            .contains("request bound"),
        "{}",
        answer.report
    );
    assert!(
        answer
            .reason_for("skipped", &heads[0])
            .contains("request bound"),
        "{}",
        answer.report
    );

    // Bad credentials: every failed request is still counted, and no file appears.
    let no_token = |host: &Host| {
        let run = host
            .command(support::plugin())
            .env_remove("GH_TOKEN")
            .current_dir(repository.path())
            .args([
                "history",
                "--repo",
                "owner/repo",
                "--base-ref",
                "main",
                "--base-sha",
                &first,
            ])
            .args([
                "--workflow",
                "42",
                "--artifact-name",
                ARTIFACT,
                "--output",
                "absent-file.json",
            ])
            .output()
            .unwrap();
        assert!(!repository.path().join("absent-file.json").exists());
        run
    };
    host.clear_requests();
    let refused = no_token(&host);
    assert_eq!(refused.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("set GH_TOKEN or GITHUB_TOKEN"));
    assert_eq!(
        host.rolling_paths().len(),
        0,
        "no request is made without a credential"
    );
}

#[test]
fn listing_failures_git_failures_and_output_failures_are_diagnostic() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let jobs = BaseJobs::new(&host, &repository, 1);
    let head = repository.commit();
    jobs.run(&head, true);
    let base = repository.commit();

    // A stale file from another read cannot pass for this read's answer.
    let output = host.root.path().join("stale.json");
    std::fs::write(&output, "stale").unwrap();
    let unknown = "1".repeat(40);
    let answer = host.run_history(repository.path(), &unknown, &output);
    assert_eq!(answer.code, Some(1));
    assert!(
        answer.stderr.contains("is not available locally"),
        "{}",
        answer.stderr
    );
    assert!(!output.exists());
    assert_eq!(
        answer.report["cost"]["rest_requests"], 0,
        "git refuses before the host"
    );

    // Not a checkout at all.
    let elsewhere = tempfile::tempdir().unwrap();
    host.clear_requests();
    let answer = host.history(elsewhere.path(), &base);
    assert_eq!(answer.code, Some(1));
    assert!(
        answer.stderr.contains("inside the base checkout"),
        "{}",
        answer.stderr
    );
    assert_eq!(host.rolling_paths().len(), 0);

    // A shallow clone cannot prove ancestry, however good the file.
    let shallow = tempfile::tempdir().unwrap();
    let source = format!("file://{}", repository.path().display());
    let cloned = std::process::Command::new("git")
        .args(["clone", "--quiet", "--depth", "1", &source])
        .arg(shallow.path())
        .output()
        .unwrap();
    assert!(cloned.status.success(), "{cloned:?}");
    let answer = host.history(shallow.path(), &base);
    assert_eq!(answer.code, Some(1));
    assert!(answer.stderr.contains("shallow clone"), "{}", answer.stderr);

    // A run whose commit this checkout does not hold is unproven, never assumed.
    let unfetched = "2".repeat(40);
    host.add_run(77, &unfetched, 1, 900);
    let answer = answer_after(&host, &repository, &base);
    assert_eq!(answer.code, Some(0), "{}", answer.stderr);
    assert!(
        answer
            .reason_for("skipped", &unfetched)
            .contains("ancestry unproven")
    );
    assert_eq!(answer.heads(), vec![head.clone()]);

    // The host refuses the listing.
    let answer = {
        host.update(|state| state["runs"] = json!("malformed"));
        answer_after(&host, &repository, &base)
    };
    assert_eq!(answer.code, Some(1));
    assert!(
        answer.stderr.contains("could not list base runs"),
        "{}",
        answer.stderr
    );
    host.update(|state| state["runs"] = json!([]));

    // Output that cannot be written, with a host that would answer.
    host.add_run(1, &head, 1, 1);
    let missing = host.root.path().join("missing/rolling.json");
    let answer = host.run_history(repository.path(), &base, &missing);
    assert_eq!(answer.code, Some(1));
    assert!(
        answer.stderr.contains("does not exist"),
        "{}",
        answer.stderr
    );
    let directory = host.root.path().join("a-directory");
    std::fs::create_dir(&directory).unwrap();
    let answer = host.run_history(repository.path(), &base, &directory);
    assert_eq!(answer.code, Some(1));
    assert!(
        answer.stderr.contains("choose a writable --output"),
        "{}",
        answer.stderr
    );

    // Usage errors perform no work and leave the host alone.
    host.clear_requests();
    for args in [
        [
            "--repo",
            "not a slug",
            "--base-sha",
            &base,
            "--workflow",
            "1",
        ],
        [
            "--repo",
            "owner/repo",
            "--base-sha",
            "short",
            "--workflow",
            "1",
        ],
        [
            "--repo",
            "owner/repo",
            "--base-sha",
            &base,
            "--workflow",
            "0",
        ],
    ] {
        let usage = host
            .command(support::plugin())
            .current_dir(repository.path())
            .arg("history")
            .args(args)
            .args([
                "--base-ref",
                "main",
                "--artifact-name",
                ARTIFACT,
                "--output",
                "x.json",
            ])
            .output()
            .unwrap();
        assert_eq!(usage.status.code(), Some(2), "{usage:?}");
    }
    for (base_ref, name, history_name) in [
        ("refs/heads/main", ARTIFACT, "budget-history"),
        ("main", " ", "budget-history"),
        ("main", ARTIFACT, " "),
    ] {
        let usage = host
            .command(support::plugin())
            .current_dir(repository.path())
            .args([
                "history",
                "--repo",
                "owner/repo",
                "--workflow",
                "1",
                "--base-sha",
                &base,
            ])
            .args([
                "--base-ref",
                base_ref,
                "--artifact-name",
                name,
                "--history-artifact-name",
                history_name,
                "--output",
                "x.json",
            ])
            .output()
            .unwrap();
        assert_eq!(usage.status.code(), Some(1), "{usage:?}");
        assert!(String::from_utf8_lossy(&usage.stderr).contains("bare branch name"));
    }
    assert_eq!(host.rolling_paths().len(), 0);
}

#[test]
fn a_listed_commit_older_than_a_full_history_was_trimmed_not_lost() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let jobs = BaseJobs::new(&host, &repository, 1);
    let mut heads = Vec::new();
    for _ in 0..21 {
        let head = repository.commit();
        jobs.run(&head, true);
        heads.push(head);
    }
    // The oldest commit's run stays on the listed page, as a rerun's recent creation would keep it.
    host.update(|state| state["runs"][0]["created_at"] = json!("2026-11-02T00:00:00Z"));
    let answer = answer_after(&host, &repository, heads.last().unwrap());
    assert_eq!(answer.heads(), heads[1..]);
    assert_eq!(
        answer.disclosed("lost"),
        Vec::<String>::new(),
        "{}",
        answer.report
    );
}

#[test]
fn the_request_bound_also_stops_a_download_and_listing_failures_are_counted() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let jobs = BaseJobs::new(&host, &repository, 1);
    let good = repository.commit();
    jobs.run(&good, true);
    let mut failed = Vec::new();
    for _ in 0..3 {
        let head = repository.commit();
        jobs.run(&head, false);
        failed.push(head);
    }
    // One listing and four artifact lists spend the bound before the good file's download.
    let answer = answer_after(&host, &repository, failed.last().unwrap());
    assert_eq!(answer.code, Some(1), "{}", answer.report);
    assert!(
        answer
            .stderr
            .contains("limit of 5 REST requests was reached"),
        "{}",
        answer.stderr
    );
    assert_eq!(host.rolling_paths().len(), 5, "{:?}", host.rolling_paths());
    assert!(
        answer
            .reason_for("skipped", &good)
            .contains("not downloaded"),
        "{}",
        answer.report
    );

    // A refused artifact listing still reached the host, and the cost says so.
    host.update(|state| state["list_status"] = json!(500));
    let answer = answer_after(&host, &repository, &good);
    assert_eq!(answer.code, Some(1), "{}", answer.report);
    assert!(
        answer
            .reason_for("skipped", &good)
            .contains("could not list its artifacts"),
        "{}",
        answer.report
    );
    assert_eq!(host.rolling_paths().len(), 2);
}

#[test]
fn an_oversized_rolling_member_is_refused_without_reading_it_all() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let head = repository.commit();
    host.add_run(1, &head, 1, 1);
    let padding = vec![b' '; 65 * 1024 * 1024];
    host.upload(1, 7000, ARTIFACT, &archive(&[(ROLLING_FILE, &padding)]));
    let answer = answer_after(&host, &repository, &head);
    assert_eq!(answer.code, Some(1), "{}", answer.report);
    assert!(
        answer.reason_for("skipped", &head).contains("byte limit"),
        "{}",
        answer.report
    );
}

#[test]
fn an_output_that_cannot_be_written_leaves_no_file_and_says_so() {
    use std::os::unix::fs::PermissionsExt;
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let jobs = BaseJobs::new(&host, &repository, 1);
    let head = repository.commit();
    jobs.run(&head, true);
    let locked = host.root.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let path = locked.join("rolling.json");
    host.clear_requests();
    let answer = host.run_history(repository.path(), &head, &path);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(answer.code, Some(1), "{}", answer.report);
    assert!(
        answer.stderr.contains("choose a writable --output"),
        "{}",
        answer.stderr
    );
    assert_eq!(answer.report["status"], "unavailable");
    assert_eq!(
        answer.report["cost"]["rest_requests"],
        host.paths().len(),
        "the read's cost is still reported, as every request the host received"
    );
    assert!(!path.exists());
}

/// The fallback skips a run with no usable file and stops at the first valid one: an older
/// valid file holding a commit the chosen one lacks is neither read nor combined.
#[test]
fn the_fallback_uses_exactly_one_file_the_first_valid_one() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let jobs = BaseJobs::new(&host, &repository, 1);
    let oldest = repository.commit();
    let oldest_run = jobs.run(&oldest, true);
    // Started fresh, as after an unavailable baseline, so `oldest` is only in the older file.
    let chosen = repository.commit();
    let chosen_run = jobs.finish(&chosen, None, true);
    let skipped = repository.commit();
    jobs.run(&skipped, false);

    let answer = answer_after(&host, &repository, &skipped);
    assert_eq!(answer.code, Some(0), "{}", answer.stderr);
    assert!(
        answer
            .reason_for("skipped", &skipped)
            .contains("no artifact named")
    );
    assert_eq!(answer.report["selected"]["run_id"], chosen_run.to_string());
    assert_eq!(
        answer.heads(),
        vec![chosen.clone()],
        "only the chosen file's content"
    );
    let paths = host.rolling_paths();
    assert_eq!(
        paths.iter().filter(|p| p.ends_with("/zip")).count(),
        1,
        "{paths:?}"
    );
    assert_eq!(paths.len(), 4, "{paths:?}");
    assert!(
        !paths
            .iter()
            .any(|p| p.contains(&format!("/runs/{oldest_run}/"))),
        "the older valid run is never read: {paths:?}"
    );
    assert_eq!(answer.disclosed("lost"), [skipped, oldest]);
}

fn artifact_page(ids: std::ops::Range<u64>) -> serde_json::Value {
    let page: Vec<_> = ids
        .map(|id| json!({"id": id, "name": "unrelated", "size_in_bytes": 1, "expired": false}))
        .collect();
    json!(page)
}

/// The documented limit: the check sits between onevcs calls, so one listing can pass it
/// before returning. Once it has, the lookup starts nothing further and writes nothing.
#[test]
fn a_paginated_listing_can_pass_the_limit_and_then_nothing_further_starts() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let jobs = BaseJobs::new(&host, &repository, 1);
    let older = repository.commit();
    let older_run = jobs.run(&older, true);
    let newest = repository.commit();
    let newest_run = jobs.run(&newest, true);
    let good = host.state()["artifacts"][newest_run.to_string()][0].clone();
    // The wanted artifact sits on the last of six pages.
    let mut pages: Vec<_> = (0..5u64)
        .map(|page| artifact_page(8000 + page * 10..8000 + page * 10 + 2))
        .collect();
    pages.push(json!([good]));
    let host_pages = json!({newest_run.to_string(): pages});
    host.update(|state| state["artifact_pages"] = host_pages);

    let output = host.root.path().join("paginated.json");
    std::fs::write(&output, "stale").unwrap();
    host.clear_requests();
    let answer = host.run_history(repository.path(), &newest, &output);

    assert_eq!(answer.code, Some(1), "{}", answer.report);
    assert_eq!(answer.report["status"], "unavailable");
    assert!(
        answer
            .stderr
            .contains("limit of 5 REST requests was reached"),
        "{}",
        answer.stderr
    );
    assert!(!output.exists(), "no history is written");
    assert!(
        answer
            .reason_for("skipped", &newest)
            .contains("not downloaded")
    );
    assert!(answer.reason_for("skipped", &older).contains("not read"));

    // One listing plus six pages: over five, by the single call the check cannot enter.
    let paths = host.rolling_paths();
    assert_eq!(paths.len(), 7, "{paths:?}");
    assert!(
        !paths.iter().any(|path| path.ends_with("/zip")),
        "{paths:?}"
    );
    assert!(
        !paths
            .iter()
            .any(|path| path.contains(&format!("/runs/{older_run}/"))),
        "{paths:?}"
    );
    // That listing succeeded, so its cost is whole: every request the host received.
    assert_eq!(answer.report["cost"]["rest_requests"], host.paths().len());
}

/// The other documented limit: a failed query reports no cost, so a failure on a later page
/// counts its listing as one request, however many pages it read.
#[test]
fn a_later_page_failure_undercounts_only_by_the_documented_pages() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let head = repository.commit();
    host.add_run(1, &head, 1, 1);
    let pages = json!({"1": [artifact_page(9000..9002), artifact_page(9010..9012), 500]});
    host.update(|state| state["artifact_pages"] = pages);

    let output = host.root.path().join("later-page.json");
    host.clear_requests();
    let answer = host.run_history(repository.path(), &head, &output);

    assert_eq!(answer.code, Some(1), "{}", answer.report);
    assert_eq!(answer.report["status"], "unavailable");
    assert!(!output.exists());
    let reason = answer.reason_for("skipped", &head);
    assert!(reason.contains("could not list its artifacts"), "{reason}");
    assert!(reason.contains("500"), "{reason}");

    // The host saw the run listing and three artifact pages; the report holds every
    // request but the failed listing's pages after its first.
    assert_eq!(host.rolling_paths().len(), 4, "{:?}", host.rolling_paths());
    let later_pages = host
        .rolling_paths()
        .iter()
        .filter(|path| path.contains("/artifacts"))
        .count()
        - 1;
    assert_eq!(
        answer.report["cost"]["rest_requests"],
        host.paths().len() - later_pages,
        "{}",
        answer.report
    );
    assert_eq!(
        answer.report["cost"]["requests"].as_array().unwrap().len(),
        host.paths().len() - later_pages
    );
}

/// The compact files a base job saves for `heads`, one per commit: the file before, and its
/// commit's run (run id = position + 1), as the bytes it uploads.
fn compact_files(heads: &[String]) -> Vec<Vec<u8>> {
    let commits: Vec<Commit> = heads
        .iter()
        .enumerate()
        .map(|(index, head)| {
            let at = run_time((index as u64 + 1) * 10 - 5);
            let at = chrono::DateTime::parse_from_rfc3339(&at).unwrap();
            Commit::new(
                head.clone(),
                format!("change {index}"),
                "Fixture",
                at.into(),
            )
        })
        .collect();
    let mut files = Vec::new();
    let mut previous: Option<HistoryPack> = None;
    for (index, head) in heads.iter().enumerate() {
        let run = index as u64 + 1;
        let measured = MeasuredRun::new(budget_run(head, run, 1, 3, |row| {
            10.0 + run as f64 + row as f64 / 100.0
        }));
        let pack = pack_append(previous.as_ref(), &[measured], &commits[..=index])
            .unwrap()
            .history;
        files.push(serde_json::to_vec(&pack).unwrap());
        previous = Some(pack);
    }
    files
}

/// Save `file` as the compact artifact of `heads[index]`'s run.
fn save_compact(host: &Host, name: &str, heads: &[String], index: usize, id: u64, file: &[u8]) {
    host.save_named(
        &Saved {
            id,
            name,
            run: index as u64 + 1,
            branch: "main",
            head: &heads[index],
            created_at: run_time((index as u64 + 1) * 10 + 3),
            fork: false,
            expired: false,
        },
        &archive(&[(PACK_FILE, file)]),
    );
}

#[test]
fn the_newest_compact_file_is_printed_whole_from_one_listing_and_one_download() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let heads: Vec<String> = (0..25).map(|_| repository.commit()).collect();
    let files = compact_files(&heads);
    for (index, file) in files.iter().enumerate().skip(22) {
        save_compact(
            &host,
            HISTORY_ARTIFACT,
            &heads,
            index,
            3000 + index as u64,
            file,
        );
    }
    let base = repository.commit();

    let answer = answer_after(&host, &repository, &base);
    assert_eq!(answer.code, Some(0), "{}", answer.stderr);
    assert_eq!(answer.report["status"], "available");
    let selected = &answer.report["selected"];
    assert_eq!(selected["file"], PACK_FILE);
    assert_eq!(selected["entries"], 25);
    assert_eq!(selected["head_sha"], heads[24].as_str());
    assert_eq!(selected["artifact_id"], "3024");
    assert_eq!(
        host.paths(),
        [
            "/repos/owner/repo/actions/artifacts?name=budget-history-rolling&per_page=100",
            "/repos/owner/repo/actions/artifacts?name=budget-history&per_page=100",
            "/repos/owner/repo/actions/artifacts/3024/zip",
            "/repos/owner/repo/actions/artifacts?name=budget-results&per_page=100",
        ],
        "that one file, and what base pushes followed it"
    );

    // The file as it was saved: every commit and all it carries.
    let printed = answer.history.clone().unwrap();
    assert_eq!(
        printed,
        serde_json::from_slice::<Value>(&files[24]).unwrap()
    );
    assert_conforms("history-pack", &printed);
    let pack: HistoryPack = serde_json::from_value(printed).unwrap();
    assert_eq!(pack.commits().len(), 25);
    assert_eq!(pack.runs().len(), 25);
    assert_eq!(
        pack.commits()
            .iter()
            .map(|c| c.sha.clone())
            .collect::<Vec<_>>(),
        heads
    );

    // `--history-artifact-name` reads the artifact it names, and nothing else.
    save_compact(&host, "custom-history", &heads, 23, 4023, &files[23]);
    host.clear_requests();
    let output = host.root.path().join("custom.json");
    let run = host
        .command(support::plugin())
        .current_dir(repository.path())
        .args(["history", "--repo", "owner/repo", "--base-ref", "main"])
        .args([
            "--base-sha",
            &base,
            "--workflow",
            "42",
            "--artifact-name",
            ARTIFACT,
        ])
        .args(["--history-artifact-name", "custom-history", "--output"])
        .arg(&output)
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    let report: Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(report["selected"]["artifact_id"], "4023");
    assert_eq!(report["selected"]["entries"], 24);
    assert_eq!(std::fs::read(&output).unwrap(), files[23]);
    assert_eq!(
        host.paths(),
        [
            "/repos/owner/repo/actions/artifacts?name=budget-history-rolling&per_page=100",
            "/repos/owner/repo/actions/artifacts?name=custom-history&per_page=100",
            "/repos/owner/repo/actions/artifacts/4023/zip",
            "/repos/owner/repo/actions/artifacts?name=budget-results&per_page=100",
        ]
    );
}

#[test]
fn a_compact_file_out_of_order_not_its_runs_own_or_off_the_base_is_refused_and_never_used() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let heads: Vec<String> = (0..6).map(|_| repository.commit()).collect();
    let files = compact_files(&heads);
    let base = repository.commit();

    // Its commits out of the branch's order: two neighbours swapped in the file.
    let mut swapped: Value = serde_json::from_slice(&files[5]).unwrap();
    swapped["commits"].as_array_mut().unwrap().swap(1, 2);
    let swapped = serde_json::to_vec(&swapped).unwrap();
    // A divergent commit's file: its commit is not in the base's history.
    let divergent = repository.divergent_commit(&heads[2]);
    let mut off_base = heads[..3].to_vec();
    off_base.push(divergent);
    let off_base_files = compact_files(&off_base);

    // Each case: its name, the commits its artifact is of, which one, the file, why it is
    // refused, and whether it is downloaded before it is.
    type Case<'a> = (&'a str, &'a [String], usize, &'a [u8], &'a str, bool);
    let cases: [Case<'_>; 3] = [
        (
            "out of order",
            &heads,
            5,
            &swapped,
            "is not an ancestor of the next, so it is not in this branch's order",
            true,
        ),
        (
            "not its run's own",
            &heads,
            5,
            &files[4],
            &format!(
                "it ends at run 5 of {}, not this artifact's run 6",
                heads[4]
            ),
            true,
        ),
        (
            "off the base",
            &off_base,
            3,
            &off_base_files[3],
            "its commit is not in the history of base head",
            false,
        ),
    ];
    for (name, line, index, file, why, downloaded) in cases {
        host.update(|state| state["named"] = json!({}));
        save_compact(&host, HISTORY_ARTIFACT, line, index, 5000, file);
        let answer = answer_after(&host, &repository, &base);
        assert_eq!(answer.code, Some(1), "{name}: {}", answer.report);
        assert!(answer.history.is_none(), "{name}: never used");
        let reason = answer.reason_for("skipped", &line[index]);
        assert!(reason.contains(PACK_FILE), "{name}: {reason}");
        assert!(reason.contains(why), "{name}: {reason}");
        let fetched = host.paths().iter().any(|path| path.ends_with("/zip"));
        assert_eq!(fetched, downloaded, "{name}: {:?}", host.paths());
    }

    // With a rolling file beside it, the refused compact file is disclosed and the rolling
    // one is what is read.
    let jobs = BaseJobs::new(&host, &repository, 3);
    jobs.finish(&heads[5], None, true);
    let answer = answer_after(&host, &repository, &base);
    assert_eq!(answer.code, Some(0), "{}", answer.stderr);
    assert_eq!(answer.report["selected"]["file"], ROLLING_FILE);
    assert_eq!(answer.heads(), [heads[5].clone()]);
    assert!(
        answer
            .reason_for("skipped", &off_base[3])
            .contains("its commit is not in the history of base head")
    );
}

#[test]
fn compact_artifacts_that_cannot_be_used_are_disclosed_and_the_rolling_file_is_read() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let heads: Vec<String> = (0..3).map(|_| repository.commit()).collect();
    let files = compact_files(&heads);
    let jobs = BaseJobs::new(&host, &repository, 3);
    jobs.finish(&heads[2], None, true);
    let base = repository.commit();
    fn saved(id: u64, head: &str) -> Saved<'_> {
        Saved {
            id,
            name: HISTORY_ARTIFACT,
            run: 3,
            branch: "main",
            head,
            created_at: run_time(33),
            fork: false,
            expired: false,
        }
    }
    let other_repository = {
        let mut run = budget_run(&heads[0], 1, 1, 1, |_| 1.0);
        run.repository = "other/repo".into();
        let at = chrono::DateTime::parse_from_rfc3339(&run_time(5)).unwrap();
        let commit = Commit::new(heads[0].clone(), "change 0", "Fixture", at.into());
        let pack = pack_append(None, &[MeasuredRun::new(run)], &[commit]).unwrap();
        serde_json::to_vec(&pack.history).unwrap()
    };
    let unknown = "e".repeat(40);

    // Each case: what the compact listing holds, and why its file is refused, where it is
    // disclosed; the rolling file is read every time.
    // Its name, how the listing is set up, the disclosed head and reason where one is
    // disclosed, and whether the file was downloaded before it was refused.
    type Case<'a> = (
        &'a str,
        Box<dyn Fn() + 'a>,
        Option<(&'a str, &'a str)>,
        bool,
    );
    let cases: Vec<Case<'_>> = vec![
        (
            "the listing fails",
            Box::new(|| {
                host.update(|state| state["named_status"] = json!({HISTORY_ARTIFACT: 500}))
            }),
            Some(("", "could not list the budget-history artifacts")),
            false,
        ),
        (
            "a fork's, and another branch's",
            Box::new(|| {
                let fork = Saved {
                    fork: true,
                    ..saved(6001, &heads[2])
                };
                host.save_named(&fork, &archive(&[(PACK_FILE, &files[2])]));
                let branch = Saved {
                    branch: "feature",
                    ..saved(6002, &heads[2])
                };
                host.save_named(&branch, &archive(&[(PACK_FILE, &files[2])]));
            }),
            None,
            false,
        ),
        (
            "ancestry unproven",
            Box::new(|| {
                host.save_named(&saved(6003, &unknown), &archive(&[(PACK_FILE, &files[2])]))
            }),
            Some((unknown.as_str(), "its commit's ancestry is unproven")),
            false,
        ),
        (
            "expired",
            Box::new(|| {
                let expired = Saved {
                    expired: true,
                    ..saved(6004, &heads[2])
                };
                host.save_named(&expired, &archive(&[(PACK_FILE, &files[2])]));
            }),
            Some((heads[2].as_str(), "artifact 6004 has expired")),
            false,
        ),
        (
            "saved by a run whose id names none",
            Box::new(|| {
                let no_run = Saved {
                    run: 0,
                    ..saved(6008, &heads[2])
                };
                host.save_named(&no_run, &archive(&[(PACK_FILE, &files[2])]));
            }),
            Some((heads[2].as_str(), "run id: \"0\" is not a positive integer")),
            false,
        ),
        (
            "oversized",
            Box::new(|| {
                host.save_named(&saved(6005, &heads[2]), &archive(&[(PACK_FILE, &files[2])]));
                host.update(|state| {
                    state["named"][HISTORY_ARTIFACT][0]["size_in_bytes"] = json!(65 << 20);
                });
            }),
            Some((heads[2].as_str(), "over the 67108864 byte limit")),
            false,
        ),
        (
            "another repository's",
            Box::new(|| {
                host.save_named(
                    &saved(6006, &heads[2]),
                    &archive(&[(PACK_FILE, &other_repository)]),
                );
            }),
            Some((
                heads[2].as_str(),
                "it names other/repo on main, not the requested owner/repo on main",
            )),
            true,
        ),
        (
            "not a compact history",
            Box::new(|| host.save_named(&saved(6007, &heads[2]), &archive(&[(PACK_FILE, b"{}")]))),
            Some((heads[2].as_str(), "it is not a compact history")),
            true,
        ),
    ];
    for (name, arrange, disclosed, downloaded) in cases {
        host.update(|state| {
            state["named"] = json!({});
            state.as_object_mut().unwrap().remove("named_status");
        });
        arrange();
        let answer = answer_after(&host, &repository, &base);
        assert_eq!(answer.code, Some(0), "{name}: {}", answer.stderr);
        assert_eq!(answer.report["selected"]["file"], ROLLING_FILE, "{name}");
        assert_eq!(answer.heads(), [heads[2].clone()], "{name}");
        let compact: Vec<&Value> = answer.report["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| {
                d["reason"].as_str().unwrap().contains(HISTORY_ARTIFACT)
                    || d["reason"].as_str().unwrap().contains(PACK_FILE)
            })
            .collect();
        match disclosed {
            Some((head, why)) => {
                assert_eq!(compact.len(), 1, "{name}: {}", answer.report);
                assert_eq!(compact[0]["head_sha"], head, "{name}");
                assert!(
                    compact[0]["reason"].as_str().unwrap().contains(why),
                    "{name}: {}",
                    compact[0]
                );
            }
            None => assert_eq!(compact, Vec::<&Value>::new(), "{name}"),
        }
        let compact_downloads = host
            .paths()
            .iter()
            .filter(|path| path.contains("/artifacts/600") && path.ends_with("/zip"))
            .count();
        assert_eq!(
            compact_downloads,
            usize::from(downloaded),
            "{name}: {:?}",
            host.paths()
        );
    }
}

/// One base push: its commit's place on the branch, and the places of the earlier base
/// commits it measured because the history it read lacked them.
struct Push {
    at: usize,
    filled: Vec<usize>,
}

fn push(at: usize) -> Push {
    Push {
        at,
        filled: Vec::new(),
    }
}

/// The first-parent line of `head`, oldest first, as a push reads it from its checkout.
fn first_parents(repository: &Repository, head: &str) -> Vec<Commit> {
    let log = repository.git(&[
        "log",
        "--first-parent",
        "--reverse",
        "--format=%H%x09%s%x09%an%x09%cI",
        head,
    ]);
    log.lines()
        .map(|line| {
            let [sha, subject, author, at] =
                line.split('\t').collect::<Vec<_>>().try_into().unwrap();
            let at = chrono::DateTime::parse_from_rfc3339(at).unwrap();
            Commit::new(sha, subject, author, at.into())
        })
        .collect()
}

/// A base branch, and what its pushes save. Push `at` is run `at + 1`, and saves results
/// artifact `1001 + at` and, as a checkpoint, history artifact `3001 + at`.
struct Branch<'a> {
    host: &'a Host,
    commits: Vec<Commit>,
}

impl<'a> Branch<'a> {
    /// The first-parent line of `head`, as the action reads it from its checkout.
    fn new(host: &'a Host, repository: &Repository, head: &str) -> Self {
        let commits = first_parents(repository, head);
        Self { host, commits }
    }

    fn linear(host: &'a Host, repository: &Repository, length: usize) -> Self {
        let heads: Vec<_> = (0..length).map(|_| repository.commit()).collect();
        Self::new(host, repository, heads.last().unwrap())
    }

    fn sha(&self, at: usize) -> &str {
        &self.commits[at].sha
    }

    /// What run `run` measured at commit `at`: figures whose text only correct rounding
    /// reads back as they were.
    fn measured(&self, at: usize, run: usize) -> MeasuredRun {
        MeasuredRun::new(budget_run(self.sha(at), run as u64, 1, 40, |row| {
            10.0 + (at as f64) / 7.0 + ((row * run) as f64).sqrt() / 3.0
        }))
    }

    fn runs(&self, push: &Push) -> (MeasuredRun, Vec<MeasuredRun>) {
        let run = push.at + 1;
        let filled = push.filled.iter().map(|at| self.measured(*at, run));
        (self.measured(push.at, run), filled.collect())
    }

    /// The compact file each of `pushes` would have saved, writing one every time.
    fn per_push(&self, pushes: &[Push]) -> Vec<Vec<u8>> {
        let mut previous: Option<HistoryPack> = None;
        pushes
            .iter()
            .map(|push| {
                let (own, mut runs) = self.runs(push);
                runs.push(own);
                let commits = &self.commits[..=push.at];
                let pack = pack_append(previous.as_ref(), &runs, commits)
                    .unwrap()
                    .history;
                let file = serde_json::to_vec(&pack).unwrap();
                previous = Some(pack);
                file
            })
            .collect()
    }

    fn entry(&self, push: &Push) -> Vec<u8> {
        let (own, filled) = self.runs(push);
        let own = serde_json::to_vec(&own).unwrap();
        if filled.is_empty() {
            return archive(&[(RUN_FILE, &own)]);
        }
        let update = HistoryUpdate::new(REPOSITORY, BASE_REF, self.sha(push.at), filled);
        archive(&[
            (RUN_FILE, &own),
            (UPDATE_FILE, &serde_json::to_vec(&update).unwrap()),
        ])
    }

    /// Record push `at`'s completed run, and `bytes` as its results artifact.
    fn save_bytes(&self, at: usize, bytes: &[u8]) {
        let run = at as u64 + 1;
        self.host.add_run(run, self.sha(at), 1, run as u32);
        self.host.upload(run, 1000 + run, ARTIFACT, bytes);
    }

    fn save(&self, pushes: &[Push]) {
        for push in pushes {
            self.save_bytes(push.at, &self.entry(push));
        }
    }

    fn checkpoint(&self, at: usize, file: &[u8]) {
        let saved = Saved {
            name: HISTORY_ARTIFACT,
            ..self.saved(3001 + at as u64, at)
        };
        self.host.save_named(&saved, &archive(&[(PACK_FILE, file)]));
    }

    /// A results entry claiming commit `at`, for a journey to make another run's.
    fn saved(&self, id: u64, at: usize) -> Saved<'_> {
        Saved {
            id,
            name: ARTIFACT,
            run: at as u64 + 1,
            branch: BASE_REF,
            head: self.sha(at),
            created_at: run_time(at as u64 * 60),
            fork: false,
            expired: false,
        }
    }

    /// `count` pull requests' own entries, newer than every push's, each at its own commit.
    fn save_pull_requests(&self, count: u64) {
        for n in 0..count {
            let head = format!("{:040x}", 0xabc000 + n);
            let saved = Saved {
                branch: "feature",
                head: &head,
                run: 5000 + n,
                ..self.saved(7000 + n, 0)
            };
            self.host.save_named(&saved, b"never downloaded");
        }
    }
}

/// Read `branch`'s history at its newest commit with `flags`.
fn fold(branch: &Branch<'_>, repository: &Repository, flags: &[&str]) -> HistoryAnswer {
    let base = branch.commits.last().unwrap();
    branch.host.clear_requests();
    let output = branch.host.root.path().join("folded.json");
    let answer = branch
        .host
        .fold_history(repository.path(), &base.sha, &output, flags);
    assert_eq!(
        answer.report["cost"]["rest_requests"].as_u64().unwrap() as usize,
        branch.host.paths().len(),
        "every request is counted: {}",
        answer.report
    );
    answer
}

/// The results artifacts downloaded since the requests were cleared, in order.
fn updates_downloaded(host: &Host) -> Vec<u64> {
    host.paths()
        .iter()
        .filter_map(|path| {
            let id = path
                .strip_prefix("/repos/owner/repo/actions/artifacts/")?
                .strip_suffix("/zip")?;
            id.parse().ok()
        })
        .filter(|id| !(3000..4000).contains(id))
        .collect()
}

#[track_caller]
fn assert_folded(answer: &HistoryAnswer, file: &[u8], folded: usize) {
    assert_eq!(answer.code, Some(0), "{}", answer.stderr);
    assert_eq!(answer.report["status"], "available", "{}", answer.report);
    assert_eq!(answer.report["folded"], folded, "{}", answer.report);
    assert_eq!(answer.report["past_fold_limit"], Value::Null);
    assert!(
        answer.bytes.as_deref() == Some(file),
        "the output is not the per-push file: {}",
        answer.report
    );
}

/// The history is unavailable; its reason.
#[track_caller]
fn assert_unavailable(answer: &HistoryAnswer) -> &str {
    assert_eq!(answer.code, Some(1), "{}", answer.report);
    assert_eq!(answer.report["status"], "unavailable");
    assert_eq!(answer.report["folded"], 0);
    assert!(answer.bytes.is_none(), "no output file is written");
    answer.report["reason"].as_str().unwrap()
}

const FLAGS: [&[&str]; 2] = [&[], &["--fold-all"]];

#[test]
fn a_checkpoint_and_the_pushes_after_it_fold_to_the_file_the_newest_push_would_have_saved() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    for _ in 0..4 {
        repository.commit();
    }
    // A merged pull request: its own commit is on no first-parent line, and is not counted.
    repository.git(&["checkout", "--quiet", "-b", "feature"]);
    let merged = repository.commit();
    repository.git(&["checkout", "--quiet", BASE_REF]);
    repository.commit();
    repository.git(&["merge", "--quiet", "--no-ff", "-m", "merge", "feature"]);
    let branch = Branch::linear(&host, &repository, 2);
    assert_eq!(branch.commits.len(), 8);
    assert!(branch.commits.iter().all(|commit| commit.sha != merged));

    // Commit 4's own job saved nothing, and push 5 measured it.
    let filling = Push {
        at: 5,
        filled: vec![4],
    };
    let pushes = [
        push(0),
        push(1),
        push(2),
        push(3),
        filling,
        push(6),
        push(7),
    ];
    let files = branch.per_push(&pushes);
    branch.checkpoint(1, &files[1]);
    branch.checkpoint(2, &files[2]);
    branch.save(&pushes);

    for flags in FLAGS {
        let answer = fold(&branch, &repository, flags);
        assert_folded(&answer, &files[6], 4);
        assert_conforms("history-pack", answer.history.as_ref().unwrap());
        assert_eq!(
            answer.report["checkpoint"],
            json!({"run_id": "3", "head_sha": branch.sha(2), "artifact_id": "3003"})
        );
        assert_eq!(answer.report["commits_after_checkpoint"], 5);
        assert_eq!(
            answer.report["selected"],
            json!({
                "run_id": "8", "head_sha": branch.sha(7), "attempt": 1, "artifact_id": "1008",
                "entries": 8, "file": PACK_FILE,
            })
        );
        assert_eq!(answer.report["skipped"], json!([]));
        assert_eq!(updates_downloaded(&host), [1004, 1006, 1007, 1008]);
    }
}

#[test]
fn past_the_fold_limit_nothing_is_downloaded_and_a_base_push_still_folds_every_update() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let branch = Branch::linear(&host, &repository, 6);
    // Commit 3 has no update, so the commits after the checkpoint and the updates differ.
    let pushes = [push(0), push(1), push(2), push(4), push(5)];
    let files = branch.per_push(&pushes);
    branch.checkpoint(1, &files[1]);
    branch.save(&pushes);

    let answer = fold(&branch, &repository, &["--fold-limit", "2"]);
    let reason = assert_unavailable(&answer);
    assert!(
        reason.contains(&format!(
            "4 base commits follow the newest checkpoint, {}",
            branch.sha(1)
        )),
        "{reason}"
    );
    assert!(
        reason.contains("the next base push writes a checkpoint"),
        "{reason}"
    );
    let past = &answer.report["past_fold_limit"];
    assert_eq!(past["after_checkpoint"], 3);
    assert_eq!(past["fold_limit"], 2);
    assert_eq!(past["checkpoint"]["sha"], branch.sha(1));
    let at = past["checkpoint"]["committed_at"].as_str().unwrap();
    assert_eq!(
        chrono::DateTime::parse_from_rfc3339(at).unwrap(),
        branch.commits[1].committed_at
    );
    assert_eq!(answer.report["checkpoint"]["artifact_id"], "3002");
    assert_eq!(answer.report["commits_after_checkpoint"], 4);
    assert_eq!(updates_downloaded(&host), Vec::<u64>::new());

    let at_limit = fold(&branch, &repository, &["--fold-limit", "3"]);
    assert_folded(&at_limit, &files[4], 3);
    let every = fold(&branch, &repository, &["--fold-all"]);
    assert_folded(&every, &files[4], 3);
}

#[test]
fn the_default_fold_limit_is_cores() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let limit = onebudgetspec_core::history::DEFAULT_FOLD_LIMIT as usize;
    let branch = Branch::linear(&host, &repository, limit + 2);
    let pushes: Vec<_> = (0..limit + 2).map(push).collect();
    let files = branch.per_push(&pushes[..1]);
    branch.checkpoint(0, &files[0]);
    branch.save(&pushes);
    let answer = fold(&branch, &repository, &[]);
    assert_unavailable(&answer);
    assert_eq!(answer.report["past_fold_limit"]["fold_limit"], limit);
    assert_eq!(
        answer.report["past_fold_limit"]["after_checkpoint"],
        limit + 1
    );
}

#[test]
fn an_older_entry_on_an_earlier_page_does_not_end_discovery_and_a_missing_push_is_a_gap() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let branch = Branch::linear(&host, &repository, 7);
    let pushes: Vec<_> = (0..7).map(push).collect();
    let files = branch.per_push(&pushes);
    branch.checkpoint(1, &files[1]);
    branch.save(&pushes);
    // Commit 0's run, rerun late: ids put its entry on the first page, ahead of every push
    // after the checkpoint, which the pages after it hold.
    host.upload(1, 9000, ARTIFACT, &branch.entry(&pushes[0]));
    host.update(|state| state["page_size"] = json!(2));
    for flags in FLAGS {
        let answer = fold(&branch, &repository, flags);
        assert_folded(&answer, &files[6], 5);
        assert_eq!(updates_downloaded(&host), [1003, 1004, 1005, 1006, 1007]);
    }

    // Commit 4's job saved nothing: the listing is read to its end, and it stays a gap.
    host.update(|state| state["artifacts"]["5"] = json!([]));
    let without: Vec<_> = [0, 1, 2, 3, 5, 6].map(push).into();
    let files = branch.per_push(&without);
    for flags in FLAGS {
        let answer = fold(&branch, &repository, flags);
        assert_folded(&answer, &files[5], 4);
        assert_eq!(answer.report["commits_after_checkpoint"], 5);
        let pack: HistoryPack = serde_json::from_slice(answer.bytes.as_ref().unwrap()).unwrap();
        assert!(
            pack.runs()
                .iter()
                .all(|run| run.run.head_sha != branch.sha(4))
        );
    }
}

/// One entry a page, so the 50-page cap falls inside the updates; each read asks the host
/// some fifty times, so the reads run side by side.
#[test]
fn a_listing_cut_short_at_the_page_cap_is_never_folded_with_or_without_a_checkpoint() {
    let checkpointed = Repository::new();
    let without = Repository::new();
    let hosts = [0; 3].map(|_| Host::new(&"0".repeat(40)));
    let branch = Branch::linear(&hosts[0], &checkpointed, 53);
    let pushes: Vec<_> = (0..53).map(push).collect();
    branch.checkpoint(0, &branch.per_push(&pushes[..1])[0]);
    branch.save(&pushes);
    let updates = Branch::linear(&hosts[1], &without, 2);
    updates.save(&[push(0), push(1)]);
    updates.save_pull_requests(51);
    let fresh = Branch::new(&hosts[2], &without, updates.sha(1));
    fresh.save_pull_requests(51);
    for host in &hosts {
        host.update(|state| state["page_size"] = json!(1));
    }

    let read = |branch: &Branch<'_>, checkout: &Path, flags: &[&str]| {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("folded.json");
        let base = &branch.commits.last().unwrap().sha;
        let answer = branch.host.fold_history(checkout, base, &output, flags);
        let reason = assert_unavailable(&answer);
        assert!(
            reason.contains("the listing of budget-results artifacts is incomplete"),
            "{reason}"
        );
        assert_eq!(answer.report["past_fold_limit"], Value::Null);
        (reason.to_owned(), answer.report)
    };
    let (checkpointed, without) = (checkpointed.path(), without.path());
    std::thread::scope(|scope| {
        for flags in FLAGS {
            let (branch, updates, fresh, read) = (&branch, &updates, &fresh, &read);
            scope.spawn(move || {
                let (reason, report) = read(branch, checkpointed, flags);
                assert!(reason.contains(branch.sha(0)), "{reason}");
                assert_eq!(report["checkpoint"]["artifact_id"], "3001");
                assert_eq!(report["commits_after_checkpoint"], 52);
            });
            for branch in [updates, fresh] {
                scope.spawn(move || {
                    let (_, report) = read(branch, without, flags);
                    assert_eq!(report["checkpoint"], Value::Null);
                    assert_eq!(report["commits_after_checkpoint"], Value::Null);
                });
            }
        }
    });
    assert_eq!(updates_downloaded(&hosts[0]), Vec::<u64>::new());
    assert_eq!(updates_downloaded(&hosts[2]), Vec::<u64>::new());
}

#[test]
fn an_update_that_is_not_this_branchs_own_push_is_refused_alone_and_named() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let branch = Branch::linear(&host, &repository, 15);
    let good = [push(0), push(1), push(14)];
    let files = branch.per_push(&good);
    branch.checkpoint(0, &files[0]);
    branch.save(&good);

    // Entries no download is spent on: commits 2 to 5, and one off the base's history.
    let entry = |at: usize| branch.entry(&push(at));
    let off_base = repository.divergent_commit(branch.sha(3));
    let expired = Saved {
        expired: true,
        ..branch.saved(8004, 4)
    };
    let fork = Saved {
        fork: true,
        ..branch.saved(8002, 2)
    };
    let other_branch = Saved {
        branch: "release",
        ..branch.saved(8003, 3)
    };
    let outside = Saved {
        head: &off_base,
        ..branch.saved(8006, 6)
    };
    host.save_named(&fork, &entry(2));
    host.save_named(&other_branch, &entry(3));
    host.save_named(&expired, &entry(4));
    host.save_named(&outside, &entry(6));
    host.save_named(&branch.saved(8005, 5), &entry(5));
    host.update(|state| {
        let listed = state["named"][ARTIFACT].as_array_mut().unwrap();
        let large = listed.iter_mut().find(|entry| entry["id"] == 8005).unwrap();
        large["size_in_bytes"] = json!(65 << 20);
    });
    // An ordinary pull request's entry never claimed to be an update.
    branch.save_pull_requests(1);

    let run = |at: usize| branch.runs(&push(at)).0;
    let json_of = |run: &MeasuredRun| serde_json::to_vec(run).unwrap();
    let with_update = |at: usize, change: &dyn Fn(&mut HistoryUpdate)| {
        let mut update = HistoryUpdate::new(REPOSITORY, BASE_REF, branch.sha(at), Vec::new());
        change(&mut update);
        let update = serde_json::to_vec(&update).unwrap();
        archive(&[(RUN_FILE, &json_of(&run(at))), (UPDATE_FILE, &update)])
    };
    let mut other_repository = run(7);
    other_repository.run.repository = "other/repo".into();
    let mut stranger = run(1);
    stranger.run.head_sha = off_base.clone();
    let downloaded: Vec<(usize, Vec<u8>, String)> = vec![
        (
            6,
            entry(5),
            format!("it names {} of owner/repo on main", branch.sha(5)),
        ),
        (
            7,
            archive(&[(RUN_FILE, &json_of(&other_repository))]),
            "of other/repo on main".into(),
        ),
        (
            8,
            with_update(8, &|update| update.head_sha = branch.sha(7).into()),
            format!(
                "its {UPDATE_FILE} is not this push's: it names {}",
                branch.sha(7)
            ),
        ),
        (
            9,
            with_update(9, &|update| update.base_ref = "release".into()),
            "of owner/repo on release".into(),
        ),
        (
            10,
            with_update(10, &|update| update.schema_version = 2),
            "schema_version 2".into(),
        ),
        (
            11,
            with_update(11, &|update| update.filled = vec![stranger.clone()]),
            "do not list".into(),
        ),
        (
            12,
            archive(&[("report.md", b"")]),
            "has no budget-run.json".into(),
        ),
        (
            13,
            archive(&[(RUN_FILE, &json_of(&run(13))), (UPDATE_FILE, b"{}")]),
            "is not a history update".into(),
        ),
    ];
    for (at, bytes, _) in &downloaded {
        branch.save_bytes(*at, bytes);
    }

    for flags in FLAGS {
        let answer = fold(&branch, &repository, flags);
        assert_folded(&answer, &files[2], 2);
        assert_eq!(answer.report["commits_after_checkpoint"], 14);
        let mut refused: Vec<(&str, &str)> = vec![
            (branch.sha(2), "its run is a fork's"),
            (branch.sha(3), "its run is of another branch"),
            (branch.sha(4), "its artifact has expired"),
            (branch.sha(5), "over the 67108864 byte limit"),
            (&off_base, "its commit is not in the history of base head"),
        ];
        refused.extend(
            downloaded
                .iter()
                .map(|(at, _, why)| (branch.sha(*at), why.as_str())),
        );
        for (head, why) in &refused {
            let reason = answer.reason_for("skipped", head);
            assert!(reason.contains(why), "{why}: {reason}");
        }
        assert_eq!(
            answer.disclosed("skipped").len(),
            refused.len(),
            "{}",
            answer.report
        );
        assert_eq!(
            updates_downloaded(&host),
            [1002, 1007, 1008, 1009, 1010, 1011, 1012, 1013, 1014, 1015]
        );
    }
}

/// A checkpoint is a proven history of its own: later pushes that saved nothing usable leave
/// it the answer, each refusal named.
#[test]
fn a_checkpoint_followed_only_by_refused_updates_is_itself_the_history() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let branch = Branch::linear(&host, &repository, 3);
    let file = &branch.per_push(&[push(0)])[0];
    let entry = branch.entry(&push(1));
    // A run core refuses to fold: it filled in a commit the branch does not hold.
    let mut stranger = branch.measured(1, 1);
    stranger.run.head_sha = "d".repeat(40);
    let own = serde_json::to_vec(&branch.measured(1, 2)).unwrap();
    let update = HistoryUpdate::new(REPOSITORY, BASE_REF, branch.sha(1), vec![stranger]);
    let unfoldable = archive(&[
        (RUN_FILE, &own),
        (UPDATE_FILE, &serde_json::to_vec(&update).unwrap()),
    ]);

    // Each case: what the push after the checkpoint left, and why each entry is refused.
    type Case<'a> = (&'a str, Box<dyn Fn() + 'a>, &'a [&'a str]);
    let cases: Vec<Case<'_>> = vec![
        ("nothing was saved", Box::new(|| {}), &[]),
        (
            "none was this branch's own live entry",
            Box::new(|| {
                let fork = Saved {
                    fork: true,
                    ..branch.saved(8003, 1)
                };
                let other_branch = Saved {
                    branch: "release",
                    ..branch.saved(8002, 1)
                };
                let expired = Saved {
                    expired: true,
                    ..branch.saved(8001, 1)
                };
                for saved in [fork, other_branch, expired] {
                    host.save_named(&saved, &entry);
                }
            }),
            &[
                "its run is a fork's",
                "its run is of another branch",
                "its artifact has expired",
            ],
        ),
        (
            "not an archive",
            Box::new(|| host.save_named(&branch.saved(8001, 1), b"not a zip")),
            &["artifact is not a readable archive"],
        ),
        (
            "not a saved run",
            Box::new(|| host.save_named(&branch.saved(8001, 1), &archive(&[(RUN_FILE, b"{}")]))),
            &["it is not a saved run"],
        ),
        (
            "core refuses its runs",
            Box::new(|| host.save_named(&branch.saved(8001, 1), &unfoldable)),
            &["do not list"],
        ),
    ];
    for (name, arrange, refused) in cases {
        host.update(|state| state["named"] = json!({}));
        branch.checkpoint(0, file);
        arrange();
        for flags in FLAGS {
            let answer = fold(&branch, &repository, flags);
            assert_folded(&answer, file, 0);
            assert_eq!(answer.stderr, "", "{name}");
            assert_eq!(
                answer.report["checkpoint"],
                json!({"run_id": "1", "head_sha": branch.sha(0), "artifact_id": "3001"}),
                "{name}"
            );
            assert_eq!(answer.report["commits_after_checkpoint"], 2, "{name}");
            assert_eq!(answer.report["selected"]["artifact_id"], "3001", "{name}");
            let skipped = answer.report["skipped"].as_array().unwrap();
            assert_eq!(skipped.len(), refused.len(), "{name}: {}", answer.report);
            for (skip, why) in skipped.iter().zip(refused) {
                assert_eq!(skip["head_sha"], branch.sha(1), "{name}");
                let reason = skip["reason"].as_str().unwrap();
                assert!(reason.contains(why), "{name}: {reason}");
            }
        }
    }
}

/// The report of the release before folding, for a repository it saved: every member it had,
/// with the ones added since holding nothing.
#[track_caller]
fn assert_reported_as_before(answer: &HistoryAnswer, mut before: Value) {
    before["folded"] = json!(0);
    before["past_fold_limit"] = Value::Null;
    // The count reported is of the requests named.
    before["cost"]["rest_requests"] = json!(before["cost"]["requests"].as_array().unwrap().len());
    let mut report = answer.report.clone();
    for added in ["checkpoint", "commits_after_checkpoint"] {
        assert!(report.as_object_mut().unwrap().remove(added).is_some());
    }
    assert_eq!(report, before);
}

#[test]
fn a_repository_of_an_earlier_release_reads_as_that_release_read_it() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let branch = Branch::linear(&host, &repository, 3);
    let pushes = [push(0), push(1), push(2)];
    let files = branch.per_push(&pushes);
    for (at, file) in files.iter().enumerate() {
        branch.checkpoint(at, file);
    }
    branch.save(&pushes);
    for flags in FLAGS {
        let answer = fold(&branch, &repository, flags);
        assert_folded(&answer, &files[2], 0);
        assert_reported_as_before(
            &answer,
            json!({
                "schema_version": 1, "status": "available",
                "selected": {
                    "run_id": "3", "head_sha": branch.sha(2), "attempt": 1,
                    "artifact_id": "3003", "entries": 3, "file": PACK_FILE,
                },
                "skipped": [], "lost": [],
                "cost": {"graphql_points": 0, "requests": [
                    "repos/owner/repo/actions/artifacts?name=budget-history-rolling&per_page=100",
                    "repos/owner/repo/actions/artifacts?name=budget-history&per_page=100",
                    "repos/owner/repo/actions/artifacts/3003/zip",
                ]},
            }),
        );
        assert_eq!(answer.report["checkpoint"]["artifact_id"], "3003");
        assert_eq!(answer.report["commits_after_checkpoint"], 0);
    }

    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let branch = Branch::linear(&host, &repository, 2);
    let own = |at: usize| branch.runs(&push(at)).0.run;
    let first = carried_forward(None, own(0));
    let second = carried_forward(Some(first.clone()), own(1));
    branch.save_bytes(0, &rolling_archive(&first));
    branch.save_bytes(1, &rolling_archive(&second));
    for flags in FLAGS {
        let answer = fold(&branch, &repository, flags);
        assert_folded(&answer, &serde_json::to_vec(&second).unwrap(), 0);
        assert_reported_as_before(
            &answer,
            json!({
                "schema_version": 1, "status": "available",
                "selected": {
                    "run_id": "2", "head_sha": branch.sha(1), "attempt": 1,
                    "artifact_id": "1002", "entries": 2, "file": ROLLING_FILE,
                },
                "skipped": [], "lost": [],
                "cost": {"graphql_points": 0, "requests": [
                    "repos/owner/repo/actions/artifacts?name=budget-history-rolling&per_page=100",
                    "repos/owner/repo/actions/artifacts?name=budget-history&per_page=100",
                    "repos/owner/repo/actions/workflows/42/runs?branch=main&event=push&status=completed&per_page=20",
                    "repos/owner/repo/actions/runs/2/artifacts?per_page=100",
                    "repos/owner/repo/actions/artifacts/1002/zip",
                ]},
            }),
        );
        assert_eq!(answer.report["checkpoint"], Value::Null);
        assert_eq!(answer.report["commits_after_checkpoint"], Value::Null);
    }
}

#[test]
fn a_fold_limit_that_folds_nothing_or_contradicts_fold_all_is_refused_before_any_request() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let head = repository.commit();
    let output = host.root.path().join("kept.json");
    std::fs::write(&output, "kept").unwrap();
    for flags in [
        &["--fold-limit", "0"][..],
        &["--fold-limit", "few"],
        &["--fold-limit", "1.5"],
        &["--fold-limit", "5", "--fold-all"],
    ] {
        let run = host
            .command(support::plugin())
            .current_dir(repository.path())
            .args(["history", "--repo", REPOSITORY, "--base-ref", BASE_REF])
            .args(["--base-sha", &head, "--workflow", "42"])
            .args(["--artifact-name", ARTIFACT, "--output"])
            .arg(&output)
            .args(flags)
            .output()
            .unwrap();
        assert_eq!(run.status.code(), Some(2), "{flags:?}: {run:?}");
        assert!(String::from_utf8_lossy(&run.stderr).contains("--fold-limit"));
        assert!(run.stdout.is_empty());
    }
    assert_eq!(host.paths(), Vec::<String>::new());
    assert_eq!(std::fs::read_to_string(&output).unwrap(), "kept");
}

#[test]
fn a_fresh_repository_is_empty_and_its_pushes_fold_from_no_checkpoint() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let branch = Branch::linear(&host, &repository, 5);
    // Pull requests save results before any base push does.
    branch.save_pull_requests(2);
    for flags in FLAGS {
        // Another read's file, which cannot pass for this answer's.
        std::fs::write(host.root.path().join("folded.json"), "stale").unwrap();
        let answer = fold(&branch, &repository, flags);
        assert_eq!(answer.code, Some(0), "{}", answer.stderr);
        assert_eq!(answer.stderr, "");
        assert_eq!(answer.report["status"], "empty");
        let reason = answer.report["reason"].as_str().unwrap();
        assert!(reason.contains("no history exists yet"), "{reason}");
        assert!(answer.bytes.is_none());
        assert_eq!(answer.report["folded"], 0);
        for absent in ["checkpoint", "commits_after_checkpoint", "past_fold_limit"] {
            assert_eq!(answer.report.get(absent), Some(&Value::Null), "{absent}");
        }
    }

    let filling = Push {
        at: 3,
        filled: vec![2],
    };
    let pushes = [push(0), push(1), filling, push(4)];
    let files = branch.per_push(&pushes);
    branch.save(&pushes);
    // Commit 1's run, rerun: its newest entry stands for it, once.
    host.save_named(
        &Saved {
            created_at: "2026-12-01T00:00:00Z".into(),
            ..branch.saved(8001, 1)
        },
        &branch.entry(&pushes[1]),
    );
    for flags in [&["--fold-limit", "4"][..], &["--fold-all"]] {
        let answer = fold(&branch, &repository, flags);
        assert_folded(&answer, &files[3], 4);
        assert_eq!(answer.report["checkpoint"], Value::Null);
        assert_eq!(answer.report["commits_after_checkpoint"], Value::Null);
        assert_eq!(answer.report["selected"]["artifact_id"], "1005");
        assert_eq!(answer.report["selected"]["head_sha"], branch.sha(4));
        assert_eq!(answer.disclosed("skipped"), Vec::<String>::new());
        let mut downloaded = updates_downloaded(&host);
        downloaded.sort_unstable();
        assert_eq!(downloaded, [1001, 1004, 1005, 8001], "each once");
    }

    let answer = fold(&branch, &repository, &["--fold-limit", "3"]);
    let reason = assert_unavailable(&answer);
    assert!(
        reason.contains("4 base commits have saved results and there is no checkpoint"),
        "{reason}"
    );
    assert_eq!(
        answer.report["past_fold_limit"],
        json!({"after_checkpoint": 4, "fold_limit": 3, "checkpoint": null})
    );
    assert_eq!(answer.report["checkpoint"], Value::Null);
}

/// One push saved a compact file that cannot be used beside results that can: the results
/// fold, and the refusal of the file stays disclosed.
#[test]
fn a_refused_checkpoint_stays_named_when_its_own_push_folds_from_no_checkpoint() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let branch = Branch::linear(&host, &repository, 2);
    let pushes = [push(0), push(1)];
    let files = branch.per_push(&pushes);
    branch.save(&pushes);
    branch.checkpoint(1, b"{}");
    for flags in FLAGS {
        let answer = fold(&branch, &repository, flags);
        assert_folded(&answer, &files[1], 2);
        assert_eq!(answer.report["checkpoint"], Value::Null);
        assert_eq!(answer.disclosed("skipped"), [branch.sha(1)]);
        let reason = answer.reason_for("skipped", branch.sha(1));
        assert!(reason.contains("it is not a compact history"), "{reason}");
    }
}

#[test]
fn a_repository_whose_every_entry_is_refused_is_unavailable_until_its_next_push() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let branch = Branch::linear(&host, &repository, 1);
    type Case<'a> = (&'a str, Box<dyn Fn() + 'a>, &'a str);
    let cases: Vec<Case<'_>> = vec![
        (
            "a fork's entry at a base commit",
            Box::new(|| {
                let fork = Saved {
                    fork: true,
                    ..branch.saved(8001, 0)
                };
                host.save_named(&fork, &branch.entry(&push(0)));
            }),
            "its run is a fork's",
        ),
        (
            "another branch's entry at a base commit",
            Box::new(|| {
                let other_branch = Saved {
                    branch: "release",
                    ..branch.saved(8001, 0)
                };
                host.save_named(&other_branch, &branch.entry(&push(0)));
            }),
            "its run is of another branch",
        ),
        (
            "a compact file and nothing else",
            Box::new(|| branch.checkpoint(0, b"{}")),
            "it is not a compact history",
        ),
        (
            "a base push's invalid run",
            Box::new(|| branch.save_bytes(0, &archive(&[(RUN_FILE, b"{}")]))),
            "it is not a saved run",
        ),
    ];
    for (name, arrange, why) in cases {
        host.update(|state| state["named"] = json!({}));
        arrange();
        for flags in FLAGS {
            let answer = fold(&branch, &repository, flags);
            let reason = assert_unavailable(&answer);
            assert!(reason.contains("see skipped"), "{name}: {reason}");
            assert!(reason.contains("could be used"), "{name}: {reason}");
            assert_eq!(answer.report["past_fold_limit"], Value::Null, "{name}");
            let skipped = answer.report["skipped"].as_array().unwrap();
            assert!(
                skipped.iter().all(|skip| skip["head_sha"] == branch.sha(0)),
                "{name}: {}",
                answer.report
            );
            assert!(
                skipped
                    .iter()
                    .any(|skip| skip["reason"].as_str().unwrap().contains(why)),
                "{name}: {}",
                answer.report
            );
        }
    }
    host.update(|state| state["named"] = json!({}));

    // The next push saves its own valid entry, which its successor folds from no checkpoint;
    // that successor then saves the first checkpoint, and is read from it.
    let branch = {
        repository.commit();
        let head = repository.commit();
        Branch::new(&host, &repository, &head)
    };
    let pushes = [push(1), push(2)];
    let files = branch.per_push(&pushes);
    branch.save(&pushes[..1]);
    let answer = fold(&branch, &repository, &["--fold-all"]);
    assert_folded(&answer, &files[0], 1);
    assert_eq!(answer.report["checkpoint"], Value::Null);

    let read: HistoryPack = serde_json::from_slice(answer.bytes.as_ref().unwrap()).unwrap();
    let own = branch.runs(&pushes[1]).0;
    let written = pack_append(Some(&read), &[own], &branch.commits).unwrap();
    let written = serde_json::to_vec(&written.history).unwrap();
    assert!(written == files[1]);
    branch.save(&pushes[1..]);
    branch.checkpoint(2, &written);
    let answer = fold(&branch, &repository, &[]);
    assert_folded(&answer, &files[1], 0);
    assert_eq!(answer.report["checkpoint"]["artifact_id"], "3003");
}

#[test]
fn a_failed_download_leaves_the_history_unavailable_rather_than_folded_in_part() {
    for checkpointed in [true, false] {
        let repository = Repository::new();
        let host = Host::new(&"0".repeat(40));
        let branch = Branch::linear(&host, &repository, 5);
        let pushes: Vec<_> = (0..5).map(push).collect();
        if checkpointed {
            branch.checkpoint(0, &branch.per_push(&pushes[..1])[0]);
        }
        branch.save(&pushes[1..]);
        host.update(|state| state["gone"] = json!([1003]));
        for flags in FLAGS {
            let answer = fold(&branch, &repository, flags);
            let reason = assert_unavailable(&answer);
            assert!(reason.contains("artifact 1003"), "{reason}");
            assert!(reason.contains("could not download"), "{reason}");
            assert_eq!(answer.report["past_fold_limit"], Value::Null);
            let expected = checkpointed.then_some(4);
            assert_eq!(answer.report["commits_after_checkpoint"], json!(expected));
            let downloaded = updates_downloaded(&host);
            assert!(downloaded.contains(&1002), "{downloaded:?}");
            assert_eq!(downloaded.last(), Some(&1003), "{downloaded:?}");
        }
    }
}

/// Folding from no checkpoint is only for a repository known to have none: an unanswered
/// question about a checkpoint or a rolling file leaves the history unavailable.
#[test]
fn an_unanswered_lookup_is_never_taken_for_no_history() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let branch = Branch::linear(&host, &repository, 3);
    let pushes = [push(0), push(1), push(2)];
    branch.save(&pushes);
    type Case<'a> = (&'a str, Box<dyn Fn() + 'a>, &'a str);
    let cases: Vec<Case<'_>> = vec![
        (
            "the checkpoint listing fails",
            Box::new(|| {
                host.update(|state| state["named_status"] = json!({HISTORY_ARTIFACT: 500}))
            }),
            "could not list the budget-history artifacts",
        ),
        (
            "the checkpoint's download fails",
            Box::new(|| {
                branch.checkpoint(1, b"unread");
                host.update(|state| state["gone"] = json!([3002]));
            }),
            "budget-history.json was refused: could not download its artifact",
        ),
        (
            "a checkpoint may be on an older page",
            Box::new(|| {
                for id in [6001, 6002] {
                    let decoy = Saved {
                        name: HISTORY_ARTIFACT,
                        branch: "feature",
                        ..branch.saved(id, 0)
                    };
                    host.save_named(&decoy, b"never downloaded");
                }
                host.update(|state| state["page_size"] = json!(1));
            }),
            "older pages were not read",
        ),
        (
            "a rolling file may be in an entry that was not read",
            Box::new(|| host.update(|state| state["gone"] = json!([1003]))),
            "whether base run 3 saved one is unknown: could not download its artifact",
        ),
        (
            "the listing of base pushes' results fails",
            Box::new(|| host.update(|state| state["named_status"] = json!({ARTIFACT: 500}))),
            "could not list the budget-results artifacts",
        ),
    ];
    for (name, arrange, why) in cases {
        host.update(|state| {
            state["named"] = json!({});
            state["named_status"] = json!({});
            state["gone"] = json!([]);
            state["page_size"] = Value::Null;
        });
        arrange();
        for flags in FLAGS {
            let answer = fold(&branch, &repository, flags);
            let reason = assert_unavailable(&answer);
            assert!(reason.contains(why), "{name}: {reason}");
            assert_eq!(answer.report["checkpoint"], Value::Null, "{name}");
        }
    }

    // With the checkpoint read, a listing of its updates that fails is no gap either.
    host.update(|state| {
        state["gone"] = json!([]);
        state["named_status"] = json!({ARTIFACT: 500});
    });
    branch.checkpoint(0, &branch.per_push(&pushes[..1])[0]);
    let answer = fold(&branch, &repository, &[]);
    let reason = assert_unavailable(&answer);
    assert!(
        reason.contains("could not list the budget-results artifacts"),
        "{reason}"
    );
    assert_eq!(answer.report["commits_after_checkpoint"], 2);
}

/// The branch's own commits decide what is after a checkpoint and the order it folds in, so
/// a commit the checkout cannot state in full leaves the history unavailable.
#[test]
fn a_branch_the_checkout_cannot_list_is_unavailable_rather_than_folded() {
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let undatable = repository.undatable_commit();
    let output = host.root.path().join("folded.json");
    let unavailable = |answer: &HistoryAnswer| {
        let reason = assert_unavailable(answer).to_owned();
        assert!(
            reason.contains("has a committer time no timestamp names"),
            "{reason}"
        );
        assert_eq!(answer.report["past_fold_limit"], Value::Null);
    };

    // With no checkpoint, the whole branch is asked for.
    for flags in FLAGS {
        unavailable(&host.fold_history(repository.path(), &undatable, &output, flags));
    }

    // Older than the checkpoint, it is met once the updates after it are to be packed.
    repository.commit();
    let head = repository.commit();
    let branch = Branch::new(&host, &repository, &format!("{undatable}..{head}"));
    let pushes = [push(0), push(1)];
    branch.checkpoint(0, &branch.per_push(&pushes)[0]);
    branch.save(&pushes);
    for flags in FLAGS {
        let answer = fold(&branch, &repository, flags);
        unavailable(&answer);
        assert_eq!(answer.report["checkpoint"]["artifact_id"], "3001");
        assert_eq!(answer.report["commits_after_checkpoint"], 1);
    }

    // Newer than the checkpoint, it is among the commits after it.
    let undatable = repository.undatable_commit();
    for flags in FLAGS {
        host.clear_requests();
        unavailable(&host.fold_history(repository.path(), &undatable, &output, flags));
        assert_eq!(updates_downloaded(&host), Vec::<u64>::new());
    }
}

#[test]
fn a_folded_history_that_cannot_be_written_is_unavailable_and_keeps_its_checkpoint() {
    use std::os::unix::fs::PermissionsExt;
    let repository = Repository::new();
    let host = Host::new(&"0".repeat(40));
    let branch = Branch::linear(&host, &repository, 2);
    let pushes = [push(0), push(1)];
    branch.checkpoint(0, &branch.per_push(&pushes)[0]);
    branch.save(&pushes);
    let locked = host.root.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let path = locked.join("folded.json");
    for flags in FLAGS {
        let answer = host.fold_history(repository.path(), branch.sha(1), &path, flags);
        let reason = assert_unavailable(&answer);
        assert!(reason.contains("choose a writable --output"), "{reason}");
        assert_eq!(answer.report["checkpoint"]["artifact_id"], "3001");
        assert_eq!(answer.report["commits_after_checkpoint"], 1);
    }
}

/// A base branch whose pushes are saved on both hosts of a [`Twin`]. Its commit `at` is
/// measured by run `at + 1`.
struct Line {
    repository: Repository,
    twin: Twin,
    commits: Vec<Commit>,
    recorded: RecordedReads,
}

impl Line {
    /// A line whose reads by 0.4.0 are recorded as `name`.
    fn new(name: &str, every: u32) -> Self {
        Self {
            repository: Repository::new(),
            twin: Twin::new(every, Host::save_named),
            commits: Vec::new(),
            recorded: RecordedReads::new(name),
        }
    }

    /// Add `count` commits, whose jobs have saved nothing yet.
    fn commit(&mut self, count: usize) {
        for _ in 0..count {
            self.repository.reproducible_commit();
        }
        self.commits = first_parents(&self.repository, "HEAD");
    }

    fn sha(&self, at: usize) -> &str {
        &self.commits[at].sha
    }

    /// Commit `at` as run `run` measured it.
    fn measured(&self, at: usize, run: u64) -> MeasuredRun {
        MeasuredRun::new(budget_run(self.sha(at), run, 1, 3, |row| {
            10.0 + (at as f64) / 7.0 + (row as f64).sqrt() / 3.0
        }))
    }

    /// Commit `at` pushed, its job saving results and a rolling entry, whose id is given.
    fn push(&self, at: usize) -> u64 {
        let run = at as u64 + 1;
        self.twin
            .push(&self.measured(at, run), Vec::new(), &self.commits)
    }

    /// Add and push `count` commits; the last one's rolling entry.
    fn pushed(&mut self, count: usize) -> u64 {
        let from = self.commits.len();
        self.commit(count);
        (from..from + count).map(|at| self.push(at)).last().unwrap()
    }

    /// Force the branch back past its newest `count` commits, given newest first.
    fn abandon(&mut self, count: usize) -> Vec<String> {
        let gone = self.commits.split_off(self.commits.len() - count);
        let head = self.commits.last().unwrap();
        self.repository
            .git(&["reset", "--quiet", "--hard", &head.sha]);
        gone.into_iter().rev().map(|commit| commit.sha).collect()
    }

    /// Two more commits pushed to a branch forced back, by runs newer than any before.
    fn pushed_anew(&mut self) -> u64 {
        let from = self.commits.len();
        self.commit(2);
        let mut newest = 0;
        for (at, run) in [(from, 20), (from + 1, 21)] {
            let run = self.measured(at, run);
            newest = self.twin.push(&run, Vec::new(), &self.commits);
        }
        newest
    }

    /// The history of `host` at commit `at`, as `plugin` reads it.
    fn read_by(&self, plugin: &Path, host: &Host, at: usize, flags: &[&str]) -> HistoryAnswer {
        host.clear_requests();
        let output = host.root.path().join("read.json");
        host.history_of(plugin, self.repository.path(), self.sha(at), &output, flags)
    }

    /// The rolling host's history at commit `at` as this build reads it.
    fn read_rolling(&self, at: usize, flags: &[&str]) -> HistoryAnswer {
        self.read_by(&support::plugin(), &self.twin.rolling, at, flags)
    }

    /// [`Self::read_rolling`], and the earlier host's history as plugin 0.4.0 read it, which
    /// this build must still read alike.
    #[track_caller]
    fn read(&self, at: usize, flags: &[&str]) -> (HistoryAnswer, HistoryAnswer) {
        let earlier = |plugin: &Path| self.read_by(plugin, &self.twin.earlier, at, flags);
        let before = self.recorded.next(earlier);
        let still = earlier(&support::plugin());
        assert_same(&still, &still.report, &before);
        (self.read_rolling(at, flags), before)
    }

    /// Hold a read at commit `at` to be served by rolling entry `newest`: 0.4.0's file and
    /// report but for the cost and the artifact read, from that entry, `checkpoint` where it
    /// is another, and one listing.
    #[track_caller]
    fn assert_served(&self, at: usize, newest: u64, checkpoint: Option<u64>) -> HistoryAnswer {
        let (read, before) = self.read(at, &[]);
        assert_eq!(read.report["status"], "available", "{}", read.report);
        assert_eq!(
            self.twin.rolling.paths(),
            served(newest, checkpoint),
            "{}",
            read.report
        );
        assert_eq!(
            read.report["selected"]["artifact_id"],
            newest.to_string(),
            "the rolling entry read"
        );
        let mut same = read.report.clone();
        same["selected"]["artifact_id"] = before.report["selected"]["artifact_id"].clone();
        assert_same(&read, &same, &before);
        read
    }

    /// Hold a read at commit `at` to be 0.4.0's own, from the same results and the checkpoint
    /// of the same push: its file, and its report but for the cost.
    #[track_caller]
    fn assert_whole(&self, at: usize) -> HistoryAnswer {
        let (read, before) = self.read(at, &[]);
        assert_same(&read, &read.report, &before);
        let asked = self.twin.rolling.paths();
        assert!(asked.contains(&listing(HISTORY_ARTIFACT)), "{asked:?}");
        read
    }
}

/// `read`, reported as `report`, is `before` but for its cost.
#[track_caller]
fn assert_same(read: &HistoryAnswer, report: &Value, before: &HistoryAnswer) {
    let costless = |report: &Value| {
        let mut report = report.clone();
        assert!(report.as_object_mut().unwrap().remove("cost").is_some());
        report
    };
    assert_eq!(costless(report), costless(&before.report));
    assert_eq!((read.code, &read.stderr), (before.code, &before.stderr));
    assert!(read.bytes == before.bytes, "the output is not 0.4.0's");
}

/// `read`, served by a rolling entry, is `before` but for its cost, the artifact read and what
/// it names in `skipped`.
#[track_caller]
fn assert_same_but_skipped(read: &HistoryAnswer, before: &HistoryAnswer) {
    let mut same = read.report.clone();
    same["skipped"] = before.report["skipped"].clone();
    same["selected"]["artifact_id"] = before.report["selected"]["artifact_id"].clone();
    assert_same(read, &same, before);
}

fn listing(artifact: &str) -> String {
    format!("/repos/owner/repo/actions/artifacts?name={artifact}&per_page=100")
}

fn download(id: u64) -> String {
    format!("/repos/owner/repo/actions/artifacts/{id}/zip")
}

/// The requests of a read served by rolling entry `newest`.
fn served(newest: u64, checkpoint: Option<u64>) -> Vec<String> {
    [listing(ROLLING_ARTIFACT), download(newest)]
        .into_iter()
        .chain(checkpoint.map(download))
        .collect()
}

#[test]
fn more_pushes_than_a_page_are_read_from_one_listing_the_newest_entry_and_its_checkpoint() {
    let mut line = Line::new("more-pushes-than-a-page", 20);
    let newest = line.pushed(105);
    // Runs 20, 40, 60, 80 and 100 wrote a checkpoint.
    let checkpoint = rolling_id(100);
    let read = line.assert_served(104, newest, Some(checkpoint));
    assert_eq!(read.report["folded"], 5);
    assert_eq!(read.report["commits_after_checkpoint"], 5);
    assert_eq!(
        read.report["checkpoint"]["artifact_id"],
        checkpoint.to_string()
    );
    assert_eq!(read.report["skipped"], json!([]));
    let pack: HistoryPack = serde_json::from_slice(read.bytes.as_ref().unwrap()).unwrap();
    assert_eq!(pack.len(), 105);

    // The entry of a push that wrote a checkpoint holds it. With no commit after it 0.4.0 looked
    // no further; the rolling listing already shows the pushes the branch has gone on to.
    let (at_checkpoint, before) = line.read(99, &[]);
    assert_eq!(line.twin.rolling.paths(), served(checkpoint, None));
    let since: Vec<&str> = (100..105).rev().map(|at| line.sha(at)).collect();
    assert_eq!(at_checkpoint.disclosed("skipped"), since);
    assert_eq!(before.report["skipped"], json!([]));
    assert_same_but_skipped(&at_checkpoint, &before);
    // A base head the branch has gone on from: the pushes since are named, not folded.
    let behind = line.assert_served(102, rolling_id(103), Some(checkpoint));
    assert_eq!(behind.disclosed("skipped"), [line.sha(104), line.sha(103)]);

    let (read, before) = line.read(104, &["--fold-limit", "4"]);
    assert_unavailable(&read);
    assert_same(&read, &read.report, &before);
    assert_eq!(read.report["past_fold_limit"]["after_checkpoint"], 5);
    assert_eq!(line.twin.rolling.paths(), served(newest, Some(checkpoint)));
}

/// A checkpoint past the newest page is downloaded by its name; where it is gone, the read
/// lists far enough to say so and starts from the one before it.
#[test]
fn a_checkpoint_past_the_newest_page_is_read_by_name_or_found_gone() {
    let mut line = Line::new("checkpoint-past-the-page", 4);
    let newest = line.pushed(11);
    line.twin.rolling.serve_pages_of(2);
    line.assert_served(10, newest, Some(rolling_id(8)));

    for host in line.twin.hosts() {
        host.delete_artifact(rolling_id(8));
    }
    let read = line.assert_whole(10);
    assert_eq!(
        read.report["checkpoint"]["artifact_id"],
        rolling_id(4).to_string()
    );
}

#[test]
fn a_branch_with_no_checkpoint_yet_is_read_from_its_newest_entry_alone() {
    let mut line = Line::new("no-checkpoint-yet", 20);
    line.commit(3);
    line.push(0);
    // Commit 1's own job saved nothing, and push 2 measured it.
    let filled = vec![line.measured(1, 3)];
    let newest = line.twin.push(&line.measured(2, 3), filled, &line.commits);
    let read = line.assert_served(2, newest, None);
    assert_eq!(read.report["checkpoint"], Value::Null);
    assert_eq!(read.report["folded"], 2);
    let pack: HistoryPack = serde_json::from_slice(read.bytes.as_ref().unwrap()).unwrap();
    assert_eq!(pack.len(), 3, "the filled run is folded");
}

/// An entry that rolls nothing forward: the checkpoint is found through the entry before it,
/// or in the artifact earlier releases wrote where no rolling entry holds one.
#[test]
fn a_schema_1_newest_entry_is_read_past_as_0_4_0_reads_the_same_runs() {
    let push_schema_1 = |line: &mut Line| {
        line.commit(1);
        let run = line.measured(6, 7);
        line.twin.save_results(&run, &[]);
        let update = HistoryUpdate::new(REPOSITORY, BASE_REF, line.sha(6), Vec::new());
        assert_eq!(update.schema_version, 1);
        let entry = archive(&[
            (RUN_FILE, &serde_json::to_vec(&run).unwrap()),
            (UPDATE_FILE, &serde_json::to_vec(&update).unwrap()),
        ]);
        let saved = Twin::saved(rolling_id(7), ROLLING_ARTIFACT, 7, line.sha(6));
        line.twin.rolling.save_named(&saved, &entry);
    };
    let mut line = Line::new("schema-1-newest", 4);
    line.pushed(6);
    push_schema_1(&mut line);
    let read = line.assert_whole(6);
    assert_eq!(read.report["folded"], 3);
    assert_eq!(
        read.report["checkpoint"]["artifact_id"],
        rolling_id(4).to_string()
    );
    assert_eq!(
        read.report["selected"]["artifact_id"],
        results_id(7).to_string()
    );

    // Only that entry, beside a compact history an earlier release saved.
    let mut line = Line::new("schema-1-beside-compact", 4);
    line.commit(6);
    for at in 0..6 {
        let run = line.measured(at, at as u64 + 1);
        line.twin.save_results(&run, &[]);
        line.twin
            .save_compact(&line.twin.roll(&run, Vec::new(), &line.commits));
    }
    push_schema_1(&mut line);
    let read = line.assert_whole(6);
    assert_eq!(
        read.report["checkpoint"]["artifact_id"],
        rolling_id(4).to_string()
    );
}

#[test]
fn raced_pushes_are_read_whole_until_the_next_one_takes_both_in() {
    // How many pushes the race follows, and whose checkpoint the push after it names: in the
    // second race the later push writes that checkpoint itself.
    for (before, checkpoint) in [(4, 4), (6, 8)] {
        let mut line = Line::new(&format!("raced-after-{before}"), 4);
        line.pushed(before);
        line.commit(2);
        let raced: Vec<_> = [before, before + 1]
            .map(|at| {
                let run = line.measured(at, at as u64 + 1);
                line.twin.save_results(&run, &[]);
                line.twin.roll(&run, Vec::new(), &line.commits)
            })
            .into();
        assert_eq!(raced[1].checkpoint.is_some(), before == 6);
        for rolled in &raced {
            line.twin.save_rolled(rolled);
        }
        line.assert_whole(before + 1);
        let newest = line.pushed(1);
        line.assert_served(before + 2, newest, Some(rolling_id(checkpoint)));
    }
}

#[test]
fn a_force_pushed_branch_names_what_it_abandoned_and_folds_none_of_it() {
    let mut line = Line::new("force-pushed", 4);
    line.pushed(7);
    let checkpoint = rolling_id(4);
    let abandoned = line.abandon(2);
    // Before any push to the new head: the newest entry the branch still holds.
    let read = line.assert_served(4, rolling_id(5), Some(checkpoint));
    assert_eq!(read.disclosed("skipped"), abandoned);

    let newest = line.pushed_anew();
    let read = line.assert_served(6, newest, Some(checkpoint));
    assert_eq!(read.disclosed("skipped"), abandoned);
    assert_eq!(read.report["commits_after_checkpoint"], 3);
}

/// Core writes the next checkpoint onto the abandoned one, so the verb refuses it as 0.4.0
/// does and folds the branch's own pushes.
#[test]
fn a_checkpoint_a_force_push_abandoned_is_never_read_as_the_branchs_own() {
    let mut line = Line::new("abandoned-checkpoint", 4);
    line.pushed(9);
    let abandoned = line.abandon(2);
    let (read, before) = line.read(6, &[]);
    assert_eq!(
        line.twin.rolling.paths(),
        served(rolling_id(7), Some(rolling_id(4)))
    );
    // 0.4.0 also saw the abandoned checkpoint in the compact listing, which this read never
    // asks; the push that wrote it is named either way.
    let mut skipped = before.report["skipped"].clone();
    let named = skipped.as_array_mut().unwrap();
    let checkpoint = named.remove(0);
    assert_eq!(checkpoint["head_sha"], abandoned[1]);
    let reason = checkpoint["reason"].as_str().unwrap();
    assert!(reason.starts_with(PACK_FILE), "{reason}");
    assert_eq!(read.report["skipped"], skipped);
    assert_eq!(read.disclosed("skipped"), abandoned);
    assert_same_but_skipped(&read, &before);

    line.pushed_anew();
    let read = line.assert_whole(8);
    assert_eq!(read.report["checkpoint"], Value::Null);
    let reason = read.reason_for("skipped", line.sha(7));
    assert!(reason.contains("not in this branch's order"), "{reason}");
    let pack: HistoryPack = serde_json::from_slice(read.bytes.as_ref().unwrap()).unwrap();
    let held: Vec<String> = pack
        .commits()
        .into_iter()
        .map(|commit| commit.sha)
        .collect();
    assert!(abandoned.iter().all(|sha| !held.contains(sha)));
}

/// The accepted limitation: with no commits listing, a newest base commit whose job saved
/// nothing is not known of until the next push saves its update.
#[test]
fn an_unsaved_newest_commit_is_missing_until_the_next_push_saves_its_update() {
    let mut line = Line::new("unsaved-newest", 20);
    let newest = line.pushed(22);
    line.commit(1);
    let (read, before) = line.read(22, &[]);
    assert_eq!(
        line.twin.rolling.paths(),
        served(newest, Some(rolling_id(20)))
    );
    assert_eq!(read.report["commits_after_checkpoint"], 2);
    assert_eq!(before.report["commits_after_checkpoint"], 3);
    let mut same = read.report.clone();
    same["commits_after_checkpoint"] = json!(3);
    same["selected"]["artifact_id"] = before.report["selected"]["artifact_id"].clone();
    assert_same(&read, &same, &before);

    line.commit(1);
    let newest = line.push(23);
    let read = line.assert_served(23, newest, Some(rolling_id(20)));
    assert_eq!(read.report["commits_after_checkpoint"], 4);
    assert_eq!(read.report["folded"], 3);
}

/// 0.4.0 names a refused entry it saw by listing results. A read served by a rolling entry
/// lists none, so it names what the rolling listing shows alone; a read that falls back names
/// every one 0.4.0 does.
#[test]
fn a_served_read_names_what_the_rolling_listing_shows_and_a_whole_one_all_0_4_0_does() {
    let mut line = Line::new("refused-entries", 4);
    let newest = line.pushed(6);
    let stranger = "f".repeat(40);
    for host in line.twin.hosts() {
        let fork = Saved {
            fork: true,
            ..Twin::saved(9000, ARTIFACT, 900, &stranger)
        };
        host.save_named(&fork, b"never downloaded");
    }
    let (read, before) = line.read(5, &[]);
    assert_eq!(
        line.twin.rolling.paths(),
        served(newest, Some(rolling_id(4)))
    );
    assert_eq!(read.report["skipped"], json!([]));
    assert_eq!(before.disclosed("skipped"), [stranger.as_str()]);
    assert_same_but_skipped(&read, &before);

    // Rolling entries that are no push of this branch: a fork's, another branch's at a commit
    // this one holds, and another branch's own, which is passed over.
    let (copied, elsewhere) = ("e".repeat(40), "d".repeat(40));
    let fork = Saved {
        fork: true,
        ..Twin::saved(9005, ROLLING_ARTIFACT, 900, &copied)
    };
    let shared = Saved {
        branch: "release",
        ..Twin::saved(9015, ROLLING_ARTIFACT, 901, line.sha(5))
    };
    let other = Saved {
        branch: "release",
        ..Twin::saved(9025, ROLLING_ARTIFACT, 902, &elsewhere)
    };
    for saved in [fork, shared, other] {
        let rolling = &line.twin.rolling;
        rolling.save_named(&saved, b"never downloaded");
    }
    let (read, before) = line.read(5, &[]);
    assert_eq!(
        line.twin.rolling.paths(),
        served(newest, Some(rolling_id(4)))
    );
    assert_eq!(read.disclosed("skipped"), [line.sha(5), copied.as_str()]);
    let reason = read.reason_for("skipped", line.sha(5));
    assert!(reason.contains("its run is of another branch"), "{reason}");
    let reason = read.reason_for("skipped", &copied);
    assert!(reason.contains("its run is a fork's"), "{reason}");
    assert_same_but_skipped(&read, &before);

    line.twin.rolling.expire_artifact(newest);
    let read = line.assert_whole(5);
    assert_eq!(read.disclosed("skipped"), [stranger.as_str()]);
}

/// The update names the entry of a push whose results no history holds and not its run, so the
/// history is read whole, as 0.4.0 names it, until a checkpoint takes the gap in.
#[test]
fn a_push_whose_results_no_history_holds_is_named_with_its_run_and_left_a_gap() {
    let mut line = Line::new("results-not-held", 4);
    line.pushed(5);
    line.commit(1);
    line.twin.save_broken_results(&line.measured(5, 6));
    line.pushed(1);
    let read = line.assert_whole(6);
    assert_eq!(read.report["folded"], 2);
    assert_eq!(read.disclosed("skipped"), [line.sha(5)]);
    assert_eq!(read.report["skipped"][0]["run_id"], "6");
    let reason = read.reason_for("skipped", line.sha(5));
    assert!(
        reason.starts_with("budget-run.json was not folded: "),
        "{reason}"
    );

    let checkpoint = line.pushed(1);
    let read = line.assert_served(7, checkpoint, None);
    assert_eq!(read.report["skipped"], json!([]));
}

/// A push the newest entry rolls forward may state a run id no host gives; the results listing
/// has the host's own.
#[test]
fn a_push_stating_no_host_run_id_is_read_whole_and_named_by_the_hosts() {
    let mut line = Line::new("no-host-run-id", 4);
    line.pushed(5);
    line.commit(1);
    let mut run = line.measured(5, 6);
    run.run.run_id = "local-6".into();
    line.twin.push(&run, Vec::new(), &line.commits);
    line.pushed(1);
    let read = line.assert_whole(6);
    assert_eq!(read.report["folded"], 3);
    assert_eq!(read.report["skipped"], json!([]));
}

/// What cannot be read is never taken for what is not there, and what is refused is read
/// past.
#[test]
fn rolling_entries_that_cannot_be_used_leave_0_4_0s_read_or_no_history() {
    let mut line = Line::new("unusable-entries", 4);
    let newest = line.pushed(6);
    let checkpoint = rolling_id(4);
    let rolling = &line.twin.rolling;

    for (gone, why) in [
        (
            newest,
            "history-update.json of budget-history-rolling artifact 65 was not read",
        ),
        (
            checkpoint,
            "budget-history.json was refused: could not download",
        ),
    ] {
        rolling.lose_artifact(REPOSITORY, gone);
        for flags in FLAGS {
            let read = line.read_rolling(5, flags);
            let reason = assert_unavailable(&read);
            assert!(reason.contains(why), "{reason}");
            let asked = rolling.paths();
            let downloads = asked.iter().filter(|path| **path == download(gone));
            assert_eq!(downloads.count(), 1, "{asked:?}");
        }
        rolling.recover();
    }

    rolling.fail_listing(ROLLING_ARTIFACT, 500);
    let read = line.read_rolling(5, &[]);
    let reason = assert_unavailable(&read);
    assert!(
        reason.contains("could not list the budget-history-rolling artifacts"),
        "{reason}"
    );
    rolling.recover();

    // A newest entry holding no update that reads: the one before it names the checkpoint.
    for bytes in [archive(&[(UPDATE_FILE, b"{}")]), b"not a zip".to_vec()] {
        rolling.damage_artifact(newest, &bytes);
        line.assert_whole(5);
    }
    rolling.recover();
    line.assert_served(5, newest, Some(checkpoint));

    // A checkpoint that is no compact history is refused as 0.4.0 refuses it: named, with
    // the pushes then folded from none.
    let broken = archive(&[(PACK_FILE, b"{}")]);
    for host in line.twin.hosts() {
        host.damage_artifact(checkpoint, &broken);
    }
    let read = line.assert_whole(5);
    assert_eq!(read.report["checkpoint"], Value::Null);
    let reason = read.reason_for("skipped", line.sha(3));
    assert!(reason.contains("it is not a compact history"), "{reason}");
}

/// A setup whose body the stand-in does not understand is refused by name and arranges
/// nothing, so no journey passes over a condition it never made.
#[test]
fn a_malformed_setup_is_refused_and_leaves_the_host_as_it_was() {
    let mut line = Line::new("malformed-setup", 4);
    let newest = line.pushed(2);
    let rolling = &line.twin.rolling;
    let before = rolling.state();
    let asked = |mut fields: Value| {
        fields["repository"] = json!(REPOSITORY);
        fields.to_string()
    };

    for (what, body, why) in [
        ("recover", "{".to_owned(), "Expecting property name"),
        ("recover", "[]".to_owned(), "the body must be an object"),
        ("recover", "{}".to_owned(), "exactly repository"),
        (
            "recover",
            json!({"repository": "owner/unknown"}).to_string(),
            "repository cannot be",
        ),
        (
            "recover",
            json!({"repository": [REPOSITORY]}).to_string(),
            "repository cannot be",
        ),
        ("pages", asked(json!({"size": "2"})), "size cannot be"),
        ("pages", asked(json!({"size": 0})), "size cannot be"),
        ("lose", asked(json!({})), "exactly repository, artifact"),
        (
            "lose",
            asked(json!({"artifact": newest, "name": ROLLING_ARTIFACT})),
            "exactly repository, artifact",
        ),
        (
            "delete",
            asked(json!({"artifact": true})),
            "artifact cannot be",
        ),
        (
            "expire",
            asked(json!({"artifact": null})),
            "artifact cannot be",
        ),
        (
            "damage",
            asked(json!({"artifact": newest, "bytes": "0"})),
            "bytes cannot be",
        ),
        (
            "outage",
            asked(json!({"name": "", "status": 500})),
            "name cannot be",
        ),
        (
            "outage",
            asked(json!({"name": ROLLING_ARTIFACT, "status": 200})),
            "status cannot be",
        ),
    ] {
        let (status, answer) = rolling.ask_setup(what, &body);
        assert_eq!(status, 400, "{what} {body}: {answer}");
        assert!(answer.contains(why), "{what} {body}: {answer}");
    }
    let (status, answer) = rolling.ask_setup("vanish", &asked(json!({})));
    assert_eq!(status, 404, "{answer}");

    assert_eq!(rolling.state(), before);
    line.assert_served(1, newest, None);
}
