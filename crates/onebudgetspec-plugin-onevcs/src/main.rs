use std::{
    io::{self, Read, Write},
    num::NonZeroU32,
    path::PathBuf,
    process::ExitCode,
    sync::LazyLock,
};

use clap::{Arg, ArgAction, ArgMatches, FromArgMatches, Parser, Subcommand};
use onebudgetspec_core::delivery::{DeliveryResult, PublishRequest, Reporter};
use onebudgetspec_plugin_onevcs::{
    history::{self, ArtifactName, FoldLimit, HistoryRequest, Resolution},
    reporter::{self, OnevcsReporter},
};
use onevcs::host_query::{CommitSha, PositiveId, RepositorySlug};
use serde::Serialize;

/// Deliver onebudgetspec reports and read saved base-branch budget history through onevcs.
/// With no command, answers a PublishRequest on stdin with a DeliveryResult on stdout.
///
/// The default invocation is the reporter protocol `onebudgetspec report --reporter` speaks,
/// one JSON value each way. A delivery failure is `delivered: false` with a reason and
/// exit 0: it never changes a budget verdict.
///
/// GitHub is reached through `gh`, authenticated by GH_TOKEN or GITHUB_TOKEN.
#[derive(Debug, Parser)]
#[command(name = "onebudgetspec-plugin-onevcs", version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Write the saved history of a base branch, up to a base head.
    ///
    /// Run it inside a full-history checkout. The newest budget-history-rolling artifact whose
    /// commit the base head reaches is read first, folded onto the checkpoint it names. Where
    /// it does not account for every base push, the newest checkpoint is read, from one of
    /// those or a --history-artifact-name artifact, and the --artifact-name results of the
    /// base pushes after it are folded in; where there is none, the newest rolling file; where there is neither, every saved base push
    /// is folded. Exit 0: PATH holds a history-pack or a RollingHistory, or, with status
    /// "empty", does not exist because no history does yet. Exit 1: the history is
    /// unavailable, and PATH does not exist. Either way, standard output is a JSON report of
    /// the checkpoint, what was folded, every refused or lost run with its reason, and the
    /// REST request cost.
    History(HistoryArgs),
}

#[derive(Debug, clap::Args)]
struct HistoryArgs {
    /// Repository as OWNER/NAME.
    #[arg(long)]
    repo: RepositorySlug,
    /// Exact base branch name.
    #[arg(long)]
    base_ref: String,
    /// Base head commit every saved entry must reach.
    #[arg(long)]
    base_sha: CommitSha,
    /// Numeric workflow id whose push runs saved the history.
    #[arg(long)]
    workflow: PositiveId,
    // llmlint: ignore-block[invalid_states_unrepresentable] Both names become `ArtifactName` in `run_history` before any read; they are taken as text here because a blank name has always been the verb's own refusal, exit 1 with its JSON report, and a clap parse error would exit 2.
    /// Name of the artifact each base push saves its results in.
    #[arg(long)]
    artifact_name: String,
    /// Name of the artifact earlier releases saved the compact file in.
    #[arg(long, default_value = history::DEFAULT_HISTORY_ARTIFACT)]
    history_artifact_name: String,
    // llmlint: ignore-end[invalid_states_unrepresentable]
    #[command(flatten)]
    fold: FoldFlags,
    /// Where to write the history JSON.
    #[arg(long)]
    output: PathBuf,
}

/// `--fold-limit` and `--fold-all`, parsed as the one [`FoldLimit`] they state between them.
#[derive(Debug)]
struct FoldFlags(FoldLimit);

impl clap::Args for FoldFlags {
    fn augment_args(command: clap::Command) -> clap::Command {
        static DEFAULT: LazyLock<String> =
            LazyLock::new(|| history::DEFAULT_FOLD_LIMIT.to_string());
        command
            .arg(
                Arg::new(FOLD_LIMIT)
                    .long("fold-limit")
                    .value_name("N")
                    .value_parser(clap::value_parser!(NonZeroU32))
                    .default_value(DEFAULT.as_str())
                    .help(
                        "Most base pushes after the newest checkpoint to fold; with more, the history is unavailable",
                    ),
            )
            .arg(
                Arg::new(FOLD_ALL)
                    .long("fold-all")
                    .action(ArgAction::SetTrue)
                    .conflicts_with(FOLD_LIMIT)
                    .help(
                        "Fold every base push after the newest checkpoint, as a base push writing the next one needs",
                    ),
            )
    }

    fn augment_args_for_update(command: clap::Command) -> clap::Command {
        Self::augment_args(command)
    }
}

impl FromArgMatches for FoldFlags {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        Ok(Self(if matches.get_flag(FOLD_ALL) {
            FoldLimit::All
        } else {
            matches
                .get_one(FOLD_LIMIT)
                .copied()
                .map_or_else(FoldLimit::default, FoldLimit::AtMost)
        }))
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

const FOLD_LIMIT: &str = "fold_limit";
const FOLD_ALL: &str = "fold_all";

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            return match error.print() {
                Ok(()) => ExitCode::from(u8::try_from(error.exit_code()).unwrap_or(2)),
                Err(failure) => write_failed(&failure),
            };
        }
    };
    let (answer, status) = match cli.command {
        None => (write_json(&report_stdin()), ExitCode::SUCCESS),
        Some(Command::History(args)) => run_history(args),
    };
    match answer {
        Ok(()) => status,
        Err(failure) => write_failed(&failure),
    }
}

fn report_stdin() -> DeliveryResult {
    let mut bytes = Vec::new();
    if let Err(error) = io::stdin().lock().read_to_end(&mut bytes) {
        return reporter::undelivered(&format!("could not read the request: {error}"));
    }
    match serde_json::from_slice::<PublishRequest>(&bytes) {
        Ok(request) => OnevcsReporter.publish(&request),
        Err(error) => reporter::undelivered(&format!("malformed PublishRequest: {error}")),
    }
}

fn run_history(args: HistoryArgs) -> (io::Result<()>, ExitCode) {
    let names = (
        args.artifact_name.parse::<ArtifactName>(),
        args.history_artifact_name.parse::<ArtifactName>(),
    );
    let report = if let (Ok(artifact_name), Ok(history_artifact_name)) = names {
        let request = HistoryRequest {
            repository: args.repo,
            base_ref: args.base_ref,
            base_sha: args.base_sha,
            workflow: args.workflow,
            artifact_name,
            history_artifact_name,
            fold_limit: args.fold.0,
            checkout: PathBuf::from("."),
        };
        history::read_to_file(&request, &args.output)
    } else {
        history::refuse_to_file(history::USAGE_REFUSAL.into(), &args.output)
    };
    let answer = write_json(&report);
    if let Resolution::Unavailable { reason, .. } = &report.resolution {
        let diagnostic = writeln!(io::stderr().lock(), "error: history unavailable: {reason}");
        return (answer.and(diagnostic), ExitCode::FAILURE);
    }
    (answer, ExitCode::SUCCESS)
}

fn write_json(value: &impl Serialize) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, value)?;
    writeln!(stdout)
}

fn write_failed(error: &io::Error) -> ExitCode {
    // Reporting is best-effort when the diagnostic stream itself is broken.
    let _ = writeln!(
        io::stderr().lock(),
        "error: could not write output: {error}; restore the output stream and retry."
    );
    ExitCode::FAILURE
}
