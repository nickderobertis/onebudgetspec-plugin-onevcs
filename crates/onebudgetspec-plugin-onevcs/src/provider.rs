//! onebudgetspec's history provider over onevcs: [`OnevcsProvider`] implements
//! `onebudgetspec_core::history::provider::Provider`, and [`answer`] speaks the same thing
//! as the provider protocol, one JSON request in and one JSON answer out, which the
//! `onebudgetspec-provider` binary reads on stdin and writes on stdout.
//!
//! - `entries` is `onevcs::host_query::named_artifacts`, in the host's own listing order,
//!   which follows the artifact id and not always its creation time: nothing here sorts or
//!   stops by time. `revision` is handed to the host and back unread, so a look when
//!   nothing is new is one conditional request the host does not charge. An artifact a
//!   fork's run uploaded is left out, whatever its branch is called. `newest` reads only the
//!   pages that many entries fill, and says `complete: false` when it left any out.
//! - `entry` downloads one artifact and writes its JSON files into the directory asked,
//!   refusing an archive or member over [`MAX_SAVED_BYTES`] and any member whose name is
//!   not a plain file name.
//! - `commits` is `onevcs::host_query::commits`, or, when a directory is given,
//!   `onevcs::history::commit_facts` from that checkout, with no host request.
//! - `workspace` is answered from onevcs's reads of the checkout.
//!
//! Every cost is onevcs's own count of the requests sent and of those the host charged.
use std::fs;
use std::io::Read;
use std::num::NonZeroU32;
use std::path::Path;

use chrono::{DateTime, Utc};
use onebudgetspec_core::history::Commit;
use onebudgetspec_core::history::provider::{
    CommitListing, CommitsQuery, Cost, Downloaded, EntriesQuery, ListedCommit, ListedEntry,
    Listing, Provider, ProviderError, Workspace,
};
use onevcs::Sha;
use onevcs::host_query::{
    self, ArtifactRequest, CommitFacts, CommitSha, CommitsRequest, NamedArtifact,
    NamedArtifactsRequest, PositiveId, QueryCost, RepositorySlug, Timestamp,
};
use serde::Deserialize;
use serde_json::Value;

/// The largest archive, and the largest member of one, an entry reads: what onebudgetspec
/// reads one saved file up to.
pub const MAX_SAVED_BYTES: u64 = 64 * 1024 * 1024;
/// The most pages of 100 artifacts one listing reads. A listing it cuts short says so
/// (`complete: false`), and the next look asks again from the newest key held.
pub(crate) const ENTRY_PAGES: u32 = 50;
/// The most pages of 100 commits one listing of a branch reads, as for [`ENTRY_PAGES`].
const COMMIT_PAGES: u32 = 20;
/// The artifacts onevcs asks the host for on each page of a listing.
const PAGE_ENTRIES: u32 = 100;

/// The provider that reaches version control and its host through onevcs alone.
#[derive(Debug, Clone, Copy, Default)]
pub struct OnevcsProvider;

impl Provider for OnevcsProvider {
    fn workspace(&self, directory: &Path) -> Result<Workspace, ProviderError> {
        crate::checkout::workspace(directory).map_err(ProviderError::new)
    }

    fn entries(&self, query: &EntriesQuery) -> Result<Listing, ProviderError> {
        let repo = slug(&query.repository)?;
        let after = query
            .after
            .as_deref()
            .map(|key| artifact_id(key, &query.repository))
            .transpose()?;
        let listed = host_query::named_artifacts(&NamedArtifactsRequest {
            repo,
            name: query.artifact.clone(),
            after,
            if_changed_from: query.revision.clone(),
            max_pages: query.newest.map_or(ENTRY_PAGES, |newest| {
                newest.get().div_ceil(PAGE_ENTRIES).min(ENTRY_PAGES)
            }),
        })
        .map_err(|error| {
            refused(&format!(
                "could not list the {} artifacts of {}",
                query.artifact, query.repository
            ))(error.reason)
        })?;
        let cost = cost(&listed.cost, listed.charged);
        if listed.newest_page_unchanged {
            return Ok(Listing::unchanged(listed.revision, cost));
        }
        let mut entries = listed
            .artifacts
            .iter()
            .filter_map(entry_of)
            .collect::<Result<Vec<_>, _>>()?;
        let most = query.newest.map_or(usize::MAX, |newest| {
            usize::try_from(newest.get()).unwrap_or(usize::MAX)
        });
        let complete = listed.complete && entries.len() <= most;
        entries.truncate(most);
        Ok(Listing::new(entries, complete, listed.revision, cost))
    }

