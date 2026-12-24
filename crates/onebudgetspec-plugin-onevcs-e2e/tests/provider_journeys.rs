//! The built `onebudgetspec-provider`, driven by the released onebudgetspec command line,
//! which finds it on `PATH` by its name, through the real `gh` against the GitHub stand-in
//! (tests/support/boundary.py) on loopback. Only GitHub's end is stood in for; every request
//! the stand-in receives is what these journeys hold the provider to, with the status it
//! answered, so a 304 GitHub does not charge for reads as one.
#![cfg(unix)]
mod support;

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use chrono::{DateTime, Utc};
use onebudgetspec_core::config::Sources;
use onebudgetspec_core::history::cache::{HostCache, Program};
use onebudgetspec_core::history::provider::ProgramProvider;
use onebudgetspec_core::history::{
    self, BudgetQuery, Commit, ExportQuery, HistoryPack, HistorySetup, ListQuery, ROLLING_ARTIFACT,
    Reader, ShiftsQuery, Store, TreeQuery, Unit, pack_append,
};
use onebudgetspec_core::measured::MeasuredRun;
use serde_json::{Value, json};
use support::recorded::RecordedProvider;
use support::twin::{Twin, results_id, rolling_id};
use support::{
    HISTORY_ARTIFACT, Host, PACK_FILE, ROLLING_FILE, Repository, Saved, archive, assert_conforms,
    budget_run, core_cli, recorded, rolling, run_time,
};

const RESULTS_ARTIFACT: &str = "budget-results";
const RUN_FILE: &str = "budget-run.json";
/// Every journey's window: the fixture runs measured in November 2026.
const WINDOW: [&str; 4] = ["--since", "2026-10-01", "--until", "2026-12-01"];
/// The recorded `budget-results` artifact of the public `nickderobertis/onepipeline-ui`,
/// saved before this change: its rolling file holds 20 real base commits.
const RECORDED: &str = "nickderobertis/onepipeline-ui";
const RECORDED_ID: u64 = 17_379_211_166;

/// A base branch of a stand-in repository: its commits oldest first, and the run each one
/// measured, budget-000 stepping from 10 to 20 at `step`, budget-001 steady at 50.
struct Base {
    slug: &'static str,
    seed: u64,
    commits: Vec<Commit>,
    step: usize,
}

impl Base {
    fn new(slug: &'static str, seed: u64, count: usize, step: usize) -> Self {
        let mut base = Self {
            slug,
            seed,
            commits: Vec::new(),
            step,
        };
        base.commits = (0..count)
            .map(|index| {
                let mut commit = Commit::new(
                    format!("{seed:02x}{index:038x}"),
                    format!("change {index}"),
                    "Fixture Author",
                    time(&run_time(base.run_id(index) * 10 - 5)),
                );
                commit.url = Some(format!(
                    "https://github.com/{slug}/commit/{seed:02x}{index:038x}"
                ));
                commit
            })
            .collect();
        base
    }

    fn sha(&self, index: usize) -> &str {
        &self.commits[index].sha
    }

    fn run_id(&self, index: usize) -> u64 {
        self.seed * 1000 + index as u64 + 1
    }

    fn run(&self, index: usize) -> MeasuredRun {
        let noise = [0.0, 0.3, -0.2, 0.1, -0.1][index % 5];
        let level = if index < self.step { 10.0 } else { 20.0 };
        let mut run = budget_run(self.sha(index), self.run_id(index), 1, 2, |row| {
            (if row == 0 { level } else { 50.0 }) + noise
        });
        run.repository = self.slug.into();
        MeasuredRun::new(run)
    }

    /// Each compact file the base job saves, one per commit: the one before, and its run.
    fn packs(&self) -> Vec<HistoryPack> {
        let mut packs: Vec<HistoryPack> = Vec::new();
        for index in 0..self.commits.len() {
            let packed =
                pack_append(packs.last(), &[self.run(index)], &self.commits[..=index]).unwrap();
            packs.push(packed.history);
        }
        packs
    }

    /// The branch as GitHub lists its commits, newest first.
    fn listed(&self) -> Value {
        let commits: Vec<Value> = self
            .commits
            .iter()
            .enumerate()
            .rev()
            .map(|(index, commit)| {
                let parents: Vec<Value> = index
                    .checked_sub(1)
                    .map(|parent| json!({"sha": self.sha(parent)}))
                    .into_iter()
                    .collect();
                json!({
                    "sha": commit.sha, "parents": parents, "html_url": commit.url,
                    "commit": {
                        "message": format!("{}\n\nbody", commit.summary),
                        "author": {"name": commit.author, "email": "author@example.invalid"},
                        "committer": {"date": commit.committed_at.to_rfc3339()},
                    },
                })
            })
            .collect();
        json!(commits)
    }

    fn saved<'a>(&'a self, index: usize, id: u64, name: &'a str) -> Saved<'a> {
        Saved {
            id,
            name,
            run: self.run_id(index),
            branch: "main",
            head: self.sha(index),
            created_at: run_time(self.run_id(index) * 10 + 3),
            fork: false,
            expired: false,
        }
    }

    /// The compact file of commit `index`, saved as the base job saves it.
    fn save_pack(&self, host: &Host, index: usize, pack: &HistoryPack) -> u64 {
        let id = pack_id(self.run_id(index));
        host.save(
            self.slug,
            &self.saved(index, id, HISTORY_ARTIFACT),
            &archive(&[(PACK_FILE, &serde_json::to_vec(pack).unwrap())]),
        );
        id
    }
}

fn pack_id(run: u64) -> u64 {
    500_000 + run
}

fn time(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .unwrap()
        .with_timezone(&Utc)
}

/// One answer of the released command line, and the requests the stand-in received while
/// it ran, each as `STATUS PATH`.
struct Asked {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    requests: Vec<String>,
}

impl Asked {
    /// The cost line the answer owes for the requests the stand-in received: each one, and
    /// as charged every one not answered 304.
    fn cost(&self) -> String {
        let charged = self
            .requests
            .iter()
            .filter(|r| !r.starts_with("304 "))
            .count();
        format!("{} request(s), {charged} charged", self.requests.len())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|error| panic!("{error}: {}{}", self.stdout, self.stderr))
    }
}

fn ask(host: &Host, args: &[&str]) -> Asked {
    ask_in(host, host.root.path(), args)
}

