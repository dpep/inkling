//! What a session wrote, as the `post-tool` hook sees it: the title and body
//! of a pull request it opened, a comment or review it left, a Jira comment.
//!
//! Recall's only source of prose. It is the session's own words and nobody
//! else's — the line `docs/watching.md` draws in "Recall" — so it is read from
//! the command the session ran, never from what a command printed.
//!
//! Kept apart from `detect`, which decides what to watch, on purpose: a link
//! in a description must never start a watch (`detect::arguments` stops at
//! the first body or title), and nothing here feeds back into that.

use crate::domain::detect::{self, run_at};
use crate::domain::model::Reference;

/// A command that writes words, the flags that carry them, and how it names
/// what it wrote on.
struct Write {
    verb: &'static str,
    title: &'static [&'static str],
    body: &'static [&'static str],
}

const WRITES: [Write; 4] = [
    // Names no pull request in its arguments: it writes on the one it made.
    Write {
        verb: "gh pr create",
        title: &["--title", "-t"],
        body: &["--body", "-b"],
    },
    Write {
        verb: "gh pr comment",
        title: &[],
        body: &["--body", "-b"],
    },
    Write {
        verb: "gh pr review",
        title: &[],
        body: &["--body", "-b"],
    },
    Write {
        verb: "acli jira workitem comment",
        title: &[],
        body: &["--body"],
    },
];

/// What one command wrote, on what, and with which verb.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    pub reference: Reference,
    pub verb: &'static str,
    /// The title it was given, when the command gave one.
    pub title: Option<String>,
    /// Everything it wrote, title included.
    pub text: String,
}

/// Everything `command` wrote that can be read off it and tied to a pull
/// request or issue. Text behind `--body-file`, a variable or any command
/// substitution but `$(cat <<'EOF' … EOF)` can't be, and is skipped: recall
/// makes no extra reads to fill a gap. So is a comment on a pull request
/// named only by number — the hook never builds a reference from one.
///
/// `created` is the pull request `gh pr create` made, as `detect::touched`
/// found it. Nothing here reads what a command printed.
pub fn said(command: &str, created: Option<&Reference>, hosts: &[String]) -> Vec<Said> {
    let mut found = Vec::new();
    for write in &WRITES {
        let Some(at) = run_at(command, write.verb) else {
            continue;
        };
        let Some(words) = words(&command[at + write.verb.len()..]) else {
            continue;
        };
        let title = value(&words, write.title);
        let body = value(&words, write.body);
        let text = match (&title, body) {
            (Some(title), Some(body)) => format!("{title}\n\n{body}"),
            (Some(text), None) => text.clone(),
            (None, Some(text)) => text,
            (None, None) => continue,
        };
        if text.trim().is_empty() {
            continue;
        }
        let Some(reference) = named(write, &words, created, hosts) else {
            continue;
        };
        found.push(Said {
            reference,
            verb: write.verb,
            title: title
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty()),
            text: text.trim().to_string(),
        });
    }
    found
}

/// What the command wrote on: for `gh pr create` the pull request it made,
/// for the rest a URL or Jira key among its plain arguments — never inside
/// the words.
fn named(
    write: &Write,
    words: &[Word],
    created: Option<&Reference>,
    hosts: &[String],
) -> Option<Reference> {
    if write.verb == "gh pr create" {
        return created.cloned();
    }
    let carries: Vec<&str> = write.title.iter().chain(write.body).copied().collect();
    let mut plain = Vec::new();
    let mut skip = false;
    for word in words {
        let Some(word) = word.as_deref() else {
            skip = false;
            continue;
        };
        if std::mem::take(&mut skip) {
            continue;
        }
        if carries.contains(&word) || word == "-F" || word == "--body-file" {
            skip = true;
            continue;
        }
        plain.push(word);
    }
    if write.verb.starts_with("acli") {
        return plain.iter().find_map(|word| detect::parse_jira(word));
    }
    detect::detect(&plain.join(" "), hosts)
        .into_iter()
        .next()
        .or_else(|| {
            // A word only the shell knows is no number.
            let words = words.iter().map(|word| word.as_deref().unwrap_or("$"));
            detect::numbered(words, hosts)
        })
}

/// The value of the first of `flags` given, as `--flag value` or
/// `--flag=value`. `None` when absent or when its value can't be read.
fn value(words: &[Word], flags: &[&str]) -> Option<String> {
    let mut words = words.iter();
    while let Some(word) = words.next() {
        let Some(word) = word.as_deref() else {
            continue;
        };
        if flags.contains(&word) {
            return words.next().cloned().flatten();
        }
        if let Some((flag, rest)) = word.split_once('=')
            && flags.contains(&flag)
            && flag.starts_with("--")
        {
            return Some(rest.to_string());
        }
    }
    None
}