    fn entry(
        &self,
        repository: &str,
        key: &str,
        output: &Path,
    ) -> Result<Downloaded, ProviderError> {
        let repo = slug(repository)?;
        let artifact_id = artifact_id(key, repository)?;
        let what = format!("entry {key} of {repository}");
        // Untested: only a system temporary directory that cannot be written fails here, and
        // no journey can arrange that without `gh` failing first; the reason names it.
        let scratch = tempfile::tempdir().map_err(|error| {
            ProviderError::new(format!("{what}: no scratch directory: {error}"))
        })?;
        let archive = scratch.path().join("entry.zip");
        let downloaded = host_query::artifact(&ArtifactRequest {
            repo,
            artifact_id,
            output: archive.clone(),
        })
        .map_err(|error| refused(&format!("could not download {what}"))(error.reason))?;
        let cost = cost(&downloaded.cost, downloaded.cost.rest_requests);
        let files = extract_json(&archive, output)
            .map_err(|reason| ProviderError::new(format!("{what} was refused: {reason}")))?;
        Ok(Downloaded::new(files, cost))
    }

    fn commits(&self, query: &CommitsQuery) -> Result<CommitListing, ProviderError> {
        let since = query
            .since
            .map(|since| {
                since
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                    .parse::<Timestamp>()
                    .map_err(ProviderError::new)
            })
            .transpose()?;
        let after = query
            .after
            .as_deref()
            .map(|sha| {
                sha.parse::<CommitSha>().map_err(|reason| {
                    ProviderError::new(format!("after {sha:?} is not a commit: {reason}"))
                })
            })
            .transpose()?;
        if let Some(directory) = &query.directory {
            let commits = crate::checkout::commits(
                directory,
                &query.base_ref,
                after.as_ref(),
                since.as_ref(),
            )
            .map_err(ProviderError::new)?;
            return Ok(CommitListing::new(commits, true, Cost::default()));
        }
        let listed = host_query::commits(&CommitsRequest {
            repo: slug(&query.repository)?,
            branch: query.base_ref.clone(),
            after,
            since,
            max_pages: COMMIT_PAGES,
        })
        .map_err(|error| {
            refused(&format!(
                "could not list the commits of {} on {}",
                query.repository, query.base_ref
            ))(error.reason)
        })?;
        let commits = listed
            .commits
            .iter()
            .map(listed_commit)
            .collect::<Result<_, _>>()?;
        Ok(CommitListing::new(
            commits,
            listed.complete,
            cost(&listed.cost, listed.cost.rest_requests),
        ))
    }
}

fn refused(what: &str) -> impl Fn(String) -> ProviderError + '_ {
    move |reason| ProviderError::new(format!("{what}: {reason}"))
}

/// The host onevcs asks repositories of, as a repository named with its host spells it.
pub(crate) const HOST: &str = "github.com";

/// A repository as onevcs asks about it: `OWNER/NAME`, or that on [`HOST`] as onebudgetspec
/// names a repository, `github.com/OWNER/NAME`.
fn slug(repository: &str) -> Result<RepositorySlug, ProviderError> {
    let named = repository
        .strip_prefix(HOST)
        .and_then(|rest| rest.strip_prefix('/'))
        .unwrap_or(repository);
    named.parse::<RepositorySlug>().map_err(|reason| {
        ProviderError::new(format!(
            "{repository:?} is not a repository onevcs can ask about, OWNER/NAME or {HOST}/OWNER/NAME: {reason}"
        ))
    })
}

fn artifact_id(key: &str, repository: &str) -> Result<PositiveId, ProviderError> {
    key.parse::<PositiveId>().map_err(|reason| {
        ProviderError::new(format!(
            "{key:?} is not an artifact of {repository}: {reason}"
        ))
    })
}

/// What a query cost: every request onevcs sent, and of those, the ones it counted charged.
fn cost(sent: &QueryCost, charged: u32) -> Cost {
    Cost::new(sent.rest_requests, charged.min(sent.rest_requests)).unwrap_or_default()
}

