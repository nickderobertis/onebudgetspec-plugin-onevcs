//! A base branch's saved history, read from its runs' immutable artifacts: the newest base
//! push's rolling entry folded onto the checkpoint it names (`rolled`), else the newest
//! checkpoint with the base pushes after it folded in, else the 20-commit `RollingHistory`,
//! else every saved base push folded from nothing.
//!
//! The checkpoint is the compact file, [`PACK_FILE`], of the newest rolling entry holding one
//! or artifact named `--history-artifact-name` whose commit is in the base head's history. The
//! updates are the `--artifact-name` entries of the base pushes after it, each downloaded
//! once, at most `--fold-limit` of them; the answer is the file a push writing one every time
//! would have saved, and never one made from part of the updates.
//! Host facts select a run, the file's own entries must agree with that run, and the
//! checkout must prove its commits are in the branch's order and reach the requested base
//! head. A file that fails any of it is refused whole rather than filtered: losing an entry
//! is acceptable, and an unrelated entry is not.
//!
//! # The request limit and its two known gaps
//!
//! The rolling lookup stops before starting another listing or download once its reported cost has
//! reached five REST requests. The check sits between onevcs calls, because onevcs's artifact
//! listing follows every page before it returns. So one multi-page listing can pass the limit
//! before the check sees it, and a failure on a later page reports no cost: the report counts
//! that listing as one request however many pages it read. A base run's artifacts fit one
//! page, so neither arises in ordinary use.
use std::{
    cmp::Reverse,
    collections::HashMap,
    fmt, fs,
    io::{Read, Write},
    num::NonZeroU32,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    str::FromStr,
};

use onebudgetspec_core::comparison::{RollingHistory, validate_history};
use onebudgetspec_core::history::{
    Commit, HistoryPack, PACK_FILE, PastFoldLimit, ROLLING_ARTIFACT,
};
use onevcs::host_query::{
    self, ArtifactRequest, CommitSha, HostArtifact, NamedArtifact, NamedArtifacts,
    NamedArtifactsRequest, PositiveId, QueryCost, RepositorySlug, Run, RunArtifactsRequest,
    RunsRequest,
};
use serde::{Serialize, ser::SerializeStruct};

use crate::ancestry::{Checkout, Relation};

mod rolled;
mod updates;

use rolled::Standing;
use updates::Followed;

/// The rolling file's name at the root of the artifact the base job uploads.
pub const ROLLING_HISTORY_FILE: &str = onebudgetspec_core::history::ROLLING_FILE;

/// The one listing page this reads; older runs are never walked.
const LISTED_RUNS: u32 = 20;
/// The artifact the compact file is saved in when `--history-artifact-name` names none.
pub const DEFAULT_HISTORY_ARTIFACT: &str = onebudgetspec_core::history::DEFAULT_HISTORY_ARTIFACT;

/// The most updates a read folds when neither `--fold-limit` nor `--fold-all` says.
pub const DEFAULT_FOLD_LIMIT: NonZeroU32 =
    match NonZeroU32::new(onebudgetspec_core::history::DEFAULT_FOLD_LIMIT) {
        Some(limit) => limit,
        None => NonZeroU32::MIN,
    };

/// Why a request naming a nested base ref or a blank artifact is refused before any read.
pub const USAGE_REFUSAL: &str = "--base-ref must be a bare branch name, and neither --artifact-name nor --history-artifact-name may be blank";

/// An artifact's name, matched exactly against the host's listing; never blank.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactName(String);

impl ArtifactName {
    /// The name as the host lists it.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for ArtifactName {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        if name.trim().is_empty() {
            return Err("an artifact name may not be blank".into());
        }
        Ok(Self(name.to_owned()))
    }
}

impl fmt::Display for ArtifactName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The rolling lookup's REST bound: a listing and two runs' artifact list and download, so a
/// failed upload can fall back to the run before it. The first valid file is the answer and
/// files are never combined; the normal path is three reads.
const MAX_REST_REQUESTS: u32 = 5;
/// Refuses an archive or member far beyond 20 commits of 100 rows before reading it.
const MAX_SAVED_BYTES: u64 = 64 * 1024 * 1024;
/// What onevcs's host queries authenticate with, checked first because a query refused
/// for lacking one reaches no host and so costs no request.
const CREDENTIALS: [&str; 2] = ["GITHUB_TOKEN", "GH_TOKEN"];
/// The largest a rolling file can be, from `RollingHistory`'s own contract.
const MAX_ROLLING_RUNS: usize = 20;

/// How many base pushes after the newest checkpoint a read folds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldLimit {
    /// At most this many; past it the history is unavailable.
    AtMost(NonZeroU32),
    /// Every one, as a base push reads so that the checkpoint it writes is exact.
    All,
}

impl Default for FoldLimit {
    fn default() -> Self {
        Self::AtMost(DEFAULT_FOLD_LIMIT)
    }
}

/// What `history` asks for.
#[derive(Debug, Clone)]
pub struct HistoryRequest {
    /// The repository as `OWNER/NAME`, which every entry must name.
    pub repository: RepositorySlug,
    /// The exact base branch, which every entry must name.
    pub base_ref: String,
    /// The base head every embedded commit must reach.
    pub base_sha: CommitSha,
    /// The workflow whose push runs are read.
    pub workflow: PositiveId,
    /// The artifact each base push saves its results in, holding its own run and, from
    /// earlier releases, [`ROLLING_HISTORY_FILE`].
    pub artifact_name: ArtifactName,
    /// The artifact earlier releases saved [`PACK_FILE`] in, read beside the rolling entries
    /// where the newest of those does not serve.
    pub history_artifact_name: ArtifactName,
    /// How many base pushes after the newest checkpoint are folded.
    pub fold_limit: FoldLimit,
    /// The full-history checkout that proves ancestry.
    pub checkout: PathBuf,
}

