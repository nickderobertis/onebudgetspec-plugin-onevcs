//! What a checkout says of itself, read through `onevcs::history`, with no host request.
use std::path::Path;

use onebudgetspec_core::history::provider::{ListedCommit, Workspace};
use onevcs::history::{self, HeadRef};
use onevcs::host_query::{CommitSha, Timestamp};

use crate::provider::{listed_commit, sha};

/// The checkout of `directory`: the repository its origin names, as onebudgetspec names one
/// (`github.com/OWNER/NAME`), the commit and branch it has checked out, and whether it
/// holds uncommitted changes, all from onevcs's one read of the checkout.
pub(crate) fn workspace(directory: &Path) -> Result<Workspace, String> {
    let state = history::checkout_state(directory)
        .map_err(|reason| format!("{} cannot be read: {reason}", directory.display()))?;
    let repository = state
        .identity
        .filter(|identity| hosted_here(identity))
        .ok_or_else(|| {
            format!(
                "{}'s origin names no repository onevcs knows a host for; set `repositories` in onebudgetspec.yaml",
                directory.display()
            )
        })?;
    let HeadRef::Branch(branch) = state.head_ref else {
        return Err(format!(
            "{} has no branch checked out; check out the branch being measured",
            directory.display()
        ));
    };
    Ok(Workspace::new(
        repository,
        state.head.0,
        branch,
        state.clean,
    ))
}

/// Whether onevcs's identity of a checkout is a repository on [`crate::provider::HOST`],
/// `github.com/OWNER/NAME`, rather than a local origin's path or another host's repository.
fn hosted_here(identity: &str) -> bool {
    identity
        .strip_prefix(crate::provider::HOST)
        .and_then(|rest| rest.strip_prefix('/'))
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(owner, name)| !owner.is_empty() && !name.is_empty() && !name.contains('/'))
}

/// The commits of `base_ref` in the checkout at `directory`, newest first: after `after`
/// when it is given, and from `since` on when it is given.
pub(crate) fn commits(
    directory: &Path,
    base_ref: &str,
    after: Option<&CommitSha>,
    since: Option<&Timestamp>,
) -> Result<Vec<ListedCommit>, String> {
    let read = |reason: onevcs::Error| format!("{} cannot be read: {reason}", directory.display());
    let tip = [base_ref.to_owned(), format!("origin/{base_ref}")]
        .iter()
        .find_map(|name| history::commit(directory, name).transpose())
        .transpose()
        .map_err(read)?
        .ok_or_else(|| format!("{} has no branch {base_ref}", directory.display()))?;
    let after = after.map(|after| sha(after.as_str()));
    let facts = history::commit_facts(directory, after.as_ref(), &tip.id, false).map_err(read)?;
    facts
        .iter()
        .filter(|facts| since.is_none_or(|since| facts.committed_at.instant() >= since.instant()))
        .map(|facts| listed_commit(facts).map_err(|error| error.reason))
        .collect()
}
