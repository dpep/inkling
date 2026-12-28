//! The vocabulary everything else is expressed in: the things a watch points
//! at, and how far along they are.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// A Slack emoji name, normalized. Slack reports reactions without colons but
/// humans write them with, and casing varies; comparing raw strings would let
/// `:LGTM:` and `lgtm` read as different emoji.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ReactionName(String);

impl ReactionName {
    pub fn new(raw: impl AsRef<str>) -> Self {
        Self(raw.as_ref().trim().trim_matches(':').to_lowercase())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ReactionName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A recognized pointer to something worth watching.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Reference {
    #[serde(rename = "GitHubPullRequest")]
    GitHub {
        host: String,
        owner: String,
        repo: String,
        number: u64,
    },
    /// No site: `acli` is authenticated to exactly one, and carrying a field
    /// nothing reads would imply a multi-site story that doesn't exist.
    JiraIssue { key: String },
    /// One Slack message, watched for replies and reactions. `ts` is the
    /// message's own; `thread` is the root it replies to, when it is a reply —
    /// replies are read from the root, so a reply alone can't find them.
    SlackMessage {
        channel: String,
        ts: String,
        thread: Option<String>,
    },
    /// A whole Slack conversation, watched for new top-level messages. `name`
    /// is display only (`#incidents`), filled in when it is known; the id is
    /// what is read.
    SlackChannel {
        channel: String,
        name: Option<String>,
    },
    /// Texts from one person, in any conversation: iMessage and SMS, as the
    /// Messages app on this Mac has them. `handles` are their phone numbers'
    /// last ten digits and lowercased email addresses, sorted; `name` is
    /// display only, from Contacts. `asked` is a number or address as the
    /// watch was asked for, shown first so the news reads back what was asked.
    Texts {
        handles: Vec<String>,
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        asked: Option<String>,
    },
    /// Every Slack DM and group DM to the reader, `slack:dms`, or every
    /// message that @mentions them, `slack:mentions`: read by search, so
    /// who wrote is the news.
    SlackInbox { mentions: bool },
    /// Texts from anyone, `text:*`, or from anyone Contacts doesn't have,
    /// `text:unknown`. Who sent them is the news, so it is read each time.
    AllTexts { unknown: bool },
    /// Mail from one person, in Gmail: every message from any of their
    /// addresses, lowercased and sorted. `name` and `asked` are `Texts`'s.
    Mail {
        addresses: Vec<String>,
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        asked: Option<String>,
    },
}

/// The upstream a reference is read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    GitHub,
    Jira,
    Slack,
    Texts,
    Mail,
}

impl Source {
    pub const fn as_str(self) -> &'static str {
        match self {
            Source::GitHub => "github",
            Source::Jira => "jira",
            Source::Slack => "slack",
            Source::Texts => "texts",
            Source::Mail => "mail",
        }
    }
}

impl Reference {
    /// A stream asked for by name — a channel, the inbox, someone's texts or
    /// mail —
    /// which never finishes: it ends only at its deadline, and never pauses.
    pub fn is_standing(&self) -> bool {
        match self {
            Reference::SlackChannel { .. }
            | Reference::SlackInbox { .. }
            | Reference::Texts { .. }
            | Reference::AllTexts { .. }
            | Reference::Mail { .. } => true,
            Reference::GitHub { .. }
            | Reference::JiraIssue { .. }
            | Reference::SlackMessage { .. } => false,
        }
    }

    pub fn source(&self) -> Source {
        match self {
            Reference::GitHub { .. } => Source::GitHub,
            Reference::JiraIssue { .. } => Source::Jira,
            Reference::SlackMessage { .. } | Reference::SlackChannel { .. } => Source::Slack,
            Reference::Texts { .. } | Reference::AllTexts { .. } => Source::Texts,
            Reference::SlackInbox { .. } => Source::Slack,
            Reference::Mail { .. } => Source::Mail,
        }
    }

