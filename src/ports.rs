//! The seams between the domain and the outside world.
//!
//! Everything here is a trait the core calls and an adapter implements. The
//! core never learns whether Slack is reached over MCP or the Web API, or
//! whether state lives in a file or a database.

use crate::domain::model::{Reference, Source, State};
use crate::domain::wait::CheckState;
use crate::domain::watch::{Actors, Category, Discussion, FailedCheck, Head, MailCursor};
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;

#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    /// A Slack read or lookup: a channel, a user, whoami.
    #[error("slack read failed: {0}")]
    Read(String),
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum ProviderError {
    #[error("{GITHUB_FAILED}{0}")]
    Transport(String),
    #[error("{JIRA_FAILED}{0}")]
    Jira(String),
    #[error("{SLACK_FAILED}{0}")]
    Slack(String),
}

const GITHUB_FAILED: &str = "github request failed: ";
const JIRA_FAILED: &str = "jira request failed: ";
const SLACK_FAILED: &str = "slack read failed: ";
const TEXTS_FAILED: &str = "texts read failed: ";
const MAIL_FAILED: &str = "mail read failed: ";

impl ProviderError {
    /// How a failure of the provider that reads `reference` begins, so a
    /// caller holding only its text can tell whose it was.
    pub fn prefix(reference: &Reference) -> &'static str {
        match reference.source() {
            Source::GitHub => GITHUB_FAILED,
            Source::Jira => JIRA_FAILED,
            Source::Slack => SLACK_FAILED,
            Source::Texts => TEXTS_FAILED,
            Source::Mail => MAIL_FAILED,
        }
    }
}

/// Why one reference couldn't be resolved, while its siblings could.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RefError {
    #[error("not found or not visible")]
    NotFound,
    #[error("{0}")]
    Other(String),
}

/// What a provider knows about one reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefStatus {
    pub state: State,
    /// Display only. A bare `owner/repo#12` says nothing about what it is.
    pub title: String,
    /// Where CI stands, or `None` when the repository runs none.
    ///
    /// Never part of `state`: a finished suite can go back to pending on a
    /// push, and a terminal state means "stop polling forever".
    pub checks: Option<CheckState>,
    /// A check that is red, when one is. "Checks went red" is most of a page
    /// of investigation; "checks went red: tidy" is a command.
    pub failing: Option<FailedCheck>,
    /// The branch its commits come from, so a push to it can be recognised.
    pub head: Option<Head>,
    /// Who did what to it, so a transition can say.
    pub by: Actors,
    /// Who has said something on it lately, and when. Never what.
    pub discussion: Option<Discussion>,
    /// An issue rather than a pull request: one number space holds both, so
    /// only a reading knows.
    pub issue: bool,
}

impl RefStatus {
    pub fn new(state: State) -> Self {
        Self {
            state,
            title: String::new(),
            checks: None,
            failing: None,
            head: None,
            by: Default::default(),
            discussion: None,
            issue: false,
        }
    }
}

/// One reference's outcome. The inner `Result` is the in-band part: a
/// reference nobody can read shouldn't take its siblings down with it.
pub type Lookup = (Reference, Result<RefStatus, RefError>);

pub trait StatusProvider {
    /// Batched lookup.
    fn lookup(&self, references: &[Reference]) -> Result<Vec<Lookup>, ProviderError>;
}

/// What Jira knows about one issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JiraIssueStatus {
    /// The status as the project spells it — "In Review", not a category.
    /// This is what an event is about, so it isn't normalized away.
    pub name: String,
    pub category: Category,
    /// Display only, so an event reads without a second lookup.
    pub summary: String,
}

/// Jira issues, kept separate from `StatusProvider` rather than generalized
/// with it. The two upstreams answer different questions and their shapes have
/// nothing in common but the word "status" — one ordered ladder plus a CI
/// rollup, one project-defined name plus a category. A common interface here
/// would be a union with a discriminant, which is what `Standing` already is,
/// one layer up where it earns itself. A third tracker is when this becomes a
/// registry.
pub trait JiraIssueProvider {
    fn read(&self, keys: &[String]) -> Result<Vec<JiraIssueLookup>, ProviderError>;
}

/// One Jira issue's outcome, in-band like `Lookup`.
pub type JiraIssueLookup = (String, Result<JiraIssueStatus, RefError>);

/// What a Slack message has gathered since it was posted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessageStatus {
    /// Emoji → how many. The bridge reads counts, not who reacted.
    pub reactions: BTreeMap<String, u32>,
    /// Every reply after it — in its thread, or the conversation's later
    /// messages that answer it: ts → the user id that wrote it.
    pub replies: BTreeMap<String, String>,
    /// User id → name, for everyone the read met, so a push names people.
    pub names: BTreeMap<String, String>,
}

