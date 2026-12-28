//! Keeping watches current — the one step that turns readings into events.
//!
//! Everything that wants the feed fresh calls `poll`: today the `events`
//! command, when the readings have aged past its refresh interval; tomorrow
//! whatever else wants to, on whatever cadence it likes. There is no owner.
//! All the state is on disk and every change lands under the store's lock, so
//! a poller that dies mid-flight costs its own query and nothing else.
//!
//! The lock belongs to `poll_if_stale`, not to `poll`. Correctness is the
//! store's — see `poll` — so the lock saves a redundant request and nothing
//! more, which makes it the business of the caller that might be redundant.
//! No lease, no heartbeat, no takeover: unlike `waits.json`, the holder here
//! is not long-lived, so there is nothing to take over from.

use crate::adapters::lock::FileLock;
use crate::adapters::watches_json::{Seen, Watch, WatchStore, Watches};
use crate::domain::model::{Reference, Source};
use crate::domain::slack::ts_key;
use crate::domain::watch::{Actors, Event, MailCursor, Sighting, Span, Standing};
use crate::ports::{
    Clock, JiraIssueProvider, MailProvider, MessageProvider, ProviderError, RefError, Senders,
    StatusProvider, StoreError, TextProvider,
};
use crate::recall::Recall;
use chrono::{DateTime, TimeDelta, Utc};

pub struct Poller<'a> {
    pub store: &'a WatchStore,
    pub github: &'a dyn StatusProvider,
    /// `None` in the server's GitHub worker; Jira has one of its own.
    pub jira: Option<&'a dyn JiraIssueProvider>,
    /// `None` leaves Slack messages unread by this caller. A read is a
    /// `claude -p` call of seconds to a minute, which a prompt hook's budget
    /// can't hold; the resident server and the explicit commands read them.
    pub slack: Option<&'a dyn MessageProvider>,
    /// `None` leaves texts unread by this caller: only this Mac has them.
    pub texts: Option<&'a dyn TextProvider>,
    /// `None` leaves mail unread by this caller. A read is a login to Gmail,
    /// which a prompt hook's budget shouldn't spend.
    pub mail: Option<&'a dyn MailProvider>,
    pub clock: &'a dyn Clock,
    /// Where readings are also remembered, for `inkling recall`. A side
    /// effect only: nothing here reads it back, and a failed write is
    /// logged and dropped.
    pub recall: Option<&'a Recall>,
}

/// What one call did, for the log line and for the caller's summary.
#[derive(Debug, Default)]
pub struct Polled {
    pub events: Vec<Event>,
    /// What was read, in full. The store keeps the live ones, but a reference
    /// that was already finished has its watch dropped on the way in, so this
    /// is the only place its standing survives — which is what lets `watch`
    /// say "already merged" rather than "watching nothing".
    pub sightings: Vec<(Reference, Sighting)>,
    /// References asked about.
    pub watched: usize,
    /// References that couldn't be read, with why. Not fatal: this runs on
    /// the prompt hot path, where an unreachable GitHub must degrade to
    /// silence rather than to a failed turn.
    pub failures: Vec<String>,
    /// References read as not there at all (`RefError::NotFound`).
    pub missing: Vec<Reference>,
    /// Nothing was asked because the readings were still fresh, or because
    /// somebody else was already asking.
    pub skipped: bool,
}

/// How many unreadable references one poll names before it stops naming them.
///
/// A line per reference is what identifies the cause — wrong credentials, or a
/// watch that outlived what it points at — and the first few carry that as well
/// as all of them do. All of them is what a bad watch list costs: measured
/// 2026-09-20, a poll of 1,586 references wrote 838KiB of log, and a daemon
/// does that four times a minute. `polled watches` carries the count.
const NAMED_FAILURES: usize = 5;

/// Read through the bridge: slow and paid for, so only some callers do.
fn is_slack(reference: &Reference) -> bool {
    reference.source() == Source::Slack
}

fn is_jira(reference: &Reference) -> bool {
    reference.source() == Source::Jira
}

fn is_texts(reference: &Reference) -> bool {
    reference.source() == Source::Texts
}

fn is_mail(reference: &Reference) -> bool {
    reference.source() == Source::Mail
}

/// Whether anything a caller without the bridge would read is due: what the
/// prompt hook asks before paying for a GitHub token.
pub fn due_without_bridge(watches: &Watches, now: DateTime<Utc>, floor: TimeDelta) -> bool {
    watches
        .due_now(now, floor)
        .iter()
        .any(|reference| !is_slack(reference) && !is_mail(reference))
}

fn name(so_far: &[String], reference: &Reference, error: &impl std::fmt::Display) {
    match so_far.len() < NAMED_FAILURES {
        true => tracing::warn!(%reference, %error, "could not read watch"),
        false => tracing::debug!(%reference, %error, "could not read watch"),
    }
}

/// A reference that couldn't be read. One that isn't there at all — deleted, or
/// never visible to these credentials — will never be, so its watch is over.
fn unreadable(
    failures: &mut Vec<String>,
    gone: &mut Vec<Reference>,
    reference: &Reference,
    error: RefError,
) {
    name(failures, reference, &error);
    if error == RefError::NotFound {
        gone.push(reference.clone());
    }
    failures.push(format!("{reference}: {error}"));
}