    /// A pull request or issue, lowercased: GitHub ignores case in all three, and the
    /// key is case-sensitive, so `CLI/Cli#1` and `cli/cli#1` must spell alike.
    pub fn github(host: &str, owner: &str, repo: &str, number: u64) -> Self {
        Reference::GitHub {
            host: host.to_lowercase(),
            owner: owner.to_lowercase(),
            repo: repo.to_lowercase(),
            number,
        }
    }

    /// What makes two references one watch: the display form, except that a
    /// channel is its id whether or not its name is known yet.
    pub fn key(&self) -> String {
        match self {
            Reference::SlackChannel { channel, .. } => format!("slack:{channel}"),
            Reference::Texts { handles, .. } => format!("text:{}", handles.join(",")),
            Reference::Mail { addresses, .. } => format!("mail:{}", addresses.join(",")),
            Reference::GitHub { .. }
            | Reference::JiraIssue { .. }
            | Reference::SlackMessage { .. }
            | Reference::SlackInbox { .. }
            | Reference::AllTexts { .. } => self.to_string(),
        }
    }

    /// What `watch` takes back to name this again: the printed form, except
    /// for a person's texts or mail, which it names as asked, or by name.
    pub fn target(&self) -> String {
        match self {
            Reference::Texts {
                asked: Some(asked), ..
            } => format!("text:{asked}"),
            Reference::Texts {
                name: Some(name), ..
            } => format!("text:{name}"),
            Reference::Mail {
                asked: Some(asked), ..
            } => format!("mail:{asked}"),
            Reference::Mail {
                name: Some(name), ..
            } => format!("mail:{name}"),
            Reference::Texts { .. }
            | Reference::Mail { .. }
            | Reference::GitHub { .. }
            | Reference::JiraIssue { .. }
            | Reference::SlackMessage { .. }
            | Reference::SlackChannel { .. }
            | Reference::SlackInbox { .. }
            | Reference::AllTexts { .. } => self.to_string(),
        }
    }

    /// Whether `other` names the same thing, however fully. `==` also compares
    /// what only says how to read or print it: a thread, a channel's name.
    pub fn same(&self, other: &Reference) -> bool {
        self.key() == other.key()
    }

    /// Take from another form of the same reference what this one lacks: a
    /// channel's name, or a message's thread. Whether it took a thread, which
    /// is when its replies can first be read.
    pub fn learn(&mut self, other: &Reference) -> bool {
        match (self, other) {
            // The later name wins: a channel can be renamed.
            (
                Reference::SlackChannel { name, .. },
                Reference::SlackChannel {
                    name: Some(known), ..
                },
            ) => {
                *name = Some(known.clone());
                false
            }
            (
                Reference::Texts { name, .. },
                Reference::Texts {
                    name: Some(known), ..
                },
            ) => {
                *name = Some(known.clone());
                false
            }
            (
                Reference::Mail { name, .. },
                Reference::Mail {
                    name: Some(known), ..
                },
            ) => {
                *name = Some(known.clone());
                false
            }
            (
                Reference::SlackMessage {
                    thread: thread @ None,
                    ..
                },
                Reference::SlackMessage {
                    thread: Some(root), ..
                },
            ) => {
                *thread = Some(root.clone());
                true
            }
            _ => false,
        }
    }
}

