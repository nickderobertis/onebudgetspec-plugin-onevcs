//! The base pushes after a checkpoint: which results entries they are, and the compact file
//! they fold to.
//!
//! The host lists artifacts by id, which is not their order of creation, so an entry older
//! than the checkpoint says nothing about the pages after it. The listing is read until every
//! base commit after the checkpoint has its update, or to its end; one that stops before
//! either is never folded, because the updates it holds may not be all there are.
use std::collections::{HashMap, HashSet};

use onebudgetspec_core::history::provider::ListedEntry;
use onebudgetspec_core::history::{
    Commit, FILLED_SCHEMA_VERSION, HistoryPack, HistoryUpdate, PastFoldLimit, RUN_FILE,
    UPDATE_FILE, Update, fold, updates_after,
};
use onebudgetspec_core::measured::MeasuredRun;
use onevcs::host_query::{self, CommitSha, NamedArtifact, NamedArtifactsRequest, PositiveId};

use super::{
    CompactHistory, FoldLimit, HistoryRequest, MAX_SAVED_BYTES, ReadError, SelectedArtifact, Spent,
    Unused, member, optional_member, positive_artifact_id,
};
use crate::ancestry::Checkout;
use crate::provider::{ENTRY_PAGES, entry_of};

/// The pages asked for in turn. onevcs reads a listing from its newest page every time, so
/// asking one page further each time would read the first ones over and over.
const PAGES: [u32; 3] = [1, 5, ENTRY_PAGES];

/// What following a checkpoint, or none, came to.
pub(super) enum Followed {
    /// No update was folded: none was listed, or every one was refused.
    Unused(Unused),
    /// The file the newest folded push would have saved.
    Folded {
        history: Box<CompactHistory>,
        /// The newest folded update.
        newest: SelectedArtifact,
        folded: usize,
    },
    /// Not every update could be read, or there are more than the fold limit.
    Unavailable {
        reason: String,
        past_fold_limit: Option<PastFoldLimit>,
    },
}

impl Followed {
    fn unavailable(reason: String) -> Self {
        Self::Unavailable {
            reason,
            past_fold_limit: None,
        }
    }
}

/// The results entries of a listing that are this read's to fold, and those refused.
struct Sorted<'l> {
    eligible: Vec<&'l NamedArtifact>,
    refused: Vec<(&'l NamedArtifact, String)>,
}

/// One base push's update, and the entry it was read from.
pub(super) struct Push {
    pub(super) run_id: PositiveId,
    pub(super) head_sha: CommitSha,
    pub(super) artifact_id: PositiveId,
    pub(super) update: Update,
}