/// A shell word as the command would see it, or `None` for one whose value
/// only the shell knows: a variable, a command substitution, a backtick.
type Word = Option<String>;

/// The words of one simple command, up to the end of its shell segment or a
/// redirection. Not a shell: enough quoting to read a body back, and the one
/// heredoc form agents write bodies with — `--body "$(cat <<'EOF'` … `EOF` …
/// `)"`. `None` for a quote never closed, whose words can't be told apart.
fn words(command: &str) -> Option<Vec<Word>> {
    let chars: Vec<char> = command.chars().collect();
    let mut out = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut opaque = false;
    let mut i = 0;
    let finish = |out: &mut Vec<Word>, word: &mut String, started: &mut bool, opaque: &mut bool| {
        if *started {
            out.push((!*opaque).then(|| std::mem::take(word)));
        }
        word.clear();
        *started = false;
        *opaque = false;
    };
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\n' | ';' | '|' | '&' => break,
            '<' | '>' => {
                // `2>&1`: the digits were a file descriptor, not a word.
                if !opaque && word.chars().all(|c| c.is_ascii_digit()) {
                    started = false;
                }
                break;
            }
            ' ' | '\t' => finish(&mut out, &mut word, &mut started, &mut opaque),
            '\\' => {
                started = true;
                i += 1;
                match chars.get(i) {
                    Some('\n') => {}
                    Some(&next) => word.push(next),
                    None => {}
                }
            }
            '\'' => {
                started = true;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    word.push(chars[i]);
                    i += 1;
                }
                if i == chars.len() {
                    return None;
                }
            }
            '"' => {
                started = true;
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    match chars[i] {
                        '\\' if matches!(chars.get(i + 1), Some('"' | '\\' | '$' | '`')) => {
                            word.push(chars[i + 1]);
                            i += 1;
                        }
                        '\\' if chars.get(i + 1) == Some(&'\n') => i += 1,
                        '$' if chars.get(i + 1) == Some(&'(') => match heredoc(&chars, i) {
                            Some((body, end)) => {
                                word.push_str(&body);
                                i = end;
                            }
                            None => {
                                opaque = true;
                                i = closing(&chars, i + 1);
                            }
                        },
                        '$' if chars
                            .get(i + 1)
                            .is_some_and(|n| n.is_alphanumeric() || "_{".contains(*n)) =>
                        {
                            opaque = true;
                        }
                        '`' => opaque = true,
                        other => word.push(other),
                    }
                    i += 1;
                }
                if i >= chars.len() {
                    return None;
                }
            }
            '$' if chars.get(i + 1) == Some(&'(') => {
                started = true;
                match heredoc(&chars, i) {
                    Some((body, end)) => {
                        word.push_str(&body);
                        i = end;
                    }
                    None => {
                        opaque = true;
                        i = closing(&chars, i + 1);
                    }
                }
            }
            '$' | '`' => {
                started = true;
                opaque = true;
            }
            other => {
                started = true;
                word.push(other);
            }
        }
        i += 1;
    }
    finish(&mut out, &mut word, &mut started, &mut opaque);
    Some(out)
}

/// `$(cat <<'EOF'` at `at`: the heredoc's body, and where its `)` is. `None`
/// for any other substitution.
fn heredoc(chars: &[char], at: usize) -> Option<(String, usize)> {
    let rest: String = chars[at..].iter().collect();
    let inner = rest.strip_prefix("$(")?.trim_start();
    let inner = inner.strip_prefix("cat")?.trim_start();
    let inner = inner
        .strip_prefix("<<")?
        .trim_start_matches('-')
        .trim_start();
    let (first, body) = inner.split_once('\n')?;
    let delimiter = first.trim().trim_matches(|c| c == '\'' || c == '"');
    if delimiter.is_empty() || delimiter.contains(char::is_whitespace) {
        return None;
    }
    let mut text = Vec::new();
    let mut consumed = rest.len() - body.len();
    for line in body.split_inclusive('\n') {
        consumed += line.len();
        if line.trim() == delimiter {
            let after: String = rest[consumed..].chars().collect();
            let close = after.find(')')?;
            let end = at + rest[..consumed].chars().count() + after[..close].chars().count();
            return Some((text.join("").trim_end().to_string(), end));
        }
        text.push(line);
    }
    None
}

