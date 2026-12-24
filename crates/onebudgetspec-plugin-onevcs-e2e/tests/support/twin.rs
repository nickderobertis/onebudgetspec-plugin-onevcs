//! One base branch's pushes saved on two hosts under the same artifact ids: as rolling
//! entries, and as an earlier release saved the same runs, its checkpoints in the compact
//! artifact. Core writes each rolling entry, reading what the pushes before it saved.
use std::{
    collections::HashMap,
    num::NonZeroU32,
    path::Path,
    sync::{Arc, Mutex},
};

use onebudgetspec_core::history::cache::HostCache;
use onebudgetspec_core::history::provider::{
    CommitListing, CommitsQuery, Cost, Downloaded, EntriesQuery, ListedEntry, Listing, Provider,
    ProviderError, Workspace,
};
use onebudgetspec_core::history::{
    self, Commit, HistoryUpdate, Push, ROLLING_ARTIFACT, RolledPush, Store, Unit,
};
use onebudgetspec_core::measured::MeasuredRun;

use super::{
    ARTIFACT, BASE_REF, HISTORY_ARTIFACT, Host, PACK_FILE, RUN_FILE, Saved, UPDATE_FILE, archive,
    run_time,
};

type Files = Vec<(String, Vec<u8>)>;

/// What the pushes saved, for core to roll the next one forward from.
#[derive(Clone, Default)]
struct Entries(Arc<Mutex<Held>>);

#[derive(Default)]
struct Held {
    /// Newest first.
    listed: HashMap<String, Vec<ListedEntry>>,
    files: HashMap<String, Files>,
}

impl Provider for Entries {
    fn workspace(&self, _: &Path) -> Result<Workspace, ProviderError> {
        Err(ProviderError::new("a push states its own commits"))
    }

    fn entries(&self, query: &EntriesQuery) -> Result<Listing, ProviderError> {
        let held = self.0.lock().unwrap();
        let listed = held.listed.get(&query.artifact);
        let entries = listed
            .into_iter()
            .flatten()
            .take_while(|entry| Some(&entry.key) != query.after.as_ref())
            .cloned()
            .collect();
        Ok(Listing::new(entries, true, None, Cost::default()))
    }

    fn entry(&self, _: &str, key: &str, output: &Path) -> Result<Downloaded, ProviderError> {
        let files = &self.0.lock().unwrap().files[key];
        for (name, bytes) in files {
            std::fs::write(output.join(name), bytes).unwrap();
        }
        let names = files.iter().map(|(name, _)| name.clone()).collect();
        Ok(Downloaded::new(names, Cost::default()))
    }

    fn commits(&self, _: &CommitsQuery) -> Result<CommitListing, ProviderError> {
        Err(ProviderError::new("a push states its own commits"))
    }
}