/// The run and artifact a history reaches: the one its file was read from, or the newest
/// base push folded into it. The report also names the file and how many base commits it
/// holds, both taken from the [`SavedHistory`] beside it.
// llmlint: ignore-block[invalid_states_unrepresentable] These public fields are as the previous release published them, and a newtype would break its library consumers; every value comes from an id onevcs has decoded, and `CheckpointArtifact`, which is new, holds the typed ones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SelectedArtifact {
    /// The producing run.
    pub run_id: String,
    /// The commit it ran at.
    pub head_sha: String,
    /// Its latest attempt, which produced the file.
    pub attempt: u64,
    /// The immutable artifact read.
    pub artifact_id: String,
}
// llmlint: ignore-end[invalid_states_unrepresentable]

/// The run and artifact a checkpoint was saved by. Its ids are written as strings, as
/// every id of the report is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckpointArtifact {
    /// The run that saved it.
    #[serde(serialize_with = "serialize_id")]
    pub run_id: PositiveId,
    /// The commit it ran at, the checkpoint's newest.
    pub head_sha: CommitSha,
    /// The immutable artifact holding it.
    #[serde(serialize_with = "serialize_id")]
    pub artifact_id: PositiveId,
}

fn serialize_id<S: serde::Serializer>(id: &PositiveId, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&id.get())
}

/// The checkpoint a read started from, and how far the base branch has gone since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    /// Where it was saved.
    pub artifact: CheckpointArtifact,
    /// The base branch's commits after it through the base head, those with no saved
    /// results included.
    pub commits_after: usize,
}

/// Which saved file a history was read from, written as its file name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavedFile {
    /// The compact file, [`PACK_FILE`].
    Compact,
    /// The 20-commit file, [`ROLLING_HISTORY_FILE`].
    Rolling,
}

impl SavedFile {
    /// Its file name, as core names it.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Compact => PACK_FILE,
            Self::Rolling => ROLLING_HISTORY_FILE,
        }
    }
}

impl Serialize for SavedFile {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

/// The compact file as its bytes, with what it holds. Each constructor makes one from the
/// other, so the pack is always the one those bytes hold.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactHistory {
    bytes: Vec<u8>,
    pack: HistoryPack,
}

impl CompactHistory {
    /// Reads a compact file's bytes.
    ///
    /// # Errors
    ///
    /// When the bytes are not a [`HistoryPack`].
    pub fn parse(bytes: Vec<u8>) -> Result<Self, serde_json::Error> {
        let pack = serde_json::from_slice(&bytes)?;
        Ok(Self { bytes, pack })
    }

    /// The file `pack` is saved as.
    fn of(pack: HistoryPack) -> Result<Self, serde_json::Error> {
        let bytes = serde_json::to_vec(&pack)?;
        Ok(Self { bytes, pack })
    }

    /// The file's bytes, which are what is written.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// What it holds.
    #[must_use]
    pub fn pack(&self) -> &HistoryPack {
        &self.pack
    }
}

/// The file a read found, as it was saved.
#[derive(Debug, Clone, PartialEq)]
pub enum SavedHistory {
    /// The compact file.
    Compact(Box<CompactHistory>),
    /// The 20-commit file.
    Rolling(RollingHistory),
}

impl SavedHistory {
    /// Which file it is.
    #[must_use]
    pub fn file(&self) -> SavedFile {
        match self {
            Self::Compact(_) => SavedFile::Compact,
            Self::Rolling(_) => SavedFile::Rolling,
        }
    }

    /// How many base commits it holds.
    #[must_use]
    pub fn entries(&self) -> usize {
        match self {
            Self::Compact(compact) => compact.pack().len(),
            Self::Rolling(history) => history.runs.len(),
        }
    }
}

/// A listed run, and why it did not contribute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Disclosure {
    /// The host's run id.
    pub run_id: String,
    /// The commit it ran at.
    pub head_sha: String,
    /// Why.
    pub reason: String,
}

/// How the read ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Resolution {
    /// A history whose provenance was proven.
    Available {
        /// Where it came from.
        selected: SelectedArtifact,
        /// The history, which is written to the output file rather than to the report.
        history: SavedHistory,
        /// How many base pushes were folded into it.
        folded: usize,
    },
    /// The whole listing was read and nothing was ever saved: a base history to begin.
    Empty {
        /// What was looked for.
        reason: String,
    },
    /// A history that could not be read, or not whole: the caller's baseline is unavailable.
    Unavailable {
        /// Why.
        reason: String,
        /// Set where more base pushes were saved than the fold limit.
        past_fold_limit: Option<PastFoldLimit>,
    },
}

impl Resolution {
    fn unavailable(reason: String) -> Self {
        Self::Unavailable {
            reason,
            past_fold_limit: None,
        }
    }
}

/// A resolution as the report writes it: the selected artifact with the file it held and
/// that file's commit count, read from the history rather than stored beside it.
#[derive(Serialize)]
struct ResolutionReport<'a> {
    #[serde(flatten)]
    status: StatusReport<'a>,
    folded: usize,
    past_fold_limit: Option<&'a PastFoldLimit>,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
