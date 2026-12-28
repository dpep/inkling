//! Finding the things an argument or a command's output points at.
//!
//! The hard half — pulling URLs out of prose and parsing them into parts — is
//! `iriq`'s. What is left is a structural match on the path shape, which is
//! why repo roots, `/issues/new`, and `/commit/<sha>` need no rejection rules:
//! they simply don't match.

use crate::domain::model::{Reference, State};
use crate::domain::watch::{Axis, Head, Receipt};
use iriq::Extractor;

pub(crate) mod shell;
use shell::Word;

#[cfg(test)]
mod corpus;

/// What a positional argument turned out to mean.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A fully-qualified pull request.
    Reference(Reference),
    /// A reference missing some of its parts — `inkling#2`, `dpep/inkling#2`,
    /// or a bare `2`. Ambiguous until matched against what is watched;
    /// guessing the rest would watch the wrong pull request.
    Partial {
        owner: Option<String>,
        repo: Option<String>,
        number: u64,
    },
    /// A person's texts, `text:who`: Contacts or the number says whose.
    Texts(String),
    /// A person's mail, `mail:who`: Contacts or the address says whose.
    Mail(String),
    /// A Slack channel by `#name` or id: a lookup says which, or its name.
    Channel(String),
    /// None of the above.
    Unknown(String),
}

/// Classify one positional argument.
///
/// Order matters: inkling's own `text:`, `mail:` and `slack:` forms first, then a URL,
/// which is unambiguous, then the short form Inkling prints in its own
/// output, then a bare number, then a channel's handle or id.
///
/// An argument that plainly means a pull request but doesn't parse is an
/// error rather than a channel — `github.com/dpep/inklng#2` is a typo, not a
/// channel somebody named that.
pub fn parse_target(arg: &str, hosts: &[String]) -> Result<Target, String> {
    let trimmed = arg.trim();

    if let Some(who) = strip_prefix_ignore_case(trimmed, "text:") {
        return Ok(Target::Texts(who.to_string()));
    }
    if let Some(who) = strip_prefix_ignore_case(trimmed, "mail:") {
        return Ok(Target::Mail(who.to_string()));
    }
    match trimmed.to_lowercase().as_str() {
        "slack:dms" => return Ok(Target::Reference(Reference::SlackInbox { mentions: false })),
        "slack:mentions" => return Ok(Target::Reference(Reference::SlackInbox { mentions: true })),
        _ => {}
    }
    // The form inkling prints a named channel in.
    if let Some(name) = trimmed.strip_prefix("slack:#") {
        return Ok(Target::Channel(format!("#{name}")));
    }
    if let Some(reference) = detect(trimmed, hosts).into_iter().next() {
        return Ok(Target::Reference(reference));
    }
    if let Some(reference) = parse_short_ref(trimmed, hosts) {
        return Ok(Target::Reference(reference));
    }
    if let Some(reference) = parse_jira(trimmed) {
        return Ok(Target::Reference(reference));
    }
    if let Some(reference) = crate::domain::slack::parse_reference(trimmed) {
        return Ok(Target::Reference(reference));
    }
    if let Some(reference) = crate::domain::slack::parse_channel(trimmed) {
        return Ok(Target::Reference(reference));
    }

    if let Some(partial) = parse_partial(trimmed) {
        return Ok(partial);
    }

    if looks_like_github(trimmed) {
        return Err(format!(
            "{trimmed}: looks like a pull request or issue but isn't one — expected \
             https://<host>/<owner>/<repo>/pull/<number>, or /issues/<number>"
        ));
    }
    if crate::domain::slack::looks_like_slack(trimmed) {
        return Err(format!(
            "{trimmed}: looks like a Slack message but isn't one — expected a \
             permalink, https://<workspace>.slack.com/archives/<channel>/p<digits>, \
             or a channel's link, https://<workspace>.slack.com/archives/<channel>"
        ));
    }
    if looks_like_a_jira_issue(trimmed) {
        return Err(format!(
            "{trimmed}: looks like a Jira issue but isn't one — expected a key \
             like AI-123, or an .atlassian.net/browse/ URL"
        ));
    }
    if trimmed.starts_with('#') || crate::domain::slack::is_channel(trimmed) {
        return Ok(Target::Channel(trimmed.to_string()));
    }
    Ok(Target::Unknown(trimmed.to_string()))
}

fn strip_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

/// `AI-123`, or the browse URL Jira puts in the address bar.
///
/// Uppercase only, which is how Jira itself writes keys — accepting `eng-1`
/// would swallow channel handles of the same shape.
pub(crate) fn parse_jira(arg: &str) -> Option<Reference> {
    let key = match arg.split_once("/browse/") {
        Some((site, tail)) if is_jira_site(site) => tail.split(['/', '?', '#']).next()?,
        Some(_) => return None,
        None => arg,
    };
    is_jira_key(key).then(|| Reference::JiraIssue {
        key: key.to_string(),
    })
}

/// A site and nothing else, so a sentence that ends in a link isn't one.
fn is_jira_site(site: &str) -> bool {
    let site = site.to_lowercase();
    let host = ["https://", "http://"]
        .iter()
        .find_map(|scheme| site.strip_prefix(scheme))
        .unwrap_or(&site);
    host.ends_with(".atlassian.net")
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
}

fn is_jira_key(key: &str) -> bool {
    let Some((project, number)) = key.split_once('-') else {
        return false;
    };
    project.starts_with(|c: char| c.is_ascii_uppercase())
        && project
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        && !number.is_empty()
        && number.chars().all(|c| c.is_ascii_digit())
}

/// `github.com/owner/repo#12` — the form Inkling prints, accepted back.
fn parse_short_ref(arg: &str, hosts: &[String]) -> Option<Reference> {
    let (path, number) = arg.rsplit_once('#')?;
    let number: u64 = number.parse().ok()?;
    let parts: Vec<&str> = path.split('/').collect();
    let [host, owner, repo] = parts.as_slice() else {
        return None;
    };
    let host = host.to_lowercase();
    hosts
        .iter()
        .any(|h| h.to_lowercase() == host)
        .then(|| Reference::github(&host, owner, repo, number))
}

/// `2`, `#2`, `inkling#2`, or `dpep/inkling#2` — everything short of a host.
fn parse_partial(arg: &str) -> Option<Target> {
    let (prefix, digits) = match arg.rsplit_once('#') {
        Some((prefix, digits)) => (prefix, digits),
        // A bare number, with no `#` to split on.
        None => ("", arg),
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let number: u64 = digits.parse().ok()?;

    let (owner, repo) = match prefix.split('/').collect::<Vec<_>>().as_slice() {
        [""] => (None, None),
        [repo] => (None, Some((*repo).to_string())),
        [owner, repo] => (Some((*owner).to_string()), Some((*repo).to_string())),
        // Three parts means a host, which `parse_short_ref` already handled;
        // reaching here means its host wasn't configured.
        _ => return None,
    };
    Some(Target::Partial {
        owner,
        repo,
        number,
    })
}

/// Enough of a pull-request shape that treating it as a channel would hide a
/// typo rather than do what was asked.
fn looks_like_github(arg: &str) -> bool {
    let lower = arg.to_lowercase();
    lower.contains("/pull/") || lower.contains("/issues/") || lower.contains("github.")
}

fn looks_like_a_jira_issue(arg: &str) -> bool {
    let lower = arg.to_lowercase();
    lower.contains("/browse/") || lower.contains("atlassian.net")
}

/// Extract every distinct reference in `text`, in the order they appear.
///
/// `hosts` is the set of GitHub hosts to honor, so an enterprise install can
/// be recognized without treating every lookalike domain as GitHub.
pub fn detect(text: &str, hosts: &[String]) -> Vec<Reference> {
    links(text, &["pull", "issues"], hosts)
}

/// `detect`, of links to these kinds of page only.
fn links(text: &str, kinds: &[&str], hosts: &[String]) -> Vec<Reference> {
    let unwrapped = unwrap_slack_links(text);
    let mut found = Vec::new();
    for iri in Extractor::new().extract(&unwrapped) {
        if let Some(reference) = as_github(&iri, kinds, hosts)
            && !found.contains(&reference)
        {
            found.push(reference);
        }
    }
    found
}

/// Why a reference was noticed: the command, or the kind of it, that named it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    Create,
    View,
    Checks,
    Ready,
    /// `gh pr ready --undo`: back to a draft.
    Draft,
    Merge,
    /// `gh pr merge --auto`: the merge happens later, unseen.
    AutoMerge,
    DisableAuto,
    Edit,
    Comment,
    Approve,
    RequestChanges,
    Reviewed,
    JiraIssue,
    JiraComment,
    IssueCreate,
    IssueView,
    IssueEdit,
    IssueComment,
    IssueReopen,
    Push,
    Browse,
    SlackSend,
    ChatPost,
}

impl Why {
    /// How the log's `matched=` spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            Why::Create => "gh pr create",
            Why::View => "gh pr view",
            Why::Checks => "gh pr checks",
            Why::Ready => "gh pr ready",
            Why::Draft => "gh pr ready --undo",
            Why::Merge => "gh pr merge",
            Why::AutoMerge => "gh pr merge --auto",
            Why::DisableAuto => "gh pr merge --disable-auto",
            Why::Edit => "gh pr edit",
            Why::Comment => "gh pr comment",
            Why::Approve => "gh pr review --approve",
            Why::RequestChanges => "gh pr review --request-changes",
            Why::Reviewed => "gh pr review --comment",
            Why::JiraIssue => JIRA_COMMAND,
            Why::JiraComment => "acli jira workitem comment create",
            Why::IssueCreate => "gh issue create",
            Why::IssueView => "gh issue view",
            Why::IssueEdit => "gh issue edit",
            Why::IssueComment => "gh issue comment",
            Why::IssueReopen => "gh issue reopen",
            Why::Push => "git push",
            Why::Browse => "browse url",
            Why::SlackSend => "slack send",
            Why::ChatPost => crate::domain::slack::POST_METHOD,
        }
    }

    /// What a session did, from what made the hook notice it.
    pub fn action(self) -> &'static str {
        match self {
            Why::Create | Why::IssueCreate => "opened",
            Why::IssueReopen => "reopened",
            Why::Comment | Why::IssueComment | Why::JiraComment => "commented",
            Why::Approve => "approved",
            Why::RequestChanges => "requested changes",
            Why::Reviewed => "reviewed",
            Why::Merge => "merged",
            Why::Ready => "readied",
            Why::Draft => "drafted",
            Why::AutoMerge => "enabled auto-merge",
            Why::DisableAuto => "disabled auto-merge",
            Why::Edit | Why::IssueEdit => "edited",
            Why::View | Why::IssueView | Why::Checks | Why::JiraIssue | Why::Browse => "viewed",
            Why::Push => "pushed",
            Why::SlackSend | Why::ChatPost => "posted",
        }
    }

    /// Whether the command is about a GitHub issue, not a pull request.
    fn on_issue(self) -> bool {
        matches!(
            self,
            Why::IssueCreate
                | Why::IssueView
                | Why::IssueEdit
                | Why::IssueComment
                | Why::IssueReopen
        )
    }

    /// Whether the command made what it names, so only its output can say.
    pub fn creates(self) -> bool {
        matches!(self, Why::Create | Why::IssueCreate)
    }

    /// How much it says about what the session did: of two reasons for one
    /// reference, the weightier is the one kept.
    fn weight(self) -> u8 {
        match self {
            Why::View | Why::IssueView | Why::Checks | Why::JiraIssue | Why::Browse => 0,
            Why::Push => 1,
            Why::Create | Why::IssueCreate => 2,
            Why::Edit | Why::IssueEdit | Why::AutoMerge | Why::DisableAuto => 3,
            Why::Ready | Why::Draft | Why::IssueReopen => 4,
            Why::Comment
            | Why::IssueComment
            | Why::JiraComment
            | Why::SlackSend
            | Why::ChatPost => 5,
            Why::Reviewed | Why::RequestChanges | Why::Approve => 6,
            Why::Merge => 7,
        }
    }
}