/// [`ask`], run in `directory`.
fn ask_in(host: &Host, directory: &std::path::Path, args: &[&str]) -> Asked {
    host.clear_requests();
    let output = host
        .through_gh(core_cli())
        .current_dir(directory)
        .args(args)
        .output()
        .unwrap();
    Asked {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        requests: host
            .requests()
            .iter()
            .map(|r| format!("{} {}", r["status"], r["path"].as_str().unwrap()))
            .collect(),
    }
}

/// `history list` of `units` over the journeys' window, as JSON.
fn list(host: &Host, units: &[&str]) -> Asked {
    let mut args = vec!["history", "list", "--json", "--limit", "200"];
    for unit in units {
        args.extend(["--unit", unit]);
    }
    args.extend(WINDOW);
    let asked = ask(host, &args);
    assert_eq!(asked.code, Some(0), "{}", asked.stderr);
    asked
}

fn unit<'a>(answer: &'a Value, slug: &str) -> &'a Value {
    answer["units"]
        .as_array()
        .unwrap()
        .iter()
        .find(|unit| unit["unit"] == slug)
        .unwrap_or_else(|| panic!("{slug} not listed: {}", answer["units"]))
}

fn row<'a>(answer: &'a Value, slug: &str, id: &str) -> &'a Value {
    answer["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["unit"] == slug && row["id"] == id)
        .unwrap_or_else(|| panic!("{slug} {id} not listed"))
}

/// The requests one repository's reads sent, in order.
fn of(asked: &Asked, slug: &str) -> Vec<String> {
    let path = format!(" /repos/{slug}/");
    asked
        .requests
        .iter()
        .filter(|request| request.contains(&path))
        .cloned()
        .collect()
}

fn listing(slug: &str, artifact: &str) -> String {
    format!("/repos/{slug}/actions/artifacts?name={artifact}&per_page=100")
}

fn download(slug: &str, id: u64) -> String {
    format!("302 /repos/{slug}/actions/artifacts/{id}/zip")
}

fn commits(slug: &str) -> String {
    format!("200 /repos/{slug}/commits?sha=main&per_page=100")
}

/// The recorded artifact, as its repository lists it, and the base commits its rolling file
/// names, which the stand-in lists as the branch's.
fn save_recorded(host: &Host) {
    let entry: Value = serde_json::from_slice(
        &std::fs::read(recorded("onepipeline-ui-budget-results.json")).unwrap(),
    )
    .unwrap();
    let bytes = std::fs::read(recorded("onepipeline-ui-budget-results.zip")).unwrap();
    let run = &entry["workflow_run"];
    host.add_repository(RECORDED, run["repository_id"].as_u64().unwrap());
    host.save(
        RECORDED,
        &Saved {
            id: RECORDED_ID,
            name: RESULTS_ARTIFACT,
            run: run["id"].as_u64().unwrap(),
            branch: "main",
            head: run["head_sha"].as_str().unwrap(),
            created_at: entry["created_at"].as_str().unwrap().into(),
            fork: false,
            expired: false,
        },
        &bytes,
    );
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    let rolling: Value = serde_json::from_reader(zip.by_name(ROLLING_FILE).unwrap()).unwrap();
    let runs = rolling["runs"].as_array().unwrap();
    let listed: Vec<Value> = runs
        .iter()
        .enumerate()
        .rev()
        .map(|(index, run)| {
            let sha = run["head_sha"].as_str().unwrap();
            let parents: Vec<Value> = index
                .checked_sub(1)
                .map(|parent| json!({"sha": runs[parent]["head_sha"]}))
                .into_iter()
                .collect();
            json!({
                "sha": sha, "parents": parents,
                "html_url": format!("https://github.com/{RECORDED}/commit/{sha}"),
                "commit": {
                    "message": format!("commit {sha}"),
                    "author": {"name": "Recorded Author", "email": "author@example.invalid"},
                    "committer": {"date": run["completed_at"]},
                },
            })
        })
        .collect();
    host.set_commits(RECORDED, "main", json!(listed));
}

/// A results artifact holding only its run's own file, as a run that saved no 20-commit
/// file leaves.
fn save_run_only(host: &Host, base: &Base, index: usize) {
    let run = serde_json::to_vec(&base.run(index)).unwrap();
    host.save(
        base.slug,
        &base.saved(index, 700_000 + base.run_id(index), RESULTS_ARTIFACT),
        &archive(&[(RUN_FILE, &run)]),
    );
}

#[test]
fn every_saved_form_ranks_in_one_list_and_a_filled_cache_asks_nothing() {
    let host = Host::new(&"0".repeat(40));
    let compact = Base::new("acme/compact", 1, 30, 24);
    host.add_repository(compact.slug, 101);
    let packs = compact.packs();
    for (index, pack) in packs.iter().enumerate().take(30).skip(27) {
        compact.save_pack(&host, index, pack);
    }
    let runs = Base::new("acme/runs", 2, 3, 99);
    host.add_repository(runs.slug, 102);
    host.set_commits(runs.slug, "main", runs.listed());
    for index in 0..3 {
        save_run_only(&host, &runs, index);
    }
    save_recorded(&host);
    // onebudgetspec names a repository with its host, as a checkout's origin does.
    let qualified = "github.com/acme/compact";

    let asked = list(&host, &[qualified, runs.slug, RECORDED]);
    let answer = asked.json();
    assert_conforms("history-list", &answer);

    // The compact file is one listing and one download, its older files never fetched; each
    // repository that saves none asks for its empty listing, its results, its newest file
    // and its commits. Repositories are read side by side, each in its own order.
    assert_eq!(asked.requests.len(), 10, "{:?}", asked.requests);
    assert_eq!(
        of(&asked, compact.slug),
        [
            format!("200 {}", listing(compact.slug, HISTORY_ARTIFACT)),
            download(compact.slug, pack_id(compact.run_id(29))),
        ]
    );
    for (slug, newest) in [
        (runs.slug, 700_000 + runs.run_id(2)),
        (RECORDED, RECORDED_ID),
    ] {
        assert_eq!(
            of(&asked, slug),
            [
                format!("200 {}", listing(slug, HISTORY_ARTIFACT)),
                format!("200 {}", listing(slug, RESULTS_ARTIFACT)),
                download(slug, newest),
                commits(slug),
            ]
        );
    }
    let held = |slug| {
        (
            unit(&answer, slug)["runs"].clone(),
            unit(&answer, slug)["limited"].clone(),
        )
    };
    assert_eq!(held(qualified), (json!(30), json!(false)));
    assert_eq!(held(runs.slug), (json!(1), json!(false)));
    assert_eq!(held(RECORDED), (json!(20), json!(true)));

    // Ranked by the change in standard deviations: the compact file's step leads.
    let rows = answer["rows"].as_array().unwrap();
    assert_eq!(
        (rows[0]["unit"].clone(), rows[0]["id"].clone()),
        (json!(qualified), json!("budget-000"))
    );
    assert_eq!(rows[0]["state"], "worse", "{}", rows[0]);
    assert_eq!(row(&answer, qualified, "budget-001")["state"], "normal");
    // The newest run's own file: its budget-000 measured 9.8.
    assert_eq!(row(&answer, runs.slug, "budget-000")["current"], 9.8);
    assert!(
        rows.iter().filter(|row| row["unit"] == RECORDED).count() > 1,
        "the recorded file's budgets are ranked beside the others"
    );

    // Everything is held now: the same question asks the stand-in nothing.
    let again = list(&host, &[qualified, runs.slug, RECORDED]);
    assert_eq!(again.requests, Vec::<String>::new());
    assert_eq!(again.json()["rows"], answer["rows"]);
}