enum StatusReport<'a> {
    Available { selected: SelectedReport<'a> },
    Empty { reason: &'a str },
    Unavailable { reason: &'a str },
}

#[derive(Serialize)]
struct SelectedReport<'a> {
    #[serde(flatten)]
    artifact: &'a SelectedArtifact,
    entries: usize,
    file: SavedFile,
}

impl Serialize for Resolution {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (status, folded, past_fold_limit) = match self {
            Self::Available {
                selected,
                history,
                folded,
            } => (
                StatusReport::Available {
                    selected: SelectedReport {
                        artifact: selected,
                        entries: history.entries(),
                        file: history.file(),
                    },
                },
                *folded,
                None,
            ),
            Self::Empty { reason } => (StatusReport::Empty { reason }, 0, None),
            Self::Unavailable {
                reason,
                past_fold_limit,
            } => (
                StatusReport::Unavailable { reason },
                0,
                past_fold_limit.as_ref(),
            ),
        };
        ResolutionReport {
            status,
            folded,
            past_fold_limit,
        }
        .serialize(serializer)
    }
}

/// The two report members a checkpoint is written as, each `null` with none.
fn serialize_checkpoint<S: serde::Serializer>(
    checkpoint: &Option<Checkpoint>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let checkpoint = checkpoint.as_ref();
    let mut members = serializer.serialize_struct("Checkpoint", 2)?;
    members.serialize_field("checkpoint", &checkpoint.map(|found| &found.artifact))?;
    members.serialize_field(
        "commits_after_checkpoint",
        &checkpoint.map(|found| found.commits_after),
    )?;
    members.end()
}

/// What one read did, written as JSON on standard output whichever way it ended.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HistoryReport {
    /// Always `1`.
    pub schema_version: u32,
    /// How it ended.
    #[serde(flatten)]
    pub resolution: Resolution,
    /// The checkpoint read, whichever way it ended.
    #[serde(flatten, serialize_with = "serialize_checkpoint")]
    pub checkpoint: Option<Checkpoint>,
    /// Listed runs refused or not read, with the reason.
    pub skipped: Vec<Disclosure>,
    /// Reachable base runs whose entries the history does not hold.
    pub lost: Vec<Disclosure>,
    /// Every REST request made, including one that failed.
    pub cost: QueryCost,
}

impl HistoryReport {
    fn ended(resolution: Resolution, checkpoint: Option<Checkpoint>, spent: Spent) -> Self {
        Self {
            schema_version: 1,
            resolution,
            checkpoint,
            skipped: spent.skipped,
            lost: Vec::new(),
            cost: spent.cost,
        }
    }

    fn unavailable(reason: String, spent: Spent) -> Self {
        Self::ended(Resolution::unavailable(reason), None, spent)
    }
}

/// Refuse before reading, clearing `output` as [`read_to_file`] does, so a caller that
/// could not build a [`HistoryRequest`] answers the same way a refused one does.
#[must_use]
pub fn refuse_to_file(reason: String, output: &Path) -> HistoryReport {
    let reason = clear_output(output).err().unwrap_or(reason);
    HistoryReport::unavailable(reason, Spent::default())
}

/// Read the history and write it to `output`; `output` afterwards holds this read's
/// history or does not exist, so a stale file cannot pass for this read's answer.
#[must_use]
pub fn read_to_file(request: &HistoryRequest, output: &Path) -> HistoryReport {
    if let Err(reason) = clear_output(output) {
        return HistoryReport::unavailable(reason, Spent::default());
    }
    let mut report = read(request);
    if let Resolution::Available { history, .. } = &report.resolution
        && let Err(reason) = write_output(history, output)
    {
        report.resolution = Resolution::unavailable(reason);
    }
    report
}

/// Read, validate and fold one history, without writing it anywhere.
#[must_use]
pub fn read(request: &HistoryRequest) -> HistoryReport {
    let mut spent = Spent::default();
    if request.base_ref.trim().is_empty() || request.base_ref.starts_with("refs/") {
        return HistoryReport::unavailable(USAGE_REFUSAL.into(), spent);
    }
    if !CREDENTIALS
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
    {
        return HistoryReport::unavailable(
            "no GitHub credential: set GH_TOKEN or GITHUB_TOKEN to a token with actions: read"
                .into(),
            spent,
        );
    }
    let checkout = match Checkout::open(&request.checkout, &request.base_sha) {
        Ok(checkout) => checkout,
        Err(reason) => return HistoryReport::unavailable(reason, spent),
    };
    let rolling = spent.list_for_pack(request, ROLLING_ARTIFACT, 1);
    let checkpoints = match rolling {
        Ok(listing) => match rolled::read(&mut spent, request, &checkout, &listing) {
            Standing::Served {
                resolution,
                checkpoint,
            } => return HistoryReport::ended(resolution, checkpoint, spent),
            Standing::Unread(reason) => Err(reason),
            Standing::Whole => rolled::checkpoints(&mut spent, request, &checkout, listing),
        },
        Err(reason) => Err(reason),
    };
    let compact = match checkpoints {
        Ok(checkpoints) => spent.read_compact(request, &checkout, checkpoints),
        Err(reason) => Compact::Unread(reason),
    };
    let compact = match compact {
        Compact::Found(found) => return read_after(request, &checkout, *found, spent),
        Compact::Unused(unused) => Ok(unused),
        Compact::Unread(reason) => Err(reason),
    };
    spent.rolling_from = spent.cost.rest_requests;
    let rolling_skips = spent.skipped.len();
    let runs = match spent.list_runs(request) {
        Ok(runs) => runs,
        Err(reason) => return HistoryReport::unavailable(reason, spent),
    };
    let candidates = spent.reachable(&checkout, &runs);
    let mut chosen = None;
    let mut unread = None;
    for (position, run) in candidates.iter().enumerate() {
        if spent.rolling_spent() >= MAX_REST_REQUESTS {
            for unread in &candidates[position..] {
                spent.skip(
                    unread,
                    "not read: this read's request bound was reached, and older artifacts are never walked",
                );
            }
            break;
        }
        match spent.read_candidate(request, &checkout, &runs, run) {
            Ok(found) => {
                chosen = Some(found);
                break;
            }
            Err(ReadError::Refused(reason)) => spent.skip(run, &reason),
            Err(ReadError::Unread(reason)) => {
                spent.skip(run, &reason);
                unread.get_or_insert_with(|| {
                    format!("whether base run {} saved one is unknown: {reason}", run.id)
                });
            }
        }
    }
    spent.rolling_skips = rolling_skips..spent.skipped.len();
    let Some((history, selected)) = chosen else {
        let bound = if spent.rolling_spent() >= MAX_REST_REQUESTS {
            format!(
                "this lookup's limit of {MAX_REST_REQUESTS} REST requests was reached with no valid file; "
            )
        } else {
            String::new()
        };
        let reason = format!(
            "{bound}no eligible rolling history among {} completed push run(s) of workflow {} on {}; see skipped",
            runs.len(),
            request.workflow.get(),
            request.base_ref
        );
        return match (compact, unread) {
            (Ok(compact), None) => read_from_none(request, &checkout, &reason, compact, spent),
            (Err(unknown), _) | (_, Some(unknown)) => {
                HistoryReport::unavailable(format!("{reason}; {unknown}"), spent)
            }
        };
    };
    let lost = lost_entries(&checkout, &candidates, &history);
    HistoryReport {
        schema_version: 1,
        resolution: Resolution::Available {
            selected,
            history: SavedHistory::Rolling(history),
            folded: 0,
        },
        checkpoint: None,
        skipped: spent.skipped,
        lost,
        cost: spent.cost,
    }
}

