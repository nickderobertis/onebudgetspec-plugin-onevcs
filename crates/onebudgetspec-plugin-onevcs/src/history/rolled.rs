//! The history read from the newest rolling entry and the checkpoint its update names, and,
//! where that entry does not serve, the rolling entries that hold a checkpoint.
//!
//! An entry serves when its update accounts for every other listed base push of this base
//! head's history and rolls forward over the very commits the checkout holds after the
//! checkpoint. Everything that can refuse it is checked before anything is disclosed, so a
//! read that goes on without it reports nothing of the attempt but its cost.
use std::collections::HashSet;

use onebudgetspec_core::history::provider::ListedEntry;
use onebudgetspec_core::history::rolling::{BasePush, RolledCheckpoint};
use onebudgetspec_core::history::{Commit, HistoryUpdate, ROLLING_ARTIFACT, UPDATE_FILE, Update};
use onevcs::host_query::{CommitSha, NamedArtifact, NamedArtifacts, PositiveId};

use super::updates::{self, Followed, Push, names_push, not_folded};
use super::{
    Checkpoint, HistoryRequest, MAX_SAVED_BYTES, PACK_FILE, ProvenCompact, ReadError, Resolution,
    SavedPack, Spent, answered, optional_member,
};
use crate::ancestry::Checkout;
use crate::provider::{ENTRY_PAGES, entry_of};

/// How the newest rolling entry stands.
pub(super) enum Standing {
    /// It gives the answer.
    Served {
        resolution: Resolution,
        checkpoint: Option<Checkpoint>,
    },
    /// The history is read whole, as without rolling entries.
    Whole,
    /// It, or the checkpoint it names, is listed and could not be downloaded.
    Unread(String),
}

/// A rolling entry that serves, before its checkpoint is read.
struct Serving<'l> {
    artifact: &'l NamedArtifact,
    update: HistoryUpdate,
    /// The base commits it rolls forward over, as the checkout states them.
    commits: Vec<Commit>,
    /// The base branch through the requested base head.
    branch: Vec<Commit>,
}

/// Read the history from the newest entry of `listing`, the newest page of
/// [`ROLLING_ARTIFACT`], whose commit the base head reaches.
pub(super) fn read(
    spent: &mut Spent,
    request: &HistoryRequest,
    checkout: &Checkout<'_>,
    listing: &NamedArtifacts,
) -> Standing {
    let Ok(ancestors) = checkout.ancestors() else {
        return Standing::Whole;
    };
    let serving = match serving(spent, request, checkout, listing, &ancestors) {
        Ok(Some(serving)) => serving,
        Ok(None) => return Standing::Whole,
        Err(unread) => return Standing::Unread(unread),
    };
    let named = serving
        .update
        .rolled
        .as_ref()
        .and_then(|rolled| rolled.checkpoint.as_ref());
    let found = match named {
        None => None,
        Some(named) => {
            match read_checkpoint(spent, request, checkout, listing, serving.artifact, named) {
                Ok(found) => Some(found),
                Err(ReadError::Refused(_)) => return Standing::Whole,
                Err(ReadError::Unread(reason)) => return Standing::Unread(reason),
            }
        }
    };
    serve(spent, request, listing, &ancestors, serving, found)
}

/// The newest entry that can serve; `None` where it cannot.
///
/// # Errors
/// Why it could not be downloaded.
fn serving<'l>(
    spent: &mut Spent,
    request: &HistoryRequest,
    checkout: &Checkout<'_>,
    listing: &'l NamedArtifacts,
    ancestors: &HashSet<String>,
) -> Result<Option<Serving<'l>>, String> {
    let newest = listing.artifacts.iter().find(|artifact| {
        is_base_push(request, artifact) && ancestors.contains(artifact.head_sha.as_str())
    });
    let Some(artifact) = newest.filter(|artifact| readable(artifact)) else {
        return Ok(None);
    };
    let archive = match spent.kept_archive(request, &artifact.id) {
        Ok(archive) => archive,
        Err(error) => return unread_entry(spent, artifact, error).map(|()| None),
    };
    let Some(update) = rolling_update(request, &archive, artifact) else {
        return Ok(None);
    };
    let Some(rolled) = &update.rolled else {
        return Ok(None);
    };
    // A push off this base head's history is no part of the answer, so it need not be
    // accounted for; the entry the update listed back to still shows how far it saw.
    let reached = rolled.listed.rolling.as_deref();
    let entries: Result<Vec<ListedEntry>, _> = listing
        .artifacts
        .iter()
        .filter(|other| {
            ancestors.contains(other.head_sha.as_str()) || Some(other.id.as_str()) == reached
        })
        .filter_map(entry_of)
        .collect();
    let covered =
        entries.is_ok_and(|entries| update.covers(&artifact.id, &entries, listing.complete));
    if !covered {
        return Ok(None);
    }
    let after = match &rolled.checkpoint {
        None => None,
        Some(checkpoint) => match checkpoint.sha().parse::<CommitSha>() {
            Ok(sha) if ancestors.contains(sha.as_str()) => Some(sha),
            _ => return Ok(None),
        },
    };
    let (Ok(branch), Ok(mut commits)) = (checkout.branch(None), checkout.branch(after.as_ref()))
    else {
        return Ok(None);
    };
    let through = commits
        .iter()
        .position(|commit| commit.sha == artifact.head_sha.as_str())
        .map_or(0, |at| at + 1);
    commits.truncate(through);
    let same = rolled
        .commits
        .iter()
        .map(|commit| &commit.sha)
        .eq(commits.iter().map(|commit| &commit.sha));
    Ok(same.then_some(Serving {
        artifact,
        update,
        commits,
        branch,
    }))
}