/// What one read of a Slack channel found after the place it started from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelStatus {
    /// Top-level messages read: ts → the user id that wrote it.
    pub arrived: BTreeMap<String, String>,
    /// The read hit its page limit, so there were more than `arrived` holds.
    pub more: bool,
    /// User id → name, for everyone the read met.
    pub names: BTreeMap<String, String>,
}

/// One message's outcome, in-band like `Lookup`.
pub type MessageLookup = (Reference, Result<MessageStatus, RefError>);

/// Slack messages, a third provider beside pull requests and issues for the
/// same reason those two are separate: nothing in its answer is shaped like
/// theirs.
pub trait MessageProvider {
    fn read(&self, messages: &[Reference]) -> Result<Vec<MessageLookup>, ProviderError>;

    /// A channel's top-level messages after `oldest` (exclusive), or with
    /// `None` just its newest, for a baseline.
    fn channel(&self, _channel: &str, _oldest: Option<&str>) -> Result<ChannelStatus, RefError> {
        Err(RefError::Other("channels are not read here".into()))
    }

    /// Messages to the reader from anyone else after `oldest` (exclusive):
    /// their DMs, or with `mentions` what @mentions them. With `None` just the
    /// newest, for a baseline.
    fn inbox(&self, _mentions: bool, _oldest: Option<&str>) -> Result<ChannelStatus, RefError> {
        Err(RefError::Other("the inbox is not read here".into()))
    }
}

/// Whose texts a read is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Senders<'a> {
    /// These handles, as `handle_key` writes them.
    Of(&'a [String]),
    Anyone,
    /// Anyone Contacts doesn't have.
    Unknown,
}

/// What one read of texts found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextStatus {
    /// The newest message on this Mac, from anyone: where the next read
    /// starts. `None` only when there are no messages at all.
    pub newest: Option<i64>,
    /// The messages after the place the read started, by row id, each with
    /// who sent it: their name in Contacts when a read of anyone has it,
    /// else their handle as Messages writes it.
    pub arrived: std::collections::BTreeMap<i64, String>,
}

/// Texts, read from the Messages app's database on this Mac.
pub trait TextProvider {
    /// Messages from `senders` after row `after`, or with `None` just where
    /// the newest message is, for a baseline.
    fn read(&self, senders: Senders, after: Option<i64>) -> Result<TextStatus, RefError>;
}

/// What one read of the mailbox found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mailbox {
    /// Where the next read starts.
    pub newest: MailCursor,
    /// Who each message after the place the read started is from, by UID:
    /// their address, lowercased, and nothing else from the message.
    pub arrived: BTreeMap<u32, String>,
}

/// Mail, read from the one account configured.
pub trait MailProvider {
    /// The sender of each message after `after`, or with `None`, or a cursor
    /// from another UIDVALIDITY, just where the newest is, for a baseline.
    fn read(&self, after: Option<MailCursor>) -> Result<Mailbox, RefError>;
}

/// Where a wait gets its readings.
///
/// Identical in shape to `StatusProvider` and deliberately separate: a wait
/// asks "what is true now", on behalf of someone blocked, while a watch asks
/// on its own schedule.
pub trait Observer {
    fn observe(&self, references: &[Reference]) -> Result<Vec<Lookup>, ProviderError>;
}

impl<T: StatusProvider> Observer for T {
    fn observe(&self, references: &[Reference]) -> Result<Vec<Lookup>, ProviderError> {
        self.lookup(references)
    }
}

/// Passing time. Behind a trait so a test of a thirty-minute wait takes no
/// longer than any other test.
pub trait Sleeper {
    fn sleep(&self, duration: std::time::Duration);
}

pub struct RealSleeper;

impl Sleeper for RealSleeper {
    fn sleep(&self, duration: std::time::Duration) {
        std::thread::sleep(duration);
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("reading state: {0}")]
    Read(String),
    #[error("writing state: {0}")]
    Write(String),
    #[error("state was written by a newer version ({found}); refusing to overwrite it")]
    FutureVersion { found: u32 },
    /// Somebody else held the lock for longer than the caller could wait. Its
    /// own class because it is the one store failure that is nobody's fault
    /// and fixes itself: the next caller gets in.
    #[error("the store was busy for {waited_ms}ms")]
    Busy { waited_ms: u64 },
}

pub trait Clock {
    fn now(&self) -> DateTime<Utc>;
}

/// The real clock. Tests use a fixed one so time-dependent behavior is
/// asserted rather than waited for.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}
