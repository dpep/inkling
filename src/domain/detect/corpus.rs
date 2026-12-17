//! Every command shape the hook has been caught misreading, and what each
//! reads as: what it touched, pushed and acted on, and what it said. The
//! table is `corpus.txt`; a case is a command, optionally `-----` and its
//! output, then `>>>>>` and the expected reading. `#` lines in an expectation
//! are notes. On a mismatch the whole actual reading is written to
//! `target/corpus.actual.txt` to diff against the table.

use super::{Named, acted, pushed, touched, worth_reading};
use crate::domain::said::said;
use crate::domain::watch::Receipt;

const TABLE: &str = include_str!("corpus.txt");

/// What a command's output is when a case gives none: a pull request URL and
/// a landed push, so every reader has something to find.
const OUTPUT: &str =
    "https://github.com/o/r/pull/99\nTo github.com:o/r.git\n   1a2b3c4..5d6e7f8  main -> main\n";

fn reading(command: &str, output: &str) -> String {
    let hosts = vec!["github.com".to_string()];
    let mut lines = Vec::new();
    if !worth_reading(command) {
        lines.push("not worth reading".to_string());
    }
    let touched = touched(command, output, &hosts);
    for (reference, why) in &touched {
        lines.push(format!("touched {} <{}>", reference.key(), why.as_str()));
    }
    for push in pushed(command, output, &hosts) {
        lines.push(format!("pushed {}:{}", push.repository(), push.branch));
    }
    for receipt in acted(command, &hosts, || Some("current".into())) {
        let line = match receipt {
            Receipt::Moved { named, axis, .. } => match named {
                Named::Reference(reference) => format!("{axis:?} {}", reference.key()),
                Named::Number { number, repo } => format!("{axis:?} #{number} in {repo:?}"),
                Named::Branch { branch, repo } => format!("{axis:?} branch {branch} in {repo:?}"),
            },
            other => format!("{other:?}"),
        };
        lines.push(format!("acted {line}"));
    }
    let created = touched
        .iter()
        .find(|(_, why)| *why == super::Why::Create)
        .map(|(reference, _)| reference);
    for said in said(command, created, &hosts) {
        lines.push(format!(
            "said {} title={:?} text={:?}",
            said.reference.key(),
            said.title,
            said.text
        ));
    }
    if lines.is_empty() {
        lines.push("nothing".into());
    }
    lines.join("\n")
}

#[test]
fn every_shape_in_the_corpus_reads_as_recorded() {
    let mut actual = Vec::new();
    let mut wrong = Vec::new();
    for case in TABLE.trim_end().split("\n=====\n") {
        let (input, expected) = case.split_once("\n>>>>>\n").unwrap_or((case, ""));
        let (command, output) = input.split_once("\n-----\n").unwrap_or((input, OUTPUT));
        let command = match command.strip_prefix("#CRLF\n") {
            Some(rest) => rest.replace('\n', "\r\n"),
            None => command.to_string(),
        };
        let notes: Vec<&str> = expected.lines().filter(|l| l.starts_with('#')).collect();
        let expected: Vec<&str> = expected.lines().filter(|l| !l.starts_with('#')).collect();
        let got = reading(&command, output);
        if got != expected.join("\n") {
            wrong.push(format!(
                "{command:?}\n  expected: {expected:?}\n  actual:   {got:?}"
            ));
        }
        let mut written = vec![input.to_string(), ">>>>>".into()];
        written.extend(notes.iter().map(|n| n.to_string()));
        written.push(got);
        actual.push(written.join("\n"));
    }
    if !wrong.is_empty() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/target/corpus.actual.txt");
        let _ = std::fs::write(path, actual.join("\n=====\n") + "\n");
        panic!(
            "{} of the corpus read differently (whole reading in {path}):\n{}",
            wrong.len(),
            wrong.join("\n")
        );
    }
}
