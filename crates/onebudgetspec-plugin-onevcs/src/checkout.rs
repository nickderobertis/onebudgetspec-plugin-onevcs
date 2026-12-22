//! What a checkout says of itself, read through `onevcs::history`, with no host request.
use std::path::Path;

use onebudgetspec_core::history::provider::{ListedCommit, Workspace};
use onevcs::history;
use onevcs::host_query::{CommitSha, Timestamp};

use crate::provider::{listed_commit, sha};

/// The checkout of `directory`: the repository its origin names, as onebudgetspec names one
/// (`github.com/OWNER/NAME`), the commit and branch it has checked out, and whether it
/// holds uncommitted changes.
pub(crate) fn workspace(directory: &Path) -> Result<Workspace, String> {
    let head = history::commit(directory, "HEAD")
        .map_err(|reason| format!("{} cannot be read: {reason}", directory.display()))?
        .ok_or_else(|| format!("{} has no commit checked out", directory.display()))?;
    let facts = history::commit_facts(directory, head.parents.first(), &head.id, true)
        .map_err(|reason| format!("{} cannot be read: {reason}", directory.display()))?;
    let url = facts
        .iter()
        .find(|commit| commit.sha.as_str() == head.id.0)
        .and_then(|commit| commit.url.clone())
        .ok_or_else(|| {
            format!(
                "{}'s origin names no repository onevcs knows a host for; set `repositories` in onebudgetspec.yaml",
                directory.display()
            )
        })?;
    let repository = repository_of(&url).ok_or_else(|| {
        format!(
            "{}'s origin names no repository onevcs knows a host for ({url})",
            directory.display()
        )
    })?;
    let checked_out = crate::checkout::checked_out(directory)
        .map_err(|reason| format!("{} cannot be read: {reason}", directory.display()))?;
    Ok(Workspace::new(
        format!("{}/{repository}", crate::provider::HOST),
        head.id.0,
        checked_out.branch.ok_or_else(|| {
            format!(
                "{} has no branch checked out; check out the branch being measured",
                directory.display()
            )
        })?,
        checked_out.clean,
    ))
}

/// `OWNER/NAME` of a commit's page, `https://github.com/OWNER/NAME/commit/SHA`.
fn repository_of(url: &str) -> Option<String> {
    let path = url.split_once("://")?.1.split_once('/')?.1;
    let (repository, _) = path.split_once("/commit/")?;
    (repository.split('/').count() == 2).then(|| repository.to_owned())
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

/// The branch a checkout has checked out, where it has one, and whether its worktree is
/// clean.
struct CheckedOut {
    branch: Option<String>,
    clean: bool,
}

/// The one read the branch and cleanliness come from. onevcs 0.77 publishes no read of
/// either, so this refuses, naming why, until the onevcs release that adds one (manager
/// ruling a30): neither is read here around onevcs.
fn checked_out(_directory: &Path) -> Result<CheckedOut, String> {
    Err(
        "its branch and uncommitted changes cannot be read: onevcs 0.77 publishes no read of a checkout's branch or cleanliness"
            .into(),
    )
}
