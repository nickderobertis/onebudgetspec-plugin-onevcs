//! The checkout as the ancestry proof, read through `onevcs::history`: no host request is
//! made here, and no process is started by this crate.
use std::collections::{HashMap, HashSet};
use std::path::Path;

use onebudgetspec_core::history::Commit;
use onevcs::Sha;
use onevcs::history;
use onevcs::host_query::CommitSha;

use crate::provider::listed_commit;

/// What the checkout can say about one commit relative to another.
pub(crate) enum Relation {
    /// The first commit is the second, or one of its ancestors.
    Ancestor,
    /// Both commits are known and the first is not an ancestor of the second.
    Unrelated,
    /// The checkout could not answer, so nothing is proven.
    Unknown(String),
}

/// A full-history checkout holding the requested base head.
pub(crate) struct Checkout<'a> {
    directory: &'a Path,
    base: &'a CommitSha,
}

impl<'a> Checkout<'a> {
    /// Refuse a checkout that cannot prove ancestry, before any host request is spent.
    pub(crate) fn open(directory: &'a Path, base: &'a CommitSha) -> Result<Self, String> {
        let shallow = history::is_shallow(directory)
            .map_err(|reason| format!("{reason}; run this inside the base checkout"))?;
        if shallow {
            return Err(format!(
                "{} is a shallow clone, so ancestry cannot be proven; check out with full history (fetch-depth: 0)",
                directory.display()
            ));
        }
        match history::commit(directory, base.as_str()) {
            Ok(Some(_)) => Ok(Self { directory, base }),
            unread => Err(format!(
                "base commit {} is not available locally{}; fetch it before reading history",
                base.as_str(),
                unread
                    .err()
                    .map_or_else(String::new, |reason| format!(" ({reason})"))
            )),
        }
    }

    /// Whether `commit` is reachable from `descendant`. Both must already be validated
    /// object names.
    pub(crate) fn relation(&self, commit: &str, descendant: &str) -> Relation {
        let sha = |name: &str| Sha(name.to_owned());
        match history::is_ancestor(self.directory, &sha(commit), &sha(descendant)) {
            Ok(true) => Relation::Ancestor,
            Ok(false) => Relation::Unrelated,
            Err(reason) => Relation::Unknown(one_line(&reason.to_string())),
        }
    }

    /// Whether `commit` is reachable from the requested base head.
    pub(crate) fn relation_to_base(&self, commit: &str) -> Relation {
        self.relation(commit, self.base.as_str())
    }

    /// Commits between a reachable `commit` and the base head: the ancestry order that
    /// picks the nearest run, whatever its timestamps say.
    pub(crate) fn distance_to_base(&self, commit: &str) -> Result<u64, String> {
        let between = history::log(
            self.directory,
            Some(&Sha(commit.to_owned())),
            &Sha(self.base.as_str().to_owned()),
            false,
        )
        .map_err(|reason| one_line(&reason.to_string()))?;
        Ok(between.len() as u64)
    }

    /// The base branch's own commits up to the base head, oldest first: its first-parent
    /// line, which is what a base push packs by. After `after` when it is given.
    pub(crate) fn branch(&self, after: Option<&CommitSha>) -> Result<Vec<Commit>, String> {
        let after = after.map(|after| Sha(after.as_str().to_owned()));
        let head = Sha(self.base.as_str().to_owned());
        history::commit_facts(self.directory, after.as_ref(), &head, true)
            .map_err(|reason| one_line(&reason.to_string()))?
            .iter()
            .rev()
            .map(|facts| {
                listed_commit(facts)
                    .map(|listed| listed.commit)
                    .map_err(|error| error.reason)
            })
            .collect()
    }

    /// Every commit the base head reaches, itself included, in one walk.
    pub(crate) fn ancestors(&self) -> Result<HashSet<String>, String> {
        let head = Sha(self.base.as_str().to_owned());
        history::log(self.directory, None, &head, false)
            .map(|commits| commits.into_iter().map(|commit| commit.id.0).collect())
            .map_err(|reason| one_line(&reason.to_string()))
    }

    /// Whether `commits`, oldest first, are each an ancestor of the next, read in one walk
    /// of the history between the first and the last rather than one question a pair: the
    /// first commit out of order, or why the checkout could not say.
    pub(crate) fn in_order(&self, commits: &[String]) -> Result<(), String> {
        let (Some(first), Some(last)) = (commits.first(), commits.last()) else {
            return Ok(());
        };
        let listed = history::log(
            self.directory,
            Some(&Sha(first.clone())),
            &Sha(last.clone()),
            false,
        )
        .map_err(|reason| one_line(&reason.to_string()))?;
        let parents: HashMap<&str, Vec<&str>> = listed
            .iter()
            .map(|commit| {
                let parents = commit.parents.iter().map(|p| p.0.as_str()).collect();
                (commit.id.0.as_str(), parents)
            })
            .collect();
        for pair in commits.windows(2) {
            if !reaches(&parents, &pair[1], &pair[0]) {
                return Err(pair[0].clone());
            }
        }
        Ok(())
    }
}

/// Whether `ancestor` is `from` or reachable from it through `parents`, which hold every
/// commit after the oldest one asked about; the walk stops at a commit it does not hold.
fn reaches(parents: &HashMap<&str, Vec<&str>>, from: &str, ancestor: &str) -> bool {
    let mut seen = HashSet::new();
    let mut next = vec![from];
    while let Some(commit) = next.pop() {
        if commit == ancestor {
            return true;
        }
        if seen.insert(commit)
            && let Some(above) = parents.get(commit)
        {
            next.extend(above.iter().copied());
        }
    }
    false
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