/// The checkpoint `found`, with the base pushes after it folded in.
fn read_after(
    request: &HistoryRequest,
    checkout: &Checkout<'_>,
    found: ProvenCompact,
    mut spent: Spent,
) -> HistoryReport {
    let commits = match checkout.branch(Some(&found.artifact.head_sha)) {
        Ok(commits) => commits,
        Err(reason) => return HistoryReport::unavailable(reason, spent),
    };
    let followed = updates::follow(
        &mut spent,
        request,
        checkout,
        Some(found.compact.pack()),
        &commits,
    );
    let (resolution, checkpoint) = answered(followed, Some(found), commits.len());
    HistoryReport::ended(resolution, checkpoint, spent)
}

/// What following `found`, the checkpoint read, over the `commits_after` it came to. With no
/// update folded the checkpoint is itself the answer; with neither, there is none.
fn answered(
    followed: Followed,
    found: Option<ProvenCompact>,
    commits_after: usize,
) -> (Resolution, Option<Checkpoint>) {
    let checkpoint = found.as_ref().map(|found| Checkpoint {
        artifact: found.artifact.clone(),
        commits_after,
    });
    let resolution = match (followed, found) {
        (Followed::Unused(_), Some(found)) => Resolution::Available {
            selected: SelectedArtifact {
                run_id: found.artifact.run_id.get().to_string(),
                head_sha: found.artifact.head_sha.as_str().to_owned(),
                attempt: found.attempt,
                artifact_id: found.artifact.artifact_id.get().to_string(),
            },
            history: SavedHistory::Compact(Box::new(found.compact)),
            folded: 0,
        },
        // Both callers with no checkpoint answer an unused fold themselves.
        (Followed::Unused(_), None) => {
            Resolution::unavailable("no checkpoint and no update could be used".into())
        }
        (
            Followed::Folded {
                history,
                newest,
                folded,
            },
            _,
        ) => Resolution::Available {
            selected: newest,
            history: SavedHistory::Compact(history),
            folded,
        },
        (
            Followed::Unavailable {
                reason,
                past_fold_limit,
            },
            _,
        ) => Resolution::Unavailable {
            reason,
            past_fold_limit,
        },
    };
    (resolution, checkpoint)
}

/// Every saved base push folded from no checkpoint, where the rolling lookup found nothing
/// for the reason `no_rolling`, and the compact file's came to `compact`.
fn read_from_none(
    request: &HistoryRequest,
    checkout: &Checkout<'_>,
    no_rolling: &str,
    compact: Unused,
    mut spent: Spent,
) -> HistoryReport {
    let commits: Vec<Commit> = match checkout.branch(None) {
        Ok(commits) => commits,
        Err(reason) => return HistoryReport::unavailable(reason, spent),
    };
    let resolution = match updates::follow(&mut spent, request, checkout, None, &commits) {
        Followed::Unused(updates) => match (compact, updates) {
            (Unused::Nothing, Unused::Nothing) => Resolution::Empty {
                reason: format!(
                    "no history exists yet: no base push of {} through {} has saved one",
                    request.base_ref,
                    request.base_sha.as_str()
                ),
            },
            (Unused::Refused, _) | (_, Unused::Refused) => Resolution::unavailable(format!(
                "{no_rolling}; and nothing listed as {} or {} could be used",
                request.history_artifact_name, request.artifact_name
            )),
        },
        followed => answered(followed, None, commits.len()).0,
    };
    HistoryReport::ended(resolution, None, spent)
}

/// What a listing held of this branch's, where none of it could be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unused {
    /// Nothing at all.
    Nothing,
    /// Only entries that were refused, each disclosed.
    Refused,
}

/// A compact file proven to be the one its artifact's run saved.
struct ProvenCompact {
    compact: CompactHistory,
    artifact: CheckpointArtifact,
    attempt: u64,
}

