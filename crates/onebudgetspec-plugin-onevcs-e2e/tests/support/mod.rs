//! Real installed executables and real git; only GitHub's HTTP boundary is doubled.
#![allow(
    dead_code,
    reason = "each journey binary compiles this whole module and uses its own part of it"
)]
pub mod recorded;
pub mod twin;

use std::{
    io::{Read, Write},
    net::TcpStream,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

use onebudgetspec_core::comparison::{BudgetRun, ComparisonInput, RollingHistory};
use serde_json::{Value, json};

pub const REPOSITORY: &str = "owner/repo";
pub const BASE_REF: &str = "main";
pub const WORKFLOW: u64 = 42;
pub const ARTIFACT: &str = "budget-results";
pub const CHANGE: &str = "https://github.com/owner/repo/pull/1";
pub const KEY: &str = "budget-report";
pub const ROLLING_FILE: &str = "rolling-history.json";
pub const PACK_FILE: &str = "budget-history.json";
pub const HISTORY_ARTIFACT: &str = "budget-history";
pub const RUN_FILE: &str = "budget-run.json";
pub const UPDATE_FILE: &str = "history-update.json";
/// The listing of base pushes' results the `history` verb asks once no rolling file is found.
const RESULTS_LISTING_PATH: &str = "/repos/owner/repo/actions/artifacts?name=budget-results&";
/// The two listings the `history` verb asks before its rolling lookup, which its rolling bound
/// does not count: the base pushes' rolling entries, first, and the compact artifact.
const ENTRIES_LISTING_PATH: &str =
    "/repos/owner/repo/actions/artifacts?name=budget-history-rolling&";
const COMPACT_LISTING_PATH: &str = "/repos/owner/repo/actions/artifacts?name=budget-history&";

/// The executable `variable` names, or `otherwise` where it is unset.
fn executable(variable: &str, otherwise: impl FnOnce() -> PathBuf) -> PathBuf {
    let Some(named) = std::env::var_os(variable) else {
        return otherwise();
    };
    let path = PathBuf::from(named);
    assert_executable(variable, &path);
    path
}

fn assert_executable(variable: &str, path: &Path) {
    assert!(
        path.is_absolute() && is_executable(path),
        "{variable} must lead to an executable file by an absolute path, not {}",
        path.display()
    );
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

pub fn plugin() -> PathBuf {
    executable("PLUGIN_BIN", || {
        workspace().join("target/debug/onebudgetspec-plugin-onevcs")
    })
}

/// The built history provider, which the released core CLI finds on `PATH` by its name.
pub fn provider() -> PathBuf {
    executable("PROVIDER_BIN", || {
        workspace().join("target/debug/onebudgetspec-provider")
    })
}

/// One artifact of a stand-in repository as GitHub's repository-wide listing gives it: the
/// recorded `budget-results` artifact of `nickderobertis/onepipeline-ui`, its values
/// written over.
pub struct Saved<'a> {
    pub id: u64,
    pub name: &'a str,
    pub run: u64,
    pub branch: &'a str,
    pub head: &'a str,
    pub created_at: String,
    /// Uploaded by a run whose head is a fork's, whatever its branch is called.
    pub fork: bool,
    pub expired: bool,
}

/// `saved` as GitHub's repository-wide artifact listing gives it: the recorded entry, each
/// field this journey sets written over one the recording carries.
pub fn artifact_entry(slug: &str, repository_id: u64, saved: &Saved<'_>, size: usize) -> Value {
    let mut entry: Value = serde_json::from_slice(
        &std::fs::read(recorded("onepipeline-ui-budget-results.json")).unwrap(),
    )
    .unwrap();
    let api = format!(
        "https://api.github.com/repos/{slug}/actions/artifacts/{}",
        saved.id
    );
    for (key, value) in [
        ("id", json!(saved.id)),
        ("name", json!(saved.name)),
        ("size_in_bytes", json!(size)),
        ("url", json!(api)),
        ("archive_download_url", json!(format!("{api}/zip"))),
        ("expired", json!(saved.expired)),
        ("created_at", json!(saved.created_at)),
        ("updated_at", json!(saved.created_at)),
    ] {
        assert!(entry.get(key).is_some(), "the recording carries {key}");
        entry[key] = value;
    }
    let head_repository = if saved.fork {
        repository_id + 1
    } else {
        repository_id
    };
    let run = &mut entry["workflow_run"];
    for (key, value) in [
        ("id", json!(saved.run)),
        ("repository_id", json!(repository_id)),
        ("head_repository_id", json!(head_repository)),
        ("head_branch", json!(saved.branch)),
        ("head_sha", json!(saved.head)),
    ] {
        assert!(
            run.get(key).is_some(),
            "the recording carries workflow_run.{key}"
        );
        run[key] = value;
    }
    entry
}

fn listed_newest_first(listing: &mut Value, entry: Value) {
    let mut listed = listing.as_array().cloned().unwrap_or_default();
    listed.push(entry);
    listed.sort_by_key(|artifact| std::cmp::Reverse(artifact["id"].as_u64().unwrap()));
    *listing = json!(listed);
}

/// The recorded fixtures: a real artifact listing entry and its archive.
pub fn recorded(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/recorded")
        .join(name)
}

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The released core CLI: `just dependencies` installs the version package.json pins.
pub fn core_cli() -> PathBuf {
    std::env::var_os("ONEBUDGETSPEC_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace().join("node_modules/.bin/onebudgetspec"))
}

/// One `onebudgetspec schema` root, from the installed consumer's view of the contract.
pub fn schema_root(root: &str) -> Value {
    let output = Command::new(core_cli())
        .args(["schema", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let bundle: Value = serde_json::from_slice(&output.stdout).unwrap();
    bundle["roots"][root].clone()
}

pub fn assert_conforms(root: &str, instance: &Value) {
    let schema = schema_root(root);
    let validator = jsonschema::validator_for(&schema).unwrap();
    let errors: Vec<_> = validator
        .iter_errors(instance)
        .map(|e| e.to_string())
        .collect();
    assert!(errors.is_empty(), "{root}: {errors:?}");
}

/// The external host. `ONEVCS_HOME` is empty for its whole life, which `drop` holds it to.
pub struct Host {
    pub root: tempfile::TempDir,
    server: Child,
    url: String,
    home: PathBuf,
}

impl Host {
    pub fn new(head: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("archives")).unwrap();
        let home = root.path().join("onevcs-home");
        std::fs::create_dir(&home).unwrap();
        let host_state = json!({"head": head, "comments": [], "runs": [], "artifacts": {}});
        std::fs::write(root.path().join("state.json"), host_state.to_string()).unwrap();
        let mut server = Command::new("python3")
            .arg(Self::program())
            .arg("serve")
            .arg(root.path())
            .stderr(std::fs::File::create(root.path().join("server.stderr")).unwrap())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        let port = loop {
            let record = std::fs::read_to_string(root.path().join("port")).unwrap_or_default();
            if let Some(port) = record.strip_suffix('\n') {
                break port.to_owned();
            }
            let exited = server.try_wait().unwrap();
            assert!(
                exited.is_none() && Instant::now() < deadline,
                "HTTP boundary did not start ({exited:?}): {}",
                std::fs::read_to_string(root.path().join("server.stderr")).unwrap()
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        Self {
            server,
            url: format!("http://127.0.0.1:{port}"),
            home,
            root,
        }
    }

    /// The provider at `provider` over this host through the real `gh`, as a command line whole
    /// in itself.
    pub fn provider_command(&self, provider: &Path) -> Vec<String> {
        let mut program = vec!["env".to_owned(), "-i".to_owned()];
        for (name, value) in self.through_gh(provider).get_envs() {
            let value = value.unwrap_or_default().to_str().unwrap();
            program.push(format!("{}={value}", name.to_str().unwrap()));
        }
        program.push(provider.to_str().unwrap().to_owned());
        program
    }

    fn program() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/boundary.py")
    }

    /// No ambient auth, Actions variables or registry: only what a runner must supply.
    pub fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", self.root.path())
            .env("ONEVCS_HOME", &self.home)
            .env("GH_TOKEN", "boundary-token")
            .env("ONEVCS_GH", Self::program())
            .env("BOUNDARY_HOST", &self.url)
            .current_dir(self.root.path());
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        command
    }

    /// A program reaching this host through the real `gh` on `PATH`, told
    /// `GH_HOST=github.localhost` (the host `gh` addresses over plain HTTP) and
    /// `HTTP_PROXY` naming this listener, with the built provider first on `PATH`.
    pub fn through_gh(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let provider_directory = provider().parent().unwrap().to_path_buf();
        let path = std::env::join_paths(
            std::iter::once(provider_directory)
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("PATH", path)
            .env("HOME", self.root.path())
            .env("ONEVCS_HOME", &self.home)
            .env("GH_CONFIG_DIR", self.root.path().join("gh-config"))
            .env("GH_HOST", "github.localhost")
            .env("HTTP_PROXY", &self.url)
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            // `gh` would otherwise ask a desktop keyring over D-Bus.
            .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
            .env("GH_TOKEN", "boundary-token")
            .current_dir(self.root.path());
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        command
    }

    /// A repository the stand-in answers for, with no artifact or commit yet.
    pub fn add_repository(&self, slug: &str, id: u64) {
        self.update(|state| {
            state["repos"][slug] = json!({"id": id, "artifacts": [], "commits": {}, "gone": []});
        });
    }

    /// One upload: its archive, and its entry in the listing, which GitHub orders by id,
    /// newest first, whatever its creation time.
    pub fn save(&self, slug: &str, saved: &Saved<'_>, bytes: &[u8]) {
        self.store_archive(saved.id, bytes);
        self.update(|state| {
            let repository = &mut state["repos"][slug];
            let id = repository["id"].as_u64().unwrap();
            let entry = artifact_entry(slug, id, saved, bytes.len());
            listed_newest_first(&mut repository["artifacts"], entry);
        });
    }

    /// One upload of `owner/repo` that the `history` verb lists by its name.
    pub fn save_named(&self, saved: &Saved<'_>, bytes: &[u8]) {
        self.store_archive(saved.id, bytes);
        self.update(|state| {
            let entry = artifact_entry(REPOSITORY, 4242, saved, bytes.len());
            listed_newest_first(&mut state["named"][saved.name], entry);
        });
    }

    fn store_archive(&self, id: u64, bytes: &[u8]) {
        let path = self.root.path().join("archives").join(format!("{id}.zip"));
        std::fs::write(path, bytes).unwrap();
    }

    // llmlint: ignore-block[tests_mirror_real_usage] GitHub is a paid, rate-limited third-party service these journeys double, and what befalls a repository on its side (expiry, deletion, lost or damaged downloads, outages, pagination) no interface of the plugin can produce; only the stand-in's setup can arrange it, and each journey still drives the installed executable and asserts on what it answers.
    /// Ask the stand-in to arrange `what` in `repository`; `boundary.py`'s `arrange` lists what
    /// it can.
    fn setup(&self, repository: &str, what: &str, mut asked: Value) {
        asked["repository"] = json!(repository);
        let (status, answer) = self.ask_setup(what, &asked.to_string());
        assert_eq!(status, 200, "setup {what}: {answer}");
    }

    /// The status and whole answer the stand-in gives `body` sent to its setup `what`.
    pub fn ask_setup(&self, what: &str, body: &str) -> (u16, String) {
        let address = self.url.strip_prefix("http://").unwrap();
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "POST /setup/{what} HTTP/1.0\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        let status = answer
            .strip_prefix("HTTP/1.")
            .and_then(|line| line.split(' ').nth(1)?.parse().ok())
            .unwrap_or_else(|| panic!("setup {what} was answered no HTTP status: {answer:?}"));
        (status, answer)
    }

    /// List `size` artifacts of `owner/repo` a page, whatever a request asks for.
    pub fn serve_pages_of(&self, size: usize) {
        self.setup(REPOSITORY, "pages", json!({"size": size}));
    }

    /// Someone deletes the artifact.
    pub fn delete_artifact(&self, id: u64) {
        self.setup(REPOSITORY, "delete", json!({"artifact": id}));
    }

    /// The artifact's retention ends.
    pub fn expire_artifact(&self, id: u64) {
        self.setup(REPOSITORY, "expire", json!({"artifact": id}));
    }

    /// The artifact's download fails while its listing still offers it.
    pub fn lose_artifact(&self, repository: &str, id: u64) {
        self.setup(repository, "lose", json!({"artifact": id}));
    }

    /// The artifact's download gives `bytes`, not what was uploaded.
    pub fn damage_artifact(&self, id: u64, bytes: &[u8]) {
        let bytes: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        self.setup(
            REPOSITORY,
            "damage",
            json!({"artifact": id, "bytes": bytes}),
        );
    }

    /// Listing the artifacts called `name` answers `status`.
    pub fn fail_listing(&self, name: &str, status: u16) {
        self.setup(
            REPOSITORY,
            "outage",
            json!({"name": name, "status": status}),
        );
    }

    /// Every lost or damaged artifact and failing listing is as it was.
    pub fn recover(&self) {
        self.setup(REPOSITORY, "recover", json!({}));
    }
    // llmlint: ignore-end[tests_mirror_real_usage]

    /// A branch's commits as GitHub lists them, newest first.
    pub fn set_commits(&self, slug: &str, branch: &str, commits: Value) {
        self.update(|state| state["repos"][slug]["commits"][branch] = commits);
    }

    /// Change what the stand-in holds of one repository.
    pub fn repository(&self, slug: &str, change: impl FnOnce(&mut Value)) {
        self.update(|state| change(&mut state["repos"][slug]));
    }

    pub fn state(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.root.path().join("state.json")).unwrap())
            .unwrap()
    }

    pub fn update(&self, change: impl FnOnce(&mut Value)) {
        let mut state = self.state();
        change(&mut state);
        std::fs::write(self.root.path().join("state.json"), state.to_string()).unwrap();
    }

    pub fn requests(&self) -> Vec<Value> {
        std::fs::read_to_string(self.root.path().join("requests.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    pub fn clear_requests(&self) {
        let _ = std::fs::remove_file(self.root.path().join("requests.jsonl"));
    }

    pub fn writes(&self) -> usize {
        self.requests()
            .iter()
            .filter(|r| r["method"] == "POST" && r["path"] != "/graphql" || r["method"] == "PATCH")
            .count()
    }

    pub fn paths(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|r| r["path"].as_str().unwrap().to_owned())
            .collect()
    }

    /// The `history` verb's rolling lookup, in a repository with no rolling entry: every
    /// request after its one listing of those and its one of the compact artifact, which,
    /// where the verb reached the host, came first and only once, and before it lists the
    /// base pushes to fold.
    pub fn rolling_paths(&self) -> Vec<String> {
        let mut paths = self.paths();
        for listing in [ENTRIES_LISTING_PATH, COMPACT_LISTING_PATH] {
            let asked = |path: &String| path.starts_with(listing);
            assert!(
                paths.iter().skip(1).all(|path| !asked(path)),
                "{listing} is asked once, before the rolling lookup: {paths:?}"
            );
            if paths.first().is_some_and(asked) {
                paths.remove(0);
            }
        }
        paths
            .into_iter()
            .take_while(|path| !path.starts_with(RESULTS_LISTING_PATH))
            .collect()
    }

    /// The body as GitHub holds it, marker included, for the comment on that index.
    pub fn comment_body(&self, index: usize) -> String {
        self.state()["comments"][index]["body"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// Record a completed run as the host lists it, ordered by the given creation minute.
    pub fn add_run(&self, id: u64, head: &str, attempt: u32, minute: u32) {
        self.add_listed_run(json!({
            "id": id, "head_sha": head, "run_attempt": attempt,
            "created_at": format!("2026-11-01T{:02}:{:02}:00Z", minute / 60, minute % 60),
        }));
    }

    pub fn add_listed_run(&self, facts: Value) {
        let mut run = json!({
            "workflow_id": WORKFLOW, "name": "budgets", "event": "push", "head_branch": BASE_REF,
            "status": "completed", "conclusion": "success", "run_attempt": 1,
            "created_at": "2026-11-01T00:00:00Z", "run_started_at": null,
            "updated_at": "2026-11-01T23:59:00Z",
        });
        for (key, value) in facts.as_object().unwrap() {
            run[key] = value.clone();
        }
        self.update(|state| state["runs"].as_array_mut().unwrap().push(run));
    }

    /// Set a listed run's latest attempt, as a rerun does.
    pub fn rerun(&self, id: u64, attempt: u32) {
        self.update(|state| {
            let runs = state["runs"].as_array_mut().unwrap();
            let run = runs.iter_mut().find(|r| r["id"] == id).unwrap();
            run["run_attempt"] = json!(attempt);
        });
    }

    /// One completed upload: an immutable archive attached to its run.
    pub fn upload(&self, run_id: u64, artifact_id: u64, name: &str, bytes: &[u8]) {
        let path = self
            .root
            .path()
            .join("archives")
            .join(format!("{artifact_id}.zip"));
        std::fs::write(path, bytes).unwrap();
        self.attach(run_id, artifact_id, name, bytes.len() as u64, false);
    }

    pub fn attach(&self, run_id: u64, artifact_id: u64, name: &str, size: u64, expired: bool) {
        self.update(|state| {
            let artifacts = &mut state["artifacts"];
            let listed = artifacts[run_id.to_string()].take();
            let mut listed = listed.as_array().cloned().unwrap_or_default();
            listed.push(json!({
                "id": artifact_id, "name": name, "size_in_bytes": size, "expired": expired,
            }));
            artifacts[run_id.to_string()] = json!(listed);
        });
    }

    /// Drive the installed `history` verb inside `checkout`.
    pub fn history(&self, checkout: &Path, base_sha: &str) -> HistoryAnswer {
        let output = self.root.path().join("rolling.out.json");
        self.run_history(checkout, base_sha, &output)
    }

    pub fn run_history(&self, checkout: &Path, base_sha: &str, path: &Path) -> HistoryAnswer {
        self.fold_history(checkout, base_sha, path, &[])
    }

    /// [`Self::run_history`] with the fold flags given.
    pub fn fold_history(
        &self,
        checkout: &Path,
        base_sha: &str,
        path: &Path,
        flags: &[&str],
    ) -> HistoryAnswer {
        self.history_of(&plugin(), checkout, base_sha, path, flags)
    }

    /// [`Self::fold_history`] by the plugin at `plugin`.
    pub fn history_of(
        &self,
        plugin: &Path,
        checkout: &Path,
        base_sha: &str,
        path: &Path,
        flags: &[&str],
    ) -> HistoryAnswer {
        let run = self
            .command(plugin)
            .current_dir(checkout)
            .args(["history", "--repo", REPOSITORY, "--base-ref", BASE_REF])
            .args(["--base-sha", base_sha])
            .args(["--workflow", &WORKFLOW.to_string()])
            .args(["--artifact-name", ARTIFACT])
            .args(flags)
            .arg("--output")
            .arg(path)
            .output()
            .unwrap();
        let report = serde_json::from_slice(&run.stdout).unwrap_or_else(|error| {
            panic!(
                "{error}: {}{}",
                String::from_utf8_lossy(&run.stdout),
                String::from_utf8_lossy(&run.stderr)
            )
        });
        let bytes = std::fs::read(path).ok();
        HistoryAnswer {
            code: run.status.code(),
            report,
            stderr: String::from_utf8_lossy(&run.stderr).into_owned(),
            history: bytes
                .as_ref()
                .map(|bytes| serde_json::from_slice(bytes).unwrap()),
            bytes,
        }
    }

    /// Drive real core over the real plugin as its reporter.
    pub fn report(&self, input: &ComparisonInput) -> Reported {
        let path = self.root.path().join("input.json");
        std::fs::write(&path, serde_json::to_vec(input).unwrap()).unwrap();
        let output = self
            .command(core_cli())
            .args(["report", "--json", "--input"])
            .arg(&path)
            .arg("--reporter")
            .arg(plugin())
            .args(["--destination", CHANGE, "--key", KEY])
            .output()
            .unwrap();
        let report: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!("{error}: {output:?}");
        });
        Reported {
            code: output.status.code(),
            report,
        }
    }

    /// Pipe one raw request to the plugin's default invocation.
    pub fn publish_raw(&self, request: &str) -> Output {
        let mut child = self
            .command(plugin())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(request.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.server.kill().unwrap();
        self.server.wait().unwrap();
        if !std::thread::panicking() {
            let held: Vec<_> = std::fs::read_dir(&self.home).unwrap().collect();
            assert!(held.is_empty(), "ONEVCS_HOME gained state: {held:?}");
        }
    }
}

pub struct HistoryAnswer {
    pub code: Option<i32>,
    pub report: Value,
    pub stderr: String,
    pub history: Option<Value>,
    /// The output file as it was written.
    pub bytes: Option<Vec<u8>>,
}

impl HistoryAnswer {
    pub fn parsed(&self) -> RollingHistory {
        serde_json::from_value(self.history.clone().expect(&self.stderr)).unwrap()
    }

    pub fn heads(&self) -> Vec<String> {
        self.parsed().runs.into_iter().map(|r| r.head_sha).collect()
    }

    pub fn disclosed(&self, list: &str) -> Vec<String> {
        self.report[list]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["head_sha"].as_str().unwrap().to_owned())
            .collect()
    }

    pub fn reason_for(&self, list: &str, head: &str) -> String {
        self.report[list]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["head_sha"] == head)
            .unwrap_or_else(|| panic!("{head} not in {list}: {}", self.report))["reason"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}

pub struct Reported {
    pub code: Option<i32>,
    pub report: Value,
}

impl Reported {
    pub fn diagnostics(&self) -> String {
        self.report["diagnostics"].to_string()
    }

    pub fn delivered(&self) -> bool {
        !self.diagnostics().contains("report not delivered")
    }
}

/// A real repository, with commits on `main` unless the journey checks out elsewhere.
pub struct Repository {
    pub directory: tempfile::TempDir,
    made: std::cell::Cell<u32>,
}

impl Repository {
    pub fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let repository = Self {
            directory,
            made: std::cell::Cell::new(0),
        };
        repository.git(&["init", "--quiet", "--initial-branch", BASE_REF]);
        repository
    }

    pub fn path(&self) -> &Path {
        self.directory.path()
    }

    pub fn git(&self, args: &[&str]) -> String {
        self.git_dated(args, None)
    }

    /// `git args`, whose commit is dated `at` where that is given.
    fn git_dated(&self, args: &[&str], at: Option<&str>) -> String {
        let dates = at
            .into_iter()
            .flat_map(|at| [("GIT_AUTHOR_DATE", at), ("GIT_COMMITTER_DATE", at)]);
        let output = Command::new("git")
            .current_dir(self.path())
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.test",
            ])
            .args(args)
            .envs(dates)
            // A developer's own settings, signing among them, would change what is committed.
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    pub fn commit(&self) -> String {
        self.commit_dated(None)
    }

    /// A commit with the same SHA wherever and whenever the journey runs, for a recorded
    /// answer to name.
    pub fn reproducible_commit(&self) -> String {
        let at = run_time(u64::from(self.made.get()) * 60);
        self.commit_dated(Some(&at))
    }

    fn commit_dated(&self, at: Option<&str>) -> String {
        self.made.set(self.made.get() + 1);
        let message = format!("commit {}", self.made.get());
        self.git_dated(&["commit", "--quiet", "--allow-empty", "-m", &message], at);
        self.git(&["rev-parse", "HEAD"])
    }

    /// A commit dated in the year 10000, which git records and no RFC 3339 time can say.
    pub fn undatable_commit(&self) -> String {
        let output = Command::new("git")
            .current_dir(self.path())
            .env("GIT_COMMITTER_DATE", "@253402300800 +0000")
            .args(["-c", "user.name=fixture"])
            .args(["-c", "user.email=fixture@example.test"])
            .args(["commit", "--quiet", "--allow-empty", "-m", "undatable"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        self.git(&["rev-parse", "HEAD"])
    }

    /// A commit on its own branch, leaving the current branch where it was.
    pub fn divergent_commit(&self, from: &str) -> String {
        let back = self.git(&["rev-parse", "HEAD"]);
        self.git(&["checkout", "--quiet", "--detach", from]);
        let commit = self.commit();
        self.git(&["branch", &format!("fork-{commit}")]);
        self.git(&["checkout", "--quiet", "--detach", &back]);
        commit
    }
}

/// `second` seconds into November 2026, as RFC 3339: when fixture run `n` measured is
/// second `10 n`.
pub fn run_time(second: u64) -> String {
    assert!(second < 29 * 86_400, "fixture times stay in November");
    format!(
        "2026-11-{:02}T{:02}:{:02}:{:02}Z",
        1 + second / 86_400,
        second / 3600 % 24,
        second / 60 % 60,
        second % 60
    )
}

/// A completed ordinary run: `rows` budgets, each measured by `value(row)`.
pub fn budget_run(
    head: &str,
    run_id: u64,
    attempt: u32,
    rows: usize,
    value: impl Fn(usize) -> f64,
) -> BudgetRun {
    let threshold = 100.0;
    // Each run measures at its own time, as runs do: equal times would be one replay.
    let at = |second: u64| run_time(run_id * 10 + second);
    let (catalog, results): (Vec<_>, Vec<_>) = (0..rows)
        .map(|row| {
            let id = format!("budget-{row:03}");
            let actual = value(row);
            let direction = onebudgetspec_core::Direction::Max;
            let (verdict, headroom, percent) =
                onebudgetspec_core::judge(direction, threshold, actual);
            (
                json!({
                    "id": id, "file": "budgets.yaml", "description": null, "labels": ["report"],
                    "measure": "reported", "command": ["node", "measure.js"], "unit": "ms",
                    "direction": "max", "threshold": threshold, "timeout_seconds": null,
                }),
                json!({
                    "id": id, "file": "budgets.yaml", "labels": ["report"], "unit": "ms",
                    "direction": "max", "threshold": threshold, "verdict": verdict,
                    "actual": actual, "headroom": headroom, "headroom_percent": percent,
                    "detail": null, "error": null,
                    "started_at": at(0), "ended_at": at(1),
                    "host": {"load1": null, "cpus": 1, "mem_available_mib": null, "conditions": {}},
                }),
            )
        })
        .unzip();
    serde_json::from_value(json!({
        "schema_version": 1, "repository": REPOSITORY, "head_sha": head, "base_ref": BASE_REF,
        "run_id": run_id.to_string(),
        "run_url": format!("https://github.com/owner/repo/actions/runs/{run_id}"),
        "attempt": attempt, "completed_at": at(2),
        "catalog": catalog,
        "results": {"schema_version": 1, "results": results},
        "unavailable": [],
    }))
    .unwrap()
}

pub fn rolling(runs: Vec<BudgetRun>) -> RollingHistory {
    RollingHistory {
        schema_version: 1,
        repository: REPOSITORY.into(),
        base_ref: BASE_REF.into(),
        runs,
    }
}

pub fn archive(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    let mut writer = zip::ZipWriter::new(&mut bytes);
    for (name, content) in members {
        writer
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(content).unwrap();
    }
    writer.finish().unwrap();
    bytes.into_inner()
}

pub fn rolling_archive(history: &RollingHistory) -> Vec<u8> {
    let json = serde_json::to_vec(history).unwrap();
    archive(&[(ROLLING_FILE, &json), ("budget-run.json", b"{}")])
}

/// What the action's base job does around the history verb, which owns no carry-forward:
/// read one history, drop this commit's earlier attempt, append, trim to 20, upload.
pub fn carried_forward(previous: Option<RollingHistory>, run: BudgetRun) -> RollingHistory {
    let mut history = previous.unwrap_or_else(|| rolling(Vec::new()));
    history.runs.retain(|known| known.head_sha != run.head_sha);
    history.runs.push(run);
    let excess = history.runs.len().saturating_sub(20);
    history.runs.drain(..excess);
    history
}