/// A host's time as onebudgetspec holds one. Its failure is untested: onevcs has already
/// read the same text as RFC 3339, so only a time chrono cannot hold reaches it, and
/// standing one in would need a host answer onevcs refuses first.
fn time(timestamp: &Timestamp) -> Result<DateTime<Utc>, ProviderError> {
    DateTime::parse_from_rfc3339(timestamp.as_str())
        .map(|time| time.with_timezone(&Utc))
        .map_err(|error| {
            ProviderError::new(format!(
                "the host named a time {:?} that is not RFC 3339: {error}",
                timestamp.as_str()
            ))
        })
}

/// An artifact as an entry, or `None` for one a fork's run uploaded or one whose run names
/// no branch, which no history can place.
pub(crate) fn entry_of(artifact: &NamedArtifact) -> Option<Result<ListedEntry, ProviderError>> {
    if !artifact.same_repository {
        return None;
    }
    let branch = artifact
        .head_branch
        .as_deref()
        .filter(|branch| !branch.trim().is_empty())?;
    Some((|| {
        let mut entry = ListedEntry::new(
            artifact.id.clone(),
            branch,
            artifact.head_sha.as_str(),
            time(&artifact.created_at)?,
        );
        entry.expires_at = artifact.expires_at.as_ref().map(time).transpose()?;
        entry.expired = artifact.expired;
        Ok(entry)
    })())
}

pub(crate) fn listed_commit(facts: &CommitFacts) -> Result<ListedCommit, ProviderError> {
    let mut commit = Commit::new(
        facts.sha.as_str(),
        facts.summary.clone(),
        facts.author.clone(),
        time(&facts.committed_at)?,
    );
    commit.url = facts.url.clone();
    Ok(ListedCommit::new(
        commit,
        facts
            .parents
            .iter()
            .map(|parent| parent.as_str().to_owned())
            .collect(),
    ))
}

/// Write the JSON members of the archive at `archive` into `output`, refusing the whole
/// archive when it, or any member, is over [`MAX_SAVED_BYTES`], or when any member's name
/// is not a plain file name; the names written.
pub(crate) fn extract_json(archive: &Path, output: &Path) -> Result<Vec<String>, String> {
    let size = fs::metadata(archive)
        .map_err(|error| format!("the download cannot be read: {error}"))?
        .len();
    if size > MAX_SAVED_BYTES {
        return Err(format!(
            "its archive is {size} bytes, over the {MAX_SAVED_BYTES} byte limit"
        ));
    }
    let file =
        fs::File::open(archive).map_err(|error| format!("the download cannot be read: {error}"))?;
    let mut zip = zip::ZipArchive::new(file)
        .map_err(|error| format!("it is not a readable archive: {error}"))?;
    let names = zip
        .file_names()
        .map(|name| {
            name.map(std::borrow::Cow::into_owned)
                .map_err(|error| format!("a member's name cannot be read: {error}"))
        })
        .collect::<Result<Vec<String>, _>>()?;
    if let Some(name) = names.iter().find(|name| !plain(name)) {
        return Err(format!(
            "its member {name:?} is not a plain file name, so nothing of it is written"
        ));
    }
    let mut members = Vec::new();
    for name in names.iter().filter(|name| name.ends_with(".json")) {
        let member = zip
            .by_name(name)
            .map_err(|error| format!("its member {name} cannot be read: {error}"))?;
        let mut bytes = Vec::new();
        member
            .take(MAX_SAVED_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("its member {name} cannot be read: {error}"))?;
        if bytes.len() as u64 > MAX_SAVED_BYTES {
            return Err(format!(
                "its member {name} is over the {MAX_SAVED_BYTES} byte limit"
            ));
        }
        members.push((name.clone(), bytes));
    }
    for (name, bytes) in &members {
        fs::write(output.join(name), bytes)
            .map_err(|error| format!("{name} cannot be written: {error}"))?;
    }
    Ok(members.into_iter().map(|(name, _)| name).collect())
}

/// A name that is one file's and nothing else: not empty, no separator of any platform, no
/// `.` or `..`, and no character a file name cannot hold.
fn plain(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name
            .chars()
            .any(|letter| matches!(letter, '/' | '\\' | ':') || letter.is_control())
}

