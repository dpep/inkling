//! What a session wrote, as the `post-tool` hook sees it: the title and body
//! of a pull request it opened, a comment or review it left, a Jira comment.
//!
//! Recall's only source of prose. It is the session's own words and nobody
//! else's — the line `docs/watching.md` draws in "Recall" — so it is read from
//! the command the session ran, never from what a command printed.
//!
//! Kept apart from `detect`, which decides what to watch, on purpose: a link
//! in a description must never start a watch (`detect::arguments` skips
//! every body, title and subject), and nothing here feeds back into that.

use crate::domain::detect::shell::Word;
use crate::domain::detect::{self, Why, runs};
use crate::domain::model::Reference;

/// A command that writes words, the flags that carry them, and how it names
/// what it wrote on.
struct Write {
    verb: &'static str,
    title: &'static [&'static str],
    body: &'static [&'static str],
    on: On,
}

/// How a command names what it wrote on.
#[derive(Clone, Copy)]
enum On {
    /// Not at all: it writes on what it made.
    Created(Why),
    /// A pull request's or issue's URL, or its number and `--repo`.
    GitHub,
    /// A Jira key.
    JiraIssue,
}

const WRITES: [Write; 6] = [
    Write {
        verb: "gh pr create",
        title: &["--title", "-t"],
        body: &["--body", "-b"],
        on: On::Created(Why::Create),
    },
    Write {
        verb: "gh pr comment",
        title: &[],
        body: &["--body", "-b"],
        on: On::GitHub,
    },
    Write {
        verb: "gh pr review",
        title: &[],
        body: &["--body", "-b"],
        on: On::GitHub,
    },
    Write {
        verb: "gh issue create",
        title: &["--title", "-t"],
        body: &["--body", "-b"],
        on: On::Created(Why::IssueCreate),
    },
    Write {
        verb: "gh issue comment",
        title: &[],
        body: &["--body", "-b"],
        on: On::GitHub,
    },
    Write {
        verb: "acli jira workitem comment",
        title: &[],
        body: &["--body"],
        on: On::JiraIssue,
    },
];

/// What one command wrote, and on what.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    pub reference: Reference,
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
/// `touched` is what `detect::touched` found, which is how what a command
/// made is known. Nothing here reads what a command printed.
pub fn said(command: &str, touched: &[(Reference, Why)], hosts: &[String]) -> Vec<Said> {
    let mut found = Vec::new();
    for write in &WRITES {
        // In the order they ran, as their links were printed.
        let made: Vec<_> = touched
            .iter()
            .filter(|(_, why)| matches!(write.on, On::Created(create) if create == *why))
            .map(|(reference, _)| reference)
            .collect();
        let ran: Vec<_> = runs(command, write.verb).collect();
        // One that failed made nothing, and the links don't say which it was.
        if matches!(write.on, On::Created(_)) && made.len() != ran.len() {
            continue;
        }
        let mut made = made.into_iter();
        for words in ran {
            let on = match write.on {
                On::Created(_) => made.next().cloned(),
                _ => named(write, &words, hosts),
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
            let Some(reference) = on else {
                continue;
            };
            found.push(Said {
                reference,
                title: title
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty()),
                text: text.trim().to_string(),
            });
        }
    }
    found
}

/// What the command wrote on: for `gh pr create` the pull request it made,
/// for the rest a URL or Jira key among its plain arguments — never inside
/// the words.
fn named(write: &Write, words: &[Word], hosts: &[String]) -> Option<Reference> {
    let carries: Vec<&str> = write.title.iter().chain(write.body).copied().collect();
    let mut plain = Vec::new();
    let mut skip = false;
    for word in words {
        let Some(word) = word.literal() else {
            skip = false;
            continue;
        };
        if std::mem::take(&mut skip) {
            continue;
        }
        let flag = word.split_once('=').map_or(word, |(flag, _)| flag);
        if flag != word && (carries.contains(&flag) || flag == "--body-file") {
            continue;
        }
        if carries.contains(&word) || word == "-F" || word == "--body-file" {
            skip = true;
            continue;
        }
        plain.push(word);
    }
    if let On::JiraIssue = write.on {
        return plain.iter().find_map(|word| detect::parse_jira(word));
    }
    detect::detect(&plain.join(" "), hosts)
        .into_iter()
        .next()
        .or_else(|| detect::numbered(words, hosts))
}

