# onebudgetspec-plugin-onevcs

A general onebudgetspec-to-onevcs tool, independent of GitHub Actions: it delivers
onebudgetspec reports to one standing change-request comment, reads saved base-branch
results back, and is the provider onebudgetspec's history asks about version control and CI.
It needs no Actions variables, onevcs session or registry. Version control and its host are
reached only through [onevcs](https://crates.io/crates/onevcs), which runs `gh` authenticated
by `GH_TOKEN` or `GITHUB_TOKEN`; nothing here starts `git` or `gh` itself. Comparison,
rendering and the history's meaning stay in
[onebudgetspec-core](https://crates.io/crates/onebudgetspec-core), whose types this imports.

## Installation

Once the first crate has been published, install with stable Rust and Cargo:

```sh
cargo install onebudgetspec-plugin-onevcs --locked
onebudgetspec-plugin-onevcs --help
onebudgetspec-plugin-onevcs --version
onebudgetspec-provider --version
```

The one install puts both executables on `PATH`: `onebudgetspec-plugin-onevcs` and
`onebudgetspec-provider`.

Supported tool platforms: Linux, macOS and Windows. Until that first release,
CI packages the crate, installs from the extracted packaged directory with
`cargo install --locked --root <empty-root> --path target/package/onebudgetspec-plugin-onevcs-<version>`,
and repeats the real binary tests from outside the checkout. `just install-smoke`
runs that journey locally; it uploads nothing. There is no downloaded-archive
installer, npm wrapper, or PyPI distribution.

## Reporting

With no arguments the executable is the reporter `onebudgetspec report` runs:

```sh
onebudgetspec report --input comparison.json --reporter onebudgetspec-plugin-onevcs \
  --destination https://github.com/OWNER/NAME/pull/1 --key budget-report
```

It reads one `PublishRequest` from stdin, reads the keyed comment the authenticated author
owns, merges it through core's bounded per-head history, upserts it against the request's
`head_sha`, and writes one `DeliveryResult` to stdout. There is one comment and no description
edit or other history store. A stale head, refused permission, failed post or malformed
request is `delivered: false` with a reason and exit 0; the caller's budget verdict is untouched.
Callers serialize writers per destination and key, because the host has no atomic create.

## History provider

`onebudgetspec-provider` is the program onebudgetspec's `provider` setting names by default,
so once it is on `PATH` and a GitHub credential is set, history already saved in CI
artifacts reads with no other setup:

```sh
export GH_TOKEN="$(gh auth token)"   # or GITHUB_TOKEN; actions: read and contents: read
onebudgetspec history list --unit github.com/OWNER/NAME
```

It speaks the provider protocol of `onebudgetspec_core::history::provider`: one JSON request on
stdin, one JSON answer on stdout, and on failure exit 1 with the reason on stderr. A Rust
program links the same thing as `onebudgetspec_plugin_onevcs::OnevcsProvider`, which implements
`onebudgetspec_core::history::provider::Provider`. A repository is `OWNER/NAME` or
`github.com/OWNER/NAME`.

| Operation | Answered from |
| --- | --- |
| `workspace` | onevcs's reads of the checkout: the repository its origin names, its commit, branch and cleanliness |
| `entries` | `onevcs::host_query::named_artifacts`: each artifact's id is its `key` and its run's branch its `ref`, in the host's listing order (by id, not always by creation time); nothing is sorted or stopped by time. With `newest`, at most that many of the newest, from no more pages than they fill, and `complete: false` where any is left out. An artifact whose run came from a fork is left out, whatever its branch is called |
| `entry` | one artifact downloaded, its JSON files written into the directory asked; an archive or member over 64 MB, or any member whose name is not a plain file name, refuses the whole entry |
| `commits` | `onevcs::host_query::commits`, or `onevcs::history::commit_facts` from the checkout when a directory is given, which asks the host nothing |

`revision` is handed to the host and back unread, so a look when nothing is new is one
conditional request that GitHub answers 304 and does not charge; every answer's `cost` is
onevcs's own count of the requests sent and of those charged. What onebudgetspec asks of the
host per repository is in its README: nothing on a filled cache, one free listing when nothing
is new, two charged requests after new base pushes and at most three for a first load, where base
pushes save their rolling entries (`onebudgetspec history roll`).

## History verb

```sh
onebudgetspec-plugin-onevcs history --repo OWNER/NAME --base-ref REF --base-sha SHA \
  --workflow ID --artifact-name NAME [--history-artifact-name NAME] \
  [--fold-limit N | --fold-all] --output PATH
```

Run it inside a full-history checkout; ancestry is proven through onevcs's reads of it. It
writes the compact history, `budget-history.json`, that the newest base push would have saved
had every push saved one, from the first of these there is:

1. **The newest rolling entry.** `budget-history-rolling` artifacts, which base pushes alone
   save, hold every base push since a checkpoint and name that checkpoint. The newest one at a
   commit in `--base-sha`'s history is folded onto it: one page of that listing, that entry and,
   unless the entry holds it, the checkpoint. It serves only where its update accounts for every
   other listed push of that history and rolls over the commits the checkout holds; after two
   pushes that raced, where it is an earlier release's, or while it rolls forward a push whose
   results no history holds, the history is read as below.
2. **The checkpoint and the pushes after it.** The checkpoint is the compact file of the newest
   artifact holding one, a rolling entry or `--history-artifact-name` (`budget-history` by
   default, which earlier releases wrote), whose commit is in
   `--base-sha`'s history and whose run is this repository's own. It must name the repository
   and branch, end at that artifact's own run, and hold its commits in the branch's order.
   Each later base push's `NAME` artifact, its `budget-run.json` and any
   `history-update.json`, is folded onto it in commit order.
3. **The 20-commit file**, a `RollingHistory` written as it stands, found as below.
4. **Every saved base push**, folded from no checkpoint.

An entry of a fork's run, of another branch, at a commit outside the base head's history, or
whose files name another repository, branch or commit is refused alone, with its reason in
`skipped`; its commit stays a gap. Pull requests' own entries are passed over, as are another
branch's at commits this one does not hold.

A read the rolling entry serves lists neither results nor `--history-artifact-name`, so its
`skipped` differs from any other read's. It names every refused entry the rolling listing shows,
pushes after a base head that is itself a checkpoint's commit included, and omits one only those
two listings would show: a fork's results, say, or the refusal of a checkpoint a force push
abandoned, whose push it still names once. Every other read names them all. A served read also
neither holds nor counts a newest base commit whose job saved nothing until the next push saves
its entry.

The history is never answered from part of the updates. It is unavailable, with no results
downloaded, when more than `--fold-limit` of them (20 by default) follow the checkpoint, until
the next base push writes one; `--fold-all` folds however many there are, which is what a base
push reads with. It is unavailable too when a download fails, or when the artifact listing
stops at 50 pages of 100 before every base commit after the checkpoint has its update: ids do
not follow creation time, so only a listing read to its end shows that a commit saved nothing.
A checkpoint whose later entries were all refused is itself the answer; with no checkpoint,
entries that were all refused leave the history unavailable until a base push saves a valid one.

For the 20-commit file it lists one page of completed push runs of that workflow on that
exact branch, keeps those the checkout proves reach `--base-sha`, and reads the nearest by
ancestry, never by timestamp. The run's artifact `NAME` must hold
`rolling-history.json` at its root: a core `RollingHistory`, oldest commit first, whose last
entry is that run's latest attempt at its head and whose every embedded commit is an ancestor
of the next. A file failing any of that is refused whole and the next run is tried, within five
REST requests for this lookup (three normally), besides the rolling and compact listings; the first valid file is the only one used, and
files are never merged. The limit is checked between onevcs calls, so two gaps remain: one artifact
listing of several pages can pass it before returning, and a failure on a later page reports no
cost, counting that listing as one request. A base run's artifacts normally fit one page.

| Exit | `PATH` | Meaning |
| --- | --- | --- |
| 0 | the `history-pack` or `RollingHistory` JSON | `available`: a proven history |
| 0 | absent, even if it existed | `empty`: the whole listing was read and no base push has saved anything yet |
| 1 | absent, even if it existed | `unavailable`: a history that could not be read, or not whole; the reason is on stderr |
| 2 | untouched | invalid arguments |

Stdout is JSON on exit 0 and 1: `status`; `selected` (the newest push the file reaches, with
the `file` and its `entries`) or `reason`; `checkpoint` (`run_id`, `head_sha`, `artifact_id`)
and `commits_after_checkpoint`, the base commits since, those that saved nothing included (through
the rolling entry's own, where one is read), both
`null` with no checkpoint; `folded`, the updates folded; `past_fold_limit`
(`after_checkpoint`, `fold_limit`, `checkpoint`), `null` unless that is why it is unavailable;
`skipped` (refused runs, updates and compact files);
`lost` (reachable base commits the history does not hold, for example after a failed upload or
a concurrent push) and `cost`, the onevcs `QueryCost` for job telemetry. Appending a run, trimming
to 20 commits and uploading belong to the caller's base job.

No arguments read stdin; `-h` and `--help` show help; `-V` and `--version` show the package
version. An output I/O failure exits 1. Unsupported arguments print an error and suggested action
to stderr, exit 2, and perform no work.

## Development

Install Rust (rustup), Node, bun, just, uv, Python 3.11+, curl and actionlint.
The development scripts are POSIX (Linux/macOS); the installed binary is portable.
`rust-toolchain.toml` pins stable Rust. Then run:

```sh
just bootstrap
just check
just test-e2e
```

`just --list` lists scoped commands. Nx owns the project/task graph; Cargo owns
one workspace lockfile. The default check uses the explicit NX_BASE (origin/main
locally); `just check all` sweeps every project on a release PR. The aggregate
coverage gate requires 95% lines; supply-chain checks run separately on Linux.
`just upgrade` updates bun/Cargo dependencies and checks the result. Budget tooling
is wired from the start, but there are no invented measurement thresholds.

The journeys also need python3, git and the core CLI that package.json pins (`just dependencies`).
Repository tests need the onevcs version pinned in `tools/onevcs.version`;
bootstrap installs it when absent or mismatched.
The declared release probe needs Python 3.11+ and curl; it reads public crates.io
without credentials. Tests stub only that external registry and run real onevcs
with isolated temporary host state, never modifying the host registry.

The plugin crate's journeys and the provider journeys run real `gh` (preinstalled on CI's
runners) against a local server, offline; the provider journeys reach it with
`GH_HOST=github.localhost` and `HTTP_PROXY`. `tests/fixtures/recorded/` in the e2e crate holds
one real `budget-results` artifact of the public `nickderobertis/onepipeline-ui`, recorded
read-only before the provider existed. `tests/fixtures/github-wire.json` holds GitHub's answers; `just record-github-wire`
re-records it read-only from public comments and needs `gh auth`. Run it when a wire test fails
after a onevcs or `@octokit` package upgrade, or to check for GitHub drift, then review its diff.

## Releases and credentials

Semantic versions and changelogs are computed by release-plz from Conventional
Commits. The release PR has auto-merge armed and lands once its checks pass. Landing it tags
and cuts the GitHub Release, which fires `release.yml` to publish the crate; a re-run skips a
version already live. Ordinary pushes only propose a release PR.

`gh-secrets.json` contains names/mappings only. From this clone, the user may run:

```sh
gh-secrets sync
```

This task does not read, write or sync any secret. Bitwarden items use their notes
field. RELEASE_PLZ_TOKEN maps to GH_TOKEN: a fine-grained GitHub PAT restricted to
this repository with Contents and Pull requests read/write (and Metadata read),
or a classic PAT with public_repo for this public repository. Secret sync itself
needs repository Secrets write permission (classic repo scope also works), plus
Bitwarden read access to the named items. CARGO_REGISTRY_TOKEN needs crates.io
publish permission for this crate (initial publication requires permission to
create it). OPENAI_API_KEY needs model API access; CLAUDE_CODE_OAUTH_TOKEN needs
an active Claude Code subscription credential.

The required `llmlint` CI check awaits provider credentials (OPENAI_API_KEY or
CLAUDE_CODE_OAUTH_TOKEN); validation runs before the model call. Release PR
orchestration awaits RELEASE_PLZ_TOKEN; `release.yml` also awaits
CARGO_REGISTRY_TOKEN. Actions' built-in GITHUB_TOKEN is used only for ordinary
repository operations. A PAT is required for release orchestration so bot-created
PRs/tags can trigger downstream workflows. npm/PyPI credentials are not needed.