/// Fold the updates of `commits`, the base commits after `checkpoint` oldest first, onto it;
/// with no checkpoint, `commits` is the whole branch.
pub(super) fn follow(
    spent: &mut Spent,
    request: &HistoryRequest,
    checkout: &Checkout<'_>,
    checkpoint: Option<&HistoryPack>,
    commits: &[Commit],
) -> Followed {
    if commits.is_empty() {
        return Followed::Unused(Unused::Nothing);
    }
    // No journey fails this one: git has just listed `commits` up to the same head, so only a
    // stand-in git, which these tests never use, could. The branch listing's failure has one.
    let ancestors = match checkout.ancestors() {
        Ok(ancestors) => ancestors,
        Err(reason) => return Followed::unavailable(reason),
    };
    let at = checkpoint.and_then(|pack| pack.commits().pop());
    let mut listing = None;
    for max_pages in PAGES {
        let answer = host_query::named_artifacts(&NamedArtifactsRequest {
            repo: request.repository.clone(),
            name: request.artifact_name.as_str().to_owned(),
            after: None,
            if_changed_from: None,
            max_pages,
        });
        let read = match answer {
            Ok(read) => read,
            Err(error) => {
                spent.add(error.cost);
                return Followed::unavailable(format!(
                    "could not list the {} artifacts: {}",
                    request.artifact_name, error.reason
                ));
            }
        };
        spent.add(read.cost.clone());
        let done = read.complete
            || checkpoint.is_some()
                && covers(
                    &sorted(request, &read.artifacts, commits, &ancestors),
                    commits,
                );
        listing = Some((read, done));
        if done {
            break;
        }
    }
    // `PAGES` is never empty, so there is always a last listing.
    let Some((listing, done)) = listing else {
        return Followed::Unused(Unused::Nothing);
    };
    let Sorted { eligible, refused } = sorted(request, &listing.artifacts, commits, &ancestors);
    let mut unused = Unused::Nothing;
    for (artifact, reason) in &refused {
        unused = Unused::Refused;
        spent.skip_artifact(artifact, reason);
    }
    if !done {
        let after = at.as_ref().map_or_else(
            || "and there is no checkpoint".to_owned(),
            |commit| {
                format!(
                    "before every base commit after the newest checkpoint, {}, had its update",
                    commit.sha
                )
            },
        );
        return Followed::unavailable(format!(
            "the listing of {} artifacts is incomplete: it stopped after {ENTRY_PAGES} pages, {after}, so none is folded",
            request.artifact_name
        ));
    }

    // No journey fails this one: onevcs refuses a listing whose times are not RFC 3339, and a
    // failed listing has its own.
    let chosen = match chosen(checkpoint, &eligible, commits) {
        Ok(chosen) => chosen,
        Err(reason) => return Followed::unavailable(reason),
    };
    if let Some(past) = past_limit(request.fold_limit, chosen.len(), commits.len(), at) {
        return past;
    }

    let mut updates = Vec::with_capacity(chosen.len());
    for artifact in chosen {
        match read_update(spent, request, artifact) {
            Ok(push) => updates.push(push),
            Err(ReadError::Refused(reason)) => {
                unused = Unused::Refused;
                spent.skip_artifact(artifact, &not_folded(&reason));
            }
            Err(ReadError::Unread(reason)) => {
                return Followed::unavailable(format!(
                    "the update of base commit {}, artifact {}, was not read, so none is folded: {reason}",
                    artifact.head_sha.as_str(),
                    artifact.id
                ));
            }
        }
    }
    if updates.is_empty() {
        return Followed::Unused(unused);
    }
    let branch = match checkpoint {
        None => commits.to_vec(),
        Some(_) => match checkout.branch(None) {
            Ok(branch) => branch,
            Err(reason) => return Followed::unavailable(reason),
        },
    };
    match folded(spent, checkpoint, &updates, &branch) {
        Followed::Unused(Unused::Nothing) => Followed::Unused(unused),
        followed => followed,
    }
}

/// The answer where `count` updates over `commits` base commits after the checkpoint, whose
/// newest commit is `at`, are more than `fold_limit` allows; `None` where they are not.
pub(super) fn past_limit(
    fold_limit: FoldLimit,
    count: usize,
    commits: usize,
    at: Option<Commit>,
) -> Option<Followed> {
    let FoldLimit::AtMost(limit) = fold_limit else {
        return None;
    };
    if count <= limit.get() as usize {
        return None;
    }
    let follow = at.as_ref().map_or_else(
        || format!("{count} base commits have saved results and there is no checkpoint"),
        |commit| {
            format!(
                "{commits} base commits follow the newest checkpoint, {}, and {count} of them saved results",
                commit.sha
            )
        },
    );
    Some(Followed::Unavailable {
        reason: format!(
            "{follow}, more than the {limit} this read folds; the next base push writes a checkpoint"
        ),
        past_fold_limit: Some(PastFoldLimit::new(count, limit.get() as usize, at)),
    })
}

/// Disclose the entries of `artifacts` that are no push of this base head's history: a fork's,
/// another branch's at one of `commits`, or of a commit it no longer or does not yet hold.
pub(super) fn disclose_outside(
    spent: &mut Spent,
    request: &HistoryRequest,
    artifacts: &[NamedArtifact],
    commits: &[Commit],
    ancestors: &HashSet<String>,
) {
    for (artifact, reason) in sorted(request, artifacts, commits, ancestors).refused {
        let on_base = artifact.head_branch.as_deref() == Some(request.base_ref.as_str());
        if !artifact.same_repository || !on_base || !ancestors.contains(artifact.head_sha.as_str())
        {
            spent.skip_artifact(artifact, &reason);
        }
    }
}