/// Where a compact file was saved, for it to be proven against.
struct SavedPack {
    artifact_id: PositiveId,
    head_sha: CommitSha,
    /// The run that saved it; `None` where no listing says, and the file's own word is taken.
    run_id: Option<PositiveId>,
}

/// How the lookup of the compact file ended.
enum Compact {
    /// The newest one, proven.
    Found(Box<ProvenCompact>),
    /// None that could be used.
    Unused(Unused),
    /// Whether there is one is unknown, for this reason.
    Unread(String),
}

/// Why a saved file was not used.
enum ReadError {
    /// What was saved is not usable, and will not be on another read.
    Refused(String),
    /// It could not be reached, so what it holds is unknown.
    Unread(String),
}

impl From<String> for ReadError {
    fn from(reason: String) -> Self {
        Self::Refused(reason)
    }
}

impl ReadError {
    fn into_reason(self) -> String {
        match self {
            Self::Refused(reason) | Self::Unread(reason) => reason,
        }
    }
}

/// The requests and refusals one read has accumulated.
#[derive(Default)]
struct Spent {
    cost: QueryCost,
    skipped: Vec<Disclosure>,
    /// The requests made before the rolling lookup began, which its bound does not count.
    rolling_from: u32,
    /// The part of `skipped` the rolling lookup disclosed.
    rolling_skips: Range<usize>,
    /// Archives downloaded before what they hold was settled, by artifact id, so that none is
    /// downloaded twice: the rolling lookup's entries are updates too, and a rolling entry
    /// that does not serve may hold a checkpoint.
    archives: HashMap<String, Rc<[u8]>>,
}

impl Spent {
    /// The requests the rolling lookup has made.
    fn rolling_spent(&self) -> u32 {
        self.cost.rest_requests - self.rolling_from
    }

    /// Withdraw what the rolling lookup disclosed of run `run_id`, that it saved no rolling
    /// file, now that its own update is folded.
    fn folded(&mut self, run_id: PositiveId) {
        let run_id = run_id.get().to_string();
        let disclosed = self.rolling_skips.clone().find(|at| {
            self.skipped
                .get(*at)
                .is_some_and(|skip| skip.run_id == run_id)
        });
        if let Some(at) = disclosed {
            self.skipped.remove(at);
            self.rolling_skips.end -= 1;
        }
    }

    fn skip_artifact(&mut self, artifact: &NamedArtifact, reason: &str) {
        self.disclose(
            artifact.run_id.clone(),
            artifact.head_sha.as_str().to_owned(),
            reason.to_owned(),
        );
    }

    fn disclose(&mut self, run_id: String, head_sha: String, reason: String) {
        self.skipped.push(Disclosure {
            run_id,
            head_sha,
            reason,
        });
    }

    /// The newest `max_pages` pages of the artifact `name`, which may hold a compact file; a
    /// failure is disclosed.
    fn list_for_pack(
        &mut self,
        request: &HistoryRequest,
        name: &str,
        max_pages: u32,
    ) -> Result<NamedArtifacts, String> {
        let listing = host_query::named_artifacts(&NamedArtifactsRequest {
            repo: request.repository.clone(),
            name: name.to_owned(),
            after: None,
            if_changed_from: None,
            max_pages,
        });
        match listing {
            Ok(listing) => {
                self.add(listing.cost.clone());
                Ok(listing)
            }
            Err(error) => {
                self.add(error.cost);
                let reason = format!(
                    "could not list the {name} artifacts, so no {PACK_FILE} was read: {}",
                    error.reason
                );
                self.disclose(String::new(), String::new(), reason.clone());
                Err(reason)
            }
        }
    }

    /// The compact file of the newest artifact whose commit the base head reaches, proven,
    /// every refusal disclosed: of `rolling`, the rolling entries holding one, and of the
    /// artifact earlier releases saved it in.
    fn read_compact(
        &mut self,
        request: &HistoryRequest,
        checkout: &Checkout<'_>,
        rolling: Vec<NamedArtifact>,
    ) -> Compact {
        let name = request.history_artifact_name.as_str();
        let mut listing = match self.list_for_pack(request, name, 1) {
            Ok(listing) => listing,
            Err(reason) => return Compact::Unread(reason),
        };
        if !rolling.is_empty() {
            listing.artifacts.extend(rolling);
            // The host lists by id, whatever an artifact's name.
            listing
                .artifacts
                .sort_by_key(|artifact| Reverse(artifact.id.parse::<PositiveId>().ok()));
        }
        let mut unused = Unused::Nothing;
        for artifact in &listing.artifacts {
            if !artifact.same_repository
                || artifact.head_branch.as_deref() != Some(request.base_ref.as_str())
            {
                continue;
            }
            unused = Unused::Refused;
            match checkout.relation_to_base(artifact.head_sha.as_str()) {
                Relation::Ancestor => {}
                Relation::Unrelated => {
                    self.skip_artifact(
                        artifact,
                        &format!(
                            "{PACK_FILE} was refused: its commit is not in the history of base head {}",
                            request.base_sha.as_str()
                        ),
                    );
                    continue;
                }
                Relation::Unknown(reason) => {
                    self.skip_artifact(
                        artifact,
                        &format!(
                            "{PACK_FILE} was refused: its commit's ancestry is unproven: {reason}"
                        ),
                    );
                    continue;
                }
            }
            let error = match self.read_pack(request, checkout, artifact) {
                Ok(found) => return Compact::Found(Box::new(found)),
                Err(error) => error,
            };
            let unread = matches!(error, ReadError::Unread(_));
            let reason = format!("{PACK_FILE} was refused: {}", error.into_reason());
            self.skip_artifact(artifact, &reason);
            return if unread {
                Compact::Unread(reason)
            } else {
                Compact::Unused(Unused::Refused)
            };
        }
        if !listing.complete {
            return Compact::Unread(format!(
                "the newest page of {} artifacts holds no {PACK_FILE} of this base head's history, and older pages were not read",
                request.history_artifact_name
            ));
        }
        Compact::Unused(unused)
    }