#[test]
fn a_look_costs_only_what_is_new_and_overlapping_pushes_lose_no_commit() {
    let host = Host::new(&"0".repeat(40));
    let base = Base::new("acme/looks", 3, 36, 99);
    host.add_repository(base.slug, 103);
    let packs = base.packs();
    for (index, pack) in packs.iter().enumerate().take(30).skip(25) {
        base.save_pack(&host, index, pack);
    }
    let first = list(&host, &[base.slug]);
    assert_eq!(
        first.requests,
        [
            format!("200 {}", listing(base.slug, HISTORY_ARTIFACT)),
            download(base.slug, pack_id(base.run_id(29))),
        ]
    );
    assert_eq!(unit(&first.json(), base.slug)["runs"], 30);

    // A pull request's own results change none of what follows.
    let pull = Base::new("acme/looks", 4, 2, 99);
    for index in 0..2 {
        let mut saved = pull.saved(index, 800_000 + pull.run_id(index), RESULTS_ARTIFACT);
        saved.branch = "feature";
        host.save(base.slug, &saved, &archive(&[(RUN_FILE, b"{}")]));
    }

    // Nothing new on the base: one conditional listing, answered 304, charged nothing.
    let look = ask(&host, &["history", "refresh", "--unit", base.slug]);
    assert_eq!(look.code, Some(0), "{}", look.stderr);
    assert_eq!(
        look.requests,
        [format!("304 {}", listing(base.slug, HISTORY_ARTIFACT))]
    );
    assert!(look.stdout.contains(&look.cost()), "{}", look.stdout);

    // One new base commit: that listing and the new file, and nothing else.
    base.save_pack(&host, 30, &packs[30]);
    let look = ask(&host, &["history", "refresh", "--unit", base.slug]);
    assert_eq!(look.code, Some(0), "{}", look.stderr);
    assert_eq!(
        look.requests,
        [
            format!("200 {}", listing(base.slug, HISTORY_ARTIFACT)),
            download(base.slug, pack_id(base.run_id(30))),
        ]
    );
    assert!(look.stdout.contains(&look.cost()), "{}", look.stdout);
    assert_eq!(
        unit(&list(&host, &[base.slug]).json(), base.slug)["runs"],
        31
    );

    // Two pushes overlapped: commit 32's job read the file before commit 31's was saved, so
    // the newest file lacks 31, whose own file finished last. One more download fills it.
    let skipped = pack_append(Some(&packs[30]), &[base.run(32)], &base.commits[..=32])
        .unwrap()
        .history;
    host.save(
        base.slug,
        &Saved {
            created_at: run_time(base.run_id(32) * 10 + 3),
            ..base.saved(32, pack_id(base.run_id(31)), HISTORY_ARTIFACT)
        },
        &archive(&[(PACK_FILE, &serde_json::to_vec(&skipped).unwrap())]),
    );
    host.save(
        base.slug,
        &Saved {
            created_at: run_time(base.run_id(32) * 10 + 60),
            ..base.saved(31, pack_id(base.run_id(32)), HISTORY_ARTIFACT)
        },
        &archive(&[(PACK_FILE, &serde_json::to_vec(&packs[31]).unwrap())]),
    );
    let look = ask(&host, &["history", "refresh", "--unit", base.slug]);
    assert_eq!(look.code, Some(0), "{}", look.stderr);
    assert_eq!(
        look.requests,
        [
            format!("200 {}", listing(base.slug, HISTORY_ARTIFACT)),
            download(base.slug, pack_id(base.run_id(32))),
            download(base.slug, pack_id(base.run_id(31))),
        ]
    );
    assert_eq!(
        unit(&list(&host, &[base.slug]).json(), base.slug)["runs"],
        33
    );

    // Neighbours whose creation times run against their ids: the listing's own order is
    // kept, nothing is stopped by time, and no entry is lost.
    let carried = pack_append(Some(&skipped), &[base.run(33)], &base.commits[..=33])
        .unwrap()
        .history;
    let newest = pack_append(Some(&carried), &[base.run(34)], &base.commits[..=34])
        .unwrap()
        .history;
    for (index, pack, created) in [(33, &carried, 50), (34, &newest, 10)] {
        host.save(
            base.slug,
            &Saved {
                created_at: run_time(base.run_id(33) * 10 + created),
                ..base.saved(index, pack_id(base.run_id(index)), HISTORY_ARTIFACT)
            },
            &archive(&[(PACK_FILE, &serde_json::to_vec(pack).unwrap())]),
        );
    }
    let look = ask(&host, &["history", "refresh", "--unit", base.slug]);
    assert_eq!(look.code, Some(0), "{}", look.stderr);
    assert_eq!(
        look.requests,
        [
            format!("200 {}", listing(base.slug, HISTORY_ARTIFACT)),
            download(base.slug, pack_id(base.run_id(34))),
        ]
    );
    let answer = list(&host, &[base.slug]).json();
    assert_eq!(unit(&answer, base.slug)["runs"], 35, "{}", answer["notes"]);
}