impl fmt::Display for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reference::GitHub {
                host,
                owner,
                repo,
                number,
            } => write!(f, "{host}/{owner}/{repo}#{number}"),
            Reference::JiraIssue { key } => f.write_str(key),
            // Channel and ts alone: they name the message, and they are what
            // an agent hands Slack's own tools to read it. The thread root is
            // how to read it, not which message it is.
            Reference::SlackMessage { channel, ts, .. } => write!(f, "slack:{channel}/{ts}"),
            Reference::SlackChannel {
                name: Some(name), ..
            } => write!(f, "slack:#{name}"),
            Reference::SlackChannel { channel, .. } => write!(f, "slack:{channel}"),
            Reference::Texts {
                asked: Some(asked),
                name: Some(name),
                ..
            } => write!(f, "text:{asked} ({name})"),
            Reference::Texts {
                asked: Some(asked), ..
            } => write!(f, "text:{asked}"),
            // A person's numbers, not their addresses: a number is what
            // someone texts from.
            Reference::Texts {
                name: Some(name),
                handles,
                ..
            } => match shown(handles)
                .into_iter()
                .filter(|h| !h.contains('@'))
                .collect::<Vec<_>>()
            {
                numbers if numbers.is_empty() => write!(f, "text:{name}"),
                numbers => write!(f, "text:{name} ({})", numbers.join(", ")),
            },
            Reference::Texts { handles, .. } => write!(f, "text:{}", shown(handles).join(",")),
            Reference::SlackInbox { mentions: false } => write!(f, "slack:dms"),
            Reference::SlackInbox { mentions: true } => write!(f, "slack:mentions"),
            Reference::AllTexts { unknown: false } => write!(f, "text:*"),
            Reference::AllTexts { unknown: true } => write!(f, "text:unknown"),
            Reference::Mail {
                asked: Some(asked),
                name: Some(name),
                ..
            } => write!(f, "mail:{asked} ({name})"),
            Reference::Mail {
                asked: Some(asked), ..
            } => write!(f, "mail:{asked}"),
            // Every address, unlike texts: any of them is what they write from.
            Reference::Mail {
                name: Some(name),
                addresses,
                ..
            } => write!(f, "mail:{name} ({})", addresses.join(", ")),
            Reference::Mail { addresses, .. } => write!(f, "mail:{}", addresses.join(",")),
        }
    }
}

/// Handles as Messages writes them, so a reader can look a text up by what
/// the line says. A number is kept as its last ten digits, so it is
/// shown as a US one.
fn shown(handles: &[String]) -> Vec<String> {
    handles
        .iter()
        .map(
            |h| match h.len() == 10 && h.bytes().all(|b| b.is_ascii_digit()) {
                true => format!("+1{h}"),
                false => h.clone(),
            },
        )
        .collect()
}

/// How far along the lifecycle something is.
///
/// The declaration order *is* the ordering: a wait on several pull requests
/// is as far along as the lowest of them. `Closed` sits lowest because a
/// closed PR is going nowhere, so one approved and one closed never read as
/// approved.
///
/// There is no transition graph. GitHub is the authority on what state a PR
/// is in; nothing here could meaningfully disbelieve it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Closed,
    Draft,
    Open,
    Approved,
    Merged,
}

impl State {
    /// Nothing follows a terminal state, so a reference in one never needs
    /// checking again: it decides when to stop polling.
    pub fn is_terminal(self) -> bool {
        matches!(self, State::Merged | State::Closed)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            State::Closed => "closed",
            State::Draft => "draft",
            State::Open => "open",
            State::Approved => "approved",
            State::Merged => "merged",
        }
    }

    pub const ALL: [State; 5] = [
        State::Closed,
        State::Draft,
        State::Open,
        State::Approved,
        State::Merged,
    ];
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // pad, not write_str: write_str ignores width, so `{state:<10}` in a
        // aligned column would silently do nothing.
        f.pad(self.as_str())
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("unknown state: {0}")]
pub struct UnknownState(pub String);