    fn read_pack(
        &mut self,
        request: &HistoryRequest,
        checkout: &Checkout<'_>,
        artifact: &NamedArtifact,
    ) -> Result<ProvenCompact, ReadError> {
        if artifact.expired {
            return Err(format!("artifact {} has expired", artifact.id).into());
        }
        if artifact.size_bytes > MAX_SAVED_BYTES {
            return Err(format!(
                "artifact {} is {} bytes, over the {MAX_SAVED_BYTES} byte limit",
                artifact.id, artifact.size_bytes
            )
            .into());
        }
        let run_id = artifact
            .run_id
            .parse::<PositiveId>()
            .map_err(|reason| format!("run id: {reason}"))?;
        let artifact_id = positive_artifact_id(&artifact.id)?;
        let archive = self.kept_archive(request, &artifact.id)?;
        let saved = SavedPack {
            artifact_id,
            head_sha: artifact.head_sha.clone(),
            run_id: Some(run_id),
        };
        prove_pack(request, checkout, &archive, saved)
    }

    fn add(&mut self, cost: QueryCost) {
        self.cost.graphql_points += cost.graphql_points;
        self.cost.rest_requests += cost.rest_requests;
        self.cost.requests.extend(cost.requests);
    }

    /// A failed query reports no cost of its own, yet it reached GitHub: at least this one
    /// request, and any earlier pages of a listing go uncounted (see the module docs).
    fn add_failed(&mut self, path: String) {
        self.cost.rest_requests += 1;
        self.cost.requests.push(path);
    }

    fn skip(&mut self, run: &Run, reason: &str) {
        self.skipped.push(Disclosure {
            run_id: run.id.to_string(),
            head_sha: run.head_sha.as_str().to_owned(),
            reason: reason.to_owned(),
        });
    }

    fn list_runs(&mut self, request: &HistoryRequest) -> Result<Vec<Run>, String> {
        let answer = host_query::runs(&RunsRequest {
            repo: request.repository.clone(),
            branch: request.base_ref.clone(),
            workflow: request.workflow,
            event: "push".into(),
            limit: LISTED_RUNS,
        });
        match answer {
            Ok(page) => {
                self.add(page.cost);
                Ok(page.runs)
            }
            Err(error) => {
                self.add_failed(format!(
                    "repos/{}/actions/workflows/{}/runs",
                    request.repository.as_str(),
                    request.workflow.get()
                ));
                Err(format!("could not list base runs: {error}"))
            }
        }
    }

    /// The listed runs local git proves reach the base head, nearest first; the listing's
    /// own newest-first order only breaks ties between runs of one commit.
    fn reachable(&mut self, checkout: &Checkout<'_>, runs: &[Run]) -> Vec<Run> {
        let mut reachable = Vec::new();
        for run in runs {
            let distance = match checkout.relation_to_base(run.head_sha.as_str()) {
                Relation::Ancestor => checkout.distance_to_base(run.head_sha.as_str()),
                Relation::Unrelated => Err("not reachable from the requested base head".into()),
                Relation::Unknown(reason) => Err(format!("ancestry unproven: {reason}")),
            };
            match distance {
                Ok(distance) => reachable.push((distance, run.clone())),
                Err(reason) => self.skip(run, &reason),
            }
        }
        reachable.sort_by_key(|(distance, _)| *distance);
        reachable.into_iter().map(|(_, run)| run).collect()
    }

    fn read_candidate(
        &mut self,
        request: &HistoryRequest,
        checkout: &Checkout<'_>,
        listed: &[Run],
        run: &Run,
    ) -> Result<(RollingHistory, SelectedArtifact), ReadError> {
        let (artifact_id, artifact) = self.find_artifact(request, run)?;
        if artifact.size_bytes > MAX_SAVED_BYTES {
            return Err(format!(
                "artifact {} is {} bytes, over the {MAX_SAVED_BYTES} byte limit",
                artifact.id, artifact.size_bytes
            )
            .into());
        }
        if self.rolling_spent() >= MAX_REST_REQUESTS {
            return Err(
                "not downloaded: this read's request bound was reached, and older artifacts are never walked"
                    .to_owned()
                    .into(),
            );
        }
        let archive = self.download(request, artifact_id)?;
        self.archives
            .insert(artifact.id.clone(), Rc::from(archive.as_slice()));
        let history = rolling_file(&archive)?;
        validate_provenance(request, checkout, listed, run, &history)?;
        let selected = SelectedArtifact {
            run_id: run.id.to_string(),
            head_sha: run.head_sha.as_str().to_owned(),
            attempt: run.run_attempt,
            artifact_id: artifact.id,
        };
        Ok((history, selected))
    }