/// Commands whose text or output names a pull request or issue the caller is
/// working on, and why each is noticed; `gh pr review`'s is its kind, from
/// `REVIEWS`. Not `list` or `status`: those name everybody's. What creates
/// comes first, because the first one run decides how the output is read.
const GITHUB_COMMANDS: [(&str, Why); 13] = [
    ("gh pr create", Why::Create),
    ("gh issue create", Why::IssueCreate),
    ("gh pr view", Why::View),
    ("gh issue view", Why::IssueView),
    ("gh pr checks", Why::Checks),
    ("gh pr ready", Why::Ready),
    ("gh pr merge", Why::Merge),
    ("gh pr edit", Why::Edit),
    ("gh pr comment", Why::Comment),
    ("gh pr review", Why::Reviewed),
    ("gh issue edit", Why::IssueEdit),
    ("gh issue comment", Why::IssueComment),
    ("gh issue reopen", Why::IssueReopen),
];

/// The kinds of `gh pr review`, by flag. gh refuses a review with none of
/// them, or more than one.
const REVIEWS: [(&[&str], Why); 3] = [
    (&["-a", "--approve"], Why::Approve),
    (&["-r", "--request-changes"], Why::RequestChanges),
    (&["-c", "--comment"], Why::Reviewed),
];

const JIRA_COMMAND: &str = "acli jira workitem";
const BROWSE: &str = "atlassian.net/browse/";

/// Enough output to find a reference in, and no more.
///
/// A command that prints a pull request's URL prints it early — `gh pr
/// create` prints it alone, `git push` in its remote block. Reading a whole
/// megabyte of somebody's test output to find that out would put the cost of
/// a rare case on every tool call.
const OUTPUT_LIMIT: usize = 64 * 1024;

/// How many references one command may be about.
///
/// `gh pr create` prints one, `git push` prints one, and a command that names
/// a dozen pull requests is not a command about any of them. Without a cap,
/// 64KiB of URLs is ~1,600 of them: measured 2026-09-20, one PostToolUse
/// registered 1,586 watches, which the next poll turned into a 481KiB GraphQL
/// query that GitHub will refuse — and one refused batch is every watch on the
/// machine going unread, because a poll asks about all of them at once.
pub const MAX_REFERENCES: usize = 8;

/// Whether a command is worth reading at all.
///
/// The gate, and the reason a hook on every tool call is affordable: a few
/// substring scans over the command itself. Anything that isn't plainly about
/// a pull request or an issue stops here, before any parsing and before the
/// store is opened.
pub fn worth_reading(command: &str) -> bool {
    might_push(command)
        || command.contains(BROWSE)
        || command.contains(JIRA_COMMAND)
        || GITHUB_COMMANDS
            .iter()
            .any(|(verb, _)| command.contains(verb))
        || MOVES.iter().any(|step| command.contains(step.verb))
}

/// What a shell command was about, and what makes us think so.
///
/// Narrow on purpose, because the cost of being wrong is a session told about
/// something it never asked for. A reference is taken from a URL, which is
/// unambiguous, or from a Jira key that was an *argument* to `acli`, or whose
/// browse URL was an argument to anything that could open it. Never
/// from a key-shaped word in arbitrary output: `UTF-8`, `SHA-256` and
/// `CVE-2024` are all issue keys as far as the shape goes.
pub fn touched(command: &str, output: &str, hosts: &[String]) -> Vec<(Reference, Why)> {
    let output = capped(output);
    let mut found: Vec<(Reference, Why)> = Vec::new();
    // Named twice, a reference keeps the weightier reason: a line that checks
    // and then merges merged.
    let mut add = |reference: Reference, why: Why| match found
        .iter()
        .position(|(seen, _)| *seen == reference)
    {
        Some(at) if why.weight() > found[at].1.weight() => found[at].1 = why,
        Some(_) => {}
        None if found.len() < MAX_REFERENCES => found.push((reference, why)),
        None => {}
    };

    let ran: Vec<(Why, Vec<Word>)> = GITHUB_COMMANDS
        .iter()
        .flat_map(|(verb, why)| runs(command, verb).map(|words| (*why, words)))
        .filter_map(|(why, words)| Some((pull_label(why, &words)?, words)))
        .collect();
    for (why, words) in &ran {
        if why.creates() {
            continue;
        }
        for reference in detect(&arguments(*why, words), hosts) {
            add(reference, *why);
        }
        if let Some(reference) = numbered(words, hosts) {
            add(reference, *why);
        }
    }
    // The output is the whole line's, read for the first verb of each kind:
    // once something has printed a body, every URL after it is prose.
    let viewed = ran
        .iter()
        .any(|(why, _)| matches!(why, Why::View | Why::IssueView));
    for on_issue in [false, true] {
        match ran.iter().find(|(why, _)| why.on_issue() == on_issue) {
            // Everything new to the output is watched. The ones made are
            // those alone on their line, or any when none is, and only when
            // there are no more of them than commands that make one. A new
            // link in prose before them may be the one made, so then none is.
            Some((create, _)) if create.creates() => {
                let made = ran.iter().filter(|(why, _)| why == create).count();
                let view = if on_issue { Why::IssueView } else { Why::View };
                let new = fresh(command, output, *create, hosts);
                let mut own = fresh(command, output, view, hosts);
                if own.is_empty() {
                    own.clone_from(&new);
                }
                let sure = own.len() <= made && own.first() == new.first();
                for reference in new {
                    let why = match sure && own.contains(&reference) {
                        true => *create,
                        false => Why::View,
                    };
                    add(reference, why);
                }
            }
            None => {}
            Some(_) if viewed => {}
            // Output is only seen, unless the verb named nothing and the
            // output names one: the one it acted on, as `gh pr comment`
            // prints.
            Some((why, words)) => {
                // Named nothing: no link, no number, and no word only the
                // shell knows outside prose. A flag's value (`--add-label
                // bug`) names nothing.
                let arguments = arguments(*why, words);
                let bare = detect(&arguments, hosts).is_empty()
                    && !arguments.split_whitespace().any(|word| {
                        word == "$" || word.trim_start_matches('#').parse::<u64>().is_ok()
                    });
                let new = fresh(command, output, *why, hosts);
                for reference in printed(output, *why, hosts) {
                    let why = match bare && new == [reference.clone()] {
                        true => *why,
                        false => Why::View,
                    };
                    add(reference, why);
                }
            }
        }
    }
    if is_push(command) {
        // Only the output: a push command never carries the pull request's
        // URL, and some remotes print it. When none does, `pushed` names the
        // branch and the hook looks it up.
        for reference in printed(output, Why::Push, hosts) {
            add(reference, Why::Push);
        }
    }
    for words in runs(command, JIRA_COMMAND) {
        let literal: Vec<&str> = words.iter().filter_map(Word::literal).collect();
        let why = match literal.as_slice() {
            ["comment", "create", ..] => Why::JiraComment,
            _ => Why::JiraIssue,
        };
        for word in targets(&words, &[]).flat_map(|word| word.split('=')) {
            if let Some(reference) = parse_jira(word) {
                add(reference, why);
            }
        }
    }
    for reference in browsed(command) {
        add(reference, Why::Browse);
    }
    found
}

/// The issues whose browse URL is an argument of a command the line runs. Not
/// `git`'s or `gh`'s: neither opens a Jira link, so there it is prose. Nor
/// `acli`'s, whose `touched` reads past its own.
fn browsed(command: &str) -> Vec<Reference> {
    if !command.contains(BROWSE) {
        return Vec::new();
    }
    let mut found = Vec::new();
    for text in shell::commands(command) {
        // What such a word leads is listed as a command of its own.
        if shell::leads(&text) {
            continue;
        }
        let words = shell::words(&text).unwrap_or_default();
        let Some((name, words)) = shell::unwrapped(&words).split_first() else {
            continue;
        };
        if matches!(
            name.literal().map(shell::command_name),
            Some("git" | "gh" | "acli")
        ) {
            continue;
        }
        found.extend(
            words
                .iter()
                .filter_map(Word::literal)
                .map(|word| match word.split_once('=') {
                    Some((flag, value)) if flag.starts_with('-') => value,
                    _ => word,
                })
                .filter(|word| word.contains(BROWSE))
                .filter_map(parse_jira),
        );
    }
    found
}

/// The pull request a `gh pr` verb's arguments name by number in the
/// repository `--repo` gives: `33 --repo o/r`, `-R o/r 33`. Only the first
/// argument once `--repo` is set aside counts, so no flag's value is read as
/// the number. A `--repo` without a host means github.com, as gh reads it,
/// when github.com is a configured host.
pub(crate) fn numbered(words: &[Word], hosts: &[String]) -> Option<Reference> {
    let (mut repo, mut first) = (None, None);
    // A word only the shell knows is no number.
    let mut words = words.iter().map(|word| word.literal().unwrap_or("$"));
    while let Some(word) = words.next() {
        match word.split_once('=') {
            Some(("--repo", value)) => repo = repo.or(Some(value)),
            _ if REPO.contains(&word) => repo = repo.or(words.next()),
            _ => first = first.or(Some(word)),
        }
    }
    let number = first?.trim_start_matches('#').parse().ok()?;
    let (host, owner, name) = match repo?.split('/').collect::<Vec<_>>().as_slice() {
        [owner, name] => ("github.com", *owner, *name),
        [host, owner, name] => (*host, *owner, *name),
        _ => return None,
    };
    let host = hosts.iter().find(|h| h.eq_ignore_ascii_case(host))?;
    (is_name(owner) && is_name(name))
        .then(|| Reference::github(&host.to_lowercase(), owner, name, number))
}