/// Where the `)` that closes the `(` at `open` is, or the end.
fn closing(chars: &[char], open: usize) -> usize {
    let mut depth = 0;
    for (i, c) in chars.iter().enumerate().skip(open) {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
    }
    chars.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts() -> Vec<String> {
        vec!["github.com".into()]
    }

    fn pr(number: u64) -> Reference {
        Reference::pull_request("github.com", "dpep", "inkling", number)
    }

    fn created() -> Option<Reference> {
        Some(pr(12))
    }

    #[test]
    fn a_pull_request_opened_with_inline_words_is_its_title_and_body() {
        let said = said(
            r#"gh pr create --draft --title "Recall: a local index" --body 'What it does'"#,
            created().as_ref(),
            &hosts(),
        );
        assert_eq!(
            said,
            vec![Said {
                reference: pr(12),
                verb: "gh pr create",
                title: Some("Recall: a local index".into()),
                text: "Recall: a local index\n\nWhat it does".into(),
            }]
        );
    }

    #[test]
    fn a_body_written_through_a_heredoc_is_read_back() {
        // How Claude Code writes nearly every pull request body.
        let command = "gh pr create --title \"Recall\" --body \"$(cat <<'EOF'\n## Summary\n\nIt remembers what it saw.\nEOF\n)\" --draft";
        let said = said(command, created().as_ref(), &hosts());
        assert_eq!(said.len(), 1);
        assert_eq!(
            said[0].text,
            "Recall\n\n## Summary\n\nIt remembers what it saw."
        );
    }

    #[test]
    fn a_body_only_the_shell_knows_is_skipped_but_the_title_is_kept() {
        for hidden in [
            "--body \"$BODY\"",
            "--body-file body.md",
            "--body \"$(git log -1 --format=%B)\"",
            "--body `cat body.md`",
        ] {
            let command = format!("gh pr create --title Recall {hidden}");
            let said = said(&command, created().as_ref(), &hosts());
            assert_eq!(said.len(), 1, "{hidden}");
            assert_eq!(said[0].text, "Recall", "{hidden}");
        }
    }

    #[test]
    fn a_comment_is_tied_to_the_pull_request_its_arguments_name() {
        let said = said(
            r#"gh pr comment https://github.com/dpep/inkling/pull/7 --body "See https://github.com/dpep/inkling/pull/9""#,
            None,
            &hosts(),
        );
        assert_eq!(said.len(), 1);
        assert_eq!(said[0].reference, pr(7));
        assert_eq!(said[0].verb, "gh pr comment");
    }

    #[test]
    fn a_comment_on_a_bare_number_is_not_tied_to_anything() {
        let said = said(r#"gh pr comment 7 --body "lgtm""#, None, &hosts());
        assert!(said.is_empty());
    }

    #[test]
    fn a_comment_on_a_number_in_a_named_repository_is_tied_to_it() {
        let said = said(
            r#"gh pr comment 7 --repo dpep/inkling --body "lgtm""#,
            None,
            &hosts(),
        );
        assert_eq!(said.len(), 1);
        assert_eq!(said[0].reference, pr(7));
    }

    #[test]
    fn a_review_body_is_said_on_the_pull_request_it_reviews() {
        let said = said(
            "gh pr review --approve https://github.com/dpep/inkling/pull/7 -b 'Ship it'",
            None,
            &hosts(),
        );
        assert_eq!(said.len(), 1);
        assert_eq!(said[0].text, "Ship it");
    }

    #[test]
    fn a_jira_comment_is_said_on_its_key() {
        let said = said(
            r#"acli jira workitem comment create --key PROJ-123 --body "Fixed in the API layer""#,
            None,
            &hosts(),
        );
        assert_eq!(said.len(), 1);
        assert_eq!(
            said[0].reference,
            Reference::JiraIssue {
                key: "PROJ-123".into()
            }
        );
    }

    #[test]
    fn a_command_quoted_in_another_writes_nothing() {
        let said = said(
            "echo done && git commit -m 'gh pr create --title x'",
            created().as_ref(),
            &hosts(),
        );
        assert!(said.is_empty());
    }

    #[test]
    fn the_segment_ends_at_the_next_command() {
        let said = said(
            "gh pr create --title Recall && gh pr view --body nope",
            created().as_ref(),
            &hosts(),
        );
        assert_eq!(said[0].text, "Recall");
    }

    #[test]
    fn equals_form_and_escapes_read_back() {
        let said = said(
            r#"gh pr create --title="A \"quoted\" title" --body=plain"#,
            created().as_ref(),
            &hosts(),
        );
        assert_eq!(said[0].text, "A \"quoted\" title\n\nplain");
    }

    #[test]
    fn a_quote_never_closed_says_nothing() {
        for body in [r#""half"#, "'half"] {
            let command = format!("gh pr create --title Recall --body {body}");
            let said = said(&command, created().as_ref(), &hosts());
            assert!(said.is_empty(), "{body}");
        }
    }

    #[test]
    fn a_redirection_ends_the_words() {
        let said = said(
            "gh pr create --title Recall 2>out.log --body Why",
            created().as_ref(),
            &hosts(),
        );
        assert_eq!(said[0].text, "Recall");
    }

    #[test]
    fn words_for_a_pull_request_nobody_knows_was_made_are_not_kept() {
        let said = said("gh pr create --title Recall --body Why", None, &hosts());
        assert!(said.is_empty());
    }
}