    /// One attempt can leave an earlier attempt's artifact of the same name listed. Every
    /// artifact is immutable, so the newest live one stands for the run.
    fn find_artifact(
        &mut self,
        request: &HistoryRequest,
        run: &Run,
    ) -> Result<(PositiveId, HostArtifact), ReadError> {
        let run_id = run
            .id
            .to_string()
            .parse::<PositiveId>()
            .map_err(|reason| format!("run id: {reason}"))?;
        let answer = host_query::run_artifacts(&RunArtifactsRequest {
            repo: request.repository.clone(),
            run_id,
        });
        let page = match answer {
            Ok(page) => {
                self.add(page.cost.clone());
                page
            }
            Err(error) => {
                self.add_failed(format!(
                    "repos/{}/actions/runs/{}/artifacts",
                    request.repository.as_str(),
                    run.id
                ));
                return Err(ReadError::Unread(format!(
                    "could not list its artifacts: {error}"
                )));
            }
        };
        let named: Vec<_> = page
            .artifacts
            .into_iter()
            .filter(|artifact| artifact.name == request.artifact_name.as_str())
            .collect();
        if named.is_empty() {
            return Err(format!(
                "no artifact named {}: its upload failed or never ran",
                request.artifact_name
            )
            .into());
        }
        named
            .into_iter()
            .filter(|artifact| !artifact.expired)
            .filter_map(|artifact| Some((artifact.id.parse::<PositiveId>().ok()?, artifact)))
            .max_by_key(|(id, _)| *id)
            .ok_or_else(|| format!("artifact {} has expired", request.artifact_name).into())
    }

    /// The archive of the artifact the listing names `id`, downloaded at most once.
    fn archive(&mut self, request: &HistoryRequest, id: &str) -> Result<Rc<[u8]>, ReadError> {
        if let Some(archive) = self.archives.remove(id) {
            return Ok(archive);
        }
        Ok(self.download(request, positive_artifact_id(id)?)?.into())
    }

    /// [`Self::archive`], kept for a later look at the same artifact.
    fn kept_archive(&mut self, request: &HistoryRequest, id: &str) -> Result<Rc<[u8]>, ReadError> {
        let archive = self.archive(request, id)?;
        self.archives.insert(id.to_owned(), Rc::clone(&archive));
        Ok(archive)
    }

    fn download(
        &mut self,
        request: &HistoryRequest,
        artifact_id: PositiveId,
    ) -> Result<Vec<u8>, ReadError> {
        let directory = tempfile::tempdir()
            .map_err(|error| ReadError::Unread(format!("cannot prepare a download: {error}")))?;
        let output = directory.path().join("artifact.zip");
        let answer = host_query::artifact(&ArtifactRequest {
            repo: request.repository.clone(),
            artifact_id,
            output: output.clone(),
        });
        match answer {
            Ok(download) => self.add(download.cost),
            Err(error) => {
                self.add_failed(format!(
                    "repos/{}/actions/artifacts/{}/zip",
                    request.repository.as_str(),
                    artifact_id.get()
                ));
                return Err(ReadError::Unread(format!(
                    "could not download its artifact: {error}"
                )));
            }
        }
        fs::read(&output)
            .map_err(|error| ReadError::Unread(format!("cannot read the download: {error}")))
    }
}

/// The compact file `archive` holds, proven to be the one saved as `saved`.
fn prove_pack(
    request: &HistoryRequest,
    checkout: &Checkout<'_>,
    archive: &[u8],
    saved: SavedPack,
) -> Result<ProvenCompact, ReadError> {
    let compact = CompactHistory::parse(member(archive, PACK_FILE)?)
        .map_err(|error| format!("it is not a compact history: {error}"))?;
    let pack = compact.pack();
    if pack.repository() != request.repository.as_str() || pack.base_ref() != request.base_ref {
        return Err(format!(
            "it names {} on {}, not the requested {} on {}",
            pack.repository(),
            pack.base_ref(),
            request.repository.as_str(),
            request.base_ref
        )
        .into());
    }
    let newest = pack
        .run(pack.len().saturating_sub(1))
        .ok_or_else(|| "it holds no runs".to_owned())?;
    let run_id = match saved.run_id {
        Some(run_id) => run_id,
        None => newest
            .run
            .run_id
            .parse::<PositiveId>()
            .map_err(|reason| format!("run id: {reason}"))?,
    };
    let commits: Vec<String> = pack
        .commits()
        .into_iter()
        .map(|commit| commit.sha)
        .collect();
    if newest.run.head_sha != saved.head_sha.as_str()
        || newest.run.run_id != run_id.get().to_string()
        || commits.last().map(String::as_str) != Some(saved.head_sha.as_str())
    {
        return Err(format!(
            "it ends at run {} of {}, not this artifact's run {} of {}",
            newest.run.run_id,
            newest.run.head_sha,
            run_id.get(),
            saved.head_sha.as_str()
        )
        .into());
    }
    if let Some(sha) = commits.iter().find(|sha| sha.parse::<CommitSha>().is_err()) {
        return Err(format!("it names {sha:?}, which is not a commit").into());
    }
    checkout.in_order(&commits).map_err(|out_of_order| {
        format!(
            "its commit {out_of_order} is not an ancestor of the next, so it is not in this branch's order"
        )
    })?;
    Ok(ProvenCompact {
        attempt: u64::from(newest.run.attempt),
        compact,
        artifact: CheckpointArtifact {
            run_id,
            head_sha: saved.head_sha,
            artifact_id: saved.artifact_id,
        },
    })
}

fn positive_artifact_id(id: &str) -> Result<PositiveId, String> {
    id.parse()
        .map_err(|reason| format!("artifact id: {reason}"))
}

/// The one member `name` of an artifact, read without extracting anything.
fn member(archive: &[u8], name: &str) -> Result<Vec<u8>, String> {
    optional_member(archive, name)?.ok_or_else(|| format!("artifact has no {name}"))
}