/// A GitHub owner or repository name: what GitHub allows in one.
fn is_name(part: &str) -> bool {
    !part.is_empty()
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Why a pull request command is noticed: as its verb is, as a flag among its
/// arguments, `words`, turns it, or for `gh pr review` the kind of review
/// they ask for.
fn pull_label(why: Why, words: &[Word]) -> Option<Why> {
    let given = |flag: &str| {
        words
            .iter()
            .filter_map(Word::literal)
            .any(|word| word.split_once('=').map_or(word, |(name, _)| name) == flag)
    };
    match why {
        Why::Merge if given("--disable-auto") => return Some(Why::DisableAuto),
        Why::Merge if given("--auto") => return Some(Why::AutoMerge),
        Why::Ready if given("--undo") => return Some(Why::Draft),
        Why::Reviewed => {}
        _ => return Some(why),
    }
    let mut kinds = REVIEWS.iter().filter(|(flags, _)| {
        words
            .iter()
            .any(|word| word.literal().is_some_and(|word| flags.contains(&word)))
    });
    let (_, why) = kinds.next()?;
    kinds.next().is_none().then_some(*why)
}

/// The links in a command's output that its verb may have printed, the line
/// being shared with compilers, changelogs and commit messages that cite
/// others: `gh` prints one alone on its line, as a remote does behind git's
/// `remote:`. A new pull request's counts anywhere, as in `echo "PR: $url"`.
fn printed(output: &str, why: Why, hosts: &[String]) -> Vec<Reference> {
    let kind = if why.on_issue() { "issues" } else { "pull" };
    let own: Vec<&str> = output
        .lines()
        .map(|line| line.strip_prefix("remote:").unwrap_or(line).trim())
        .filter(|line| why == Why::Create || !line.contains(char::is_whitespace))
        .collect();
    links(&own.join("\n"), &[kind], hosts)
}

/// `printed`, less everything the command named itself.
fn fresh(command: &str, output: &str, why: Why, hosts: &[String]) -> Vec<Reference> {
    let named = detect(command, hosts);
    let mut new = printed(output, why, hosts);
    new.retain(|reference| !named.contains(reference));
    new
}

/// The words after `verb` each time the shell runs it as a command, rather than
/// quoting it inside one, to where that command ends: in command position, as
/// `shell` defines it. A hook payload or commit message that mentions `gh pr
/// view <url>` is not a command about that pull request. Nor is one whose words
/// can't be told apart.
pub(crate) fn runs(command: &str, verb: &str) -> impl Iterator<Item = Vec<Word>> {
    let verb: Vec<&str> = verb.split(' ').collect();
    shell::commands(command)
        .into_iter()
        .filter_map(move |text| {
            let words = shell::words(&text)?;
            let words = shell::unwrapped(&words);
            let named = words.len() >= verb.len()
                && words.iter().zip(&verb).enumerate().all(|(i, (word, v))| {
                    let word = word.literal();
                    match i {
                        0 => word.map(shell::command_name) == Some(v),
                        _ => word == Some(v),
                    }
                });
            named.then(|| words[verb.len()..].to_vec())
        })
}

/// What a pull request command's arguments, `words`, link, past every body,
/// title or subject and its value. Prose is not a target: a description or
/// comment that links other pull requests says nothing about which one this
/// command touched. Likewise `gh pr view`'s output is skipped by the caller,
/// since it prints the body.
fn arguments(why: Why, words: &[Word]) -> String {
    // Only here: `gh pr review`'s `-c` takes no value.
    let comment: &[&str] = match why {
        Why::IssueReopen => &["-c", "--comment"],
        _ => &[],
    };
    targets(words, comment).collect::<Vec<_>>().join(" ")
}

/// `words` less every prose flag, those in `also` too, and its value.
fn targets<'a>(words: &'a [Word], also: &'a [&str]) -> impl Iterator<Item = &'a str> {
    // A word only the shell knows reads as `$`: it may name anything.
    let mut words = words.iter().map(|word| word.literal().unwrap_or("$"));
    std::iter::from_fn(move || {
        loop {
            let word = words.next()?;
            let flag = word.split_once('=').map_or(word, |(flag, _)| flag);
            if !PROSE.contains(&flag) && !also.contains(&flag) {
                return Some(word);
            }
            if flag == word {
                words.next();
            }
        }
    })
}

/// The flags whose value is prose, or the file it is read from.
const PROSE: [&str; 7] = [
    "-b",
    "--body",
    "-F",
    "--body-file",
    "-t",
    "--title",
    "--subject",
];

/// How a command named the pull request or issue it acted on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Named {
    /// In full: a URL, or a Jira key.
    Reference(Reference),
    /// `gh pr merge 3`, in `repo` (`owner/name`) when `--repo` said.
    Number { number: u64, repo: Option<String> },
    /// By head branch; `gh pr merge` alone names the current one.
    Branch {
        branch: String,
        repo: Option<String>,
    },
}

impl Named {
    /// Whether this names `reference`, whose head branch is `head` when known.
    pub fn names(&self, reference: &Reference, head: Option<&Head>) -> bool {
        // `--repo` is `owner/name`, or `host/owner/name`.
        let in_repo = |repo: &Option<String>, owner: &str, name: &str| {
            repo.as_deref().is_none_or(|want| {
                let mut parts = want.rsplit('/');
                parts.next().is_some_and(|r| r.eq_ignore_ascii_case(name))
                    && parts.next().is_none_or(|o| o.eq_ignore_ascii_case(owner))
            })
        };
        match (self, reference) {
            (Named::Reference(named), _) => named.key() == reference.key(),
            (
                Named::Number { number, repo },
                Reference::GitHub {
                    owner,
                    repo: name,
                    number: n,
                    ..
                },
            ) => n == number && in_repo(repo, owner, name),
            (
                Named::Branch { branch, repo },
                Reference::GitHub {
                    owner, repo: name, ..
                },
            ) => head.is_some_and(|h| h.branch == *branch) && in_repo(repo, owner, name),
            (
                Named::Number { .. } | Named::Branch { .. },
                Reference::JiraIssue { .. }
                | Reference::SlackMessage { .. }
                | Reference::SlackChannel { .. }
                | Reference::Texts { .. }
                | Reference::AllTexts { .. }
                | Reference::Mail { .. }
                | Reference::SlackInbox { .. },
            ) => false,
        }
    }
}

/// A `gh pr` verb that moves a pull request's state.
struct Move {
    verb: &'static str,
    /// Flags that take a value, so the value isn't read as the pull request.
    values: &'static [&'static str],
    /// One of these must be given; none listed means none is needed.
    needs: &'static [&'static str],
    /// Any of these means nothing moves now.
    refuses: &'static [&'static str],
    /// The state it leads to, or the first of `unless` whose flag is given.
    to: State,
    unless: &'static [(&'static str, State)],
}

const REPO: [&str; 2] = ["-R", "--repo"];

const MOVES: [Move; 7] = [
    Move {
        verb: "gh pr merge",
        values: &[
            "-R",
            "--repo",
            "-A",
            "--author-email",
            "-b",
            "--body",
            "-F",
            "--body-file",
            "-t",
            "--subject",
            "--match-head-commit",
        ],
        needs: &[],
        // The merge happens later, unseen; that push is the useful one.
        refuses: &["--auto", "--disable-auto"],
        to: State::Merged,
        unless: &[],
    },
    Move {
        verb: "gh pr close",
        values: &["-R", "--repo", "-c", "--comment"],
        needs: &[],
        refuses: &[],
        to: State::Closed,
        unless: &[],
    },
    Move {
        verb: "gh pr reopen",
        values: &["-R", "--repo", "-c", "--comment"],
        needs: &[],
        refuses: &[],
        to: State::Open,
        unless: &[],
    },
    Move {
        verb: "gh pr ready",
        values: &["-R", "--repo"],
        needs: &[],
        refuses: &[],
        to: State::Open,
        unless: &[("--undo", State::Draft)],
    },
    Move {
        verb: "gh pr review",
        values: &["-R", "--repo", "-b", "--body", "-F", "--body-file"],
        needs: &["-a", "--approve", "-r", "--request-changes"],
        refuses: &[],
        to: State::Approved,
        unless: &[("-r", State::Open), ("--request-changes", State::Open)],
    },
    Move {
        verb: "gh issue close",
        values: &[
            "-R",
            "--repo",
            "-c",
            "--comment",
            "-r",
            "--reason",
            "--duplicate-of",
        ],
        needs: &[],
        refuses: &[],
        to: State::Closed,
        unless: &[],
    },
    Move {
        verb: "gh issue reopen",
        values: &["-R", "--repo", "-c", "--comment"],
        needs: &[],
        refuses: &[],
        to: State::Open,
        unless: &[],
    },
];

const TRANSITION: &str = "acli jira workitem transition";

/// The commands that move what they name, each a receipt for that axis: a
/// Jira transition for each `--key`, a `gh pr` verb for the one pull request
/// it names. A name or a status that isn't plain — two of them, an unclosed
/// quote, a variable — is no receipt, so the news is told.
pub fn acted(
    command: &str,
    hosts: &[String],
    current_branch: impl FnOnce() -> Option<String>,
) -> Vec<Receipt> {
    let mut found = Vec::new();
    let mut current = Some(current_branch);
    let mut branch: Option<String> = None;
    let moves = MOVES
        .iter()
        .flat_map(|step| runs(command, step.verb).map(move |words| (step, words)));
    for (step, words) in moves {
        let (mut flags, mut positional, mut repo) = (Vec::new(), Vec::new(), None);
        // A pull request or repository only the shell knows names nothing.
        let mut unknown = false;
        let mut words = words.into_iter().map(|word| match word {
            Word::Literal(text) => Some(text),
            Word::Opaque => None,
        });
        while let Some(word) = words.next() {
            let Some(word) = word else {
                unknown = true;
                continue;
            };
            if !word.starts_with('-') || word == "-" {
                positional.push(word);
                continue;
            }
            let (flag, value) = match word.split_once('=') {
                Some((flag, value)) => (flag.to_string(), Some(value.to_string())),
                None => (word, None),
            };
            let value = match step.values.contains(&flag.as_str()) {
                true => value.or_else(|| words.next().flatten()),
                false => None,
            };
            if REPO.contains(&flag.as_str()) {
                unknown |= value.is_none();
                repo = value;
            }
            flags.push(flag);
        }
        let given = |list: &[&str]| flags.iter().any(|f| list.contains(&f.as_str()));
        if unknown || given(step.refuses) || !(step.needs.is_empty() || given(step.needs)) {
            continue;
        }
        let named = match positional.as_slice() {
            [] => {
                if let Some(read) = current.take() {
                    branch = read();
                }
                let Some(branch) = branch.clone() else {
                    continue;
                };
                Named::Branch { branch, repo }
            }
            [arg] => pull_request(arg, repo, hosts),
            _ => continue,
        };
        let to = step
            .unless
            .iter()
            .find(|(flag, _)| given(&[flag]))
            .map_or(step.to, |(_, to)| *to);
        found.push(Receipt::Moved {
            named,
            axis: Axis::State,
            to: to.to_string(),
        });
    }
    for words in runs(command, TRANSITION) {
        let (Some(to), Some(keys)) = (
            value_of(&words, &["--status", "-s"]),
            value_of(&words, &["--key", "-k"]),
        ) else {
            continue;
        };
        for key in keys.split(',').filter_map(|key| parse_jira(key.trim())) {
            found.push(Receipt::Moved {
                named: Named::Reference(key),
                axis: Axis::Status,
                to: to.to_string(),
            });
        }
    }
    found
}