/// The checkpoint `named` by the update of `entry`, proven.
fn read_checkpoint(
    spent: &mut Spent,
    request: &HistoryRequest,
    checkout: &Checkout<'_>,
    listing: &NamedArtifacts,
    entry: &NamedArtifact,
    named: &RolledCheckpoint,
) -> Result<ProvenCompact, ReadError> {
    let key = named.entry(&entry.id);
    if let Some(artifact) = listing.artifacts.iter().find(|listed| listed.id == key) {
        if !is_base_push(request, artifact) || artifact.head_sha.as_str() != named.sha() {
            return Err(ReadError::Refused(format!(
                "artifact {key} is not the push of {}",
                named.sha()
            )));
        }
        let read = spent.read_pack(request, checkout, artifact);
        if let Err(ReadError::Unread(reason)) = read {
            let reason = format!("{PACK_FILE} was refused: {reason}");
            spent.skip_artifact(artifact, &reason);
            return Err(ReadError::Unread(reason));
        }
        return read;
    }
    if listing.complete {
        return Err(ReadError::Refused(format!("artifact {key} is gone")));
    }
    // It may lie past the newest page, where one that cannot be downloaded may as well be
    // gone: the whole read lists far enough to say.
    let saved = SavedPack {
        artifact_id: super::positive_artifact_id(key)?,
        head_sha: named.sha().parse::<CommitSha>()?,
        run_id: None,
    };
    let archive = spent
        .kept_archive(request, key)
        .map_err(|error| ReadError::Refused(error.into_reason()))?;
    super::prove_pack(request, checkout, &archive, saved)
}

/// The answer `serving` gives folded onto `found`, the checkpoint it names.
fn serve(
    spent: &mut Spent,
    request: &HistoryRequest,
    listing: &NamedArtifacts,
    ancestors: &HashSet<String>,
    serving: Serving<'_>,
    found: Option<ProvenCompact>,
) -> Standing {
    let Serving {
        artifact,
        update,
        commits,
        branch,
    } = serving;
    let disclosed = spent.skipped.len();
    if !commits.is_empty() {
        updates::disclose_outside(spent, request, &listing.artifacts, &commits, ancestors);
    }
    let pack = found.as_ref().map(|found| found.compact.pack());
    let past = updates::past_limit(
        request.fold_limit,
        update.pushes(),
        commits.len(),
        pack.and_then(|pack| pack.commits().pop()),
    );
    let followed = match past {
        Some(past) => past,
        None => match pushes(spent, request, listing, artifact, update) {
            Ok(pushes) => updates::folded(spent, pack, &pushes, &branch),
            Err(_) => {
                spent.skipped.truncate(disclosed);
                return Standing::Whole;
            }
        },
    };
    if found.is_none() && matches!(followed, Followed::Unused(_)) {
        spent.skipped.truncate(disclosed);
        return Standing::Whole;
    }
    let (resolution, checkpoint) = answered(followed, found, commits.len());
    Standing::Served {
        resolution,
        checkpoint,
    }
}

/// Each push `update`, read from `artifact`, rolls forward, oldest first; one that is not this
/// branch's own is disclosed and left out.
///
/// # Errors
/// Where a push states an id no host gives a run, which only its own listing entry corrects.
fn pushes(
    spent: &mut Spent,
    request: &HistoryRequest,
    listing: &NamedArtifacts,
    artifact: &NamedArtifact,
    update: HistoryUpdate,
) -> Result<Vec<Push>, String> {
    let mut own = Some(update.filled);
    let commits = update.rolled.map_or_else(Vec::new, |rolled| rolled.commits);
    let mut pushes = Vec::with_capacity(commits.len());
    for commit in commits {
        let is_own = commit.sha == artifact.head_sha.as_str();
        match commit.push {
            None => {}
            // The update names the entry and not its run, which only a listing holding that
            // entry says; the results listing, where most are, is not asked for it.
            Some(BasePush::Skipped { entry, reason }) => {
                let run_id = listing
                    .artifacts
                    .iter()
                    .find(|listed| listed.id == entry)
                    .map_or_else(String::new, |listed| listed.run_id.clone());
                spent.disclose(run_id, commit.sha, not_folded(&reason));
            }
            Some(BasePush::Run { run, filled }) => {
                let names = [&run.run.repository, &run.run.base_ref, &run.run.head_sha];
                let run_id = if is_own {
                    artifact.run_id.clone()
                } else {
                    run.run.run_id.clone()
                };
                if let Err(reason) = names_push(request, &commit.sha, names) {
                    spent.disclose(run_id, commit.sha, not_folded(&reason));
                    continue;
                }
                let filled = if is_own {
                    own.take().unwrap_or_default()
                } else {
                    filled
                };
                pushes.push(Push {
                    run_id: run_id.parse()?,
                    head_sha: commit.sha.parse()?,
                    artifact_id: super::positive_artifact_id(&artifact.id)?,
                    update: Update::new(*run, filled),
                });
            }
        }
    }
    Ok(pushes)
}