/// `updates` folded one at a time, so that one whose runs core refuses is refused alone.
pub(super) fn folded(
    spent: &mut Spent,
    checkpoint: Option<&HistoryPack>,
    pushes: &[Push],
    branch: &[Commit],
) -> Followed {
    let mut unused = Unused::Nothing;
    let mut pack: Option<HistoryPack> = None;
    let mut newest = None;
    let mut count = 0;
    for push in pushes {
        let onto = pack.as_ref().or(checkpoint);
        match fold(onto, std::slice::from_ref(&push.update), branch) {
            Ok(folded) => {
                pack = Some(folded.packed.history);
                count += folded.folded;
                spent.folded(push.run_id);
                newest = Some(SelectedArtifact {
                    run_id: push.run_id.get().to_string(),
                    head_sha: push.head_sha.as_str().to_owned(),
                    attempt: u64::from(push.update.run.run.attempt),
                    artifact_id: push.artifact_id.get().to_string(),
                });
            }
            Err(error) => {
                unused = Unused::Refused;
                let reason = not_folded(&error.reason);
                spent.disclose(
                    push.run_id.get().to_string(),
                    push.head_sha.as_str().to_owned(),
                    reason,
                );
            }
        }
    }
    let (Some(pack), Some(newest)) = (pack, newest) else {
        return Followed::Unused(unused);
    };
    match CompactHistory::of(pack) {
        Ok(history) => Followed::Folded {
            history: Box::new(history),
            newest,
            folded: count,
        },
        // No journey fails this one: core just made the pack, and no input leaves it
        // unwritable.
        Err(error) => {
            Followed::unavailable(format!("the folded history cannot be written: {error}"))
        }
    }
}

pub(super) fn not_folded(reason: &str) -> String {
    format!("{RUN_FILE} was not folded: {reason}")
}

/// Sort a listing by what the host and the checkout say of each entry. A pull request's own
/// entry, of another branch and at a commit the base branch does not hold, is no update of
/// it and is passed over in silence, as is a base push the checkpoint already holds.
fn sorted<'l>(
    request: &HistoryRequest,
    artifacts: &'l [NamedArtifact],
    commits: &[Commit],
    ancestors: &HashSet<String>,
) -> Sorted<'l> {
    let after: HashSet<&str> = commits.iter().map(|commit| commit.sha.as_str()).collect();
    let mut sorted = Sorted {
        eligible: Vec::new(),
        refused: Vec::new(),
    };
    for artifact in artifacts {
        let head = artifact.head_sha.as_str();
        let on_base = artifact.head_branch.as_deref() == Some(request.base_ref.as_str());
        let wanted = after.contains(head);
        let reason = if !on_base && !wanted {
            continue;
        } else if !artifact.same_repository {
            "its run is a fork's".to_owned()
        } else if !on_base {
            "its run is of another branch".to_owned()
        } else if !ancestors.contains(head) {
            format!(
                "its commit is not in the history of base head {}",
                request.base_sha.as_str()
            )
        } else if !wanted {
            continue;
        } else if artifact.expired {
            "its artifact has expired".to_owned()
        } else if artifact.size_bytes > MAX_SAVED_BYTES {
            format!("its artifact is over the {MAX_SAVED_BYTES} byte limit")
        } else {
            sorted.eligible.push(artifact);
            continue;
        };
        sorted.refused.push((artifact, not_folded(&reason)));
    }
    sorted
}

/// Whether every one of `commits` has an eligible update listed.
fn covers(sorted: &Sorted<'_>, commits: &[Commit]) -> bool {
    let held: HashSet<&str> = sorted
        .eligible
        .iter()
        .map(|artifact| artifact.head_sha.as_str())
        .collect();
    commits
        .iter()
        .all(|commit| held.contains(commit.sha.as_str()))
}