/// [`member`], `None` where the archive holds none of that name.
fn optional_member(archive: &[u8], name: &str) -> Result<Option<Vec<u8>>, String> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(archive))
        .map_err(|error| format!("artifact is not a readable archive: {error}"))?;
    let member = match archive.by_name(name) {
        Ok(member) => member,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(error) => return Err(format!("cannot read {name}: {error}")),
    };
    let mut bytes = Vec::new();
    member
        .take(MAX_SAVED_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {name}: {error}"))?;
    if bytes.len() as u64 > MAX_SAVED_BYTES {
        return Err(format!("{name} is over the {MAX_SAVED_BYTES} byte limit"));
    }
    Ok(Some(bytes))
}

/// The rolling file of a base job's artifact.
fn rolling_file(archive: &[u8]) -> Result<RollingHistory, String> {
    serde_json::from_slice(&member(archive, ROLLING_HISTORY_FILE)?)
        .map_err(|error| format!("{ROLLING_HISTORY_FILE} is not a rolling history: {error}"))
}

fn validate_provenance(
    request: &HistoryRequest,
    checkout: &Checkout<'_>,
    listed: &[Run],
    run: &Run,
    history: &RollingHistory,
) -> Result<(), String> {
    validate_history(history)
        .map_err(|reason| format!("{ROLLING_HISTORY_FILE} is invalid: {reason}"))?;
    if history.repository != request.repository.as_str() || history.base_ref != request.base_ref {
        return Err(format!(
            "{ROLLING_HISTORY_FILE} names {} on {}, not the requested {} on {}",
            history.repository,
            history.base_ref,
            request.repository.as_str(),
            request.base_ref
        ));
    }
    let newest = history
        .runs
        .last()
        .ok_or_else(|| format!("{ROLLING_HISTORY_FILE} holds no runs"))?;
    if newest.head_sha != run.head_sha.as_str()
        || newest.run_id != run.id.to_string()
        || u64::from(newest.attempt) != run.run_attempt
    {
        return Err(format!(
            "{ROLLING_HISTORY_FILE} ends at run {} attempt {} of {}, not this run's latest attempt {}",
            newest.run_id, newest.attempt, newest.head_sha, run.run_attempt
        ));
    }
    for (position, entry) in history.runs.iter().enumerate() {
        entry
            .head_sha
            .parse::<CommitSha>()
            .map_err(|reason| format!("embedded head_sha: {reason}"))?;
        let host_disagrees = listed.iter().any(|known| {
            known.id.to_string() == entry.run_id
                && (known.head_sha.as_str() != entry.head_sha
                    || u64::from(entry.attempt) > known.run_attempt)
        });
        if host_disagrees {
            return Err(format!(
                "embedded run {} attempt {} of {} contradicts the host's record of that run",
                entry.run_id, entry.attempt, entry.head_sha
            ));
        }
        let next = history.runs.get(position + 1);
        let descendant = next.map_or(run.head_sha.as_str(), |next| next.head_sha.as_str());
        if !matches!(
            checkout.relation(&entry.head_sha, descendant),
            Relation::Ancestor
        ) {
            return Err(format!(
                "embedded commit {} is not an ancestor of {descendant}, so the file is not in ancestry order on this branch",
                entry.head_sha
            ));
        }
    }
    Ok(())
}

/// Reachable base runs the history does not reflect. A commit older than a full file's
/// oldest entry was trimmed by the contract rather than lost.
fn lost_entries(
    checkout: &Checkout<'_>,
    reachable: &[Run],
    history: &RollingHistory,
) -> Vec<Disclosure> {
    let oldest = history
        .runs
        .first()
        .filter(|_| history.runs.len() == MAX_ROLLING_RUNS)
        .map(|run| run.head_sha.as_str());
    reachable
        .iter()
        .filter_map(|run| {
            let head = run.head_sha.as_str();
            let reason = match history.runs.iter().find(|entry| entry.head_sha == head) {
                Some(entry) if u64::from(entry.attempt) >= run.run_attempt => return None,
                Some(entry) => format!(
                    "the history holds attempt {} of this commit; attempt {} did not reach it",
                    entry.attempt, run.run_attempt
                ),
                None => {
                    if oldest.is_some_and(|oldest| {
                        matches!(checkout.relation(head, oldest), Relation::Ancestor)
                    }) {
                        return None;
                    }
                    "this base commit's entry is not in the selected history".to_owned()
                }
            };
            Some(Disclosure {
                run_id: run.id.to_string(),
                head_sha: head.to_owned(),
                reason,
            })
        })
        .collect()
}

fn clear_output(output: &Path) -> Result<(), String> {
    let parent = output_parent(output);
    if !parent.is_dir() {
        return Err(format!(
            "--output directory {} does not exist; create it and retry",
            parent.display()
        ));
    }
    match fs::remove_file(output) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "cannot replace {}: {error}; choose a writable --output file",
            output.display()
        )),
    }
}

fn write_output(history: &SavedHistory, output: &Path) -> Result<(), String> {
    let failed = |error: &dyn std::fmt::Display| {
        format!(
            "cannot write {}: {error}; choose a writable --output file",
            output.display()
        )
    };
    let mut file =
        tempfile::NamedTempFile::new_in(output_parent(output)).map_err(|error| failed(&error))?;
    match history {
        SavedHistory::Compact(compact) => file.write_all(compact.bytes()),
        SavedHistory::Rolling(history) => {
            file.write_all(&serde_json::to_vec(history).map_err(|error| failed(&error))?)
        }
    }
    .map_err(|error| failed(&error))?;
    file.persist(output).map_err(|error| failed(&error))?;
    Ok(())
}

fn output_parent(output: &Path) -> &Path {
    output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}