/// The rolling entries holding a checkpoint, newest first, through the newest one whose commit
/// the base head reaches: what a history read whole chooses its checkpoint from, beside the
/// compact histories of earlier releases.
///
/// An update says which entry its checkpoint is in, and so that every entry it accounts for
/// since holds none: only an entry no update speaks for is downloaded to find out.
///
/// # Errors
/// Why whether there is one is unknown.
pub(super) fn checkpoints(
    spent: &mut Spent,
    request: &HistoryRequest,
    checkout: &Checkout<'_>,
    mut listing: NamedArtifacts,
) -> Result<Vec<NamedArtifact>, String> {
    let ancestors = checkout.ancestors()?;
    let mut holding: HashSet<String> = HashSet::new();
    let mut without: HashSet<String> = HashSet::new();
    let mut relisted = false;
    loop {
        let mut found = Vec::new();
        let pushes = listing
            .artifacts
            .iter()
            .filter(|artifact| is_base_push(request, artifact));
        for artifact in pushes {
            if without.contains(&artifact.id) {
                continue;
            }
            if !holding.contains(&artifact.id) {
                if !readable(artifact) {
                    continue;
                }
                let archive = match spent.kept_archive(request, &artifact.id) {
                    Ok(archive) => archive,
                    Err(error) => {
                        unread_entry(spent, artifact, error)?;
                        continue;
                    }
                };
                if let Some(update) = rolling_update(request, &archive, artifact) {
                    learn(&update, &mut holding, &mut without);
                }
                if !matches!(optional_member(&archive, PACK_FILE), Ok(Some(_))) {
                    without.insert(artifact.id.clone());
                    continue;
                }
                holding.insert(artifact.id.clone());
            }
            found.push(artifact.clone());
            if ancestors.contains(artifact.head_sha.as_str()) {
                return Ok(found);
            }
        }
        if listing.complete {
            return Ok(found);
        }
        if relisted {
            return Err(format!(
                "the newest {ENTRY_PAGES} pages of {ROLLING_ARTIFACT} artifacts hold no {PACK_FILE} of this base head's history, and older pages were not read"
            ));
        }
        relisted = true;
        listing = spent.list_for_pack(request, ROLLING_ARTIFACT, ENTRY_PAGES)?;
    }
}

/// What `update` says of other entries: the one holding its checkpoint, and those since, which
/// hold none.
fn learn(update: &HistoryUpdate, holding: &mut HashSet<String>, without: &mut HashSet<String>) {
    let Some(rolled) = &update.rolled else {
        return;
    };
    let since = match &rolled.checkpoint {
        Some(RolledCheckpoint::ThisBundle { .. }) => return,
        Some(RolledCheckpoint::Entry { entry, .. }) => {
            holding.insert(entry.clone());
            entry.parse::<PositiveId>().ok()
        }
        None => None,
    };
    let newer = rolled.accounted.iter().filter(|accounted| {
        accounted
            .parse::<PositiveId>()
            .is_ok_and(|id| since.is_none_or(|since| id > since))
    });
    without.extend(newer.cloned());
}

/// The update of `artifact` that rolls this branch's history forward; `None` where it holds
/// none that holds together.
fn rolling_update(
    request: &HistoryRequest,
    archive: &[u8],
    artifact: &NamedArtifact,
) -> Option<HistoryUpdate> {
    let bytes = optional_member(archive, UPDATE_FILE).ok()??;
    let update: HistoryUpdate = serde_json::from_slice(&bytes).ok()?;
    let names = [&update.repository, &update.base_ref, &update.head_sha];
    names_push(request, artifact.head_sha.as_str(), names).ok()?;
    (update.problem().is_none() && update.rolled.is_some()).then_some(update)
}

/// Disclose an entry that could not be downloaded; one refused for good is only passed over.
fn unread_entry(
    spent: &mut Spent,
    artifact: &NamedArtifact,
    error: ReadError,
) -> Result<(), String> {
    let ReadError::Unread(reason) = error else {
        return Ok(());
    };
    let reason = format!(
        "{UPDATE_FILE} of {ROLLING_ARTIFACT} artifact {} was not read: {reason}",
        artifact.id
    );
    spent.skip_artifact(artifact, &reason);
    Err(reason)
}

fn is_base_push(request: &HistoryRequest, artifact: &NamedArtifact) -> bool {
    artifact.same_repository && artifact.head_branch.as_deref() == Some(request.base_ref.as_str())
}

fn readable(artifact: &NamedArtifact) -> bool {
    !artifact.expired && artifact.size_bytes <= MAX_SAVED_BYTES
}