impl Poller<'_> {
    /// Read every live watch that is due and record what moved. `floor` is
    /// the youngest reading this caller will pay to replace; the schedule in
    /// `watches_json::read_every` decides the rest. A source at a time, GitHub
    /// first, each recorded as it lands.
    ///
    /// Takes no lock of its own. Correctness is the store's: `record` runs
    /// inside the data lock and compares against the baseline it finds there,
    /// so two pollers racing produce one set of events, not two. The poll
    /// lock below exists only to save a redundant request, which is why it
    /// belongs to the caller that might be redundant rather than to this.
    pub fn poll(&self, floor: TimeDelta, why: &str) -> Result<Polled, StoreError> {
        self.read_due(floor, why, &|_| true, None, &mut || true)
    }

    /// `poll`, of `these` only: what `inkling watch` just registered, without
    /// paying for anything else that happens to be due.
    pub fn poll_these(&self, these: &[Reference], why: &str) -> Result<Polled, StoreError> {
        let given = |r: &Reference| these.iter().any(|this| this.same(r));
        // Somebody asked, so a read that just failed is worth another.
        let now = self.clock.now();
        self.store.update(now, |watches| watches.retry(these))?;
        self.read_due(TimeDelta::zero(), why, &given, None, &mut || true)
    }

    /// The server's Jira worker: every due issue, until `stop`. Like
    /// `poll_slack`, takes no poll lock.
    pub fn poll_jira(&self, why: &str, stop: &dyn Fn() -> bool) -> Result<Polled, StoreError> {
        self.read_due(TimeDelta::zero(), why, &is_jira, None, &mut || !stop())
    }

    /// The server's mail worker: every due mail watch, in one session. Like
    /// `poll_jira`, takes no poll lock.
    pub fn poll_mail(&self, why: &str, stop: &dyn Fn() -> bool) -> Result<Polled, StoreError> {
        self.read_due(TimeDelta::zero(), why, &is_mail, None, &mut || !stop())
    }

    /// The server's Slack worker: each due Slack watch in turn, until `stop`.
    /// Takes no poll lock — the claim is what keeps two readers from paying
    /// for one reading — so GitHub and Jira never wait on the bridge.
    pub fn poll_slack(&self, why: &str, stop: &dyn Fn() -> bool) -> Result<Polled, StoreError> {
        self.read_due(TimeDelta::zero(), why, &is_slack, None, &mut || !stop())
    }

    /// What `which` picks of what is due, a source at a time. `lock` is let go
    /// before the first Slack read; `go_on` runs between reads and can end
    /// the poll.
    fn read_due(
        &self,
        floor: TimeDelta,
        why: &str,
        which: &dyn Fn(&Reference) -> bool,
        lock: Option<FileLock>,
        go_on: &mut dyn FnMut() -> bool,
    ) -> Result<Polled, StoreError> {
        let observed_at = self.clock.now();
        let mut references = self.wanted(&self.store.read(), observed_at, floor);
        references.retain(|r| which(r));
        if references.is_empty() {
            tracing::debug!(why, "nothing is due");
            return Ok(Polled {
                skipped: true,
                ..Polled::default()
            });
        }

        let mut polled = Polled {
            watched: references.len(),
            ..Polled::default()
        };
        let (mut github, mut jira, mut slack) = (Vec::new(), Vec::new(), Vec::new());
        let mut mail = Vec::new();
        for reference in references {
            match reference.source() {
                // Texts are a local read, quick enough to share GitHub's turn.
                Source::GitHub | Source::Texts => github.push(reference),
                Source::Jira => jira.push(reference),
                Source::Slack => slack.push(reference),
                // Off the network and able to hang, like Jira; one login
                // serves every mail watch.
                Source::Mail => mail.push(reference),
            }
        }
        let mut first = true;
        let mut go_on = || std::mem::take(&mut first) || go_on();
        if !github.is_empty() && go_on() {
            self.read_and_record(&github, &mut polled)?;
        }
        drop(lock);
        // As many issues as are read at once, so one that hangs holds up only
        // those beside it, and each is stamped close to when it was read.
        let few = jira.chunks(crate::adapters::jira_acli::CONCURRENCY);
        let mail_group = Some(mail.as_slice()).filter(|m| !m.is_empty());
        for group in few.chain(mail_group).chain(slack.chunks(1)) {
            if !go_on() {
                break;
            }
            let claimed = self.claim(group, floor)?;
            if !claimed.is_empty() {
                self.read_and_record(&claimed, &mut polled)?;
            }
        }
        let elapsed = (self.clock.now() - observed_at).num_milliseconds();

        tracing::info!(
            why,
            watched = polled.watched,
            // Split by provider because they cost differently: pull requests
            // are one batched query, issues one `acli` apiece.
            github = github.iter().filter(|r| !is_texts(r)).count(),
            texts = github.iter().filter(|r| is_texts(r)).count(),
            jira = jira.len(),
            mail = mail.len(),
            slack = slack.len(),
            read = polled.sightings.len(),
            events = polled.events.len(),
            failures = polled.failures.len(),
            elapsed_ms = elapsed,
            "polled watches"
        );
        Ok(polled)
    }

    /// Mark slow reads as tried before making them, and return those still
    /// due: a poller arriving mid-read then waits out the attempt floor
    /// instead of reading them again.
    fn claim(
        &self,
        references: &[Reference],
        floor: TimeDelta,
    ) -> Result<Vec<Reference>, StoreError> {
        let now = self.clock.now();
        self.store.update(now, |watches| {
            let mut due = watches.due_now(now, floor);
            due.retain(|due| references.iter().any(|reference| reference.same(due)));
            watches.tried(&due, now);
            due
        })
    }

    /// Read `references` and record what came back, stamped with when the
    /// read began, which it can't be older than, and when it ended, which it
    /// can't be newer than.
    fn read_and_record(
        &self,
        references: &[Reference],
        polled: &mut Polled,
    ) -> Result<(), StoreError> {
        let read_at = self.clock.now();
        let mut gone = Vec::new();
        let read = self.sightings(references, &mut polled.failures, &mut gone);
        let span = Span {
            began: read_at,
            ended: self.clock.now(),
        };
        // Whatever came back no way at all, its whole provider's outage included.
        let failed: Vec<Reference> = references
            .iter()
            .filter(|asked| !gone.contains(asked) && !read.iter().any(|(seen, _)| seen == *asked))
            .cloned()
            .collect();
        let events = self.store.update(span.ended, |watches| {
            watches.tried(references, read_at);
            let mut events = watches.record(&read, span);
            events.extend(watches.gone(&gone, read_at));
            watches.failed(&failed);
            events
        })?;
        // After the store's lock is let go: recall waits on nobody.
        if let Some(recall) = self.recall {
            recall.readings(read_at, &read, &events);
        }
        polled.events.extend(events);
        polled.sightings.extend(read);
        polled.missing.extend(gone);
        Ok(())
    }

    /// Poll only if something is due, and only if nobody else is already
    /// doing it.
    ///
    /// This is the hook's path, run on every prompt, so the common case has
    /// to be the cheap one: a single small file read, no lock, no network.
    /// The lock is non-blocking — a caller that finds somebody mid-request
    /// has better things to do than queue for a result it can read a moment
    /// later. It is let go before any Jira or Slack read: the claim already
    /// stops a second one, and a prompt hook mustn't skip its GitHub refresh
    /// for a minute-long one.
    pub fn poll_if_stale(&self, floor: TimeDelta, why: &str) -> Result<Polled, StoreError> {
        let now = self.clock.now();
        if self.wanted(&self.store.read(), now, floor).is_empty() {
            tracing::debug!(why, "readings are fresh");
            return Ok(Polled {
                skipped: true,
                ..Polled::default()
            });
        }

        let lock_path = self.store.poll_lock_path();
        let held =
            FileLock::try_acquire(&lock_path).map_err(|e| StoreError::Write(e.to_string()))?;
        let Some(lock) = held else {
            tracing::debug!(why, "another process is polling; reading what it writes");
            return Ok(Polled {
                skipped: true,
                ..Polled::default()
            });
        };
        self.read_due(floor, why, &|_| true, Some(lock), &mut || true)
    }

    /// What this caller would read now: everything due, less what needs a
    /// provider it doesn't have.
    fn wanted(&self, watches: &Watches, now: DateTime<Utc>, floor: TimeDelta) -> Vec<Reference> {
        watches
            .due_now(now, floor)
            .into_iter()
            .filter(|r| self.slack.is_some() || !is_slack(r))
            .filter(|r| self.jira.is_some() || !is_jira(r))
            .filter(|r| self.texts.is_some() || !is_texts(r))
            .filter(|r| self.mail.is_some() || !is_mail(r))
            .collect()
    }

    /// Ask each provider about the references it answers for.
    ///
    /// Routing by variant in one place, rather than a registry. Three
    /// providers is where docs said a registry would start paying; it still
    /// doesn't, because each arm differs in what it builds, not just whom it
    /// asks.
    fn sightings(
        &self,
        references: &[Reference],
        failures: &mut Vec<String>,
        gone: &mut Vec<Reference>,
    ) -> Vec<(Reference, Sighting)> {
        let mut seen = Vec::new();

        let (mut pulls, mut keys) = (Vec::new(), Vec::new());
        let (mut messages, mut channels, mut texts) = (Vec::new(), Vec::new(), Vec::new());
        let mut mail = Vec::new();
        for reference in references {
            match reference {
                Reference::GitHub { .. } => pulls.push(reference.clone()),
                Reference::JiraIssue { key } => keys.push(key.clone()),
                Reference::SlackMessage { .. } => messages.push(reference.clone()),
                Reference::SlackChannel { channel, .. } => {
                    channels.push((reference, Stream::Channel(channel)))
                }
                Reference::SlackInbox { mentions } => channels.push((
                    reference,
                    Stream::Inbox {
                        mentions: *mentions,
                    },
                )),
                Reference::Texts { handles, .. } => texts.push((reference, Senders::Of(handles))),
                Reference::AllTexts { unknown: false } => texts.push((reference, Senders::Anyone)),
                Reference::AllTexts { unknown: true } => texts.push((reference, Senders::Unknown)),
                Reference::Mail { addresses, .. } => mail.push((reference, addresses.as_slice())),
            }
        }

        if !pulls.is_empty() {
            match self.github.lookup(&pulls) {
                Ok(lookups) => {
                    for (reference, status) in lookups {
                        match status {
                            Ok(status) => seen.push((
                                reference,
                                Sighting {
                                    standing: Standing::GitHub {
                                        state: status.state,
                                        checks: status.checks,
                                        comments: None,
                                    },
                                    title: status.title,
                                    failing: status.failing,
                                    head: status.head,
                                    by: status.by,
                                    discussion: status.discussion,
                                    issue: status.issue,
                                },
                            )),
                            Err(error) => {
                                unreadable(failures, gone, &reference, error);
                            }
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, references = pulls.len(), "github unreachable");
                    failures.push(error.to_string());
                }
            }
        }

        if let Some(jira) = self.jira.filter(|_| !keys.is_empty()) {
            match jira.read(&keys) {
                Ok(lookups) => {
                    for (key, status) in lookups {
                        let reference = Reference::JiraIssue { key };
                        match status {
                            Ok(status) => seen.push((
                                reference,
                                Sighting::new(
                                    Standing::JiraIssue {
                                        status: status.name,
                                        category: status.category,
                                    },
                                    status.summary,
                                ),
                            )),
                            Err(error) => {
                                unreadable(failures, gone, &reference, error);
                            }
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, issues = keys.len(), "jira unreachable");
                    failures.push(error.to_string());
                }
            }
        }

        if let Some(slack) = self.slack.filter(|_| !messages.is_empty()) {
            match slack.read(&messages) {
                Ok(lookups) => {
                    for (reference, status) in lookups {
                        match status {
                            Ok(status) => seen.push((
                                reference,
                                Sighting {
                                    by: Actors {
                                        names: status.names,
                                        ..Actors::default()
                                    },
                                    ..Sighting::new(
                                        Standing::Message {
                                            reactions: status.reactions,
                                            replies: status.replies,
                                        },
                                        "",
                                    )
                                },
                            )),
                            Err(error) => {
                                unreadable(failures, gone, &reference, error);
                            }
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, messages = messages.len(), "slack unreachable");
                    failures.push(error.to_string());
                }
            }
        }

        if let Some(slack) = self.slack {
            self.channels(slack, &channels, &mut seen, failures, gone);
        }
        if let Some(provider) = self.texts {
            self.texts(provider, &texts, &mut seen, failures, gone);
        }
        if let Some(provider) = self.mail.filter(|_| !mail.is_empty()) {
            self.mail(provider, &mail, &mut seen, failures);
        }
        seen
    }

    /// Each person's mail after where their last reading left off, from one
    /// read of the mailbox. No reading yet is a baseline. Who sent what is
    /// matched here, not by Gmail's search: its index lags delivery.
    ///
    /// Never "gone": a mailbox that can't be read is a password or a
    /// network, not a person who disappeared.
    fn mail(
        &self,
        provider: &dyn MailProvider,
        references: &[(&Reference, &[String])],
        seen: &mut Vec<(Reference, Sighting)>,
        failures: &mut Vec<String>,
    ) {
        let watches = self.store.read();
        let before: Vec<Option<MailCursor>> = references
            .iter()
            .map(
                |(reference, _)| match watches.watches.get(&reference.key()) {
                    Some(Watch {
                        seen:
                            Some(Seen {
                                standing: Standing::Mail { cursor, .. },
                                ..
                            }),
                        ..
                    }) => Some(*cursor),
                    _ => None,
                },
            )
            .collect();
        // From the furthest back any of them is. A UIDVALIDITY only grows,
        // and a watch still on an older one starts again whatever is read.
        let after = before
            .iter()
            .flatten()
            .max_by_key(|c| (c.validity, std::cmp::Reverse(c.uid)))
            .copied();
        let mailbox = match provider.read(after) {
            Ok(mailbox) => mailbox,
            Err(error) => {
                tracing::warn!(%error, watches = references.len(), "mail unreachable");
                let prefix = ProviderError::prefix(references[0].0);
                failures.push(format!("{prefix}{error}"));
                return;
            }
        };
        for (&(reference, addresses), before) in references.iter().zip(before) {
            let arrived = mailbox
                .arrived
                .iter()
                .filter(|(uid, from)| {
                    before.is_some_and(|was| was.before(mailbox.newest, **uid))
                        && addresses.contains(from)
                })
                .map(|(uid, _)| *uid)
                .collect();
            seen.push((
                reference.clone(),
                Sighting::new(
                    Standing::Mail {
                        count: 0,
                        cursor: mailbox.newest,
                        arrived,
                    },
                    "",
                ),
            ));
        }
    }

    /// Each person's texts after the newest message the last reading saw. No
    /// reading yet is a baseline: where the newest message is now.
    fn texts(
        &self,
        provider: &dyn TextProvider,
        references: &[(&Reference, Senders<'_>)],
        seen: &mut Vec<(Reference, Sighting)>,
        failures: &mut Vec<String>,
        gone: &mut Vec<Reference>,
    ) {
        let watches = self.store.read();
        for &(reference, senders) in references {
            let before = match watches.watches.get(&reference.key()) {
                Some(Watch {
                    seen:
                        Some(Seen {
                            standing: Standing::Texts { newest, .. },
                            ..
                        }),
                    ..
                }) => Some(*newest),
                _ => None,
            };
            // A database that was empty reads from its start.
            let after = before.map(|newest| newest.unwrap_or(0));
            match provider.read(senders, after) {
                Ok(status) => seen.push((
                    reference.clone(),
                    Sighting::new(
                        Standing::Texts {
                            count: 0,
                            newest: status.newest.or(before.flatten()),
                            arrived: status.arrived.keys().copied().collect(),
                            // A person's watch is named for them already.
                            from: match senders {
                                Senders::Of(_) => Vec::new(),
                                Senders::Anyone | Senders::Unknown => {
                                    status.arrived.into_iter().collect()
                                }
                            },
                        },
                        "",
                    ),
                )),
                Err(error) => unreadable(failures, gone, reference, error),
            }
        }
    }

    /// Each channel from the newest message its last reading saw. No reading
    /// yet is a baseline, which needs only the newest; a channel that was
    /// empty reads from when the watch began.
    fn channels(
        &self,
        slack: &dyn MessageProvider,
        references: &[(&Reference, Stream<'_>)],
        seen: &mut Vec<(Reference, Sighting)>,
        failures: &mut Vec<String>,
        gone: &mut Vec<Reference>,
    ) {
        let watches = self.store.read();
        for &(reference, stream) in references {
            let read = |oldest: Option<&str>| match stream {
                Stream::Channel(channel) => slack.channel(channel, oldest),
                Stream::Inbox { mentions } => slack.inbox(mentions, oldest),
            };
            let watch = watches.watches.get(&reference.key());
            let before = match watch {
                Some(Watch {
                    seen:
                        Some(Seen {
                            standing: Standing::Channel { newest, .. },
                            ..
                        }),
                    ..
                }) => Some(newest.clone()),
                _ => None,
            };
            // A channel that read empty is read from when the watch began: a
            // first read that wrongly came back empty must not make its
            // history news.
            let began = watch.map(|w| format!("{}.000000", w.since.timestamp()));
            let oldest = before
                .as_ref()
                .map(|newest| newest.as_deref().or(began.as_deref()).unwrap_or("0"));
            match read(oldest) {
                Ok(status) => {
                    let newest = status
                        .arrived
                        .keys()
                        .max_by_key(|ts| ts_key(ts))
                        .cloned()
                        .or_else(|| before.clone().flatten());
                    let baseline = oldest.is_none();
                    seen.push((
                        reference.clone(),
                        Sighting {
                            by: Actors {
                                names: status.names,
                                ..Actors::default()
                            },
                            ..Sighting::new(
                                Standing::Channel {
                                    count: 0,
                                    newest,
                                    arrived: if baseline {
                                        Default::default()
                                    } else {
                                        status.arrived
                                    },
                                    more: status.more && !baseline,
                                },
                                "",
                            )
                        },
                    ));
                }
                Err(error) => {
                    unreadable(failures, gone, reference, error);
                }
            }
        }
    }
}

/// A run of Slack messages a reading follows: a channel's, or the inbox's.
#[derive(Clone, Copy)]
enum Stream<'a> {
    Channel(&'a str),
    Inbox { mentions: bool },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::watches_json::{
        FASTEST_READ, JIRA_READ_FLOOR, RETENTION, SLACK_READ_FLOOR,
    };
    use crate::domain::model::State;
    use crate::domain::wait::CheckState;
    use crate::domain::watch::{Axis, Category};
    use crate::ports::{
        ChannelStatus, JiraIssueLookup, JiraIssueStatus, MessageLookup, MessageStatus,
        ProviderError, RefError,
    };
    use crate::testing::{FixedClock, ScriptedStatusProvider};
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::path::PathBuf;

    #[derive(Default)]
    struct ScriptedIssues {
        statuses: RefCell<HashMap<String, Result<JiraIssueStatus, RefError>>>,
        unreachable: std::cell::Cell<bool>,
    }

    impl ScriptedIssues {
        fn set(&self, key: &str, name: &str, category: Category) {
            self.statuses.borrow_mut().insert(
                key.to_string(),
                Ok(JiraIssueStatus {
                    name: name.into(),
                    category,
                    summary: "Try the watch feature".into(),
                }),
            );
        }
    }

    impl JiraIssueProvider for ScriptedIssues {
        fn read(&self, keys: &[String]) -> Result<Vec<JiraIssueLookup>, ProviderError> {
            if self.unreachable.get() {
                return Err(ProviderError::Transport("acli is not installed".into()));
            }
            let statuses = self.statuses.borrow();
            Ok(keys
                .iter()
                .map(|key| {
                    let status = statuses
                        .get(key)
                        .cloned()
                        .unwrap_or(Err(RefError::NotFound));
                    (key.clone(), status)
                })
                .collect())
        }
    }

    #[derive(Default)]
    struct ScriptedMessages {
        statuses: RefCell<HashMap<String, MessageStatus>>,
        calls: std::cell::Cell<usize>,
        /// A channel's messages, ts -> author, and each `oldest` asked for.
        posts: RefCell<std::collections::BTreeMap<String, String>>,
        asked: RefCell<Vec<Option<String>>>,
    }

    impl ScriptedMessages {
        fn replied(&self, reference: &Reference, replies: &[(&str, &str)]) {
            self.statuses.borrow_mut().insert(
                reference.to_string(),
                MessageStatus {
                    replies: replies
                        .iter()
                        .map(|(ts, who)| (ts.to_string(), who.to_string()))
                        .collect(),
                    names: [("U1".to_string(), "alice".to_string())].into(),
                    ..MessageStatus::default()
                },
            );
        }
    }

    impl MessageProvider for ScriptedMessages {
        fn read(&self, messages: &[Reference]) -> Result<Vec<MessageLookup>, ProviderError> {
            self.calls.set(self.calls.get() + messages.len());
            let statuses = self.statuses.borrow();
            Ok(messages
                .iter()
                .map(|r| {
                    let status = statuses.get(&r.to_string()).cloned();
                    (
                        r.clone(),
                        status.ok_or(RefError::Other("bridge failed".into())),
                    )
                })
                .collect())
        }

        /// The posts, as if every one were to the reader.
        fn inbox(&self, _: bool, oldest: Option<&str>) -> Result<ChannelStatus, RefError> {
            self.channel("", oldest)
        }

        fn channel(&self, _: &str, oldest: Option<&str>) -> Result<ChannelStatus, RefError> {
            self.asked.borrow_mut().push(oldest.map(Into::into));
            let posts = self.posts.borrow();
            let arrived = match oldest {
                Some(oldest) => posts
                    .iter()
                    .filter(|(ts, _)| crate::domain::slack::later(ts, oldest) || oldest == "0")
                    .map(|(ts, who)| (ts.clone(), who.clone()))
                    .collect(),
                None => posts
                    .iter()
                    .next_back()
                    .map(|(ts, who)| (ts.clone(), who.clone()))
                    .into_iter()
                    .collect(),
            };
            Ok(ChannelStatus {
                arrived,
                names: [("U1".to_string(), "alice".to_string())].into(),
                ..ChannelStatus::default()
            })
        }
    }

    fn slack() -> Reference {
        Reference::SlackMessage {
            channel: "C0123ABCD".into(),
            ts: "1786596050.245879".into(),
            thread: None,
        }
    }

    fn pr(number: u64) -> Reference {
        Reference::GitHub {
            host: "github.com".into(),
            owner: "dpep".into(),
            repo: "inkling".into(),
            number,
        }
    }

    fn issue(key: &str) -> Reference {
        Reference::JiraIssue { key: key.into() }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("inkling-poll-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("watches.json")
    }

    /// Held for the life of a `Harness`.
    ///
    /// These tests take real `flock`s, which belong to the open file
    /// description: a child another test forks inherits every descriptor
    /// until it execs, so a lock dropped here can still read as held. A dozen
    /// test threads in one process taking and releasing locks while others
    /// spawn is not the shape this code ever runs in. Real callers are
    /// separate processes taking one lock each, which is the case
    /// `a_concurrent_poller_is_left_to_it` covers. Serializing here tests the
    /// poll step rather than the harness.
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct Harness {
        store: WatchStore,
        github: ScriptedStatusProvider,
        jira: ScriptedIssues,
        slack: ScriptedMessages,
        texts: ScriptedTexts,
        mail: ScriptedMail,
        clock: FixedClock,
        _serial: std::sync::MutexGuard<'static, ()>,
    }

    /// One Messages database: every message's sender, by row id.
    #[derive(Default)]
    struct ScriptedTexts {
        from: RefCell<std::collections::BTreeMap<i64, String>>,
        asked: RefCell<Vec<Option<i64>>>,
    }

    impl ScriptedTexts {
        fn text(&self, handle: &str) {
            let mut from = self.from.borrow_mut();
            let row = from.keys().last().map_or(1, |last| last + 1);
            from.insert(row, handle.into());
        }
    }

    impl TextProvider for ScriptedTexts {
        fn read(
            &self,
            senders: Senders,
            after: Option<i64>,
        ) -> Result<crate::ports::TextStatus, RefError> {
            self.asked.borrow_mut().push(after);
            let from = self.from.borrow();
            Ok(crate::ports::TextStatus {
                newest: from.keys().last().copied(),
                arrived: match after {
                    None => Default::default(),
                    Some(after) => from
                        .range(after + 1..)
                        .filter(|(_, who)| match senders {
                            Senders::Of(handles) => handles.contains(who),
                            Senders::Anyone | Senders::Unknown => true,
                        })
                        .map(|(row, who)| (*row, who.clone()))
                        .collect(),
                },
            })
        }
    }

    /// One mailbox: every message's sender, by UID. `down` fails every read.
    #[derive(Default)]
    struct ScriptedMail {
        from: RefCell<std::collections::BTreeMap<u32, String>>,
        asked: RefCell<Vec<Option<MailCursor>>>,
        down: std::cell::Cell<bool>,
    }

    impl ScriptedMail {
        fn deliver(&self, address: &str) {
            let mut from = self.from.borrow_mut();
            let uid = from.keys().last().map_or(1, |last| last + 1);
            from.insert(uid, address.into());
        }
    }

    impl MailProvider for ScriptedMail {
        fn read(&self, after: Option<MailCursor>) -> Result<crate::ports::Mailbox, RefError> {
            self.asked.borrow_mut().push(after);
            if self.down.get() {
                return Err(RefError::Other("login refused".into()));
            }
            let from = self.from.borrow();
            Ok(crate::ports::Mailbox {
                newest: MailCursor {
                    validity: 1,
                    uid: from.keys().last().copied().unwrap_or(0),
                },
                arrived: after.map_or_else(Default::default, |after| {
                    from.range(after.uid + 1..)
                        .map(|(uid, who)| (*uid, who.clone()))
                        .collect()
                }),
            })
        }
    }

    impl Harness {
        fn new(name: &str) -> Self {
            Self {
                _serial: SERIAL.lock().unwrap_or_else(|e| e.into_inner()),
                store: WatchStore::new(scratch(name)),
                github: ScriptedStatusProvider::new(),
                jira: ScriptedIssues::default(),
                slack: ScriptedMessages::default(),
                texts: ScriptedTexts::default(),
                mail: ScriptedMail::default(),
                clock: FixedClock::at("2026-09-20T12:00:00Z"),
            }
        }

        fn poller(&self) -> Poller<'_> {
            Poller {
                store: &self.store,
                github: &self.github,
                jira: Some(&self.jira),
                slack: Some(&self.slack),
                texts: Some(&self.texts),
                mail: Some(&self.mail),
                clock: &self.clock,
                recall: None,
            }
        }

        /// Poll whatever is due now.
        fn poll_at(&self) -> Polled {
            self.poller().poll(TimeDelta::zero(), "test").unwrap()
        }

        /// Poll whatever is due, then let a reading's worth of time pass so
        /// the next call finds everything due again.
        fn poll(&self) -> Polled {
            let polled = self.poller().poll(TimeDelta::zero(), "test").unwrap();
            self.clock.advance(FASTEST_READ);
            polled
        }

        fn watch(&self, reference: &Reference) {
            let deadline = self.clock.now() + TimeDelta::hours(24);
            self.store
                .update(self.clock.now(), |w| {
                    w.watch(reference, "test", deadline, self.clock.now())
                })
                .unwrap();
        }
    }

    #[test]
    fn the_first_poll_baselines_and_the_next_one_reports() {
        let h = Harness::new("baseline");
        h.github.set(&pr(3), State::Open);
        h.watch(&pr(3));

        assert!(h.poll().events.is_empty());

        h.github.set(&pr(3), State::Approved);
        let polled = h.poll();
        assert_eq!(polled.events.len(), 1);
        assert_eq!(polled.events[0].axis, Axis::State);
        assert_eq!(polled.events[0].to, "approved");
    }

    #[test]
    fn what_a_poll_reads_is_recalled() {
        let h = Harness::new("recall");
        let recall = Recall::new(h.store.path().with_file_name("recall.db"));
        let poller = Poller {
            recall: Some(&recall),
            ..h.poller()
        };
        h.github.set(&pr(3), State::Open);
        h.watch(&pr(3));
        poller.poll(TimeDelta::zero(), "test").unwrap();
        h.clock.advance(FASTEST_READ);
        h.github.set(&pr(3), State::Approved);
        poller.poll(TimeDelta::zero(), "test").unwrap();

        let all = crate::recall::Query {
            limit: 10,
            ..Default::default()
        };
        let hits = recall.search(&all).unwrap();
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].state, "approved");
        assert_eq!(
            hits[0].first_seen, "2026-09-20T12:00:00Z",
            "by the poller's clock"
        );
    }

    #[test]
    fn both_kinds_of_reference_are_routed_in_one_pass() {
        let h = Harness::new("routing");
        h.github
            .set_checks(&pr(3), State::Open, CheckState::Pending);
        h.jira.set("AI-1", "To Do", Category::New);
        h.watch(&pr(3));
        h.watch(&issue("AI-1"));

        h.poll();
        h.github
            .set_checks(&pr(3), State::Open, CheckState::Failure);
        h.jira.set("AI-1", "In Progress", Category::Indeterminate);

        let polled = h.poll();
        assert_eq!(polled.watched, 2);
        let axes: Vec<_> = polled.events.iter().map(|e| e.axis).collect();
        assert!(axes.contains(&Axis::Checks), "{axes:?}");
        assert!(axes.contains(&Axis::Status), "{axes:?}");
    }

    #[test]
    fn a_watch_whose_reference_is_gone_says_so_once_and_finishes() {
        // A deleted message or a channel the connector can't see would
        // otherwise be paid for every five minutes until its deadline.
        let h = Harness::new("gone");
        h.github.fail(&pr(3), RefError::NotFound);
        h.watch(&pr(3));
        for _ in 1..crate::adapters::watches_json::GONE_AFTER {
            assert!(h.poll().events.is_empty(), "one miss can be wrong");
        }
        let polled = h.poll();
        assert_eq!(polled.failures.len(), 1);
        assert_eq!(labels(&polled.events), [("state", "watched", "gone")]);
        assert!(h.store.read().watches.is_empty());
        h.clock
            .advance(crate::adapters::watches_json::SLACK_READ_FLOOR);
        assert!(h.poll().events.is_empty(), "once");
    }

    fn labels(events: &[Event]) -> Vec<(&str, &str, &str)> {
        events
            .iter()
            .map(|e| (e.axis.as_str(), e.from.as_str(), e.to.as_str()))
            .collect()
    }

    #[test]
    fn a_slack_reply_from_someone_else_is_news_and_names_them() {
        let h = Harness::new("slack");
        h.slack.replied(&slack(), &[]);
        h.watch(&slack());
        assert!(h.poll().events.is_empty(), "baseline");

        h.clock
            .advance(crate::adapters::watches_json::SLACK_READ_FLOOR);
        h.slack.replied(&slack(), &[("1786596060.000001", "U1")]);
        let polled = h.poll();
        assert_eq!(polled.events.len(), 1);
        assert_eq!(polled.events[0].axis, Axis::Replies);
        assert_eq!(polled.events[0].detail.as_deref(), Some("@alice"));
        assert!(polled.events[0].receipt_for.is_empty());
    }

    #[test]
    fn a_dm_is_news_to_a_watch_on_every_dm() {
        let h = Harness::new("dms");
        let dms = Reference::SlackInbox { mentions: false };
        h.slack
            .posts
            .borrow_mut()
            .insert("1786596000.000001".into(), "U9".into());
        h.watch(&dms);
        assert!(h.poll().events.is_empty(), "baseline");

        h.clock
            .advance(crate::adapters::watches_json::SLACK_READ_FLOOR);
        h.slack
            .posts
            .borrow_mut()
            .insert("1786596100.000001".into(), "U1".into());
        let polled = h.poll();
        assert_eq!(polled.events.len(), 1);
        assert_eq!(polled.events[0].reference, dms);
        assert_eq!(polled.events[0].detail.as_deref(), Some("@alice"));
    }

    #[test]
    fn a_channel_is_read_from_the_newest_message_its_last_reading_saw() {
        let h = Harness::new("channel");
        let general = Reference::SlackChannel {
            channel: "C0E00000A".into(),
            name: Some("general".into()),
        };
        h.slack
            .posts
            .borrow_mut()
            .insert("1786596000.000001".into(), "U9".into());
        h.watch(&general);
        assert!(h.poll().events.is_empty(), "baseline");

        h.clock
            .advance(crate::adapters::watches_json::SLACK_READ_FLOOR);
        assert!(h.poll().events.is_empty(), "nothing new");

        h.clock
            .advance(crate::adapters::watches_json::SLACK_READ_FLOOR);
        h.slack.posts.borrow_mut().extend([
            ("1786596100.000001".to_string(), "U1".to_string()),
            ("1786596200.000001".to_string(), "U1".to_string()),
        ]);
        let polled = h.poll();
        assert_eq!(polled.events.len(), 1);
        assert_eq!(polled.events[0].axis, Axis::Messages);
        assert_eq!(
            (polled.events[0].from.as_str(), polled.events[0].to.as_str()),
            ("0", "2")
        );
        assert_eq!(polled.events[0].detail.as_deref(), Some("@alice"));
        assert_eq!(
            *h.slack.asked.borrow(),
            [
                None,
                Some("1786596000.000001".into()),
                Some("1786596000.000001".into())
            ],
            "a baseline asks for the newest, then each read starts where the last ended"
        );
    }

    #[test]
    fn a_channel_that_read_empty_counts_only_what_came_after_the_watch() {
        // A flaky empty first read must not turn a channel's history into news.
        let h = Harness::new("empty-first");
        let general = Reference::SlackChannel {
            channel: "C0E00000A".into(),
            name: None,
        };
        h.watch(&general);
        assert!(h.poll().events.is_empty(), "baseline, read as empty");

        h.clock
            .advance(crate::adapters::watches_json::SLACK_READ_FLOOR);
        h.slack.posts.borrow_mut().extend([
            ("1786596000.000001".to_string(), "U9".to_string()),
            ("1789905900.000001".to_string(), "U1".to_string()),
        ]);
        let polled = h.poll();
        assert_eq!(polled.events.len(), 1);
        assert_eq!(polled.events[0].to, "1", "{:?}", polled.events);
        assert_eq!(
            h.slack.asked.borrow()[1].as_deref(),
            Some("1789905600.000000"),
            "from when the watch began"
        );
    }

    #[test]
    fn a_text_from_them_is_news_a_minute_later_however_quiet_they_were() {
        let h = Harness::new("texts");
        let pat = Reference::Texts {
            handles: vec!["4155550100".into()],
            name: Some("Pat Doe".into()),
            asked: None,
        };
        h.texts.text("4155550199");
        h.watch(&pat);
        assert!(h.poll().events.is_empty(), "baseline");

        // Half a day of quiet would slow any other watch to half-hourly reads.
        h.clock.advance(TimeDelta::hours(12));
        assert!(h.poll().events.is_empty(), "nothing from them");
        h.texts.text("4155550199");
        h.texts.text("4155550100");
        let polled = h.poll();
        assert_eq!(polled.events.len(), 1);
        assert_eq!(polled.events[0].axis, Axis::Messages);
        assert_eq!(
            (polled.events[0].from.as_str(), polled.events[0].to.as_str()),
            ("0", "1")
        );
        assert_eq!(polled.events[0].detail, None);
        assert_eq!(*h.texts.asked.borrow(), [None, Some(1), Some(1)]);
    }

    #[test]
    fn mail_for_everyone_watched_is_one_read_every_five_minutes() {
        let h = Harness::new("mail");
        let mail = |addresses: &[&str]| Reference::Mail {
            addresses: addresses.iter().map(|a| a.to_string()).collect(),
            name: None,
            asked: None,
        };
        let (pat, sam) = (
            mail(&["pat@example.com", "pat@work.example"]),
            mail(&["sam@example.com"]),
        );
        h.mail.deliver("pat@example.com");
        h.watch(&pat);
        h.watch(&sam);
        assert!(h.poll().events.is_empty(), "baseline");

        h.mail.deliver("pat@work.example");
        h.mail.deliver("stranger@example.com");
        h.mail.deliver("pat@example.com");
        h.mail.deliver("sam@example.com");
        assert!(h.poll().watched == 0, "not due a minute later");
        h.clock.advance(TimeDelta::minutes(4));
        let polled = h.poll();
        let moved: Vec<(String, &str, &str)> = polled
            .events
            .iter()
            .map(|e| (e.reference.key(), e.from.as_str(), e.to.as_str()))
            .collect();
        assert_eq!(moved, [(pat.key(), "0", "2"), (sam.key(), "0", "1"),]);
        let cursor = |uid| Some(MailCursor { validity: 1, uid });
        assert_eq!(
            *h.mail.asked.borrow(),
            [None, cursor(1)],
            "one read for both"
        );
    }

    #[test]
    fn a_mailbox_that_cannot_be_read_backs_off_and_is_never_gone() {
        let h = Harness::new("mail-down");
        let pat = Reference::Mail {
            addresses: vec!["pat@example.com".into()],
            name: None,
            asked: None,
        };
        h.watch(&pat);
        h.poll_at();
        h.mail.down.set(true);
        let reads = || h.mail.asked.borrow().len();
        let mut failed_at = Vec::new();
        for minute in 1..=40 {
            h.clock.advance(TimeDelta::minutes(1));
            let before = reads();
            let polled = h.poll_at();
            if reads() > before {
                assert!(polled.failures[0].starts_with("mail read failed: login refused"));
                failed_at.push(minute);
            }
        }
        // Every five minutes, then ten, then twenty.
        assert_eq!(failed_at, [5, 10, 20, 40]);
        assert!(h.store.read().watches.contains_key(&pat.key()));
    }

    #[test]
    fn a_text_to_a_watch_on_anyone_says_who_sent_it() {
        let h = Harness::new("texts-anyone");
        h.texts.text("Pat Doe");
        h.watch(&Reference::AllTexts { unknown: false });
        assert!(h.poll().events.is_empty(), "baseline");

        h.texts.text("+12125550199");
        h.texts.text("Pat Doe");
        h.texts.text("+12125550199");
        let polled = h.poll();
        assert_eq!(polled.events.len(), 1);
        assert_eq!(
            polled.events[0].detail.as_deref(),
            Some("+12125550199, Pat Doe")
        );
    }

    #[test]
    fn a_caller_without_the_bridge_leaves_slack_unread() {
        // The prompt hook: a read of seconds to a minute can't fit its budget.
        let h = Harness::new("no-bridge");
        h.watch(&slack());
        let poller = Poller {
            slack: None,
            ..h.poller()
        };
        assert!(poller.poll(TimeDelta::zero(), "test").unwrap().skipped);
        assert_eq!(h.slack.calls.get(), 0);
    }

    #[test]
    fn a_failing_slack_read_is_not_retried_every_tick() {
        // Each attempt is a paid `claude -p` call, success or not.
        let h = Harness::new("slack-failing");
        h.watch(&slack());
        let polled = h.poll();
        assert_eq!(polled.failures.len(), 1);
        h.poll();
        assert_eq!(h.slack.calls.get(), 1, "a minute later is inside the floor");
    }

    #[test]
    fn fresh_readings_cost_no_request() {
        // The hot path, and the reason a hook can run this on every prompt.
        let h = Harness::new("fresh");
        h.github.set(&pr(3), State::Open);
        h.watch(&pr(3));
        h.poller().poll(TimeDelta::zero(), "test").unwrap();
        let after_first = h.github.calls();
        let stale = |h: &Harness| {
            !h.poller()
                .poll_if_stale(TimeDelta::seconds(60), "test")
                .unwrap()
                .skipped
        };

        h.clock.advance(TimeDelta::seconds(59));
        assert!(!stale(&h));
        assert_eq!(h.github.calls(), after_first, "no second request");

        h.clock.advance(TimeDelta::seconds(1));
        assert!(stale(&h));
        assert_eq!(h.github.calls(), after_first + 1);
    }

    #[test]
    fn a_quiet_watch_is_left_alone_between_its_readings() {
        // A day of nothing: the prompt path's 60s floor no longer means every
        // prompt a minute apart pays for a request.
        let h = Harness::new("quiet");
        h.github.set(&pr(3), State::Open);
        h.watch(&pr(3));
        h.clock.advance(TimeDelta::hours(24));
        h.poller().poll(TimeDelta::zero(), "test").unwrap();
        let calls = h.github.calls();

        h.clock.advance(TimeDelta::minutes(59));
        let polled = h
            .poller()
            .poll_if_stale(TimeDelta::seconds(60), "test")
            .unwrap();
        assert!(polled.skipped);
        assert_eq!(h.github.calls(), calls);
    }

    #[test]
    fn watching_nothing_asks_nothing() {
        let h = Harness::new("empty");
        assert!(h.poll().skipped);
        assert_eq!(h.github.calls(), 0);
    }

    #[test]
    fn a_concurrent_poller_is_left_to_it() {
        // Two hooks firing on the same prompt must not both query.
        let h = Harness::new("contended");
        h.github.set(&pr(3), State::Open);
        h.watch(&pr(3));

        // Held for the rest of the test. Taking it again after releasing it
        // would be a second lock on one file from one process, which is not
        // what this ever does: a real caller takes it once and exits. That a
        // free lock is taken is what every other test here relies on.
        let _held = FileLock::try_acquire(&h.store.poll_lock_path())
            .unwrap()
            .expect("free");

        let polled = h
            .poller()
            .poll_if_stale(TimeDelta::seconds(60), "test")
            .unwrap();
        assert!(polled.skipped);
        assert_eq!(
            h.github.calls(),
            0,
            "the second caller reads what the first writes rather than asking too"
        );
    }

    #[test]
    fn an_unreadable_reference_is_reported_without_stopping_the_others() {
        let h = Harness::new("partial");
        h.github.set(&pr(3), State::Open);
        h.jira.set("AI-1", "To Do", Category::New);
        h.watch(&pr(3));
        h.watch(&issue("AI-2")); // never set, so not found
        h.watch(&issue("AI-1"));

        let polled = h.poll();
        assert_eq!(polled.failures.len(), 1, "{:?}", polled.failures);
        assert!(polled.failures[0].contains("AI-2"));

        let stored = h.store.read();
        assert!(stored.watches["github.com/dpep/inkling#3"].seen.is_some());
        assert!(
            stored.watches["AI-1"].seen.is_some(),
            "its sibling still baselined"
        );
    }

    #[test]
    fn an_unreachable_provider_is_silence_not_a_failure() {
        // A hook on the prompt path must degrade to saying nothing rather
        // than to a failed turn.
        let h = Harness::new("offline");
        h.watch(&issue("AI-1"));
        h.jira.unreachable.set(true);

        let polled = h.poll();
        assert!(polled.events.is_empty());
        assert_eq!(polled.failures.len(), 1);
        assert!(!polled.skipped, "it tried");
    }

    #[test]
    fn a_finished_reference_is_polled_once_more_and_then_never() {
        let h = Harness::new("finished");
        h.github.set(&pr(3), State::Open);
        h.watch(&pr(3));
        h.poll();

        h.github.set(&pr(3), State::Merged);
        assert_eq!(h.poll().events.len(), 1);

        let calls = h.github.calls();
        assert!(h.poll().skipped, "nothing left to watch");
        assert_eq!(h.github.calls(), calls);
    }

    #[test]
    fn readings_and_cursors_outlive_the_process_that_took_them() {
        // The property a shared poller will rest on: nothing is held in
        // memory, so whoever polls next carries on from what is on disk.
        let h = Harness::new("durable");
        h.github.set(&pr(3), State::Open);
        h.watch(&pr(3));
        h.poll();
        h.github.set(&pr(3), State::Approved);
        h.poll();

        let reread = WatchStore::new(h.store.path());
        let events = reread
            .update(h.clock.now(), |w| w.take("hook", h.clock.now()))
            .unwrap();
        assert!(events.is_empty(), "a new subscriber starts at the head");

        let mut fresh = reread.read();
        assert_eq!(fresh.events.len(), 1);
        assert_eq!(fresh.collect_garbage(h.clock.now(), RETENTION).events, 0);
    }

    #[test]
    fn a_reference_the_provider_ignores_does_not_look_like_a_failure() {
        // GitHub answers about pull requests only; asking it about a Jira key
        // returns nothing rather than an error, and the Jira provider covers
        // it in the same pass.
        let h = Harness::new("ignored");
        h.jira.set("AI-1", "To Do", Category::New);
        h.watch(&issue("AI-1"));

        let polled = h.poll();
        assert!(polled.failures.is_empty(), "{:?}", polled.failures);
        assert_eq!(h.github.calls(), 0, "no pull requests, no github request");
    }

    #[test]
    fn a_reading_carries_the_check_that_failed_into_the_event() {
        let h = Harness::new("failing");
        h.github
            .set_checks(&pr(3), State::Open, CheckState::Pending);
        h.watch(&pr(3));
        h.poll();

        h.github.fail_check(&pr(3), State::Open, "test / build");
        let polled = h.poll();
        assert_eq!(polled.events[0].detail.as_deref(), Some("test / build"));
    }

    #[test]
    fn a_provider_error_does_not_disturb_the_baseline() {
        // Otherwise a blip would re-baseline and swallow the transition that
        // happened while GitHub was unreachable.
        let h = Harness::new("blip");
        h.github.set(&pr(3), State::Open);
        h.watch(&pr(3));
        h.poll();

        h.github.fail(&pr(3), RefError::Other("HTTP 502".into()));
        h.poll();

        h.github.set(&pr(3), State::Merged);
        let polled = h.poll();
        assert_eq!(polled.events.len(), 1, "open → merged, not swallowed");
        assert_eq!(polled.events[0].from, "open");
    }

    #[test]
    fn nothing_is_recorded_for_a_reference_whose_status_never_arrived() {
        let h = Harness::new("absent");
        h.watch(&pr(3));
        h.github
            .fail(&pr(3), RefError::Other("rate limited".into()));

        h.poll();
        assert!(
            h.store.read().watches["github.com/dpep/inkling#3"]
                .seen
                .is_none(),
            "a reference that couldn't be read has no baseline to record"
        );
    }

    /// Every session is listening, and what it was sent is kept.
    #[derive(Default)]
    struct Listening {
        sent: RefCell<Vec<String>>,
    }

    impl crate::push::Sessions for Listening {
        fn deliver(
            &self,
            _: &crate::adapters::session_socket::SessionAddress,
            text: &str,
        ) -> Result<
            crate::adapters::session_socket::Written,
            crate::adapters::session_socket::DeliverError,
        > {
            self.sent.borrow_mut().push(text.to_string());
            Ok(crate::adapters::session_socket::Written)
        }

        fn probe(
            &self,
            _: &crate::adapters::session_socket::SessionAddress,
        ) -> Result<(), crate::adapters::session_socket::DeliverError> {
            Ok(())
        }
    }

    /// The scripted bridge, with a look at the world at the moment a paid
    /// read starts.
    struct Spy<'a> {
        inner: &'a ScriptedMessages,
        on_read: Box<dyn Fn() + 'a>,
    }

    impl MessageProvider for Spy<'_> {
        fn read(&self, messages: &[Reference]) -> Result<Vec<MessageLookup>, ProviderError> {
            (self.on_read)();
            self.inner.read(messages)
        }
        fn channel(&self, channel: &str, oldest: Option<&str>) -> Result<ChannelStatus, RefError> {
            (self.on_read)();
            self.inner.channel(channel, oldest)
        }
    }

    #[test]
    fn a_slack_read_is_claimed_before_it_is_paid_for() {
        // Regression: `tried_at` was stamped after the read, so a
        // second poller during a minute-long read paid for it again.
        let h = Harness::new("claimed");
        h.slack.replied(&slack(), &[]);
        h.watch(&slack());
        let claimed = std::cell::Cell::new(false);
        let spy = Spy {
            inner: &h.slack,
            on_read: Box::new(|| {
                claimed.set(
                    h.store
                        .read()
                        .due_now(h.clock.now(), TimeDelta::zero())
                        .is_empty(),
                )
            }),
        };
        Poller {
            slack: Some(&spy),
            ..h.poller()
        }
        .poll(TimeDelta::zero(), "test")
        .unwrap();
        assert!(claimed.get(), "another poller would have read it too");
    }

    fn another_slack() -> Reference {
        Reference::SlackMessage {
            channel: "C0456EFGH".into(),
            ts: "1786596060.245879".into(),
            thread: None,
        }
    }

    #[test]
    fn each_slack_reading_is_recorded_as_it_lands_and_stamped_when_it_was_read() {
        // Regression: every reading waited for the last read of the
        // poll, and was stamped with the time the first one began.
        let h = Harness::new("per-read");
        h.slack.replied(&slack(), &[]);
        h.slack.replied(&another_slack(), &[]);
        h.watch(&slack());
        h.watch(&another_slack());
        h.poll();
        h.clock
            .advance(crate::adapters::watches_json::SLACK_READ_FLOOR);
        h.slack.replied(&slack(), &[("1786596100.000001", "U1")]);
        h.slack
            .replied(&another_slack(), &[("1786596100.000002", "U1")]);

        let recorded_before_next = RefCell::new(Vec::new());
        let spy = Spy {
            inner: &h.slack,
            on_read: Box::new(|| {
                let events = h.store.read().events.len();
                recorded_before_next.borrow_mut().push(events);
                // Each bridge call takes a while.
                h.clock.advance(TimeDelta::seconds(30));
            }),
        };
        let started = h.clock.now();
        let polled = Poller {
            slack: Some(&spy),
            ..h.poller()
        }
        .poll(TimeDelta::zero(), "test")
        .unwrap();

        assert_eq!(*recorded_before_next.borrow(), vec![0, 1]);
        let at: Vec<_> = polled.events.iter().map(|e| e.at).collect();
        assert_eq!(at, vec![started, started + TimeDelta::seconds(30)]);
    }

    #[test]
    fn the_poll_lock_is_let_go_before_a_slack_read() {
        // A prompt hook found the lock held for a whole Slack phase and
        // skipped the GitHub refresh it had come for.
        let h = Harness::new("lock-released");
        h.slack.replied(&slack(), &[]);
        h.watch(&slack());
        let free = std::cell::Cell::new(None);
        let spy = Spy {
            inner: &h.slack,
            on_read: Box::new(|| {
                let lock = FileLock::try_acquire(&h.store.poll_lock_path()).unwrap();
                free.set(Some(lock.is_some()));
            }),
        };
        Poller {
            slack: Some(&spy),
            ..h.poller()
        }
        .poll_if_stale(TimeDelta::zero(), "test")
        .unwrap();
        assert_eq!(free.get(), Some(true));
    }

    #[test]
    fn the_slack_worker_reads_only_slack_and_stops_between_reads() {
        let h = Harness::new("slack-worker");
        h.github.set(&pr(3), State::Open);
        h.slack.replied(&slack(), &[]);
        h.slack.replied(&another_slack(), &[]);
        h.watch(&pr(3));
        h.watch(&slack());
        h.watch(&another_slack());

        let stop = std::cell::Cell::new(false);
        let spy = Spy {
            inner: &h.slack,
            on_read: Box::new(|| stop.set(true)),
        };
        let polled = Poller {
            slack: Some(&spy),
            ..h.poller()
        }
        .poll_slack("test", &|| stop.get())
        .unwrap();

        assert_eq!(polled.sightings.len(), 1, "stopped after the first read");
        assert_eq!(h.github.calls(), 0, "GitHub has a worker of its own");
        let due = h.store.read().due_now(h.clock.now(), TimeDelta::zero());
        assert_eq!(due.len(), 2, "the PR and the unread message: {due:?}");
    }

    #[test]
    fn the_jira_and_github_workers_leave_each_other_s_alone() {
        let h = Harness::new("jira-worker");
        h.github.set(&pr(3), State::Open);
        h.jira.set("AI-1", "To Do", Category::New);
        h.watch(&pr(3));
        h.watch(&issue("AI-1"));
        let read = |polled: Polled| -> Vec<Reference> {
            polled.sightings.into_iter().map(|(r, _)| r).collect()
        };

        let github = Poller {
            jira: None,
            slack: None,
            ..h.poller()
        };
        let worked = github.poll_if_stale(TimeDelta::zero(), "test").unwrap();
        assert_eq!(read(worked), [pr(3)]);
        let again = github.poll_if_stale(TimeDelta::zero(), "test").unwrap();
        assert!(again.skipped, "the issue is due, but not here");

        h.clock.advance(FASTEST_READ);
        let worked = h.poller().poll_jira("test", &|| false).unwrap();
        assert_eq!(read(worked), [issue("AI-1")]);
    }

    #[test]
    fn an_issue_that_could_not_be_read_is_not_retried_at_once() {
        // Every tick wakes the worker, so a hung `acli` ran back to back.
        let h = Harness::new("jira-retry");
        h.watch(&issue("AI-1"));
        let work = || h.poller().poll_jira("test", &|| false).unwrap();
        assert_eq!(work().failures.len(), 1, "nothing scripted: a failed read");
        h.clock.advance(TimeDelta::seconds(15));
        assert!(work().skipped);
        let asked = h.poller().poll_these(&[issue("AI-1")], "test").unwrap();
        assert_eq!(asked.failures.len(), 1, "`inkling watch` says why");
        h.clock.advance(TimeDelta::seconds(30));
        assert!(!work().skipped);
    }

    #[test]
    fn a_threaded_reply_asked_for_by_its_printed_form_is_read_now() {
        let threaded = Reference::SlackMessage {
            channel: "C0123ABCD".into(),
            ts: "1786596050.245879".into(),
            thread: Some("1786596000.000001".into()),
        };
        let channel = |name: Option<&str>| Reference::SlackChannel {
            channel: "C0E00000A".into(),
            name: name.map(Into::into),
        };
        for (first, again) in [
            (threaded, slack()),
            (channel(Some("general")), channel(None)),
        ] {
            let h = Harness::new("printed-form");
            h.slack.replied(&first, &[]);
            h.watch(&first);
            h.watch(&again);
            let asked = h.poller().poll_these(&[again], "test").unwrap();
            assert_eq!(asked.sightings.len(), 1, "{first:?}");
            assert_eq!(asked.sightings[0].0, first, "and by the form that can");
        }
    }

    /// Read `reference` whenever it comes due, and say how long after each of
    /// `n` readings it was due again.
    fn waits(h: &Harness, reference: &Reference, n: usize) -> Vec<TimeDelta> {
        let due = || {
            let watch = &h.store.read().watches[&reference.key()];
            watch.next_read(TimeDelta::zero())
        };
        (0..n)
            .map(|_| {
                let polled = h.poller().poll(TimeDelta::zero(), "test").unwrap();
                assert!(!polled.skipped, "it was due");
                let wait = due() - h.clock.now();
                h.clock.advance(wait);
                wait
            })
            .collect()
    }

    #[test]
    fn a_source_that_keeps_failing_is_asked_less_and_less() {
        // One placeholder key cost an `acli` every 30s for hours, and a broken
        // bridge a paid call every five minutes.
        let h = Harness::new("backoff-slack");
        h.watch(&slack());
        let minutes = |waits: Vec<TimeDelta>| -> Vec<i64> {
            waits.into_iter().map(|wait| wait.num_minutes()).collect()
        };
        assert_eq!(minutes(waits(&h, &slack(), 6)), [5, 10, 20, 40, 60, 60]);

        h.slack.replied(&slack(), &[]);
        waits(&h, &slack(), 1);
        h.slack.statuses.borrow_mut().clear();
        assert_eq!(
            minutes(waits(&h, &slack(), 2)),
            [5, 10],
            "a reading starts the count again"
        );
    }

    #[test]
    fn a_whole_provider_s_outage_backs_off_and_recovers() {
        let h = Harness::new("backoff-jira");
        h.jira.set("AI-1", "To Do", Category::New);
        h.jira.unreachable.set(true);
        h.watch(&issue("AI-1"));
        let seconds: Vec<i64> = waits(&h, &issue("AI-1"), 7)
            .into_iter()
            .map(|wait| wait.num_seconds())
            .collect();
        assert_eq!(seconds, [30, 60, 120, 240, 480, 600, 600]);

        h.jira.unreachable.set(false);
        assert_eq!(h.poll().sightings.len(), 1);
    }

    #[test]
    fn asking_by_hand_reads_a_failing_watch_now() {
        for (reference, since) in [
            (issue("AI-1"), TimeDelta::seconds(1)),
            // Still never inside its floor, which is what a read costs.
            (slack(), SLACK_READ_FLOOR),
        ] {
            let h = Harness::new("backoff-asked");
            h.jira.unreachable.set(true);
            h.watch(&reference);
            waits(&h, &reference, 6);
            let poll = || h.poller().poll(TimeDelta::zero(), "test").unwrap();
            assert!(!poll().skipped);
            h.clock.advance(since);
            assert!(poll().skipped);
            let asked = h.poller().poll_these(&[reference], "test").unwrap();
            assert_eq!(asked.failures.len(), 1, "it was read");
        }
    }

    #[test]
    fn not_found_is_an_answer_not_a_failure_to_back_off_from() {
        let h = Harness::new("backoff-missing");
        h.jira
            .statuses
            .borrow_mut()
            .insert("AI-1".into(), Err(RefError::NotFound));
        h.watch(&issue("AI-1"));
        assert_eq!(
            waits(&h, &issue("AI-1"), 2),
            [JIRA_READ_FLOOR, JIRA_READ_FLOOR]
        );
        assert_eq!(h.poll().events.len(), 1, "and the third ends it");
    }

    #[test]
    fn github_is_asked_again_at_the_next_tick_however_often_it_failed() {
        let h = Harness::new("backoff-github");
        h.github.set(&pr(3), State::Open);
        h.github
            .fail(&pr(3), RefError::Other("connection refused".into()));
        h.watch(&pr(3));
        assert_eq!(waits(&h, &pr(3), 4), [TimeDelta::zero(); 4]);
    }

    #[test]
    fn issues_are_claimed_and_recorded_a_few_at_a_time() {
        // One batch of everything due: `inkling events` read it all again
        // beside the server, a hung issue held back every other, and a stop
        // waited for the lot.
        let h = Harness::new("jira-few");
        let keys: Vec<String> = (1..=6).map(|n| format!("AI-{n}")).collect();
        for key in &keys {
            h.jira.set(key, "To Do", Category::New);
            h.watch(&issue(key));
        }
        let seen = RefCell::new(Vec::new());
        let jira = IssueSpy {
            inner: &h.jira,
            on_read: Box::new(|| {
                let store = h.store.read();
                let recorded = store.watches.values().filter(|w| w.seen.is_some()).count();
                let due = store.due_now(h.clock.now(), TimeDelta::zero()).len();
                seen.borrow_mut().push((recorded, due));
            }),
        };
        let poller = Poller {
            jira: Some(&jira),
            ..h.poller()
        };
        poller.poll_jira("test", &|| false).unwrap();
        assert_eq!(*seen.borrow(), [(0, 2), (4, 0)]);

        h.clock.advance(FASTEST_READ);
        let stopped = poller.poll_jira("test", &|| true).unwrap();
        assert_eq!(stopped.sightings.len(), 4, "only what had begun");
    }

    #[test]
    fn reading_what_was_just_watched_reads_nothing_else() {
        // `inkling watch <pr>` waited on a paid Slack read it hadn't asked for.
        let h = Harness::new("these");
        h.github.set(&pr(3), State::Open);
        h.github.set(&pr(4), State::Open);
        h.slack.replied(&slack(), &[]);
        h.watch(&pr(3));
        h.watch(&pr(4));
        h.watch(&slack());

        let polled = h.poller().poll_these(&[pr(3)], "test").unwrap();

        let read: Vec<_> = polled.sightings.iter().map(|(r, _)| r.clone()).collect();
        assert_eq!(read, vec![pr(3)]);
        assert_eq!(h.slack.calls.get(), 0);
    }

    /// Issues that look at the store when asked, the way `Spy` does.
    struct IssueSpy<'a> {
        inner: &'a ScriptedIssues,
        on_read: Box<dyn Fn() + 'a>,
    }

    impl JiraIssueProvider for IssueSpy<'_> {
        fn read(&self, keys: &[String]) -> Result<Vec<JiraIssueLookup>, ProviderError> {
            (self.on_read)();
            self.inner.read(keys)
        }
    }

    #[test]
    fn a_transition_made_during_a_read_is_the_reader_s_own() {
        // A poll began, then the session ran `acli … transition`, and the
        // poll's `acli` saw the new status first.
        use crate::domain::detect::Named;
        use crate::domain::watch::Axis;
        let h = Harness::new("mid-read");
        h.jira.set("AI-1", "To Do", Category::New);
        h.watch(&issue("AI-1"));
        h.poll();
        h.jira.set("AI-1", "In Review", Category::Indeterminate);

        let moved = [crate::domain::watch::Receipt::Moved {
            named: Named::Reference(issue("AI-1")),
            axis: Axis::Status,
            to: "in review".into(),
        }];
        let jira = IssueSpy {
            inner: &h.jira,
            on_read: Box::new(|| {
                h.clock.advance(TimeDelta::seconds(1));
                let now = h.clock.now();
                h.store
                    .update(now, |w| w.running("test", &moved, "call-1", now))
                    .unwrap();
                h.clock.advance(TimeDelta::seconds(2));
            }),
        };
        let polled = Poller {
            jira: Some(&jira),
            ..h.poller()
        }
        .poll(TimeDelta::zero(), "test")
        .unwrap();
        assert_eq!(polled.events[0].receipt_for, ["test".to_string()].into());
    }

    #[test]
    fn github_is_recorded_before_jira_is_read() {
        // A slow `acli` held a red PR's reading back with it.
        let h = Harness::new("github-first");
        h.github.set(&pr(3), State::Open);
        h.jira.set("AI-1", "To Do", Category::New);
        h.watch(&pr(3));
        h.watch(&issue("AI-1"));
        h.poll();
        h.github.set(&pr(3), State::Merged);

        let recorded = std::cell::Cell::new(0);
        let jira = IssueSpy {
            inner: &h.jira,
            on_read: Box::new(|| recorded.set(h.store.read().events.len())),
        };
        Poller {
            jira: Some(&jira),
            ..h.poller()
        }
        .poll(TimeDelta::zero(), "test")
        .unwrap();
        assert_eq!(recorded.get(), 1, "merged was recorded before acli ran");
    }

    #[test]
    fn only_slack_due_is_nothing_due_for_a_caller_without_the_bridge() {
        // The prompt hook resolved a GitHub token to read nothing.
        let h = Harness::new("bridge-only");
        h.watch(&slack());
        let watches = h.store.read();
        assert!(!due_without_bridge(
            &watches,
            h.clock.now(),
            TimeDelta::zero()
        ));
        h.watch(&pr(3));
        let watches = h.store.read();
        assert!(due_without_bridge(
            &watches,
            h.clock.now(),
            TimeDelta::zero()
        ));
    }

    #[test]
    fn a_server_that_meets_a_newer_store_stands_down_for_it() {
        use crate::serve::{Pulse, Work};
        let h = Harness::new("superseded");
        let newer = r#"{"version": 999, "watches": {"x": {"reference": {"kind": "pigeon"}}}}"#;
        std::fs::write(h.store.path(), newer).unwrap();
        let tick = crate::push::Tick {
            store: &h.store,
            sessions: &Listening::default(),
            clock: &h.clock,
        };

        assert_eq!(tick.tick().unwrap().pulse, Pulse::Superseded);
        assert_eq!(std::fs::read_to_string(h.store.path()).unwrap(), newer);
    }

    /// Who hears a Slack reply, through the real thread reader and store,
    /// against a fake DM that answers each read the way the bridge does.
    mod slack_replies {
        use super::*;
        use crate::adapters::session_socket::SessionAddress;
        use crate::adapters::slack_claude::{Runner, RunnerError, SlackClaude};
        use crate::adapters::slack_thread::SlackThreads;
        use crate::domain::slack::later;
        use std::rc::Rc;

        const ROOT: &str = "1786596100.000000";

        /// (ts, author, thread root).
        type Post = (String, String, Option<String>);

        /// The DM's messages.
        #[derive(Clone, Default)]
        struct Dm(Rc<RefCell<Vec<Post>>>);

        fn arg<'a>(prompt: &'a str, name: &str) -> Option<&'a str> {
            let at = prompt.find(&format!("{name}: \""))? + name.len() + 3;
            Some(&prompt[at..at + prompt[at..].find('"')?])
        }

        impl Runner for Dm {
            fn run(&self, prompt: &str, _: &[&str], _: usize) -> Result<String, RunnerError> {
                let (thread, channel) = prompt.split_at(prompt.find("Then call").unwrap());
                let root = arg(thread, "message_ts").unwrap();
                if !self.0.borrow().iter().any(|m| m.0 == root) {
                    return Ok("execution_failed: thread_not_found".into());
                }
                let from = arg(thread, "oldest");
                let after = arg(channel, "oldest").unwrap();
                let row = |(ts, user, _): &Post| {
                    format!(
                        r#"{{"ts":"{ts}","user_id":"{user}","user_name":"n{user}","reactions":{{}},"mentions":[]}}"#
                    )
                };
                let msgs = self.0.borrow();
                let thread: Vec<String> = msgs
                    .iter()
                    .filter(|m| {
                        m.0 == root
                            || (m.2.as_deref() == Some(root)
                                && from.is_none_or(|from| later(&m.0, from)))
                    })
                    .map(row)
                    .collect();
                let channel: Vec<String> = msgs
                    .iter()
                    .filter(|m| m.2.is_none() && later(&m.0, after))
                    .map(row)
                    .collect();
                Ok(format!(
                    r#"{{"messages":[{}],"channel":[{}]}}"#,
                    thread.join(","),
                    channel.join(",")
                ))
            }
        }

        struct World {
            h: Harness,
            dm: Dm,
            slack: SlackThreads<Dm>,
        }

        fn world(name: &str) -> World {
            let dm = Dm::default();
            let slack = SlackThreads::new(SlackClaude::new(dm.clone()).without_delay(), || {
                Some("U0000000Z".into())
            });
            World {
                h: Harness::new(name),
                dm,
                slack,
            }
        }

        fn msg(ts: &str, thread: Option<&str>) -> Reference {
            Reference::SlackMessage {
                channel: "D0000000A".into(),
                ts: ts.into(),
                thread: thread.map(Into::into),
            }
        }

        impl World {
            fn post(&self, ts: &str, user: &str, thread: Option<&str>) -> Reference {
                let message = (ts.to_string(), user.to_string(), thread.map(Into::into));
                self.dm.0.borrow_mut().push(message);
                msg(ts, thread)
            }

            fn watch(&self, reference: &Reference, owner: &str, ttl: TimeDelta) {
                let (now, deadline) = (self.h.clock.now(), self.h.clock.now() + ttl);
                self.h
                    .store
                    .update(now, |w| w.watch(reference, owner, deadline, now))
                    .unwrap();
            }

            fn unwatch(&self, reference: &Reference, owner: &str) {
                let now = self.h.clock.now();
                self.h
                    .store
                    .update(now, |w| w.unwatch(reference, owner))
                    .unwrap();
            }

            fn delete(&self, ts: &str) {
                self.dm.0.borrow_mut().retain(|m| m.0 != ts);
            }

            /// Post as `owner`, the way the hook sees it: a receipt, and a watch.
            fn send(&self, ts: &str, owner: &str) -> Reference {
                let sent = self.post(ts, "U0000000Z", None);
                let now = self.h.clock.now();
                let receipt = crate::domain::slack::receipt(&sent).unwrap();
                self.h
                    .store
                    .update(now, |w| {
                        w.watch(&sent, owner, now + DAY, now);
                        w.receipt(owner, &receipt, now);
                    })
                    .unwrap();
                sent
            }

            /// Bring the clock to when `reference` is next due.
            fn until_due(&self, reference: &Reference) {
                let due =
                    self.h.store.read().watches[&reference.key()].next_read(TimeDelta::zero());
                self.h.clock.advance(due - self.h.clock.now());
            }

            fn poller(&self) -> Poller<'_> {
                Poller {
                    store: &self.h.store,
                    github: &self.h.github,
                    jira: Some(&self.h.jira),
                    slack: Some(&self.slack),
                    texts: None,
                    mail: None,
                    clock: &self.h.clock,
                    recall: None,
                }
            }

            /// Each event as `<ts> <axis> <detail> <audience>`.
            fn said(events: &[Event]) -> Vec<String> {
                events
                    .iter()
                    .map(|e| {
                        let Reference::SlackMessage { ts, .. } = &e.reference else {
                            return e.reference.key();
                        };
                        let to: Vec<&str> = e.audience.iter().map(String::as_str).collect();
                        let detail = e.detail.clone().unwrap_or_default();
                        format!("{ts} {} {detail} {}", e.axis.as_str(), to.join(","))
                    })
                    .collect()
            }

            /// Wait until every live watch is due, then read them all at once.
            fn poll(&self) -> Vec<String> {
                let now = self.h.clock.now();
                let store = self.h.store.read();
                let due = store
                    .watches
                    .values()
                    .filter(|w| w.deadline > now && !store.paused(w))
                    .map(|w| w.next_read(TimeDelta::zero()))
                    .max();
                if let Some(due) = due.filter(|due| *due > now) {
                    self.h.clock.advance(due - now);
                }
                let polled = self.poller().poll(TimeDelta::zero(), "test").unwrap();
                Self::said(&polled.events)
            }

            fn read(&self, these: &[Reference]) -> Vec<String> {
                let polled = self.poller().poll_these(these, "test").unwrap();
                Self::said(&polled.events)
            }

            fn attach(&self, session: &str) {
                let socket = SessionAddress::new(PathBuf::from("/nonexistent/x.sock"), None);
                let now = self.h.clock.now();
                self.h
                    .store
                    .update(now, |w| w.attach(session, socket, now))
                    .unwrap();
            }

            fn leave(&self, session: &str) {
                self.attach(session);
                let now = self.h.clock.now();
                self.h.store.update(now, |w| w.detach(session)).unwrap();
            }
        }

        const DAY: TimeDelta = TimeDelta::hours(24);

        #[test]
        fn a_dm_answer_is_news_once_on_the_first_watch_to_read_it() {
            let w = world("replies-dm");
            let first = w.post(ROOT, "U0000000Z", None);
            w.watch(&first, "y", DAY);
            w.poll();
            let second = w.post("1786596200.000000", "U0000000Z", None);
            w.watch(&second, "y", DAY);
            w.poll();
            w.post("1786596300.000000", "U00000001", None);
            assert_eq!(w.poll(), [format!("{ROOT} replies @nU00000001 y")]);
            assert_eq!(w.poll(), Vec::<String>::new());
        }

        #[test]
        fn a_thread_reply_is_news_once_on_the_first_watch_to_read_it() {
            let w = world("replies-thread");
            let root = w.post(ROOT, "U00000001", None);
            w.watch(&root, "y", DAY);
            w.poll();
            let mine = w.post("1786596200.000000", "U0000000Z", Some(ROOT));
            w.watch(&mine, "y", DAY);
            w.poll();
            w.post("1786596300.000000", "U00000002", Some(ROOT));
            assert_eq!(w.poll(), [format!("{ROOT} replies @nU00000002 y")]);
            assert_eq!(w.poll(), Vec::<String>::new());
        }

        #[test]
        fn another_sessions_later_message_never_takes_my_answer() {
            let w = world("replies-cross");
            let first = w.post(ROOT, "U0000000Z", None);
            w.watch(&first, "y", DAY);
            w.poll();
            let second = w.post("1786596200.000000", "U0000000Z", None);
            w.watch(&second, "x", DAY);
            w.poll();
            w.post("1786596300.000000", "U00000001", None);
            let mut got = w.poll();
            got.sort();
            assert_eq!(
                got,
                [
                    format!("{ROOT} replies @nU00000001 y"),
                    "1786596200.000000 replies @nU00000001 x".into(),
                ]
            );
            // Its watch pausing hands nothing over: y already heard.
            w.leave("x");
            w.h.clock.advance(TimeDelta::hours(3));
            assert_eq!(w.poll(), Vec::<String>::new());
        }

        #[test]
        fn another_sessions_reply_in_my_thread_never_takes_the_next_one() {
            let w = world("replies-cross-thread");
            let root = w.post(ROOT, "U00000001", None);
            w.watch(&root, "y", DAY);
            w.poll();
            let theirs = w.post("1786596200.000000", "U0000000Z", Some(ROOT));
            w.watch(&theirs, "x", DAY);
            w.poll();
            w.post("1786596300.000000", "U00000002", Some(ROOT));
            assert!(w.poll().contains(&format!("{ROOT} replies @nU00000002 y")),);
        }

        #[test]
        fn an_answer_before_a_new_watchs_first_read_is_heard_once() {
            // Both orders: the new watch read in the same poll as the old, and
            // read alone first, the way a fresh watch is due before the rest.
            for alone in [false, true] {
                let w = world(&format!("replies-early-{alone}"));
                let first = w.post(ROOT, "U0000000Z", None);
                w.watch(&first, "y", DAY);
                w.poll();
                let second = w.post("1786596200.000000", "U0000000Z", None);
                w.watch(&second, "y", DAY);
                w.post("1786596300.000000", "U00000001", None);
                let mut got = if alone {
                    w.read(std::slice::from_ref(&second))
                } else {
                    vec![]
                };
                got.extend(w.poll());
                got.extend(w.poll());
                let heard = got.iter().filter(|e| e.contains("@nU00000001")).count();
                assert_eq!(heard, 1, "alone: {alone}, {got:?}");
            }
        }

        #[test]
        fn a_reply_watch_ending_hands_nothing_back_to_the_root() {
            let w = world("replies-expire");
            let root = w.post(ROOT, "U00000001", None);
            w.watch(&root, "y", DAY);
            w.poll();
            let mine = w.post("1786596200.000000", "U0000000Z", Some(ROOT));
            w.watch(&mine, "y", TimeDelta::hours(1));
            w.poll();
            for (i, user) in ["U00000002", "U00000003", "U00000004"].iter().enumerate() {
                w.post(&format!("17865963{i}0.000000"), user, Some(ROOT));
                assert_eq!(w.poll().len(), 1);
            }
            w.h.clock.advance(TimeDelta::hours(2));
            assert_eq!(w.poll(), Vec::<String>::new());
        }

        #[test]
        fn two_readers_of_one_message_each_hear_a_reply_once() {
            let w = world("replies-shared");
            let first = w.post(ROOT, "U0000000Z", None);
            w.watch(&first, "x", DAY);
            w.watch(&first, "y", DAY);
            w.poll();
            let second = w.post("1786596200.000000", "U0000000Z", None);
            w.watch(&second, "y", DAY);
            w.poll();
            w.post("1786596300.000000", "U00000001", None);
            assert_eq!(w.poll(), [format!("{ROOT} replies @nU00000001 x,y")]);
            assert_eq!(w.poll(), Vec::<String>::new());
        }

        #[test]
        fn a_thread_reply_is_not_taken_by_a_later_message_outside_the_thread() {
            let w = world("replies-other-thread");
            let root = w.post(ROOT, "U00000001", None);
            w.watch(&root, "y", DAY);
            w.poll();
            let later = w.post("1786596200.000000", "U0000000Z", None);
            w.watch(&later, "y", DAY);
            w.poll();
            w.post("1786596300.000000", "U00000002", Some(ROOT));
            assert_eq!(w.poll(), [format!("{ROOT} replies @nU00000002 y")]);
        }

        #[test]
        fn a_thread_reply_also_sent_to_the_channel_is_told_once() {
            let w = world("replies-broadcast");
            let root = w.post(ROOT, "U00000001", None);
            w.watch(&root, "y", DAY);
            w.poll();
            let later = w.post("1786596200.000000", "U0000000Z", None);
            w.watch(&later, "y", DAY);
            w.poll();
            // One message, read from the thread and from the channel.
            w.post("1786596300.000000", "U00000002", Some(ROOT));
            w.post("1786596300.000000", "U00000002", None);
            assert_eq!(w.poll(), [format!("{ROOT} replies @nU00000002 y")]);
            assert_eq!(w.poll(), Vec::<String>::new());
        }

        /// y watches A, then a follow-up B; an answer comes after both.
        fn follow_up(name: &str, b_ttl: TimeDelta) -> (World, Reference, Reference) {
            let w = world(name);
            let a = w.post(ROOT, "U0000000Z", None);
            w.watch(&a, "y", DAY);
            w.poll();
            let b = w.post("1786596200.000000", "U0000000Z", None);
            w.watch(&b, "y", b_ttl);
            w.poll();
            (w, a, b)
        }

        fn told(got: &[String], user: &str) -> usize {
            got.iter().filter(|e| e.contains(user)).count()
        }

        #[test]
        fn a_reply_read_first_on_a_watch_later_unwatched_is_still_told() {
            let (w, a, b) = follow_up("replies-unwatched", DAY);
            w.post("1786596300.000000", "U00000001", None);
            w.until_due(&a);
            let mut got = w.read(std::slice::from_ref(&a));
            w.unwatch(&b, "y");
            got.extend((0..3).flat_map(|_| w.poll()));
            assert_eq!(told(&got, "@nU00000001"), 1, "{got:?}");
        }

        #[test]
        fn a_reply_read_first_on_a_watch_that_then_expires_is_still_told() {
            let (w, a, _) = follow_up("replies-expired", TimeDelta::minutes(20));
            w.post("1786596300.000000", "U00000001", None);
            w.until_due(&a);
            let mut got = w.read(std::slice::from_ref(&a));
            w.h.clock.advance(TimeDelta::minutes(30));
            got.extend((0..3).flat_map(|_| w.poll()));
            assert_eq!(told(&got, "@nU00000001"), 1, "{got:?}");
        }

        #[test]
        fn a_deleted_follow_up_leaves_the_answer_to_the_first_message() {
            let (w, _, _) = follow_up("replies-deleted", DAY);
            w.delete("1786596200.000000");
            w.post("1786596300.000000", "U00000001", None);
            let got: Vec<String> = (0..6).flat_map(|_| w.poll()).collect();
            assert_eq!(told(&got, "@nU00000001"), 1, "{got:?}");
        }

        #[test]
        fn a_reply_told_on_a_shared_watch_is_not_told_again_when_mine_resumes() {
            let w = world("replies-resume");
            w.attach("x");
            w.attach("y");
            let a = w.post(ROOT, "U0000000Z", None);
            w.watch(&a, "x", DAY);
            w.watch(&a, "y", DAY);
            w.poll();
            let b = w.post("1786596200.000000", "U0000000Z", None);
            w.watch(&b, "y", DAY);
            w.poll();
            w.leave("y");
            w.post("1786596300.000000", "U00000001", None);
            assert_eq!(w.poll(), [format!("{ROOT} replies @nU00000001 x,y")]);
            w.h.clock.advance(TimeDelta::hours(1));
            w.attach("y");
            assert_eq!(w.poll(), Vec::<String>::new());
        }

        #[test]
        fn my_own_post_is_not_told_on_a_watch_added_after_it() {
            let w = world("replies-own");
            let a = w.post(ROOT, "U0000000Z", None);
            w.watch(&a, "y", DAY);
            w.poll();
            let older = w.post("1786596150.000000", "U00000001", None);
            w.poll();
            w.send("1786596200.000000", "y");
            w.watch(&older, "y", DAY);
            let mut got = w.read(std::slice::from_ref(&older));
            got.extend((0..2).flat_map(|_| w.poll()));
            assert_eq!(told(&got, "@nU0000000Z"), 0, "{got:?}");
        }
    }
}