/// The newest entry of each commit of `commits`, in their order.
fn chosen<'l>(
    checkpoint: Option<&HistoryPack>,
    eligible: &[&'l NamedArtifact],
    commits: &[Commit],
) -> Result<Vec<&'l NamedArtifact>, String> {
    let entries = eligible
        .iter()
        .filter_map(|artifact| entry_of(artifact))
        .collect::<Result<Vec<ListedEntry>, _>>()
        .map_err(|error| error.reason)?;
    let updates = match checkpoint {
        Some(pack) => updates_after(pack, &entries, commits),
        None => newest_per_commit(entries, commits),
    };
    let by_id: HashMap<&str, &'l NamedArtifact> = eligible
        .iter()
        .map(|artifact| (artifact.id.as_str(), *artifact))
        .collect();
    Ok(updates
        .iter()
        .filter_map(|entry| by_id.get(entry.key.as_str()).copied())
        .collect())
}

/// What `updates_after` chooses, for the one case it cannot be asked: no checkpoint.
fn newest_per_commit(entries: Vec<ListedEntry>, commits: &[Commit]) -> Vec<ListedEntry> {
    let mut newest: HashMap<String, ListedEntry> = HashMap::new();
    for entry in entries {
        let kept = newest
            .entry(entry.head_sha.clone())
            .or_insert_with(|| entry.clone());
        if (entry.created_at, &entry.key) > (kept.created_at, &kept.key) {
            *kept = entry;
        }
    }
    commits
        .iter()
        .filter_map(|commit| newest.remove(&commit.sha))
        .collect()
}

/// One push's update, held to the commit its artifact is of.
fn read_update(
    spent: &mut Spent,
    request: &HistoryRequest,
    artifact: &NamedArtifact,
) -> Result<Push, ReadError> {
    let push = |update| -> Result<Push, String> {
        // No journey fails either id: onevcs wrote both from the numbers the host gave.
        Ok(Push {
            run_id: artifact
                .run_id
                .parse()
                .map_err(|reason| format!("run id: {reason}"))?,
            head_sha: artifact.head_sha.clone(),
            artifact_id: positive_artifact_id(&artifact.id)?,
            update,
        })
    };
    let archive = spent.archive(request, &artifact.id)?;
    let head = artifact.head_sha.as_str();
    let run: MeasuredRun = serde_json::from_slice(&member(&archive, RUN_FILE)?)
        .map_err(|error| format!("it is not a saved run: {error}"))?;
    names_push(
        request,
        head,
        [&run.run.repository, &run.run.base_ref, &run.run.head_sha],
    )?;
    let Some(bytes) = optional_member(&archive, UPDATE_FILE)? else {
        return Ok(push(Update::new(run, Vec::new()))?);
    };
    let update: HistoryUpdate = serde_json::from_slice(&bytes)
        .map_err(|error| format!("its {UPDATE_FILE} is not a history update: {error}"))?;
    if update.schema_version != FILLED_SCHEMA_VERSION {
        return Err(ReadError::Refused(format!(
            "its {UPDATE_FILE} is of schema_version {}, not {FILLED_SCHEMA_VERSION}",
            update.schema_version
        )));
    }
    names_push(
        request,
        head,
        [&update.repository, &update.base_ref, &update.head_sha],
    )
    .map_err(|reason| format!("its {UPDATE_FILE} is not this push's: {reason}"))?;
    Ok(push(Update::new(run, update.filled))?)
}

/// Refuse a file whose stated repository, branch and commit are not the push's.
pub(super) fn names_push(
    request: &HistoryRequest,
    head: &str,
    [repository, base_ref, head_sha]: [&String; 3],
) -> Result<(), String> {
    if repository == request.repository.as_str()
        && *base_ref == request.base_ref
        && head_sha == head
    {
        return Ok(());
    }
    Err(format!(
        "it names {head_sha} of {repository} on {base_ref}, not {head} of {} on {}",
        request.repository.as_str(),
        request.base_ref
    ))
}