/// A repository whose newest compact file is `bytes`, saved after five good ones.
fn refused_repository(host: &Host, slug: &'static str, seed: u64, newest: &[u8]) -> Base {
    let base = Base::new(slug, seed, 6, 99);
    host.add_repository(slug, 200 + seed);
    let packs = base.packs();
    for (index, pack) in packs.iter().enumerate().take(5) {
        base.save_pack(host, index, pack);
    }
    host.save(
        slug,
        &base.saved(5, pack_id(base.run_id(5)), HISTORY_ARTIFACT),
        newest,
    );
    base
}

#[test]
fn forks_expiry_refused_credentials_oversized_archives_and_paths_are_refused_with_reasons() {
    let host = Host::new(&"0".repeat(40));
    let healthy = Base::new("acme/healthy", 10, 6, 99);
    host.add_repository(healthy.slug, 110);
    healthy.save_pack(&host, 5, &healthy.packs()[5]);
    let answered = list(&host, &[healthy.slug]).json();
    let still_answered = || {
        let again = list(&host, &[healthy.slug]);
        assert_eq!(again.requests, Vec::<String>::new());
        assert_eq!(again.json()["rows"], answered["rows"]);
    };

    // A fork's artifact on a branch named like the base is never used, however new.
    let fork = Base::new("acme/forked", 11, 6, 99);
    host.add_repository(fork.slug, 111);
    let packs = fork.packs();
    fork.save_pack(&host, 5, &packs[5]);
    let mut planted = budget_run(&"f".repeat(40), 99_999, 1, 2, |_| 999.0);
    planted.repository = fork.slug.into();
    let planted = MeasuredRun::new(planted);
    let mut forked_commits = fork.commits.clone();
    forked_commits.push(Commit::new(
        "f".repeat(40),
        "fork",
        "Someone",
        time(&run_time(999_000)),
    ));
    let poisoned = pack_append(Some(&packs[5]), &[planted], &forked_commits)
        .unwrap()
        .history;
    host.save(
        fork.slug,
        &Saved {
            fork: true,
            run: 99_999,
            head: &"f".repeat(40),
            created_at: run_time(999_000),
            ..fork.saved(5, 990_000, HISTORY_ARTIFACT)
        },
        &archive(&[(PACK_FILE, &serde_json::to_vec(&poisoned).unwrap())]),
    );
    let asked = list(&host, &[fork.slug]);
    assert_eq!(
        asked.requests,
        [
            format!("200 {}", listing(fork.slug, HISTORY_ARTIFACT)),
            download(fork.slug, pack_id(fork.run_id(5))),
        ]
    );
    let answer = asked.json();
    assert_eq!(unit(&answer, fork.slug)["runs"], 6);
    assert_eq!(row(&answer, fork.slug, "budget-000")["current"], 10.0);

    // Each refusal names its reason, and every other repository is still answered.
    let expired = refused_repository(&host, "acme/expired", 12, &archive(&[(PACK_FILE, b"{}")]));
    host.repository(expired.slug, |repository| {
        repository["gone"] = json!([pack_id(expired.run_id(5))]);
    });
    let pack = serde_json::to_vec(&expired.packs()[4]).unwrap();
    // An archive over the limit whose file is small, and a small archive whose file is not.
    let limit = 64 * 1024 * 1024;
    refused_repository(
        &host,
        "acme/oversized",
        13,
        &zip_stored(&[(PACK_FILE, &pack), ("trace.bin", &vec![0; limit])]),
    );
    let mut bloated = vec![b' '; limit + 1];
    bloated[..pack.len()].copy_from_slice(&pack);
    refused_repository(
        &host,
        "acme/bloated",
        16,
        &archive(&[(PACK_FILE, &bloated)]),
    );
    refused_repository(
        &host,
        "acme/pathed",
        14,
        &archive(&[(PACK_FILE, &pack), ("nested/budget-history.json", &pack)]),
    );
    host.add_repository("acme/refused", 215);
    host.repository("acme/refused", |repository| {
        repository["refuse"] = json!(true)
    });
    for (slug, reason, requests) in [
        ("acme/expired", "Artifact has expired", 2),
        (
            "acme/oversized",
            "its archive is 67112090 bytes, over the 67108864 byte limit",
            2,
        ),
        (
            "acme/bloated",
            "its member budget-history.json is over the 67108864 byte limit",
            2,
        ),
        (
            "acme/pathed",
            "member \"nested/budget-history.json\" is not a plain file name",
            2,
        ),
        ("acme/refused", "Bad credentials", 1),
    ] {
        let mut args = vec!["history", "list", "--json", "--unit", slug];
        args.extend(WINDOW);
        let asked = ask(&host, &args);
        assert_eq!(asked.code, Some(3), "{slug}: {}", asked.stdout);
        assert!(asked.stderr.contains(reason), "{slug}: {}", asked.stderr);
        assert!(asked.stderr.contains(slug), "{slug}: {}", asked.stderr);
        assert_eq!(
            asked.requests.len(),
            requests,
            "{slug}: {:?}",
            asked.requests
        );
        still_answered();
    }
}

/// A ZIP archive whose members are stored, not compressed, so its size is theirs.
fn zip_stored(members: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write;
    let mut bytes = std::io::Cursor::new(Vec::new());
    let mut writer = zip::ZipWriter::new(&mut bytes);
    for (name, content) in members {
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .large_file(true);
        writer.start_file(*name, options).unwrap();
        writer.write_all(content).unwrap();
    }
    writer.finish().unwrap();
    bytes.into_inner()
}

