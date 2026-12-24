//! What the published plugin 0.4.0 answered over a journey's runs, held in
//! `tests/fixtures/plugin-0.4.0`: the reference a journey compares this build with.
//!
//! With `RECORD_PLUGIN_0_4_0` naming the directory that release is installed in, as `just
//! record-plugin-0-4-0` sets it, a journey asks that release and writes its answers there.
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    process::Command,
};

use onebudgetspec_core::history::cache::Program;
use serde_json::{Value, json};

use super::{HistoryAnswer, Host, assert_executable};

const RERECORD: &str = "if the journey's runs were meant to change, run `just record-plugin-0-4-0`";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/plugin-0.4.0")
        .join(name)
}

/// The published release's executable `name`, where its answers are being recorded.
fn published(name: &str) -> Option<PathBuf> {
    const VARIABLE: &str = "RECORD_PLUGIN_0_4_0";
    let program = PathBuf::from(std::env::var_os(VARIABLE)?).join(name);
    assert_executable(VARIABLE, &program);
    let version = Command::new(&program).arg("--version").output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        format!("{name} 0.4.0"),
        "{VARIABLE} holds another release"
    );
    Some(program)
}

/// The answer `read`, one record of a history recording, holds, or what is wrong with it.
fn recorded_answer(read: &Value) -> Result<HistoryAnswer, String> {
    let members = read.as_object().ok_or("is no object")?;
    let member = |name: &str| members.get(name).ok_or(format!("holds no {name}"));
    let code = member("code")?;
    let code = serde_json::from_value(code.clone())
        .map_err(|error| format!("holds a code that is none: {error}"))?;
    let report = member("report")?;
    if !report.is_object() && !report.is_null() {
        return Err("holds a report that is no object".into());
    }
    let stderr = member("stderr")?
        .as_str()
        .ok_or("holds a stderr that is no text")?;
    let output: Option<String> = serde_json::from_value(member("output")?.clone())
        .map_err(|error| format!("holds an output that is no text: {error}"))?;
    let history = output
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| format!("holds an output that is no JSON: {error}"))?;
    Ok(HistoryAnswer {
        code,
        report: report.clone(),
        stderr: stderr.to_owned(),
        history,
        bytes: output.map(String::into_bytes),
    })
}

/// The `history` verb's answers to one line of reads, in the order they are asked.
pub struct RecordedReads {
    file: PathBuf,
    published: Option<PathBuf>,
    reads: RefCell<Vec<Value>>,
    next: Cell<usize>,
}

impl RecordedReads {
    pub fn new(name: &str) -> Self {
        let file = fixture(&format!("history/{name}.json"));
        let published = published("onebudgetspec-plugin-onevcs");
        let reads = if published.is_some() {
            Vec::new()
        } else {
            let text = std::fs::read(&file)
                .unwrap_or_else(|error| panic!("{}: {error}; {RERECORD}", file.display()));
            let reads: Vec<Value> = serde_json::from_slice(&text)
                .unwrap_or_else(|error| panic!("{}: {error}; {RERECORD}", file.display()));
            for (at, read) in reads.iter().enumerate() {
                if let Err(why) = recorded_answer(read) {
                    panic!("{}: read {at} {why}; {RERECORD}", file.display());
                }
            }
            reads
        };
        Self {
            file,
            published,
            reads: RefCell::new(reads),
            next: Cell::new(0),
        }
    }

    /// 0.4.0's answer to the next read, which `ask` puts to the plugin given.
    pub fn next(&self, ask: impl Fn(&Path) -> HistoryAnswer) -> HistoryAnswer {
        let at = self.next.replace(self.next.get() + 1);
        if let Some(published) = &self.published {
            let answer = ask(published);
            self.reads.borrow_mut().push(json!({
                "code": answer.code,
                "stderr": answer.stderr,
                "report": answer.report,
                "output": answer.bytes.map(|bytes| String::from_utf8(bytes).unwrap()),
            }));
            let mut text = serde_json::to_string_pretty(&*self.reads.borrow()).unwrap();
            text.push('\n');
            std::fs::create_dir_all(self.file.parent().unwrap()).unwrap();
            std::fs::write(&self.file, text).unwrap();
        }
        let reads = self.reads.borrow();
        let read = reads
            .get(at)
            .unwrap_or_else(|| panic!("{} holds no read {at}; {RERECORD}", self.file.display()));
        recorded_answer(read).unwrap()
    }
}

/// 0.4.0's provider over one host, as a provider program giving the answers it gave. The
/// answers are recorded, not the documents core makes of them: core computes those with the
/// platform's own `ln` and `exp`.
pub struct RecordedProvider {
    file: PathBuf,
    published: Option<PathBuf>,
}

impl RecordedProvider {
    pub fn new(name: &str) -> Self {
        let file = fixture(&format!("provider/{name}.json"));
        let published = published("onebudgetspec-provider");
        if published.is_some() {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, "{}").unwrap();
        }
        Self { file, published }
    }

    /// The program answering for `host` as it stands at `moment`.
    pub fn program(&self, host: &Host, moment: &str) -> Program {
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/recorded_provider.py");
        let mut program = vec![
            "python3".to_owned(),
            script.to_str().unwrap().to_owned(),
            self.file.to_str().unwrap().to_owned(),
            moment.to_owned(),
        ];
        if let Some(published) = &self.published {
            program.extend(host.provider_command(published));
        }
        Program::new(program).unwrap()
    }
}
