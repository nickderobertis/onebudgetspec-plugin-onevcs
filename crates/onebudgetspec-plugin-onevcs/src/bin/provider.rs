//! `onebudgetspec-provider`: onebudgetspec's history provider over onevcs. One JSON request
//! of the provider protocol on stdin, one JSON answer on stdout; a request it cannot answer
//! exits 1 with the reason as one line on stderr.
// llmlint: ignore-file[new_command_or_client_gets_its_own_project] The provider must be installed by the plugin's own `cargo install`, which installs one package's binaries together, so it is a second `[[bin]]` of this crate; its journeys sit in the e2e project beside the plugin's, which builds both.
use std::io::{self, Read, Write};
use std::process::ExitCode;

use onebudgetspec_plugin_onevcs::{OnevcsProvider, provider};

fn main() -> ExitCode {
    if let Some(flag) = std::env::args().nth(1) {
        let text = match flag.as_str() {
            "--version" | "-V" => format!("onebudgetspec-provider {}\n", env!("CARGO_PKG_VERSION")),
            "--help" | "-h" => HELP.to_owned(),
            other => return fail(&format!("unknown argument {other:?}; see --help")),
        };
        return match io::stdout().lock().write_all(text.as_bytes()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => fail(&format!("could not write output: {error}")),
        };
    }
    let mut request = Vec::new();
    if let Err(error) = io::stdin().lock().read_to_end(&mut request) {
        return fail(&format!("could not read the request: {error}"));
    }
    let answer = match provider::answer(&OnevcsProvider, &request) {
        Ok(answer) => answer,
        Err(error) => return fail(&error.reason),
    };
    let mut stdout = io::stdout().lock();
    match serde_json::to_writer(&mut stdout, &answer)
        .map_err(io::Error::from)
        .and_then(|()| writeln!(stdout))
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => fail(&format!("could not write the answer: {error}")),
    }
}

const HELP: &str = "\
onebudgetspec's history provider over onevcs.

Usage: onebudgetspec-provider < REQUEST.json

Reads one provider protocol request on stdin and writes its JSON answer on stdout:
workspace, entries, entry or commits (see onebudgetspec_core::history::provider).
GitHub is reached through onevcs, authenticated by GH_TOKEN or GITHUB_TOKEN; a checkout
is read through onevcs too. Exit 1 with the reason on stderr when it cannot answer.
";

/// Exit 1 with `reason` as the one line on stderr. A failure to read the request or write
/// the answer reaches here untested: it needs a pipe closed under a running process, which
/// no journey can arrange deterministically; each names the error it met.
fn fail(reason: &str) -> ExitCode {
    // Reporting is best-effort when the diagnostic stream itself is broken.
    let _ = writeln!(io::stderr().lock(), "onebudgetspec-provider: {reason}");
    ExitCode::FAILURE
}