/// The plain value given to a flag spelled any of these ways.
fn value_of<'a>(words: &'a [Word], flags: &[&str]) -> Option<&'a str> {
    let mut words = words.iter().map(Word::literal);
    while let Some(word) = words.next() {
        match word.map(|word| word.split_once('=').unwrap_or((word, ""))) {
            Some((flag, value)) if flags.contains(&flag) => {
                return match value {
                    "" => words.next().flatten(),
                    value => Some(value),
                };
            }
            _ => {}
        }
    }
    None
}

/// Whether a command moves the shell to another branch, so the one checked
/// out as it starts isn't the one a later `gh pr merge` means.
pub fn changes_branch(command: &str) -> bool {
    ["git checkout", "git switch", "gh pr checkout"]
        .iter()
        .any(|verb| runs(command, verb).next().is_some())
}

/// What `gh pr` takes as a pull request: a URL, a number, or a head branch.
fn pull_request(arg: &str, repo: Option<String>, hosts: &[String]) -> Named {
    if let Some(reference) = detect(arg, hosts).into_iter().next() {
        return Named::Reference(reference);
    }
    match arg.trim_start_matches('#').parse() {
        Ok(number) => Named::Number { number, repo },
        Err(_) => Named::Branch {
            branch: arg.to_string(),
            repo,
        },
    }
}

/// A branch a `git push` updated, and where it went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pushed {
    pub host: String,
    pub owner: String,
    pub repo: String,
    pub branch: String,
    /// GitHub offered to create a pull request for it — so there isn't one.
    pub invited: bool,
}

impl Pushed {
    /// `owner/name`, the spelling a pull request's head repository uses.
    pub fn repository(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }
}

/// Whether a command runs `git push`, however `git` was pointed at a repo.
fn is_push(command: &str) -> bool {
    might_push(command)
        && shell::commands(command)
            .into_iter()
            .any(|text| runs_push(&text))
}

/// The gate's half of `is_push`: substrings only.
fn might_push(command: &str) -> bool {
    command.contains("git push")
        || command
            .split_whitespace()
            .skip_while(|word| *word != "git")
            .any(|word| word == "push")
}

/// Whether a simple command is `git … push`, past git's global options.
fn runs_push(command: &str) -> bool {
    let Some(words) = shell::words(command) else {
        return false;
    };
    let mut words = shell::unwrapped(&words).iter().map(Word::literal);
    if words.next().flatten().map(shell::command_name) != Some("git") {
        return false;
    }
    while let Some(word) = words.next() {
        match word {
            // The global options whose value is the next word.
            Some("-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env") => {
                words.next();
            }
            Some(option) if option.starts_with('-') => {}
            // A dry run prints what it would push, as if it had.
            subcommand => {
                return subcommand == Some("push")
                    && !words.any(|word| matches!(word, Some("-n" | "--dry-run")));
            }
        }
    }
    false
}

/// The branches a `git push`'s output says it updated on a GitHub host.
///
/// Read from git's own report — a `To <remote>` line, then one line per ref —
/// rather than from the command, which names a local refspec and a remote
/// alias, not a repository. Only lines git marks as landed count: a
/// fast-forward, a forced update, a new branch. A tag, a deletion or a
/// rejection changed no pull request.
pub fn pushed(command: &str, output: &str, hosts: &[String]) -> Vec<Pushed> {
    if !is_push(command) {
        return Vec::new();
    }
    let mut found = Vec::new();
    // GitHub's offer arrives as `remote:` lines before the `To` they belong to.
    let mut offered = Vec::new();
    let mut remote: Option<(String, String, String)> = None;
    let mut invited = Vec::new();
    for line in capped(output).lines() {
        let line = line.trim_end();
        if let Some((_, rest)) = line.split_once("Create a pull request for '")
            && let Some((branch, _)) = rest.split_once('\'')
        {
            offered.push(branch.to_string());
        } else if let Some(url) = line.strip_prefix("To ") {
            remote = github_remote(url, hosts);
            invited = std::mem::take(&mut offered);
        } else if let Some((host, owner, repo)) = &remote
            && let Some(branch) = landed(line)
            && found.len() < MAX_REFERENCES
        {
            found.push(Pushed {
                host: host.clone(),
                owner: owner.clone(),
                repo: repo.clone(),
                invited: invited.contains(&branch),
                branch,
            });
        }
    }
    found
}

/// The remote branch a ref line of `git push` output updated, if it did.
///
/// ` <flag> <summary> <from> -> <to> [(<reason>)]`, where the flag is ` ` for
/// a fast-forward, `+` forced, `*` new.
fn landed(line: &str) -> Option<String> {
    let rest = match line
        .strip_prefix("   ")
        .or_else(|| line.strip_prefix(" + "))
    {
        // The summary is a commit range; anything else indented is not a ref.
        Some(rest) if rest.split_whitespace().next()?.contains("..") => rest,
        Some(_) => return None,
        None => line.strip_prefix(" * [new branch]")?,
    };
    let (_, to) = rest.split_once(" -> ")?;
    let to = to.split_whitespace().next()?;
    let branch = match to.strip_prefix("refs/") {
        Some(qualified) => qualified.strip_prefix("heads/")?,
        None => to,
    };
    Some(branch.to_string())
}

/// `(host, owner, repo)` for a remote on a configured GitHub host.
///
/// git prints the remote as configured, minus any credentials: scp-style
/// `host:owner/repo.git`, or a URL with a scheme.
fn github_remote(url: &str, hosts: &[String]) -> Option<(String, String, String)> {
    let (authority, path) = match url.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?,
        None => url.split_once(':')?,
    };
    let host = authority
        .rsplit('@')
        .next()?
        .split(':')
        .next()?
        .to_lowercase();
    if !hosts.iter().any(|h| h.eq_ignore_ascii_case(&host)) {
        return None;
    }
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, repo) = path.split_once('/')?;
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return None;
    }
    Some((host, owner.to_string(), repo.to_string()))
}

/// At most `OUTPUT_LIMIT` bytes, cut on a character boundary so a cap in the
/// middle of a multi-byte glyph shortens the slice rather than panicking.
fn capped(output: &str) -> &str {
    let limit = (0..=OUTPUT_LIMIT.min(output.len()))
        .rev()
        .find(|n| output.is_char_boundary(*n))
        .unwrap_or(0);
    &output[..limit]
}

fn as_github(iri: &iriq::Identifier, kinds: &[&str], hosts: &[String]) -> Option<Reference> {
    let host = iri.host.to_lowercase();
    if !hosts.iter().any(|h| h.to_lowercase() == host) {
        return None;
    }
    match iri.path_segments.as_slice() {
        [owner, repo, kind, number, ..] if kinds.contains(&kind.as_str()) => {
            Some(Reference::github(&host, owner, repo, number.parse().ok()?))
        }
        _ => None,
    }
}