#[test]
fn a_twenty_commit_repository_is_judged_over_its_newest_file_alone() {
    let host = Host::new(&"0".repeat(40));
    let base = Base::new("acme/limited", 20, 30, 99);
    host.add_repository(base.slug, 120);
    host.set_commits(base.slug, "main", base.listed());
    // Two rolling files, as the base job saves them: the older one's commits reach back
    // further than the newest's.
    for newest in [24, 29] {
        let runs = (newest - 19..=newest)
            .map(|index| base.run(index).run)
            .collect();
        let mut history = rolling(runs);
        history.repository = base.slug.into();
        let history = serde_json::to_vec(&history).unwrap();
        let run = serde_json::to_vec(&base.run(newest)).unwrap();
        host.save(
            base.slug,
            &base.saved(newest, 700_000 + base.run_id(newest), RESULTS_ARTIFACT),
            &archive(&[(ROLLING_FILE, &history), (RUN_FILE, &run)]),
        );
    }
    let asked = list(&host, &[base.slug]);
    assert_eq!(
        asked.requests,
        [
            format!("200 {}", listing(base.slug, HISTORY_ARTIFACT)),
            format!("200 {}", listing(base.slug, RESULTS_ARTIFACT)),
            download(base.slug, 700_000 + base.run_id(29)),
            commits(base.slug),
        ],
        "its empty history listing, its results, its newest file and its commits"
    );
    let answer = asked.json();
    let held = unit(&answer, base.slug);
    assert_eq!(held["limited"], true, "judged over that file's commits");
    assert_eq!(held["runs"], 20);

    // A window reaching past what is held asks for no more than an older file, and every
    // judgement stands as it was.
    let mut args = vec![
        "history", "list", "--json", "--limit", "200", "--unit", base.slug,
    ];
    args.extend(["--since", "2026-01-01", "--until", "2026-12-01"]);
    let wide = ask(&host, &args);
    assert_eq!(wide.code, Some(0), "{}", wide.stderr);
    assert!(
        wide.requests
            .iter()
            .all(|request| *request == download(base.slug, 700_000 + base.run_id(24))),
        "{:?}",
        wide.requests
    );
    let after = list(&host, &[base.slug]);
    assert_eq!(after.requests, Vec::<String>::new());
    let judged = |answer: &Value| {
        answer["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["id"].clone(),
                    row["state"].clone(),
                    row["position"].clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(judged(&after.json()), judged(&answer));
}

/// A real checkout whose origin is `slug` on GitHub, with one commit on `main`.
fn checkout_of(slug: &str) -> Repository {
    let repository = Repository::new();
    let origin = format!("https://github.com/{slug}.git");
    repository.git(&["remote", "add", "origin", &origin]);
    repository
}

/// The settings that keep `repository`'s measurements in `folder` on this host.
fn folder_settings(repository: &str, folder: &std::path::Path) -> String {
    format!(
        "repositories:\n  - repository: {repository}\n    measurements: {{from: folder, path: {}}}\n",
        folder.display()
    )
}

#[test]
fn the_provider_answers_for_the_checkout_it_is_asked_from() {
    let host = Host::new(&"0".repeat(40));
    let base = Base::new("acme/checkout", 30, 6, 99);
    host.add_repository(base.slug, 130);
    base.save_pack(&host, 5, &base.packs()[5]);
    let checkout = checkout_of(base.slug);
    let head = checkout.commit();

    // No configuration file: the repository is the one the checkout's origin names.
    let mut args = vec!["history", "list", "--json"];
    args.extend(WINDOW);
    let asked = ask_in(&host, checkout.path(), &args);
    assert_eq!(asked.code, Some(0), "{}", asked.stderr);
    let answer = asked.json();
    assert_eq!(answer["units"][0]["unit"], "github.com/acme/checkout");
    assert_eq!(answer["units"][0]["runs"], 6);
    assert_eq!(
        asked.requests,
        [
            format!("200 {}", listing(base.slug, HISTORY_ARTIFACT)),
            download(base.slug, pack_id(base.run_id(5))),
        ]
    );

    // `check --record` appends a run holding the checkout's repository, commit and branch.
    let folder = host.root.path().join("measurements");
    std::fs::write(
        checkout.path().join("onebudgetspec.yaml"),
        folder_settings("github.com/acme/checkout", &folder),
    )
    .unwrap();
    std::fs::write(
        checkout.path().join("measure.sh"),
        "printf '{\"value\": 7}' > \"$ONEBUDGETSPEC_RESULT\"\n",
    )
    .unwrap();
    std::fs::write(
        checkout.path().join("budgets.yaml"),
        "schema_version: 1\nbudgets:\n  - id: answer\n    measure: reported\n    command: [sh, measure.sh]\n    unit: count\n    direction: max\n    threshold: 10\n",
    )
    .unwrap();
    checkout.git(&["add", "-A"]);
    checkout.git(&["commit", "--quiet", "-m", "measure"]);
    let measured = checkout.git(&["rev-parse", "HEAD"]);
    assert_ne!(measured, head);
    let recorded = ask_in(&host, checkout.path(), &["check", "--record"]);
    assert_eq!(
        recorded.code,
        Some(0),
        "{}{}",
        recorded.stdout,
        recorded.stderr
    );
    assert_eq!(recorded.requests, Vec::<String>::new());
    let saved: Vec<_> = std::fs::read_dir(&folder).unwrap().collect();
    assert_eq!(saved.len(), 1);
    let run: Value =
        serde_json::from_slice(&std::fs::read(saved[0].as_ref().unwrap().path()).unwrap()).unwrap();
    assert_eq!(run["repository"], "github.com/acme/checkout");
    assert_eq!(run["head_sha"], measured.as_str());
    assert_eq!(run["base_ref"], "main");

    // Uncommitted changes refuse it before anything is measured or appended.
    std::fs::write(checkout.path().join("scratch.txt"), "draft").unwrap();
    let refused = ask_in(&host, checkout.path(), &["check", "--record"]);
    assert_ne!(refused.code, Some(0));
    assert!(refused.stderr.contains("uncommitted"), "{}", refused.stderr);
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
}

#[test]
fn a_folder_history_names_dates_and_links_its_commits_from_the_checkout() {
    let host = Host::new(&"0".repeat(40));
    let checkout = checkout_of("acme/folder");
    let folder = host.root.path().join("measurements");
    std::fs::create_dir(&folder).unwrap();
    let heads: Vec<String> = (0..6).map(|_| checkout.commit()).collect();
    for (index, head) in heads.iter().enumerate() {
        let run_id = 9000 + index as u64;
        let mut run = budget_run(head, run_id, 1, 1, |_| 30.0 + index as f64 % 2.0);
        run.repository = "github.com/acme/folder".into();
        let bytes = serde_json::to_vec(&MeasuredRun::new(run)).unwrap();
        std::fs::write(folder.join(format!("{run_id}-{head}.json")), bytes).unwrap();
    }
    std::fs::write(
        checkout.path().join("onebudgetspec.yaml"),
        folder_settings("github.com/acme/folder", &folder),
    )
    .unwrap();

    let mut args = vec![
        "history",
        "budget",
        "--unit",
        "github.com/acme/folder",
        "--json",
    ];
    args.extend(WINDOW);
    args.push("budget-000");
    let asked = ask_in(&host, checkout.path(), &args);
    assert_eq!(asked.code, Some(0), "{}", asked.stderr);
    assert_eq!(
        asked.requests,
        Vec::<String>::new(),
        "no request to the host"
    );
    let answer = asked.json();
    assert_conforms("history-budget", &answer);
    let points = answer["points"].as_array().unwrap();
    assert_eq!(points.len(), 6);
    for (point, (index, head)) in points.iter().zip(heads.iter().enumerate()) {
        let commit = &point["commit"];
        assert_eq!(commit["sha"], head.as_str());
        assert_eq!(commit["summary"], format!("commit {}", index + 1));
        assert_eq!(commit["author"], "fixture");
        assert!(commit["committed_at"].as_str().is_some(), "{commit}");
        assert_eq!(
            commit["url"],
            format!("https://github.com/acme/folder/commit/{head}")
        );
    }
}

/// One request of the provider protocol piped to the built provider, as onebudgetspec sends
/// it: the exit code, the answer or the one-line reason.
fn provide(host: &Host, request: &Value) -> (Option<i32>, Value, String) {
    let mut child = host
        .through_gh(support::provider())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(request.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let answer = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    (
        output.status.code(),
        answer,
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// The refusal `request` is answered with: exit 1, no answer, and one line naming why.
fn refusal(host: &Host, request: &Value) -> String {
    let (code, answer, stderr) = provide(host, request);
    assert_eq!(code, Some(1), "{request}: {answer} {stderr}");
    assert_eq!(answer, Value::Null, "{request}");
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(stderr.starts_with("onebudgetspec-provider: "), "{stderr}");
    stderr
}

#[test]
fn the_protocol_answers_each_request_or_names_why_it_cannot() {
    let host = Host::new(&"0".repeat(40));
    let run = |args: &[&str]| {
        host.through_gh(support::provider())
            .args(args)
            .output()
            .unwrap()
    };
    let version = run(&["--version"]);
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8_lossy(&version.stdout),
        format!("onebudgetspec-provider {}\n", env!("CARGO_PKG_VERSION"))
    );
    let help = run(&["--help"]);
    assert!(String::from_utf8_lossy(&help.stdout).contains("workspace, entries, entry or commits"));
    let unknown = run(&["--bogus"]);
    assert_eq!(unknown.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("unknown argument \"--bogus\""));

    for request in [
        json!("not an object"),
        json!({"op": "publish"}),
        json!({"op": "entries"}),
    ] {
        assert!(refusal(&host, &request).contains("not a provider protocol request"));
    }

    // A folder's checkout answers its commits itself: after the one held, from a time on.
    let checkout = checkout_of("acme/protocol");
    let heads: Vec<String> = (0..4).map(|_| checkout.commit()).collect();
    let directory = checkout.path().to_str().unwrap();
    let (code, answer, stderr) = provide(
        &host,
        &json!({"op": "commits", "repository": "github.com/acme/protocol", "base_ref": "main",
                "after": heads[1], "since": "2000-01-01T00:00:00Z", "directory": directory}),
    );
    assert_eq!(code, Some(0), "{stderr}");
    let listed: Vec<&str> = answer["commits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|commit| commit["sha"].as_str().unwrap())
        .collect();
    assert_eq!(listed, [heads[3].as_str(), heads[2].as_str()]);
    assert_eq!(answer["commits"][1]["parents"], json!([heads[1]]));
    assert_eq!(
        (answer["complete"].clone(), answer["cost"].clone()),
        (json!(true), json!({"requests": 0, "charged": 0}))
    );
    let (_, later, _) = provide(
        &host,
        &json!({"op": "commits", "repository": "acme/protocol", "base_ref": "main",
                "since": "2999-01-01T00:00:00Z", "directory": directory}),
    );
    assert_eq!(later["commits"], json!([]));
    assert_eq!(
        host.requests(),
        Vec::<Value>::new(),
        "a checkout asks the host nothing"
    );
    for (request, why) in [
        (
            json!({"op": "commits", "repository": "acme/protocol", "base_ref": "release",
                   "directory": directory}),
            "has no branch release",
        ),
        (
            json!({"op": "commits", "repository": "acme/protocol", "base_ref": "main",
                   "after": "not-a-commit", "directory": directory}),
            "after \"not-a-commit\" is not a commit",
        ),
        (
            json!({"op": "entries", "repository": "gitlab.com/acme/protocol", "artifact": "x"}),
            "is not a repository onevcs can ask about, OWNER/NAME or github.com/OWNER/NAME",
        ),
        (
            json!({"op": "entries", "repository": "acme/protocol", "artifact": "x",
                   "after": "newest"}),
            "\"newest\" is not an artifact of acme/protocol",
        ),
        (
            json!({"op": "entry", "repository": "acme/protocol", "key": "0", "output": directory}),
            "\"0\" is not an artifact of acme/protocol",
        ),
    ] {
        assert!(refusal(&host, &request).contains(why), "{request}");
    }
    assert_eq!(
        host.requests(),
        Vec::<Value>::new(),
        "refused before any request"
    );

    // What the host refuses is named with the request it refused.
    host.add_repository("acme/private", 140);
    host.repository("acme/private", |repository| {
        repository["refuse"] = json!(true)
    });
    let refused = refusal(
        &host,
        &json!({"op": "commits", "repository": "acme/private", "base_ref": "main"}),
    );
    assert!(
        refused.contains("could not list the commits of acme/private on main"),
        "{refused}"
    );
    assert!(refused.contains("Bad credentials"), "{refused}");
    let missing = refusal(
        &host,
        &json!({"op": "entry", "repository": "acme/protocol", "key": "77", "output": directory}),
    );
    assert!(
        missing.contains("could not download entry 77 of acme/protocol"),
        "{missing}"
    );

    // `workspace` reads the checkout through onevcs: a directory that is no checkout, one
    // with no commit, and one whose origin names no host onevcs knows are each refused.
    let asked_before = host.requests();
    let elsewhere = tempfile::tempdir().unwrap();
    let workspace = |directory: &std::path::Path| {
        refusal(&host, &json!({"op": "workspace", "directory": directory}))
    };
    assert!(workspace(elsewhere.path()).contains("cannot be read"));
    let empty = Repository::new();
    assert!(workspace(empty.path()).contains("has no commit checked out"));
    let local = Repository::new();
    local.commit();
    local.git(&["remote", "add", "origin", "/srv/git/local.git"]);
    assert!(workspace(local.path()).contains("names no repository onevcs knows a host for"));
    // A detached checkout has no branch to name.
    let detached = checkout_of("acme/detached");
    let at = detached.commit();
    detached.git(&["checkout", "--quiet", "--detach", &at]);
    assert!(workspace(detached.path()).contains("has no branch checked out"));
    assert_eq!(host.requests(), asked_before, "a refusal asks nothing");

    // A checkout is answered with its repository, commit, branch and cleanliness.
    let (code, answer, stderr) =
        provide(&host, &json!({"op": "workspace", "directory": directory}));
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        answer,
        json!({"repository": "github.com/acme/protocol", "head_sha": heads[3],
               "head_ref": "main", "clean": true})
    );
    std::fs::write(checkout.path().join("draft.txt"), "draft").unwrap();
    let (_, dirty, _) = provide(&host, &json!({"op": "workspace", "directory": directory}));
    assert_eq!(dirty["clean"], json!(false));
    assert_eq!(
        host.requests(),
        asked_before,
        "a checkout asks the host nothing"
    );
}

#[test]
fn entries_reads_no_more_pages_than_the_newest_it_is_asked_for_and_says_what_it_left() {
    let host = Host::new(&"0".repeat(40));
    let base = Base::new("acme/newest", 6, 1, 99);
    host.add_repository(base.slug, 106);
    for id in 1..=205 {
        let saved = base.saved(0, id, RESULTS_ARTIFACT);
        host.save(base.slug, &saved, b"never downloaded");
    }
    let entries = |newest: Option<u32>| {
        host.clear_requests();
        let mut request = json!({"op": "entries", "repository": base.slug,
                                 "artifact": RESULTS_ARTIFACT});
        if let Some(newest) = newest {
            request["newest"] = json!(newest);
        }
        let (code, answer, stderr) = provide(&host, &request);
        assert_eq!(code, Some(0), "{stderr}");
        let keys: Vec<u64> = answer["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["key"].as_str().unwrap().parse().unwrap())
            .collect();
        let pages = host.paths().len();
        assert_eq!(answer["cost"], json!({"requests": pages, "charged": pages}));
        (keys, answer["complete"].as_bool().unwrap(), host.paths())
    };
    let first = listing(base.slug, RESULTS_ARTIFACT);
    let newest = |count: u64| (206 - count..=205).rev().collect::<Vec<_>>();

    assert_eq!(
        entries(Some(100)),
        (newest(100), false, vec![first.clone()])
    );
    assert_eq!(entries(Some(5)), (newest(5), false, vec![first.clone()]));
    let (keys, complete, pages) = entries(Some(101));
    assert_eq!((keys, complete, pages.len()), (newest(101), false, 2));
    // The host's whole listing is read, and an entry of it left out.
    let (keys, complete, pages) = entries(Some(204));
    assert_eq!((keys, complete, pages.len()), (newest(204), false, 3));
    // As many as there are, and more: every one, so the answer is whole.
    for count in [None, Some(205), Some(1000)] {
        let (keys, complete, pages) = entries(count);
        assert_eq!((keys, complete, pages.len()), (newest(205), true, 3));
        assert_eq!(pages[0], first);
    }
    let none = json!({"op": "entries", "repository": base.slug, "artifact": RESULTS_ARTIFACT,
                      "newest": 0});
    assert!(refusal(&host, &none).contains("not a provider protocol request"));
}

/// Core's store over the provider `program`, keeping what it reads in `cache`.
fn store(program: Program, cache: &Path) -> Store {
    Store::new(ProgramProvider::new(program), HostCache::new(cache))
}

/// The built provider over `host`, as the explorer runs it.
fn built(host: &Host) -> Program {
    Program::new(host.provider_command(&support::provider())).unwrap()
}

/// Every history document of `slug` in `store` after a look at the host, less the times it was
/// looked at, and the requests that took.
fn answers(host: &Host, store: &Store, slug: &str) -> (Vec<String>, Vec<String>) {
    host.clear_requests();
    let unit = Unit::new(slug);
    history::refresh(store, std::slice::from_ref(&unit)).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let mut sources = Sources::new(directory.path());
    let settings = directory.path().to_str().unwrap().to_owned();
    sources.environment = vec![("XDG_CONFIG_HOME".into(), settings)];
    let mut setup = HistorySetup::default();
    setup.repositories = vec![unit];
    let reader = Reader::new(store, &sources, &setup);

    let (since, until) = (
        Some(time("2026-10-01T00:00:00Z")),
        Some(time("2026-12-01T00:00:00Z")),
    );
    let mut list = ListQuery::new();
    (list.since, list.until) = (since, until);
    let mut tree = TreeQuery::new(slug);
    (tree.since, tree.until) = (since, until);
    let mut budget = BudgetQuery::new(slug, "budget-000");
    (budget.since, budget.until) = (since, until);
    let mut shifts = ShiftsQuery::new();
    (shifts.since, shifts.until) = (since, until);
    let out = directory.path().join("export");
    history::export(&reader, &ExportQuery::new(&out)).unwrap();
    let mut answers = vec![
        untimed(json!(history::list(&reader, &list).unwrap())),
        untimed(json!(history::tree(&reader, &tree).unwrap())),
        untimed(json!(history::budget(&reader, &budget).unwrap())),
        untimed(json!(history::shifts(&reader, &shifts).unwrap())),
    ];
    let mut exported: Vec<_> = [out.clone(), out.join("budgets")]
        .iter()
        .flat_map(|directory| std::fs::read_dir(directory).unwrap())
        .map(|file| file.unwrap().path())
        .filter(|path| path.is_file())
        .collect();
    exported.sort();
    assert!(!exported.is_empty());
    for path in exported {
        let document: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        answers.push(untimed(document));
    }
    let requests = host
        .requests()
        .iter()
        .map(|r| format!("{} {}", r["status"], r["path"].as_str().unwrap()))
        .collect();
    (answers, requests)
}

fn untimed(mut value: Value) -> String {
    fn strip(value: &mut Value) {
        match value {
            Value::Object(fields) => {
                for name in ["observed_at", "refreshed_at", "window"] {
                    fields.remove(name);
                }
                fields.values_mut().for_each(strip);
            }
            Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    strip(&mut value);
    value.to_string()
}

/// The recorded provider refuses, by name, a request that is not the protocol's and a file
/// that holds no recorded answers, so no journey compares this build with a misread one.
#[test]
fn the_recorded_provider_refuses_a_malformed_request_or_recording() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/recorded_provider.py");
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("answers.json");
    let ask = |held: &str, request: &str| {
        std::fs::write(&file, held).unwrap();
        let mut child = Command::new("python3")
            .arg(&script)
            .args([file.to_str().unwrap(), "push 1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(request.as_bytes()).unwrap();
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        (
            output.status.code(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };
    let entries = r#"{"op": "entries", "repository": "acme/rolling", "artifact": "a"}"#;
    let key = r#"push 1 {"artifact": "a", "op": "entries", "repository": "acme/rolling"}"#;
    let answer = json!({"code": 0, "stdout": "{}", "stderr": "", "files": {}});
    let good = json!({ key: answer }).to_string();
    assert_eq!(
        ask(&good, entries),
        (Some(0), "{}".to_owned(), String::new())
    );

    for (request, why) in [
        ("{", "Expecting property name"),
        ("[]", "it must be an object"),
        ("{}", "op cannot be null"),
        (r#"{"op": "vanish"}"#, "op cannot be \"vanish\""),
        (
            r#"{"op": "entries", "repository": "acme/rolling"}"#,
            "entries needs artifact",
        ),
        (
            r#"{"op": "entries", "repository": 7, "artifact": "a"}"#,
            "repository cannot be 7",
        ),
        (
            r#"{"op": "entries", "repository": "r", "artifact": "a", "newest": 0}"#,
            "newest cannot be 0",
        ),
        (
            r#"{"op": "entries", "repository": "r", "artifact": "a", "key": "1"}"#,
            "entries holds no key",
        ),
    ] {
        let (code, stdout, stderr) = ask(&good, request);
        assert_eq!((code, stdout.as_str()), (Some(1), ""), "{request}");
        let refusal = "not a provider protocol request: ";
        assert!(
            stderr.starts_with(refusal) && stderr.contains(why),
            "{stderr}"
        );
    }

    let with = |member: &str, value: Value| {
        let mut answer = answer.clone();
        answer[member] = value;
        json!({ key: answer }).to_string()
    };
    for (held, why) in [
        ("{".to_owned(), "Expecting property name"),
        ("[]".to_owned(), "it must be an object"),
        (
            json!({ key: {"code": 0} }).to_string(),
            "must hold exactly code",
        ),
        (with("code", json!("0")), "a member of another type"),
        (
            with("files", json!({"../escaped": ""})),
            "a file that is no plain name",
        ),
        (
            with("files", json!({"run.json": ""})),
            "files it has nowhere to put",
        ),
        ("{}".to_owned(), "holds no answer to"),
    ] {
        let (code, stdout, stderr) = ask(&held, entries);
        assert_eq!((code, stdout.as_str()), (Some(1), ""), "{held}");
        assert!(
            stderr.contains(why) && stderr.contains("just record-plugin-0-4-0"),
            "{stderr}"
        );
    }
}

#[test]
fn the_store_reads_a_rolling_repository_from_one_page_the_newest_entry_and_its_checkpoint() {
    const SLUG: &str = "acme/rolling";
    let base = Base::new(SLUG, 7, 123, 60);
    let twin = Twin::new(20, |host, saved, bytes| host.save(SLUG, saved, bytes));
    for host in twin.hosts() {
        host.add_repository(SLUG, 107);
        host.set_commits(SLUG, "main", base.listed());
    }
    let push = |at: usize| twin.push(&base.run(at), Vec::new(), &base.commits);
    let list = |status: u16| format!("{status} {}", listing(SLUG, ROLLING_ARTIFACT));
    let warm = tempfile::tempdir().unwrap();
    let read = |cache: &Path| {
        let store = store(built(&twin.rolling), cache);
        answers(&twin.rolling, &store, SLUG)
    };
    // The same runs as an earlier release saved them, read through its provider once push `at`
    // was the newest.
    let recorded = RecordedProvider::new("rolling-repository");
    let before = |at: usize| {
        let cache = tempfile::tempdir().unwrap();
        let store = store(
            recorded.program(&twin.earlier, &format!("push {at}")),
            cache.path(),
        );
        answers(&twin.earlier, &store, SLUG).0
    };
    for at in 0..118 {
        push(at);
    }

    // Cold: a page holds the newest 100 of 118 entries.
    let checkpoint = rolling_id(base.run_id(99));
    let (answered, requests) = read(warm.path());
    let newest = rolling_id(base.run_id(117));
    assert_eq!(
        requests,
        [
            list(200),
            download(SLUG, newest),
            download(SLUG, checkpoint)
        ]
    );
    assert!(answered == before(117), "a cold read");
    assert!(answered[0].contains("budget-000"), "{}", answered[0]);

    // This build still reads what that release saved as it did.
    let cache = tempfile::tempdir().unwrap();
    let still = store(built(&twin.earlier), cache.path());
    assert!(answers(&twin.earlier, &still, SLUG).0 == answered);

    // Nothing new: that page alone, which the host does not charge for.
    let (again, requests) = read(warm.path());
    assert_eq!(requests, [list(304)]);
    assert!(again == answered);

    // Each new push, the second of them writing a checkpoint: that page and its own entry.
    for at in 118..121 {
        let newest = push(at);
        let (answered, requests) = read(warm.path());
        assert_eq!(requests, [list(200), download(SLUG, newest)], "push {at}");
        assert!(answered == before(at), "a warm read of push {at}");
        if at == 119 {
            let cold = tempfile::tempdir().unwrap();
            let (answered, requests) = read(cold.path());
            assert_eq!(requests, [list(200), download(SLUG, newest)]);
            assert!(
                answered == before(at),
                "a cold read of a push's own checkpoint"
            );
        }
    }

    // A newest entry that is gone is an error naming it, never an older history.
    let newest = push(121);
    twin.rolling.lose_artifact(SLUG, newest);
    let cold = tempfile::tempdir().unwrap();
    let store = store(built(&twin.rolling), cold.path());
    let error = history::refresh(&store, &[Unit::new(SLUG)]).unwrap_err();
    assert!(
        error
            .to_string()
            .contains(&format!("could not download entry {newest}")),
        "{error}"
    );
    assert!(!twin.rolling.paths().contains(&format!(
        "/repos/{SLUG}/actions/artifacts/{}/zip",
        results_id(base.run_id(121))
    )));
}