impl FromStr for State {
    type Err = UnknownState;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        State::ALL
            .into_iter()
            .find(|state| state.as_str() == s)
            .ok_or_else(|| UnknownState(s.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_are_ordered_by_progress_toward_merged() {
        assert!(State::Open < State::Approved);
        assert!(State::Approved < State::Merged);
        assert!(State::Draft < State::Open);
    }

    #[test]
    fn closed_ranks_below_every_live_state() {
        // One approved and one closed PR aggregate to Closed.
        for state in [State::Draft, State::Open, State::Approved, State::Merged] {
            assert!(State::Closed < state, "Closed should rank below {state}");
        }
    }

    #[test]
    fn merged_and_closed_are_the_terminal_states() {
        let terminal: Vec<_> = State::ALL.into_iter().filter(|s| s.is_terminal()).collect();
        assert_eq!(terminal, vec![State::Closed, State::Merged]);
    }

    #[test]
    fn state_names_round_trip() {
        for state in State::ALL {
            assert_eq!(state.as_str().parse(), Ok(state));
        }
    }

    #[test]
    fn unknown_state_names_are_rejected() {
        assert!("changes_requested".parse::<State>().is_err());
        assert!("".parse::<State>().is_err());
    }

    #[test]
    fn reaction_names_normalize_colons_and_case() {
        assert_eq!(ReactionName::new(":LGTM:"), ReactionName::new("lgtm"));
        assert_eq!(ReactionName::new("  eyes  "), ReactionName::new("eyes"));
        assert_eq!(ReactionName::new(":shipit:").as_str(), "shipit");
    }

    #[test]
    fn a_slack_message_is_named_by_channel_and_ts_alone() {
        let reply = Reference::SlackMessage {
            channel: "C0123ABC".into(),
            ts: "1786596050.245879".into(),
            thread: Some("1786596000.123456".into()),
        };
        assert_eq!(reply.to_string(), "slack:C0123ABC/1786596050.245879");
    }

    #[test]
    fn a_slack_channel_is_named_by_its_handle_when_known() {
        let channel = |name: Option<&str>| Reference::SlackChannel {
            channel: "C0E00000A".into(),
            name: name.map(Into::into),
        };
        assert_eq!(channel(Some("general")).to_string(), "slack:#general");
        assert_eq!(channel(None).to_string(), "slack:C0E00000A");
    }

    #[test]
    fn texts_are_one_watch_by_handles_and_shown_by_name() {
        let texts = |name: Option<&str>, asked: Option<&str>| Reference::Texts {
            handles: vec!["4155550100".into(), "pat@example.com".into()],
            name: name.map(Into::into),
            asked: asked.map(Into::into),
        };
        assert_eq!(
            texts(Some("Pat Doe"), None).to_string(),
            "text:Pat Doe (+14155550100)"
        );
        assert_eq!(
            texts(None, None).to_string(),
            "text:+14155550100,pat@example.com"
        );
        assert_eq!(
            texts(Some("Pat Doe"), Some("+14155550100")).to_string(),
            "text:+14155550100 (Pat Doe)"
        );
        assert_eq!(
            texts(None, Some("+14155550100")).to_string(),
            "text:+14155550100"
        );
        let by_address = Reference::Texts {
            handles: vec!["pat@example.com".into()],
            name: Some("Pat Doe".into()),
            asked: None,
        };
        assert_eq!(by_address.to_string(), "text:Pat Doe");
        assert!(texts(Some("Pat Doe"), None).same(&texts(None, Some("+14155550100"))));
    }

    #[test]
    fn mail_is_one_watch_by_addresses_and_shows_every_one() {
        let mail = |addresses: &[&str], name: Option<&str>, asked: Option<&str>| Reference::Mail {
            addresses: addresses.iter().map(|a| a.to_string()).collect(),
            name: name.map(Into::into),
            asked: asked.map(Into::into),
        };
        let both = ["pat@example.com", "pat@work.example"];
        let cases = [
            (
                mail(&both, Some("Pat Doe"), None),
                "mail:Pat Doe (pat@example.com, pat@work.example)",
                "mail:Pat Doe",
            ),
            (
                mail(&both[..1], Some("Pat Doe"), Some("Pat@Example.com")),
                "mail:Pat@Example.com (Pat Doe)",
                "mail:Pat@Example.com",
            ),
            (
                mail(&both[..1], None, Some("pat@example.com")),
                "mail:pat@example.com",
                "mail:pat@example.com",
            ),
        ];
        for (reference, shown, target) in cases {
            assert_eq!(reference.to_string(), shown);
            assert_eq!(reference.target(), target);
            assert!(reference.is_standing());
        }
        let by_name = mail(&both[..1], Some("Pat Doe"), None);
        assert!(by_name.same(&mail(&both[..1], None, Some("pat@example.com"))));
        assert!(!by_name.same(&mail(&both, Some("Pat Doe"), None)));
    }
}