/// Slack wraps links as `<url>` or `<url|label>`. Left alone, the label
/// leaks into the parsed URL — `…/pull/42|PR 42` — and the number stops
/// parsing. `|` is not legal unescaped in a URL, so cutting there is safe.
fn unwrap_slack_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find('>') {
            Some(close) => {
                let inner = &after[..close];
                let url = inner.split('|').next().unwrap_or(inner);
                // Padded so an unwrapped link can't glue itself to whatever
                // sat against the angle bracket.
                out.push(' ');
                out.push_str(url);
                out.push(' ');
                rest = &after[close + 1..];
            }
            None => {
                out.push('<');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts() -> Vec<String> {
        vec!["github.com".to_string()]
    }

    fn pr(owner: &str, repo: &str, number: u64) -> Reference {
        Reference::GitHub {
            host: "github.com".to_string(),
            owner: owner.to_string(),
            repo: repo.to_string(),
            number,
        }
    }

    fn detected(text: &str) -> Vec<Reference> {
        detect(text, &hosts())
    }

    #[test]
    fn a_slack_permalink_is_a_target_and_a_broken_one_is_an_error() {
        let target = parse_target(
            "https://acme.slack.com/archives/C0123ABCD/p1786596050245879",
            &hosts(),
        );
        assert!(
            matches!(
                target,
                Ok(Target::Reference(Reference::SlackMessage { .. }))
            ),
            "{target:?}"
        );
        let error =
            parse_target("https://acme.slack.com/archives/C0123ABCD/p123", &hosts()).unwrap_err();
        assert!(error.contains("Slack message"), "{error}");
    }

    #[test]
    fn a_slack_channel_link_is_a_whole_channel() {
        assert_eq!(
            parse_target("https://acme.slack.com/archives/C0123ABCD", &hosts()),
            Ok(Target::Reference(Reference::SlackChannel {
                channel: "C0123ABCD".into(),
                name: None,
            }))
        );
    }

    #[test]
    fn finds_a_plain_pull_request_url() {
        assert_eq!(
            detected("https://github.com/dpep/inkling/pull/42"),
            vec![pr("dpep", "inkling", 42)]
        );
    }

    #[test]
    fn unwraps_slack_link_syntax() {
        // The label used to leak in as part of the PR number.
        assert_eq!(
            detected("ready for review <https://github.com/dpep/inkling/pull/42|PR 42>"),
            vec![pr("dpep", "inkling", 42)]
        );
        assert_eq!(
            detected("<https://github.com/dpep/inkling/pull/42>"),
            vec![pr("dpep", "inkling", 42)]
        );
    }

    #[test]
    fn tolerates_an_unclosed_angle_bracket() {
        assert_eq!(
            detected("2 < 3 and https://github.com/dpep/inkling/pull/7"),
            vec![pr("dpep", "inkling", 7)]
        );
    }

    #[test]
    fn ignores_trailing_path_fragment_and_query() {
        for suffix in [
            "/files",
            "#discussion_r123",
            "?w=1",
            "/files#diff-abc",
            "/commits",
        ] {
            let text = format!("https://github.com/dpep/inkling/pull/43{suffix}");
            assert_eq!(detected(&text), vec![pr("dpep", "inkling", 43)], "{suffix}");
        }
    }

    #[test]
    fn ignores_punctuation_against_the_url() {
        assert_eq!(
            detected("see https://github.com/dpep/inkling/pull/9."),
            vec![pr("dpep", "inkling", 9)]
        );
        assert_eq!(
            detected("(https://github.com/dpep/inkling/pull/9)"),
            vec![pr("dpep", "inkling", 9)]
        );
    }

    #[test]
    fn rejects_links_that_are_neither_pull_requests_nor_issues() {
        for url in [
            "https://github.com/dpep/inkling",
            "https://github.com/dpep/inkling/issues",
            "https://github.com/dpep/inkling/issues/new",
            "https://github.com/dpep/inkling/commit/abc123",
            "https://github.com/dpep/inkling/pulls",
            "https://github.com/dpep",
            "https://github.com/dpep/inkling/pull/not-a-number",
            "https://example.com/dpep/inkling/pull/42",
        ] {
            assert!(detected(url).is_empty(), "should not match: {url}");
        }
    }

    #[test]
    fn an_issue_and_a_pull_request_share_their_numbers() {
        assert_eq!(
            detected("https://github.com/dpep/inkling/issues/7#issuecomment-1"),
            detected("https://github.com/dpep/inkling/pull/7"),
        );
    }

    #[test]
    fn rejects_a_lookalike_host() {
        assert!(detected("https://github.com.evil.example/dpep/inkling/pull/42").is_empty());
        assert!(detected("https://notgithub.com/dpep/inkling/pull/42").is_empty());
    }

    #[test]
    fn honors_a_configured_enterprise_host() {
        let hosts = vec!["github.example.com".to_string()];
        let found = detect("https://github.example.com/team/svc/pull/5", &hosts);
        assert_eq!(
            found,
            vec![Reference::GitHub {
                host: "github.example.com".to_string(),
                owner: "team".to_string(),
                repo: "svc".to_string(),
                number: 5,
            }]
        );
    }

    #[test]
    fn finds_several_references_in_order() {
        let text = "stack: https://github.com/dpep/inkling/pull/1 then \
                    <https://github.com/dpep/inkling/pull/2|part two>";
        assert_eq!(
            detected(text),
            vec![pr("dpep", "inkling", 1), pr("dpep", "inkling", 2)]
        );
    }

    #[test]
    fn deduplicates_repeats_of_the_same_pull_request() {
        let text = "https://github.com/dpep/inkling/pull/3 and again \
                    https://github.com/dpep/inkling/pull/3/files";
        assert_eq!(detected(text), vec![pr("dpep", "inkling", 3)]);
    }

    fn target(arg: &str) -> Result<Target, String> {
        parse_target(arg, &hosts())
    }

    #[test]
    fn a_url_argument_is_a_pull_request() {
        assert_eq!(
            target("https://github.com/dpep/inkling/pull/2").unwrap(),
            Target::Reference(pr("dpep", "inkling", 2))
        );
        // Scheme optional, trailing path ignored.
        assert_eq!(
            target("github.com/dpep/inkling/pull/2/files").unwrap(),
            Target::Reference(pr("dpep", "inkling", 2))
        );
    }

    #[test]
    fn the_short_form_inkling_prints_is_accepted_back() {
        // Whatever `refs=` shows in the output should work as input.
        assert_eq!(
            target("github.com/dpep/inkling#2").unwrap(),
            Target::Reference(pr("dpep", "inkling", 2))
        );
    }

    fn partial(owner: Option<&str>, repo: Option<&str>, number: u64) -> Target {
        Target::Partial {
            owner: owner.map(String::from),
            repo: repo.map(String::from),
            number,
        }
    }

    #[test]
    fn shorter_forms_stay_ambiguous_for_the_caller_to_resolve() {
        assert_eq!(target("365304").unwrap(), partial(None, None, 365304));
        assert_eq!(target("#2").unwrap(), partial(None, None, 2));
        assert_eq!(
            target("inkling#2").unwrap(),
            partial(None, Some("inkling"), 2)
        );
        assert_eq!(
            target("dpep/inkling#2").unwrap(),
            partial(Some("dpep"), Some("inkling"), 2)
        );
    }

    #[test]
    fn inklings_own_forms_parse_ahead_of_everything_else() {
        let inbox = |mentions| Target::Reference(Reference::SlackInbox { mentions });
        let channel = |id: &str| {
            Target::Reference(Reference::SlackChannel {
                channel: id.into(),
                name: None,
            })
        };
        let cases = [
            ("text:Pat", Target::Texts("Pat".into())),
            (" TEXT:Pat Doe ", Target::Texts("Pat Doe".into())),
            ("text:*", Target::Texts("*".into())),
            ("text:", Target::Texts("".into())),
            (" Mail:Pat Doe ", Target::Mail("Pat Doe".into())),
            (
                "mail:pat@example.com",
                Target::Mail("pat@example.com".into()),
            ),
            ("slack:dms", inbox(false)),
            ("slack:DMs", inbox(false)),
            ("slack:mentions", inbox(true)),
            ("slack:#eng", Target::Channel("#eng".into())),
            ("#eng", Target::Channel("#eng".into())),
            ("C012XYZ6789", Target::Channel("C012XYZ6789".into())),
            ("slack:C012XYZ6789", channel("C012XYZ6789")),
            ("eng-prs", Target::Unknown("eng-prs".into())),
            ("text", Target::Unknown("text".into())),
        ];
        for (arg, parsed) in cases {
            assert_eq!(target(arg), Ok(parsed), "{arg:?}");
        }
        assert!(target("slack:inbox").is_err(), "a typo, not a channel");
    }

    #[test]
    fn what_a_reference_says_to_watch_it_again_names_it() {
        let texts = |name: Option<&str>, asked: Option<&str>| Reference::Texts {
            handles: vec!["4155550100".into()],
            name: name.map(Into::into),
            asked: asked.map(Into::into),
        };
        // `None`: the same reference back; otherwise what a lookup resolves.
        let cases = [
            (Reference::github("github.com", "o", "r", 7), None),
            (Reference::JiraIssue { key: "AI-1".into() }, None),
            (
                Reference::SlackMessage {
                    channel: "C0123ABCD".into(),
                    ts: "1786596050.245879".into(),
                    thread: Some("1786596000.123456".into()),
                },
                None,
            ),
            (
                Reference::SlackChannel {
                    channel: "C0123ABCD".into(),
                    name: None,
                },
                None,
            ),
            (
                Reference::SlackChannel {
                    channel: "C0123ABCD".into(),
                    name: Some("eng".into()),
                },
                Some(Target::Channel("#eng".into())),
            ),
            (Reference::SlackInbox { mentions: false }, None),
            (Reference::SlackInbox { mentions: true }, None),
            (
                texts(Some("Pat Doe"), None),
                Some(Target::Texts("Pat Doe".into())),
            ),
            (
                texts(Some("Pat Doe"), Some("+14155550100")),
                Some(Target::Texts("+14155550100".into())),
            ),
            (
                texts(None, None),
                Some(Target::Texts("+14155550100".into())),
            ),
            (
                Reference::AllTexts { unknown: false },
                Some(Target::Texts("*".into())),
            ),
            (
                Reference::AllTexts { unknown: true },
                Some(Target::Texts("unknown".into())),
            ),
            (
                Reference::Mail {
                    addresses: vec!["pat@example.com".into(), "pat@work.example".into()],
                    name: Some("Pat Doe".into()),
                    asked: None,
                },
                Some(Target::Mail("Pat Doe".into())),
            ),
            (
                Reference::Mail {
                    addresses: vec!["pat@example.com".into()],
                    name: Some("Pat Doe".into()),
                    asked: Some("Pat@example.com".into()),
                },
                Some(Target::Mail("Pat@example.com".into())),
            ),
        ];
        for (reference, resolved) in cases {
            let parsed = target(&reference.target());
            match (parsed, resolved) {
                (Ok(Target::Reference(back)), None) => {
                    assert!(back.same(&reference), "{reference}: {back}")
                }
                (parsed, Some(resolved)) => assert_eq!(parsed, Ok(resolved), "{reference}"),
                (parsed, None) => panic!("{reference}: {parsed:?}"),
            }
        }
    }

    fn issue(key: &str) -> Target {
        Target::Reference(Reference::JiraIssue {
            key: key.to_string(),
        })
    }

    #[test]
    fn a_jira_key_is_a_reference() {
        assert_eq!(target("AI-123").unwrap(), issue("AI-123"));
        assert_eq!(target("ABC2-7").unwrap(), issue("ABC2-7"));
    }

    #[test]
    fn a_browse_url_reduces_to_its_key() {
        for url in [
            "https://example.atlassian.net/browse/AI-1",
            "example.atlassian.net/browse/AI-1",
            "https://example.atlassian.net/browse/AI-1?focusedCommentId=9",
            "https://example.atlassian.net/browse/AI-1#comment",
            "HTTPS://Example.atlassian.net/browse/AI-1",
        ] {
            assert_eq!(target(url).unwrap(), issue("AI-1"), "{url}");
        }
    }

    #[test]
    fn lowercase_lookalikes_are_not_jira_keys() {
        // Jira writes keys uppercase; accepting `eng-1` would swallow every
        // channel handle of that shape.
        assert_eq!(target("eng-1").unwrap(), Target::Unknown("eng-1".into()));
        assert_eq!(target("AI").unwrap(), Target::Unknown("AI".into()));
        assert_eq!(target("AI-").unwrap(), Target::Unknown("AI-".into()));
    }

    #[test]
    fn a_malformed_jira_url_errors_rather_than_becoming_a_channel() {
        assert!(target("https://example.atlassian.net/browse/nonsense").is_err());
        assert!(target("https://example.atlassian.net/jira/software").is_err());
        assert!(target("https://atlassian.net.example.com/browse/AI-1").is_err());
    }

    #[test]
    fn jira_keys_are_not_detected_in_slack_prose() {
        // Watching a ticket is opt-in. Left in `detect`, every "AI-123" in
        // prose would become a watch — a product decision nobody made.
        assert!(detected("AI-123 is next").is_empty());
        assert!(detected("https://example.atlassian.net/browse/AI-1").is_empty());
    }

    #[test]
    fn a_malformed_pull_request_errors_rather_than_becoming_a_channel() {
        // Far more likely a typo than a channel actually named this, and
        // treating it as one would silently search for nothing.
        assert!(target("github.com/dpep/inkling#").is_err());
        assert!(target("https://github.com/dpep/pull/2").is_err());
        assert!(target("github.com/dpep/inkling/pull/abc").is_err());
    }

    #[test]
    fn an_unconfigured_host_is_not_silently_a_channel() {
        assert!(parse_target("github.enterprise.io/a/b#1", &hosts()).is_err());
    }

    #[test]
    fn finds_nothing_in_text_without_links() {
        assert!(detected("just a normal message about a pull request").is_empty());
        assert!(detected("").is_empty());
    }
}

#[cfg(test)]
mod touched_tests {
    use super::*;

    fn hosts() -> Vec<String> {
        vec!["github.com".to_string()]
    }

    #[test]
    fn pull_requests_linked_from_prose_are_not_targets() {
        // Recorded 2026-10-06: a PR body written by a heredoc in the same
        // call as `gh pr create` registered the two pull requests it linked.
        let created = "cat > /tmp/body.md <<'EOF'\nfixture from https://github.com/buildkite/agent/pull/4460\nEOF\ngh pr create --draft --body-file /tmp/body.md";
        assert_eq!(
            names(created, "https://github.com/dpep/inkling/pull/26\n"),
            ["github.com/dpep/inkling#26"]
        );
        assert_eq!(
            names(
                "gh pr comment https://github.com/dpep/inkling/pull/26 --body 'like https://github.com/dpep/inkling/pull/3'",
                ""
            ),
            ["github.com/dpep/inkling#26"]
        );
        assert_eq!(
            names(
                "gh pr view",
                "title:\tFix it\nfollows https://github.com/dpep/inkling/pull/3\n"
            ),
            Vec::<String>::new(),
            "view prints the body, which is prose"
        );
        assert_eq!(
            names(
                "gh pr view https://github.com/dpep/inkling/pull/26 | grep pull/3",
                ""
            ),
            ["github.com/dpep/inkling#26"]
        );
    }

    #[test]
    fn issue_commands_name_what_they_act_on() {
        let url = "https://github.com/dpep/inkling/issues/26";
        let other = "https://github.com/dpep/inkling/issues/3";
        let issue = ["github.com/dpep/inkling#26"];
        assert_eq!(
            names(
                &format!("gh issue create -t Broken -b 'like {other}'"),
                &format!("{url}\n")
            ),
            issue
        );
        for verb in ["comment", "edit", "view"] {
            assert_eq!(
                names(&format!("gh issue {verb} {url}"), ""),
                issue,
                "{verb}"
            );
        }
        assert_eq!(
            names(&format!("gh issue comment {url} -b 'like {other}'"), ""),
            issue
        );
        assert_eq!(
            names(&format!("gh issue reopen {url} -c 'like {other}'"), ""),
            issue
        );
        // Closing one ends it, so there is nothing left to watch.
        assert!(names(&format!("gh issue close {url} -c 'like {other}'"), "").is_empty());
        assert!(names("gh issue list", url).is_empty());
    }

    #[test]
    fn links_a_tool_prints_are_not_what_the_line_was_about() {
        let lint = "warning: see issue #79813 <https://github.com/rust-lang/rust/issues/79813>\n\
                    npm warn old: https://github.com/isaacs/node-glob/issues/499 for why\n";
        let pushed = "To github.com:o/r.git\n   0d6376f..1a2b3c4  f -> f\n";
        let pr = "https://github.com/o/r/pull/12\n";
        let seen = |command: &str, output: &str| touched(command, output, &hosts());
        assert_eq!(
            seen("gh pr create --fill && cargo test", &format!("{pr}{lint}")),
            [(Reference::github("github.com", "o", "r", 12), Why::Create)]
        );
        for command in ["cargo clippy && git push", "npm ci && git push"] {
            assert_eq!(seen(command, &format!("{lint}{pushed}")), []);
        }
        for command in [
            "gh pr edit 3 -R o/r --add-label x && cargo test",
            "gh issue edit 3 -R o/r --add-label x && cargo test",
        ] {
            assert_eq!(names(command, lint), ["github.com/o/r#3"], "{command}");
        }
        assert_eq!(
            names("gh pr merge 3 -R o/r && gh issue view 9 -R o/r", pr),
            ["github.com/o/r#9", "github.com/o/r#3"],
            "an issue's text is prose"
        );
    }

    #[test]
    fn a_line_about_an_issue_and_a_pull_request_is_read_for_both() {
        let pull = "https://github.com/o/r/pull/12#issuecomment-1\n";
        let issue = "https://github.com/o/r/issues/9\n";
        for (command, output, expected) in [
            (
                "url=$(gh issue create -t T -b B); gh pr comment 12 -b \"Follow-up: $url\"",
                pull.to_string(),
                vec!["github.com/o/r#12"],
            ),
            (
                "gh issue create -t T -b B && gh pr edit --add-label x",
                format!("{issue}{pull}"),
                vec!["github.com/o/r#12", "github.com/o/r#9"],
            ),
            (
                "gh pr create -t T -b B && gh issue comment 9 -b fix",
                format!("{pull}{issue}"),
                vec!["github.com/o/r#12", "github.com/o/r#9"],
            ),
            (
                "gh pr merge 12 --squash && gh issue comment 9 -b done",
                issue.to_string(),
                vec!["github.com/o/r#9"],
            ),
        ] {
            assert_eq!(names(command, &output), expected, "{command}");
        }
    }

    #[test]
    fn only_a_link_alone_on_its_line_was_made_when_there_is_one() {
        // The first create failed; the log after them cites another.
        let hosts = vec!["github.com".to_string()];
        let found = touched(
            "gh pr create -t A -b A; gh pr create -t B -b B; git log -1",
            "pull request create failed: No commits between main and a\n\
             https://github.com/o/r/pull/13\n\
             commit x\n    follow up to https://github.com/o/r/pull/5\n",
            &hosts,
        );
        let whys: Vec<_> = found.iter().map(|(r, why)| (r.key(), *why)).collect();
        assert_eq!(
            whys,
            [
                ("github.com/o/r#13".to_string(), Why::Create),
                ("github.com/o/r#5".to_string(), Why::View),
            ]
        );
    }

    #[test]
    fn a_link_alone_after_the_made_one_was_echoed_is_not_taken_for_it() {
        let found = touched(
            "url=$(gh pr create -t T -b B); echo \"PR: $url\"; git log -1",
            "PR: https://github.com/o/r/pull/12\ncommit x\n\n    https://github.com/o/r/pull/5\n",
            &["github.com".to_string()],
        );
        assert_eq!(found.len(), 2, "both are watched: {found:?}");
        assert!(found.iter().all(|(_, why)| *why == Why::View), "{found:?}");
    }

    #[test]
    fn no_verb_takes_a_link_another_tool_printed_in_prose() {
        let prose = "warning: see https://github.com/x/y/issues/8 for why\n\
                     Merge of https://github.com/x/y/pull/9 into main\n";
        for (verb, why) in GITHUB_COMMANDS {
            // What made one may be echoed in a sentence: `echo "PR: $url"`.
            if why == Why::Create {
                continue;
            }
            let found = names(&format!("{verb} 3 -R o/r --approve && cargo test"), prose);
            assert!(
                !found.iter().any(|r| r.contains("x/y")),
                "{verb}: {found:?}"
            );
        }
        assert!(names("git log -1 && git push", prose).is_empty());
        assert_eq!(
            names("git push", "remote:   https://github.com/o/r/pull/9\n"),
            ["github.com/o/r#9"]
        );
    }

    #[test]
    fn everything_a_line_creates_is_its_own() {
        let seen = |command: &str, output: &str| touched(command, output, &hosts());
        let at = |number| Reference::github("github.com", "o", "r", number);
        let issue = |n: u64| format!("https://github.com/o/r/issues/{n}\n");
        let pr = "https://github.com/o/r/pull/10\n";
        assert_eq!(
            seen(
                "gh issue create -t a -b b && gh pr create --fill",
                &format!("{}{pr}", issue(9))
            ),
            [(at(10), Why::Create), (at(9), Why::IssueCreate)]
        );
        assert_eq!(
            seen(
                "gh issue create -t a -b b; gh issue create -t c -b d",
                &format!("{}{}", issue(8), issue(9))
            ),
            [(at(8), Why::IssueCreate), (at(9), Why::IssueCreate)]
        );
    }

    #[test]
    fn every_run_of_a_verb_names_something() {
        assert_eq!(
            names("gh pr merge 3 -R o/r && gh pr merge 4 -R o/r", ""),
            ["github.com/o/r#3", "github.com/o/r#4"]
        );
    }

    #[test]
    fn a_command_only_quoted_inside_another_is_not_run() {
        // A hook payload passed to a test named a stranger's PR, and the live
        // hook watched it.
        for command in [
            r#"echo '{"command":"gh pr view https://github.com/dpep/inkling/pull/7"}' | inkling hook post-tool"#,
            "inkling hook post-tool <<'EOF'\ngh pr view https://github.com/dpep/inkling/pull/7\nEOF",
            "cat > p.json <<EOF\n{\"command\": \"acli jira workitem view AI-7\"}\nEOF",
            r#"git commit -m "fix: gh pr view https://github.com/dpep/inkling/pull/7 no longer hangs""#,
        ] {
            assert_eq!(names(command, ""), Vec::<String>::new(), "{command}");
        }
    }

    #[test]
    fn a_command_inside_a_quoted_argument_is_not_run() {
        // Observed live: each of these registered a watch as if run.
        for command in [
            "python3 mk.py 'gh pr comment https://github.com/dpep/inkling/pull/7'",
            "python3 mk.py 'a; gh pr view https://github.com/dpep/inkling/pull/7'",
            "python3 mk.py 'first line\ngh pr view https://github.com/dpep/inkling/pull/7'",
            "echo \"a && gh pr view https://github.com/dpep/inkling/pull/7\"",
            "# gh pr view https://github.com/dpep/inkling/pull/7",
            "echo x # ; gh pr view https://github.com/dpep/inkling/pull/7",
            "git commit -m \"$(cat <<'EOF'\nfix\ngh pr view https://github.com/dpep/inkling/pull/7\nEOF\n)\"",
        ] {
            assert_eq!(names(command, ""), Vec::<String>::new(), "{command}");
        }
    }

    #[test]
    fn a_command_the_shell_runs_counts_wherever_it_sits() {
        for command in [
            "bash -c 'gh pr view https://github.com/dpep/inkling/pull/7'",
            "sh -lc \"cd repo && gh pr view https://github.com/dpep/inkling/pull/7\"",
            "echo \"$(gh pr view https://github.com/dpep/inkling/pull/7)\"",
            "x=`gh pr view https://github.com/dpep/inkling/pull/7`",
            "if true; then gh pr view https://github.com/dpep/inkling/pull/7; fi",
            "make 2>&1 | gh pr view https://github.com/dpep/inkling/pull/7",
            "echo 'a; b' && gh pr view https://github.com/dpep/inkling/pull/7",
        ] {
            assert_eq!(
                names(command, ""),
                ["github.com/dpep/inkling#7"],
                "{command}"
            );
        }
    }

    #[test]
    fn a_push_counts_only_where_git_runs_it() {
        let output = "To github.com:dpep/inkling.git\n   1a2b3c4..5d6e7f8  main -> main\n";
        for command in [
            r#"echo '{"command":"git push"}' | inkling hook post-tool"#,
            "git log --grep push",
            "echo git; ls push",
        ] {
            assert!(pushed(command, output, &hosts()).is_empty(), "{command}");
        }
        for command in ["git push", "cd x && git -C /repo push origin main"] {
            assert_eq!(pushed(command, output, &hosts()).len(), 1, "{command}");
        }
    }

    #[test]
    fn a_command_run_after_another_or_with_env_still_counts() {
        for command in [
            "cd repo && gh pr view https://github.com/dpep/inkling/pull/7",
            "GH_HOST=github.com gh pr view https://github.com/dpep/inkling/pull/7",
            "cat <<EOF\nnotes\nEOF\ngh pr view https://github.com/dpep/inkling/pull/7",
            "(gh pr view https://github.com/dpep/inkling/pull/7)",
        ] {
            assert_eq!(
                names(command, ""),
                ["github.com/dpep/inkling#7"],
                "{command}"
            );
        }
        assert_eq!(names("true; acli jira workitem view AI-7", ""), ["AI-7"]);
    }

    fn names(command: &str, output: &str) -> Vec<String> {
        touched(command, output, &hosts())
            .into_iter()
            .map(|(reference, _)| reference.to_string())
            .collect()
    }

    #[test]
    fn the_gate_turns_away_everything_that_is_not_plainly_about_one() {
        // The property that makes a hook on every tool call affordable.
        for command in [
            "cargo test",
            "rg -n 'pull' src/",
            "gh pr list --limit 5",
            "git status",
            "echo https://github.com/dpep/inkling/pull/7",
        ] {
            assert!(!worth_reading(command), "{command}");
        }
        for command in [
            "gh pr create --draft",
            "git push -u origin HEAD",
            "acli jira workitem view --key AI-1",
            "open https://x.atlassian.net/browse/AI-1",
        ] {
            assert!(worth_reading(command), "{command}");
        }
    }

    #[test]
    fn a_pull_request_command_is_read_from_its_arguments_and_its_output() {
        assert_eq!(
            names("gh pr checks https://github.com/dpep/inkling/pull/7", ""),
            ["github.com/dpep/inkling#7"]
        );
        assert_eq!(
            names(
                "gh pr create --fill",
                "https://github.com/dpep/inkling/pull/8\n"
            ),
            ["github.com/dpep/inkling#8"]
        );
    }

    #[test]
    fn the_pull_request_created_is_the_one_url_the_command_did_not_name() {
        let tagged = |command: &str, output: &str| -> Vec<String> {
            touched(command, output, &hosts())
                .into_iter()
                .map(|(reference, why)| format!("{reference} {}", why.as_str()))
                .collect()
        };
        assert_eq!(
            tagged(
                "gh pr view https://github.com/o/r/pull/5 --json url -q .url; gh pr create --title X --body Y",
                "https://github.com/o/r/pull/5\nhttps://github.com/o/r/pull/6\n"
            ),
            [
                "github.com/o/r#5 gh pr view",
                "github.com/o/r#6 gh pr create"
            ]
        );
        // Two it didn't name: both watched, but which one it made can't be told.
        assert_eq!(
            tagged(
                "gh pr create --fill",
                "https://github.com/o/r/pull/5\nhttps://github.com/o/r/pull/6\n"
            ),
            ["github.com/o/r#5 gh pr view", "github.com/o/r#6 gh pr view"]
        );
    }

    #[test]
    fn a_push_is_read_from_its_output_only() {
        // The command never carries the URL; some remotes print it.
        assert_eq!(
            names(
                "git push -u origin HEAD",
                "remote: Create a pull request by visiting:\n\
                 remote:   https://github.com/dpep/inkling/pull/9\n"
            ),
            ["github.com/dpep/inkling#9"]
        );
        assert!(
            names("git push -u origin HEAD", "").is_empty(),
            "and nothing goes looking for one"
        );
    }

    #[test]
    fn the_branch_link_a_push_usually_prints_is_not_a_pull_request() {
        // `/pull/new/<branch>` is an invitation to open one, not one that
        // exists. Watching it would watch a number that never was.
        assert!(
            names(
                "git push -u origin HEAD",
                "remote:   https://github.com/dpep/inkling/pull/new/subscribe-push\n"
            )
            .is_empty()
        );
    }

    #[test]
    fn a_jira_key_counts_only_where_it_was_an_argument() {
        assert_eq!(
            names("acli jira workitem view --key AI-123", ""),
            ["AI-123"]
        );
        assert_eq!(names("acli jira workitem view AI-7", ""), ["AI-7"]);
    }

    #[test]
    fn key_shaped_words_in_output_are_not_issues() {
        // The reason output is never scanned for bare keys: plenty of things
        // are shaped like one.
        let noise = "UTF-8 SHA-256 CVE-2024 HTTP-2 AI-1";
        assert!(names("acli jira workitem view --key AI-9", noise).contains(&"AI-9".to_string()));
        assert_eq!(
            names("acli jira workitem view --key AI-9", noise).len(),
            1,
            "and only the argument"
        );
    }

    #[test]
    fn a_browse_url_is_an_issue_where_something_opens_it() {
        assert_eq!(
            names("open https://example.atlassian.net/browse/AI-42", ""),
            ["AI-42"]
        );
    }

    #[test]
    fn what_matched_is_reported_so_the_log_can_say_why() {
        let why: Vec<&str> = touched(
            "gh pr checks 7 https://github.com/dpep/inkling/pull/7",
            "",
            &hosts(),
        )
        .into_iter()
        .map(|(_, why)| why.as_str())
        .collect();
        assert_eq!(why, ["gh pr checks"]);
    }

    #[test]
    fn a_number_counts_where_the_command_names_its_repository() {
        for (command, expected) in [
            (
                "gh pr view 33 --repo dpep/inkling",
                vec!["github.com/dpep/inkling#33"],
            ),
            (
                "gh pr view -R dpep/inkling 33",
                vec!["github.com/dpep/inkling#33"],
            ),
            (
                // Quoted: unquoted, `#33` is a comment gh never sees.
                "gh pr view --repo=dpep/inkling '#33'",
                vec!["github.com/dpep/inkling#33"],
            ),
            (
                "gh pr checks 3 --repo github.com/dpep/inkling",
                vec!["github.com/dpep/inkling#3"],
            ),
            (
                "gh pr comment 32 --repo o/r --body x",
                vec!["github.com/o/r#32"],
            ),
            // Which repository is the checkout's, which nothing here reads.
            ("gh pr view 33", vec![]),
            // Only the first argument is the pull request: `--web` might
            // take a value for all a list of flags would know.
            ("gh pr view --web 33 --repo dpep/inkling", vec![]),
            ("gh pr view 33 --repo ghe.example.com/dpep/inkling", vec![]),
            ("gh pr view 33 --repo inkling", vec![]),
        ] {
            assert_eq!(names(command, ""), expected, "{command}");
        }
    }

    #[test]
    fn a_review_or_comment_says_which_kind_it_was() {
        let why = |command: &str| -> Vec<&str> {
            touched(command, "", &hosts())
                .into_iter()
                .map(|(_, why)| why.as_str())
                .collect()
        };
        let url = "https://github.com/dpep/inkling/pull/7";
        for (command, expected) in [
            (
                format!("gh pr review --approve {url}"),
                vec!["gh pr review --approve"],
            ),
            (
                format!("gh pr review {url} -r -b 'needs tests'"),
                vec!["gh pr review --request-changes"],
            ),
            (
                format!("gh pr review {url} --comment --body 'a thought'"),
                vec!["gh pr review --comment"],
            ),
            (format!("gh pr review {url} --approve --comment"), vec![]),
            (
                "acli jira workitem comment create --key AI-7 --body done".into(),
                vec!["acli jira workitem comment create"],
            ),
            (
                "acli jira workitem comment list --key AI-7".into(),
                vec!["acli jira workitem"],
            ),
        ] {
            assert_eq!(why(&command), expected, "{command}");
        }
    }

    #[test]
    fn one_reference_named_twice_is_watched_once() {
        assert_eq!(
            names(
                "gh pr view https://github.com/dpep/inkling/pull/7",
                "url:\thttps://github.com/dpep/inkling/pull/7\n"
            )
            .len(),
            1
        );
    }

    #[test]
    fn named_twice_it_keeps_the_weightier_reason_whichever_came_first() {
        let url = "https://github.com/dpep/inkling/pull/7";
        for (command, expected) in [
            (format!("gh pr view {url}; gh pr merge {url}"), Why::Merge),
            (format!("gh pr merge {url}; gh pr view {url}"), Why::Merge),
            (
                format!("gh pr comment {url} -b x && gh pr review {url} -a"),
                Why::Approve,
            ),
            (format!("gh pr edit {url} && gh pr ready {url}"), Why::Ready),
        ] {
            let found = touched(&command, "", &hosts());
            let pr = Reference::github("github.com", "dpep", "inkling", 7);
            assert_eq!(found, [(pr, expected)], "{command}");
        }
    }

    #[test]
    fn a_huge_output_is_not_read_to_the_end() {
        // A megabyte of somebody's test output must not be the cost of every
        // `git push`.
        let mut output = "x".repeat(OUTPUT_LIMIT + 10);
        output.push_str("https://github.com/dpep/inkling/pull/7");
        assert!(names("git push", &output).is_empty());
    }

    fn pushes(command: &str, output: &str) -> Vec<String> {
        pushed(command, output, &hosts())
            .into_iter()
            .map(|p| {
                let invited = if p.invited { " (invited)" } else { "" };
                format!("{}/{}:{}{invited}", p.host, p.repository(), p.branch)
            })
            .collect()
    }

    // Recorded from git 2.54 against github.com, stderr and all.
    const UPDATE: &str =
        "To github.com:dpep/inkling.git\n   9f40601..a9b720d  push-watch -> push-watch\n";
    const NEW_BRANCH: &str = "remote: \nremote: Create a pull request for 'push-watch' on GitHub by visiting:        \nremote:      https://github.com/dpep/inkling/pull/new/push-watch        \nremote: \nTo github.com:dpep/inkling.git\n * [new branch]      push-watch -> push-watch\nbranch 'push-watch' set up to track 'origin/push-watch'.\n";
    const FORCED: &str = "To https://github.com/dpep/inkling.git\n + a9b720d...9f40601 HEAD -> push-watch (forced update)\n";

    #[test]
    fn an_update_to_an_existing_branch_names_the_branch_and_repository() {
        assert_eq!(
            pushes("git push", UPDATE),
            ["github.com/dpep/inkling:push-watch"]
        );
    }

    #[test]
    fn a_new_branch_github_offers_a_pull_request_for_has_none() {
        assert_eq!(
            pushes("git push -u origin HEAD", NEW_BRANCH),
            ["github.com/dpep/inkling:push-watch (invited)"]
        );
    }

    #[test]
    fn a_forced_push_names_the_remote_side_not_the_local_one() {
        assert_eq!(
            pushes("git push -f", FORCED),
            ["github.com/dpep/inkling:push-watch"]
        );
    }

    #[test]
    fn every_way_of_spelling_a_github_remote_is_understood() {
        for remote in [
            "github.com:dpep/inkling.git",
            "git@github.com:dpep/inkling.git",
            "ssh://git@github.com/dpep/inkling.git",
            "ssh://git@github.com:22/dpep/inkling",
            "https://github.com/dpep/inkling",
            "https://github.com/dpep/inkling.git/",
            "https://x-access-token@GitHub.com/dpep/inkling.git",
        ] {
            let output = format!("To {remote}\n   1111111..2222222  main -> push-watch\n");
            assert_eq!(
                pushes("git push", &output),
                ["github.com/dpep/inkling:push-watch"],
                "{remote}"
            );
        }
    }

    #[test]
    fn a_remote_that_is_not_github_is_ignored() {
        for remote in [
            "git@gitlab.com:dpep/inkling.git",
            "https://github.com.evil.example/dpep/inkling.git",
            "/tmp/bare-repo.git",
            "https://github.com/dpep",
            "https://github.com/dpep/inkling/extra",
        ] {
            let output = format!("To {remote}\n   1111111..2222222  main -> main\n");
            assert!(pushes("git push", &output).is_empty(), "{remote}");
        }
    }

    #[test]
    fn several_refs_are_each_a_branch_and_the_rest_of_the_table_is_not() {
        let output = "To github.com:dpep/inkling.git\n\
             \x20  1111111..2222222  one -> one\n\
             \x20+ 3333333...4444444 two -> feature/two (forced update)\n\
             \x20* [new branch]      three -> refs/heads/three\n\
             \x20* [new tag]         v1.0 -> v1.0\n\
             \x20- [deleted]         gone\n\
             \x20! [rejected]        stale -> stale (fetch first)\n\
             \x20= [up to date]      same -> same\n\
             \x20* [new reference]   HEAD -> refs/notes/commits\n";
        assert_eq!(
            pushes("git push --all", output),
            [
                "github.com/dpep/inkling:one",
                "github.com/dpep/inkling:feature/two",
                "github.com/dpep/inkling:three",
            ]
        );
    }

    #[test]
    fn a_hint_belongs_to_the_remote_it_was_printed_for() {
        // Two push URLs on one remote: the second repository already has the
        // branch, and GitHub's offer for the first says nothing about it.
        let output = format!(
            "{NEW_BRANCH}To github.com:dpep/mirror.git\n   1111111..2222222  push-watch -> push-watch\n"
        );
        assert_eq!(
            pushes("git push", &output),
            [
                "github.com/dpep/inkling:push-watch (invited)",
                "github.com/dpep/mirror:push-watch",
            ]
        );
    }

    #[test]
    fn a_push_spelled_with_dash_c_is_still_a_push() {
        let command = "git -C /code/inkling push";
        assert!(worth_reading(command));
        assert_eq!(
            pushes(command, UPDATE),
            ["github.com/dpep/inkling:push-watch"]
        );
    }

    #[test]
    fn only_a_push_is_read_for_pushed_branches() {
        assert!(pushes("git fetch", UPDATE).is_empty());
        assert!(pushes("gh pr view 7", UPDATE).is_empty());
        assert!(pushes("git push", "Everything up-to-date\n").is_empty());
    }

    #[test]
    fn a_push_of_every_branch_is_about_none_of_them_past_the_cap() {
        let mut output = String::from("To github.com:dpep/inkling.git\n");
        for n in 0..20 {
            output.push_str(&format!("   1111111..2222222  b{n} -> b{n}\n"));
        }
        assert_eq!(pushes("git push --all", &output).len(), MAX_REFERENCES);
    }

    #[test]
    fn a_command_about_a_hundred_pull_requests_is_about_none_of_them() {
        // Measured: 64KiB of URLs registered 1,586 watches from one tool call,
        // and the poll that followed asked GitHub for all of them in one
        // 481KiB query. The cap is where that stops being possible.
        let output: String = (1..=100)
            .map(|n| format!("https://github.com/dpep/inkling/pull/{n}\n"))
            .collect();
        assert_eq!(names("gh pr checks 1", &output).len(), MAX_REFERENCES);
    }
}

#[cfg(test)]
mod acted_tests {
    use super::*;

    fn acted_on(command: &str) -> Vec<Named> {
        let hosts = vec!["github.com".to_string()];
        acted(command, &hosts, || Some("current".into()))
            .into_iter()
            .map(|receipt| match receipt {
                Receipt::Moved { named, axis, .. } => {
                    let want = match named {
                        Named::Reference(Reference::JiraIssue { .. }) => Axis::Status,
                        _ => Axis::State,
                    };
                    assert_eq!(axis, want, "{command}");
                    named
                }
                other => panic!("{command}: {other:?}"),
            })
            .collect()
    }

    fn number(number: u64, repo: Option<&str>) -> Named {
        Named::Number {
            number,
            repo: repo.map(Into::into),
        }
    }

    fn branch(branch: &str) -> Named {
        Named::Branch {
            branch: branch.into(),
            repo: None,
        }
    }

    fn issue(key: &str) -> Named {
        Named::Reference(Reference::JiraIssue { key: key.into() })
    }

    #[test]
    fn a_command_that_moves_a_reference_names_it_as_it_was_spelled() {
        let url = Named::Reference(Reference::github("github.com", "dpep", "inkling", 3));
        let cases: &[(&str, Vec<Named>)] = &[
            ("gh pr merge 3 --squash", vec![number(3, None)]),
            (
                "gh pr merge -R dpep/inkling '#3'",
                vec![number(3, Some("dpep/inkling"))],
            ),
            // Unquoted, `#3` is a comment: gh is given no pull request.
            (
                "gh pr merge --repo=dpep/inkling #3",
                vec![Named::Branch {
                    branch: "current".into(),
                    repo: Some("dpep/inkling".into()),
                }],
            ),
            (
                "gh pr merge https://github.com/dpep/inkling/pull/3",
                vec![url],
            ),
            ("gh pr merge fix-it -d", vec![branch("fix-it")]),
            (
                "gh pr merge --squash -t 'Ship it' --body \"a; b\"",
                vec![branch("current")],
            ),
            ("gh pr close 3 -c \"won't fix\"", vec![number(3, None)]),
            ("gh pr reopen 3", vec![number(3, None)]),
            ("gh pr ready 3 --undo", vec![number(3, None)]),
            ("gh pr review 3 --approve", vec![number(3, None)]),
            ("gh pr review -r 3 -b 'needs a test'", vec![number(3, None)]),
            ("cd x && gh pr merge 3", vec![number(3, None)]),
            (
                "gh pr merge 3 && gh pr merge 4",
                vec![number(3, None), number(4, None)],
            ),
            // Queued, or failing that merged now.
            (
                "gh pr merge 3 --auto || gh pr merge 3",
                vec![number(3, None)],
            ),
            (
                "acli jira workitem transition --key AI-1 --status Done; \
                 acli jira workitem transition --key AI-2 --status Done",
                vec![issue("AI-1"), issue("AI-2")],
            ),
            (
                "gh pr merge 3 --squash 2>&1 | tail -1",
                vec![number(3, None)],
            ),
            (
                "acli jira workitem transition --key \"AI-1,AI-2\" --status Done",
                vec![issue("AI-1"), issue("AI-2")],
            ),
            (
                "acli jira workitem transition --key=AI-1 --status Done --yes",
                vec![issue("AI-1")],
            ),
        ];
        for (command, want) in cases {
            assert_eq!(&acted_on(command), want, "{command}");
        }
    }

    #[test]
    fn what_only_queues_a_change_or_names_nothing_clearly_is_no_receipt() {
        for command in [
            // The merge happens later; its push is the useful one.
            "gh pr merge 3 --auto --squash",
            "gh pr merge --disable-auto 3",
            // A comment, already the account's own on the comments axis.
            "gh pr review 3 --comment -b 'looks fine'",
            "gh pr review 3",
            // Two pull requests named, or a quote never closed.
            "gh pr merge 3 4",
            "gh pr close 3 -c \"unterminated",
            // Named by what only the shell knows.
            "gh pr merge \"$PR\" --squash",
            "gh pr merge 3 -R \"$REPO\"",
            // Not run, only mentioned.
            "git commit -m \"gh pr merge 3\"",
            "cat <<END\ngh pr merge 3\nEND",
            "acli jira workitem view AI-1",
            "acli jira workitem transition --jql 'project = AI' --status Done",
            "acli jira workitem transition --key AI-1 --status \"$STATUS\"",
            "gh pr view 3",
        ] {
            assert_eq!(acted_on(command), [], "{command}");
        }
    }

    #[test]
    fn a_receipt_says_where_its_command_leads() {
        for (command, want) in [
            ("gh pr merge 3", "merged"),
            ("gh pr close 3", "closed"),
            ("gh pr reopen 3", "open"),
            ("gh pr ready 3", "open"),
            ("gh pr ready 3 --undo", "draft"),
            ("gh pr review 3 --approve", "approved"),
            ("gh pr review 3 -r -b no", "open"),
            (
                "acli jira workitem transition --key AI-1 --status 'In Review' --yes",
                "In Review",
            ),
            (
                "acli jira workitem transition --status=Done -k AI-1",
                "Done",
            ),
        ] {
            let found = acted(command, &[], || None);
            assert!(
                matches!(found.as_slice(), [Receipt::Moved { to, .. }] if to == want),
                "{command}: {found:?}"
            );
        }
    }

    #[test]
    fn the_current_branch_is_read_only_when_nothing_else_names_one() {
        let hosts = vec!["github.com".to_string()];
        let never = || -> Option<String> { panic!("read the current branch") };
        assert_eq!(acted("gh pr merge 3", &hosts, never).len(), 1);
        assert_eq!(acted("gh pr view", &hosts, never), []);
        assert_eq!(
            acted("gh pr merge", &hosts, || None),
            [],
            "detached, or not a repo"
        );
    }
}