/// The value of the first of `flags` given, as `--flag value` or
/// `--flag=value`. `None` when absent or when its value can't be read.
fn value(words: &[Word], flags: &[&str]) -> Option<String> {
    let mut words = words.iter();
    while let Some(word) = words.next() {
        let Some(word) = word.literal() else {
            continue;
        };
        if flags.contains(&word) {
            return words.next().and_then(Word::literal).map(str::to_string);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts() -> Vec<String> {
        vec!["github.com".into()]
    }

    fn pr(number: u64) -> Reference {
        Reference::github("github.com", "dpep", "inkling", number)
    }

    fn created() -> Vec<(Reference, Why)> {
        vec![(pr(12), Why::Create)]
    }

    #[test]
    fn a_pull_request_opened_with_inline_words_is_its_title_and_body() {
        let said = said(
            r#"gh pr create --draft --title "Recall: a local index" --body 'What it does'"#,
            &created(),
            &hosts(),
        );
        assert_eq!(
            said,
            vec![Said {
                reference: pr(12),
                title: Some("Recall: a local index".into()),
                text: "Recall: a local index\n\nWhat it does".into(),
            }]
        );
    }

    #[test]
    fn an_issue_s_words_are_remembered_like_a_pull_request_s() {
        let opened = said(
            "gh issue create -t Broken -b 'It fails' && gh issue create -t Slow && gh pr create -t Fix",
            &[
                (pr(14), Why::Create),
                (pr(12), Why::IssueCreate),
                (pr(13), Why::IssueCreate),
            ],
            &hosts(),
        );
        let on: Vec<_> = opened
            .iter()
            .map(|said| (said.reference.clone(), said.title.as_deref().unwrap()))
            .collect();
        assert_eq!(on, [(pr(14), "Fix"), (pr(12), "Broken"), (pr(13), "Slow")]);
        let commented = said(
            "gh issue comment https://github.com/dpep/inkling/issues/12 -b 'Still fails'",
            &[],
            &hosts(),
        );
        assert_eq!(commented[0].reference, pr(12));
        assert_eq!(commented[0].text, "Still fails");
    }

    #[test]
    fn words_are_not_kept_when_one_of_two_creates_failed() {
        let command = "gh issue create -t Broken; gh issue create -t Slow";
        assert!(said(command, &[(pr(13), Why::IssueCreate)], &hosts()).is_empty());
    }

    #[test]
    fn a_body_written_through_a_heredoc_is_read_back() {
        // How Claude Code writes nearly every pull request body.
        let command = "gh pr create --title \"Recall\" --body \"$(cat <<'EOF'\n## Summary\n\nIt remembers what it saw.\nEOF\n)\" --draft";
        let said = said(command, &created(), &hosts());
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
            let said = said(&command, &created(), &hosts());
            assert_eq!(said.len(), 1, "{hidden}");
            assert_eq!(said[0].text, "Recall", "{hidden}");
        }
    }

    #[test]
    fn a_comment_is_tied_to_the_pull_request_its_arguments_name() {
        let said = said(
            r#"gh pr comment https://github.com/dpep/inkling/pull/7 --body "See https://github.com/dpep/inkling/pull/9""#,
            &[],
            &hosts(),
        );
        assert_eq!(said.len(), 1);
        assert_eq!(said[0].reference, pr(7));
    }

    #[test]
    fn a_comment_on_a_bare_number_is_not_tied_to_anything() {
        let said = said(r#"gh pr comment 7 --body "lgtm""#, &[], &hosts());
        assert!(said.is_empty());
    }

    #[test]
    fn a_comment_on_a_number_in_a_named_repository_is_tied_to_it() {
        let said = said(
            r#"gh pr comment 7 --repo dpep/inkling --body "lgtm""#,
            &[],
            &hosts(),
        );
        assert_eq!(said.len(), 1);
        assert_eq!(said[0].reference, pr(7));
    }

    #[test]
    fn a_review_body_is_said_on_the_pull_request_it_reviews() {
        let said = said(
            "gh pr review --approve https://github.com/dpep/inkling/pull/7 -b 'Ship it'",
            &[],
            &hosts(),
        );
        assert_eq!(said.len(), 1);
        assert_eq!(said[0].text, "Ship it");
    }

    #[test]
    fn a_jira_comment_is_said_on_its_key() {
        let said = said(
            r#"acli jira workitem comment create --key PROJ-123 --body "Fixed in the API layer""#,
            &[],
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
            &created(),
            &hosts(),
        );
        assert!(said.is_empty());
    }

    #[test]
    fn the_segment_ends_at_the_next_command() {
        let said = said(
            "gh pr create --title Recall && gh pr view --body nope",
            &created(),
            &hosts(),
        );
        assert_eq!(said[0].text, "Recall");
    }

    #[test]
    fn equals_form_and_escapes_read_back() {
        let said = said(
            r#"gh pr create --title="A \"quoted\" title" --body=plain"#,
            &created(),
            &hosts(),
        );
        assert_eq!(said[0].text, "A \"quoted\" title\n\nplain");
    }

    #[test]
    fn a_quote_never_closed_says_nothing() {
        for body in [r#""half"#, "'half"] {
            let command = format!("gh pr create --title Recall --body {body}");
            let said = said(&command, &created(), &hosts());
            assert!(said.is_empty(), "{body}");
        }
    }

    #[test]
    fn a_redirection_is_no_word() {
        let said = said(
            "gh pr create --title Recall 2>out.log --body Why",
            &created(),
            &hosts(),
        );
        assert_eq!(said[0].text, "Recall\n\nWhy");
    }

    #[test]
    fn words_for_a_pull_request_nobody_knows_was_made_are_not_kept() {
        let said = said("gh pr create --title Recall --body Why", &[], &hosts());
        assert!(said.is_empty());
    }
}