// llmlint: ignore-block[invalid_states_unrepresentable] These are the provider protocol's own members as onebudgetspec writes them, strings it names repositories, branches, keys, commits and paths with; each is checked where it is used (a repository and key as onevcs's types, a commit as a `CommitSha`), and refused naming it.
// llmlint: ignore-block[code_lands_in_the_domain_that_owns_it] onebudgetspec-core 0.3.4 declares only the asking side of this protocol: its request type is private and serialize-only and its `Cost` deserialize-only, so a provider program has no core type to read a request into or write a cost with and must name those members itself (a commit is written as core's own `Commit`); the provider journeys drive the released core CLI against this binary, which refuses any request or answer the two disagree on.
/// One request of the provider protocol, as onebudgetspec sends it. Core declares the
/// protocol and keeps its own request type private, so this names its members; the
/// provider journeys hold the two together, as the released core CLI refuses any answer
/// its own types do not read.
#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Workspace {
        directory: String,
    },
    Entries {
        repository: String,
        artifact: String,
        #[serde(default)]
        after: Option<String>,
        #[serde(default)]
        revision: Option<String>,
        #[serde(default)]
        newest: Option<NonZeroU32>,
    },
    Entry {
        repository: String,
        key: String,
        output: String,
    },
    Commits {
        repository: String,
        base_ref: String,
        #[serde(default)]
        after: Option<String>,
        #[serde(default)]
        since: Option<DateTime<Utc>>,
        #[serde(default)]
        directory: Option<String>,
    },
}

// llmlint: ignore-end[invalid_states_unrepresentable]

/// `cost` as the protocol writes one: core's `Cost` is read but not written, so its two
/// counts are written here under the names core reads them by.
fn cost_answer(cost: Cost) -> Value {
    serde_json::json!({ "requests": cost.requests(), "charged": cost.charged() })
}

/// `listed` as the protocol writes a commit: core's own `Commit` as it serializes, with
/// the commit's parents beside it.
fn commit_answer(listed: &ListedCommit) -> Result<Value, ProviderError> {
    let mut commit = serde_json::to_value(&listed.commit).map_err(|error| {
        ProviderError::new(format!(
            "the commit {} cannot be written: {error}",
            listed.commit.sha
        ))
    })?;
    if let Value::Object(members) = &mut commit {
        members.insert("parents".into(), serde_json::json!(listed.parents));
    }
    Ok(commit)
}

// llmlint: ignore-end[code_lands_in_the_domain_that_owns_it]

/// Answer one protocol request with `provider`: the JSON answer, or why there is none.
///
/// # Errors
/// When the request is not one of the protocol's, or the provider cannot answer it.
pub fn answer(provider: &impl Provider, request: &[u8]) -> Result<Value, ProviderError> {
    let request: Request = serde_json::from_slice(request)
        .map_err(|error| ProviderError::new(format!("not a provider protocol request: {error}")))?;
    let answer = match request {
        Request::Workspace { directory } => {
            let workspace = provider.workspace(Path::new(&directory))?;
            serde_json::json!({
                "repository": workspace.repository,
                "head_sha": workspace.head_sha,
                "head_ref": workspace.head_ref,
                "clean": workspace.clean,
            })
        }
        Request::Entries {
            repository,
            artifact,
            after,
            revision,
            newest,
        } => {
            let mut query = EntriesQuery::new(repository, artifact);
            query.after = after;
            query.revision = revision;
            query.newest = newest;
            let listing = provider.entries(&query)?;
            serde_json::json!({
                "entries": listing.entries,
                "complete": listing.complete,
                "revision": listing.revision,
                "unchanged": listing.unchanged,
                "cost": cost_answer(listing.cost),
            })
        }
        Request::Entry {
            repository,
            key,
            output,
        } => {
            let downloaded = provider.entry(&repository, &key, Path::new(&output))?;
            serde_json::json!({
                "files": downloaded.files,
                "cost": cost_answer(downloaded.cost),
            })
        }
        Request::Commits {
            repository,
            base_ref,
            after,
            since,
            directory,
        } => {
            let mut query = CommitsQuery::new(repository, base_ref);
            query.after = after;
            query.since = since;
            query.directory = directory.map(Into::into);
            let listing = provider.commits(&query)?;
            let commits = listing
                .commits
                .iter()
                .map(commit_answer)
                .collect::<Result<Vec<_>, _>>()?;
            serde_json::json!({
                "commits": commits,
                "complete": listing.complete,
                "cost": cost_answer(listing.cost),
            })
        }
    };
    Ok(answer)
}

/// The commit `sha` names, for a checkout read.
pub(crate) fn sha(name: &str) -> Sha {
    Sha(name.to_owned())
}