pub struct Twin {
    /// Results, and a rolling entry a push.
    pub rolling: Host,
    /// Results, and a compact history at each checkpoint.
    pub earlier: Host,
    every: u32,
    save: fn(&Host, &Saved<'_>, &[u8]),
    entries: Entries,
    cache: tempfile::TempDir,
}

/// The results artifact of run `run`.
pub fn results_id(run: u64) -> u64 {
    run * 10
}

/// The rolling artifact of run `run`, and on the earlier host its compact one.
pub fn rolling_id(run: u64) -> u64 {
    run * 10 + 5
}

/// The number the host gave `run`, which its saved id may write a word before.
pub fn run_id(run: &MeasuredRun) -> u64 {
    let digits = run
        .run
        .run_id
        .trim_start_matches(|c: char| !c.is_ascii_digit());
    digits.parse().unwrap()
}

impl Twin {
    /// Two empty hosts whose checkpoints come each `every` base commits, uploaded to by `save`.
    pub fn new(every: u32, save: fn(&Host, &Saved<'_>, &[u8])) -> Self {
        Self {
            rolling: Host::new(&"0".repeat(40)),
            earlier: Host::new(&"0".repeat(40)),
            every,
            save,
            entries: Entries::default(),
            cache: tempfile::tempdir().unwrap(),
        }
    }

    pub fn hosts(&self) -> [&Host; 2] {
        [&self.rolling, &self.earlier]
    }

    pub fn saved<'a>(id: u64, name: &'a str, run: u64, head: &'a str) -> Saved<'a> {
        Saved {
            id,
            name,
            run,
            branch: BASE_REF,
            head,
            created_at: run_time(run * 60),
            fork: false,
            expired: false,
        }
    }

    fn upload(&self, hosts: &[&Host], saved: &Saved<'_>, files: Files) {
        let members: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
            .collect();
        let bytes = archive(&members);
        for host in hosts {
            (self.save)(host, saved, &bytes);
        }
        let mut entry = ListedEntry::new(
            saved.id.to_string(),
            saved.branch,
            saved.head,
            saved.created_at.parse().unwrap(),
        );
        entry.expired = saved.expired;
        let mut held = self.entries.0.lock().unwrap();
        held.files.insert(entry.key.clone(), files);
        let listed = held.listed.entry(saved.name.to_owned()).or_default();
        listed.push(entry);
        listed.sort_by_key(|entry| std::cmp::Reverse(entry.key.parse::<u64>().unwrap()));
    }

    /// The results of `run`, a base push's that filled in `filled`, on both hosts, and after
    /// them those of a pull request.
    pub fn save_results(&self, run: &MeasuredRun, filled: &[MeasuredRun]) {
        let (id, head) = (run_id(run), run.run.head_sha.as_str());
        let mut files = vec![(RUN_FILE.to_owned(), serde_json::to_vec(run).unwrap())];
        if !filled.is_empty() {
            let update = HistoryUpdate::new(&*run.run.repository, BASE_REF, head, filled.to_vec());
            files.push((UPDATE_FILE.into(), serde_json::to_vec(&update).unwrap()));
        }
        for host in self.hosts() {
            host.add_run(id, head, run.run.attempt, u32::try_from(id % 1440).unwrap());
        }
        let results = Self::saved(results_id(id), ARTIFACT, id, head);
        self.upload(&self.hosts(), &results, files);
        let head = format!("{:040x}", 0xabc000 + id);
        let pull = Saved {
            branch: "feature",
            run: 900_000 + id,
            ..Self::saved(results_id(id) + 1, ARTIFACT, id, &head)
        };
        self.upload(&self.hosts(), &pull, Vec::new());
    }

    /// Results of `run` holding no run at all, as a job that broke while saving leaves.
    pub fn save_broken_results(&self, run: &MeasuredRun) {
        let (id, head) = (run_id(run), run.run.head_sha.as_str());
        let results = Self::saved(results_id(id), ARTIFACT, id, head);
        self.upload(
            &self.hosts(),
            &results,
            vec![(RUN_FILE.into(), b"{}".into())],
        );
    }

    /// The rolling entry the push of `run` writes from what is saved now, its checkout's base
    /// branch holding `commits`.
    pub fn roll(
        &self,
        run: &MeasuredRun,
        filled: Vec<MeasuredRun>,
        commits: &[Commit],
    ) -> RolledPush {
        let store = Store::new(self.entries.clone(), HostCache::new(self.cache.path()));
        let through = commits
            .iter()
            .position(|commit| commit.sha == run.run.head_sha)
            .unwrap();
        let push = Push::new(run.clone(), commits[..=through].to_vec()).filling(filled);
        let every = NonZeroU32::new(self.every).unwrap();
        history::roll(&store, &Unit::new(&*run.run.repository), &push, every).unwrap()
    }

    /// Save `rolled` as its push's rolling entry, and any checkpoint in it as the earlier
    /// release's; the rolling entry's id.
    pub fn save_rolled(&self, rolled: &RolledPush) -> u64 {
        self.upload_rolled(rolled, &[&self.rolling], &[&self.earlier])
    }

    /// `rolled` as an earlier release saved its push on both hosts: any checkpoint in it, and
    /// no rolling entry.
    pub fn save_compact(&self, rolled: &RolledPush) {
        self.upload_rolled(rolled, &[], &self.hosts());
    }

    fn upload_rolled(&self, rolled: &RolledPush, rolling: &[&Host], compact: &[&Host]) -> u64 {
        let run = run_id(&rolled.run);
        let head = &rolled.run.run.head_sha;
        let files = rolled.files().unwrap();
        let files = files
            .into_iter()
            .map(|(name, bytes)| (name.to_owned(), bytes))
            .collect();
        let entry = Self::saved(rolling_id(run), ROLLING_ARTIFACT, run, head);
        self.upload(rolling, &entry, files);
        if let Some(checkpoint) = &rolled.checkpoint {
            let saved = Self::saved(rolling_id(run), HISTORY_ARTIFACT, run, head);
            let file = serde_json::to_vec(checkpoint).unwrap();
            for host in compact {
                (self.save)(host, &saved, &archive(&[(PACK_FILE, &file)]));
            }
        }
        rolling_id(run)
    }

    /// One whole push: its results, then its rolling entry, whose id is given.
    pub fn push(&self, run: &MeasuredRun, filled: Vec<MeasuredRun>, commits: &[Commit]) -> u64 {
        self.save_results(run, &filled);
        self.save_rolled(&self.roll(run, filled, commits))
    }
}
