//! Telling a running session what moved, instead of waiting to be asked.
//!
//! Pull already works: `inkling events` hands a session each
//! transition once. Its two limits are the reason this exists — readings can
//! be a refresh window old when the prompt arrives, and a session that is
//! waiting rather than working never runs a prompt hook at all.
//!
//! The model does not change to accommodate that. A subscriber is a named
//! cursor that may also carry an address, and push and pull drain the same
//! cursor:
//!
//! > Each transition is delivered to each subscriber that was watching it
//! > once, by whichever of push and pull reaches it first.
//!
//! What that costs is stated rather than hidden. The session socket sends no
//! ack, so a write that succeeds means the bytes reached a live socket and
//! nothing more. Advancing on a successful write therefore loses a message
//! that the session held or refused — `events --since <seq>` is where it is
//! still recoverable. The alternative, advancing only on a pull, repeats every
//! pushed transition at the next prompt, which spends the feed's one promise
//! on a case that only happens in some session configurations. See
//! docs/watching.md.
//!
//! Inkling still only observes (docs/watching.md#observe-never-act). It delivers news into a session;
//! what the session does about it is the session's business.

use crate::adapters::session_socket::{DeliverError, SessionAddress, Written};
use crate::adapters::watches_json::{WatchStore, Watches};
use crate::domain::model::{Reference, State};
use crate::domain::wait::CheckState;
use crate::domain::watch::{Axis, End, Event, addressed, listed};
use crate::ports::{Clock, StoreError};
use crate::serve::{Beat, Pulse, Ticked, Work};
use chrono::{DateTime, TimeDelta, Utc};

/// What one transition says when it arrives in a session.
///
/// Built only from fields inkling controls — the reference, the axis, the two
/// standings, the name of the check that went red. Deliberately not the pull
/// request's title or the issue's summary: this lands inside an agent's turn,
/// and prose somebody else wrote does not belong there.
pub fn message(event: &Event) -> String {
    digest(&[event])
}

/// Everything one round owes a session, as one message: a merge queue that
/// lands fifteen pull requests costs one turn, not fifteen.
pub fn digest(events: &[&Event]) -> String {
    match lines(events).as_slice() {
        [line] => format!("inkling: {line}"),
        lines => {
            let mut text = format!("inkling: {} changes", lines.len());
            for line in lines {
                text.push_str(&format!("\n- {line}"));
            }
            text
        }
    }
}

/// One line per change, with the emoji a message gained — one event per
/// emoji, per reading — said once, where the first of them was:
/// `3 reactions :dart: :+1:`.
fn lines(events: &[&Event]) -> Vec<String> {
    let gained = |event: &Event| event.axis == Axis::Reactions && growth(event).is_some();
    let mut groups: Vec<Vec<&Event>> = Vec::new();
    for event in events {
        let joins = gained(event)
            .then(|| {
                groups
                    .iter_mut()
                    .find(|group| gained(group[0]) && group[0].reference == event.reference)
            })
            .flatten();
        match joins {
            Some(group) => group.push(event),
            None => groups.push(vec![event]),
        }
    }
    groups.iter().map(|group| line(group)).collect()
}

/// `group` is one event, or the reactions one reference gained.
fn line(group: &[&Event]) -> String {
    let event = group[0];
    let moved = match group {
        [_] => said(event),
        _ => {
            let count = group.iter().filter_map(|e| growth(e)).sum();
            let mut emoji: Vec<&str> = Vec::new();
            for tag in group.iter().filter_map(|e| e.detail.as_deref()) {
                if !emoji.contains(&tag) {
                    emoji.push(tag);
                }
            }
            tally(count, REACTION, false, &[], &emoji)
        }
    };
    let kind = if event.issue { " (issue)" } else { "" };
    format!("{}{kind} | {moved}{}", event.reference, hint(event))
}

/// What reading the news needs that the reference doesn't say. The commands
/// themselves live in the inkling skill and `events`: spelled out on every
/// line, they cost more of a turn than the news.
fn hint(event: &Event) -> String {
    match (&event.reference, event.axis) {
        (Reference::GitHub { .. }, Axis::Comments) if event.lines > 0 => {
            let place = if event.lines == 1 { "a line" } else { "lines" };
            format!(", {} on {place}", event.lines)
        }
        (Reference::GitHub { .. }, Axis::Checks) if event.to == CheckState::Failure.as_str() => {
            event
                .job
                .map(|job| format!(" (job {job})"))
                .unwrap_or_default()
        }
        (
            Reference::SlackMessage {
                thread: Some(root), ..
            },
            Axis::Reactions | Axis::Replies,
        ) => format!(" (thread {root})"),
        // A named channel shows `#name`, and Slack's tools want its id.
        (Reference::SlackInbox { .. }, Axis::Messages) => event
            .after
            .as_ref()
            .map(|ts| format!(" (after {ts})"))
            .unwrap_or_default(),
        (Reference::SlackChannel { channel, name }, Axis::Messages) => {
            let id = name.as_ref().map(|_| channel.as_str());
            let after = event.after.as_ref().map(|ts| format!("after {ts}"));
            let parts: Vec<&str> = id.into_iter().chain(after.as_deref()).collect();
            match parts.as_slice() {
                [] => String::new(),
                parts => format!(" ({})", parts.join(", ")),
            }
        }
        _ => String::new(),
    }
}

/// What moved, as a reader is told it: `open → merged by @x` for an axis
/// that moves between standings, `2 comments from @alice` for one that
/// accumulates.
pub fn said(event: &Event) -> String {
    match tallied(event) {
        Some(tallied) => tallied,
        None => format!("{} {}", event.axis, moved(event)),
    }
}

/// What moved, without the axis, for a table that has a column for it:
/// `open → merged by @x`, `2 comments from @alice`.
pub fn change(event: &Event) -> String {
    tallied(event).unwrap_or_else(|| moved(event))
}

/// `from → to` and its detail.
fn moved(event: &Event) -> String {
    let mut text = format!("{} → {}", event.from, event.to);
    // A state's detail is who caused it ("by @x"), a check's its name; an
    // accumulating axis only lands here when it shrank.
    match (&event.detail, event.axis) {
        (Some(detail), Axis::Checks | Axis::Status) => text.push_str(&format!(": {detail}")),
        (Some(detail), _) => text.push_str(&format!(" {detail}")),
        (None, _) => {}
    }
    text
}

/// `2 comments from @alice`, when the event is news of more on an
/// accumulating axis. A shrink — a deleted Slack reply, a removed reaction —
/// isn't, and reads as `from → to`.
pub fn tallied(event: &Event) -> Option<String> {
    let detail = event.detail.as_deref().unwrap_or_default();
    let noun = match event.axis {
        Axis::Reactions => return Some(tally(growth(event)?, REACTION, false, &[], &[detail])),
        Axis::Comments => COMMENT,
        Axis::Messages => MESSAGE,
        Axis::Replies => REPLY,
        Axis::State | Axis::Checks | Axis::Status => return None,
    };
    let names = names(event);
    Some(match growth(event) {
        Some(count) => tally(count, noun, event.partial, &names, &[]),
        // A reply deleted as another arrived, in one reading: the counts
        // can't say how many are new, but each author named wrote one.
        None if !names.is_empty() => tally(names.len() as u64, noun, true, &names, &[]),
        None => return None,
    })
}

/// Who an accumulating event names. Events stored before this wording
/// carried "by …".
pub fn names(event: &Event) -> Vec<&str> {
    let detail = event.detail.as_deref().unwrap_or_default();
    let names = detail.strip_prefix("by ").unwrap_or(detail);
    names.split(", ").filter(|n| !n.is_empty()).collect()
}

/// How much an accumulating axis grew by, or `None` for any other axis and
/// for one that didn't grow.
fn growth(event: &Event) -> Option<u64> {
    if !matches!(
        event.axis,
        Axis::Comments | Axis::Replies | Axis::Reactions | Axis::Messages
    ) {
        return None;
    }
    let (from, to) = (
        event.from.parse::<u64>().ok()?,
        event.to.parse::<u64>().ok()?,
    );
    (to > from).then(|| to - from)
}

/// A thing that accumulates, singular and plural.
pub type Noun = (&'static str, &'static str);
pub const COMMENT: Noun = ("comment", "comments");
pub const REPLY: Noun = ("reply", "replies");
pub const REACTION: Noun = ("reaction", "reactions");
pub const MESSAGE: Noun = ("message", "messages");

/// The one wording for anything that accumulates: `2 comments from @alice
/// and coderabbitai (bot)`, `1 reaction :dart:`, `at least 40 comments from
/// 7 people`. `partial` when the count is a floor. Every line is news, so
/// there is no "new".
pub fn tally(count: u64, noun: Noun, partial: bool, from: &[&str], tags: &[&str]) -> String {
    let word = if count == 1 { noun.0 } else { noun.1 };
    let at_least = if partial { "at least " } else { "" };
    let mut text = format!("{at_least}{count} {word}");
    if !from.is_empty() {
        text.push_str(&format!(" from {}", listed(from)));
    }
    for tag in tags.iter().filter(|t| !t.is_empty()) {
        text.push_str(&format!(" {tag}"));
    }
    text
}

/// The read that shows what an `events` row announced, where the next question is
/// obviously one: checks went red, and the next question is always why;
/// something accumulated, and the next step is reading it, which the push
/// never carries. Slack's is the MCP tool call an agent would make.
pub fn more(event: &Event) -> Option<String> {
    if event.ended() == Some(End::Expired) {
        // What `watch` takes back: a person's printed form, with its numbers,
        // isn't.
        let target = match &event.reference {
            Reference::Texts {
                asked: Some(asked), ..
            } => format!("text:{asked}"),
            Reference::Texts {
                name: Some(name), ..
            } => format!("text:{name}"),
            other => other.to_string(),
        };
        return Some(format!("inkling watch '{target}' --ttl 7d"));
    }
    match &event.reference {
        Reference::GitHub {
            host,
            owner,
            repo,
            number,
        } => match event.axis {
            Axis::Comments => Some(comments(event, host, owner, repo, *number)),
            Axis::Checks if event.to == CheckState::Failure.as_str() => {
                Some(red(event.job, host, owner, repo, *number))
            }
            _ => None,
        },
        Reference::SlackMessage {
            channel,
            ts,
            thread,
        } => {
            let root = thread.as_deref().unwrap_or(ts);
            let read = format!("slack_read_thread channel_id={channel} message_ts={root}");
            match event.axis {
                Axis::Reactions => Some(read),
                // A reply is in the thread, or a later message in the
                // conversation, and the event doesn't say which. A reply's
                // replies are the ones after it.
                Axis::Replies => Some(format!(
                    "{read}{}; slack_read_channel channel_id={channel} oldest={ts}",
                    match thread {
                        Some(_) => format!(" oldest={ts}"),
                        None => String::new(),
                    }
                )),
                _ => None,
            }
        }
        Reference::SlackChannel { channel, .. } => match event.axis {
            Axis::Messages => Some(match &event.after {
                Some(ts) => format!("slack_read_channel channel_id={channel} oldest={ts}"),
                None => format!("slack_read_channel channel_id={channel}"),
            }),
            _ => None,
        },
        // The search that found them; `after` takes whole seconds.
        Reference::SlackInbox { mentions } => {
            let what = match mentions {
                true => "keywords=[\"<@your id>\"]",
                false => "channel_types=im,mpim",
            };
            let after = event
                .after
                .as_deref()
                .map(|ts| format!(" after={}", ts.split('.').next().unwrap_or(ts)))
                .unwrap_or_default();
            Some(format!(
                "slack_search_public_and_private {what}{after} sort=timestamp"
            ))
        }
        // Read with whatever the session reads texts with; inkling has no
        // command of its own that prints them.
        Reference::JiraIssue { .. } | Reference::Texts { .. } | Reference::AllTexts { .. } => None,
    }
}

/// `gh pr view --comments` shows conversation comments and reviews with a
/// body, but not line comments; those are the API's, oldest first.
fn comments(event: &Event, host: &str, owner: &str, repo: &str, number: u64) -> String {
    let noun = if event.issue { "issue" } else { "pr" };
    let view = format!("gh {noun} view {number} --repo {host}/{owner}/{repo} --comments");
    let lines =
        format!("gh api --hostname {host} --paginate repos/{owner}/{repo}/pulls/{number}/comments");
    match event.lines {
        0 => view,
        n if n >= growth(event).unwrap_or(0) => lines,
        _ => format!("{view}; {lines}"),
    }
}

/// For an Actions job its log, which GitHub serves the moment the job ends.
/// Not `gh run view --log-failed`: it refuses until every job in the run has
/// finished, so it can't answer at the moment this is pushed. Anything else
/// gets the list of checks, which is the most that can be said for it.
fn red(job: Option<u64>, host: &str, owner: &str, repo: &str, number: u64) -> String {
    match job {
        Some(job) => {
            format!("gh api --hostname {host} repos/{owner}/{repo}/actions/jobs/{job}/logs")
        }
        None => format!("gh pr checks {number} --repo {host}/{owner}/{repo}"),
    }
}

/// How long red must last before it is pushed: one later reading at least
/// this much after it. CI that marks a build red while a retry is still
/// running — Buildkite's "failing" — clears within that, and a reader told
/// of it finds nothing failing by the time they look. The reading schedule
/// re-reads a watch a minute after it moves, so this costs about a minute.
pub const RED_SETTLE: TimeDelta = TimeDelta::seconds(30);

/// How long red waits for that reading when none can be had: GitHub isn't
/// answering, or the watch is paused. Everything behind it waits too.
pub const RED_UNSETTLED: TimeDelta = TimeDelta::minutes(5);

/// What to do with a transition that is otherwise worth a turn.
#[derive(Debug, PartialEq, Eq)]
enum Ripe {
    Push,
    /// Already overtaken: a later reading moved its checks again.
    Pass,
    /// Not yet known to last. It, and everything after it, waits for a round
    /// that can tell — the cursor is one number, so nothing may overtake it.
    Hold,
}

fn ripe(event: &Event, watches: &Watches, now: DateTime<Utc>) -> Ripe {
    if event.axis != Axis::Checks || event.to != CheckState::Failure.as_str() {
        return Ripe::Push;
    }
    let overtaken = watches.events.iter().any(|later| {
        later.seq > event.seq && later.axis == Axis::Checks && later.reference == event.reference
    });
    if overtaken {
        return Ripe::Pass;
    }
    // A watch that has gone will not be read again, so nothing would ever
    // settle it.
    let Some(watch) = watches.watches.get(&event.reference.key()) else {
        return Ripe::Push;
    };
    let Some(seen) = &watch.seen else {
        return Ripe::Push;
    };
    // Not for time alone: a machine that slept reads again as it wakes.
    let unreadable = watch.failures > 0 || watches.paused(watch);
    match seen.at - event.at >= RED_SETTLE || unreadable && now - event.at >= RED_UNSETTLED {
        true => Ripe::Push,
        false => Ripe::Hold,
    }
}

/// How far a transition is taken to one of its readers, least first. Each
/// rung includes those below it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reach {
    /// Only `events` lists it.
    Feed,
    /// A prompt shows it too.
    Prompt,
    /// Worth starting a turn over.
    Push,
}

/// How far to take `event` to `reader`.
///
/// A push costs the session a turn; a prompt costs nothing. A start — a suite
/// beginning, a draft marked ready — leaves nothing to do, so it waits for the
/// next prompt, and the verdict that follows passes over it. One rule rather
/// than a setting — see docs/watching.md for what would change that, and for
/// why a receipt, not a login, says who caused a transition.
pub fn reach(event: &Event, reader: &str) -> Reach {
    let idle = match event.axis {
        Axis::Checks => event.to == CheckState::Pending.as_str(),
        Axis::State => event.from == State::Draft.as_str() && event.to == State::Open.as_str(),
        Axis::Status => false,
        // Only more is news: a deleted reply or a removed reaction leaves
        // nothing to answer.
        Axis::Replies | Axis::Reactions | Axis::Comments | Axis::Messages => {
            growth(event).is_none()
        }
    };
    match event.receipt_for.contains(reader) {
        // Known only by its account, a comment may be the person's.
        true if event.axis == Axis::Comments => Reach::Prompt,
        true => Reach::Feed,
        false if idle => Reach::Prompt,
        false => Reach::Push,
    }
}

/// Where a session's inbox is reached. A seam rather than an abstraction: it
/// exists so the fan-out below — who is told what, whose cursor moves, whose
/// address is dropped — is decided in a test without binding a socket.
pub trait Sessions {
    fn deliver(&self, address: &SessionAddress, text: &str) -> Result<Written, DeliverError>;
    fn probe(&self, address: &SessionAddress) -> Result<(), DeliverError>;
}

/// The real one.
pub struct RealSessions;

impl Sessions for RealSessions {
    fn deliver(&self, address: &SessionAddress, text: &str) -> Result<Written, DeliverError> {
        address.deliver(text)
    }

    fn probe(&self, address: &SessionAddress) -> Result<(), DeliverError> {
        address.probe()
    }
}

/// What one round decided about one subscriber.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub subscriber: String,
    /// The highest sequence number actually written. `None` when nothing was.
    pub cursor: Option<u64>,
    /// The address is not this session's any more.
    pub detach: bool,
    pub written: usize,
    /// Nothing was owed, so liveness was the only question asked.
    pub probed: bool,
    /// The probe reached the session.
    pub answered: bool,
    /// The address this round was about. The store may hold a newer one by
    /// the time this is applied, and what was learned about this one says
    /// nothing about that.
    pub address: Option<SessionAddress>,
}

impl Outcome {
    fn for_subscriber(subscriber: &str, address: &SessionAddress) -> Self {
        Self {
            subscriber: subscriber.to_string(),
            address: Some(address.clone()),
            ..Self::default()
        }
    }

    /// Fold into the store. Runs inside the data lock, which is why delivery
    /// itself happens outside it: a wedged session must not hold up a prompt.
    pub fn apply(&self, watches: &mut Watches, now: DateTime<Utc>) {
        if let Some(seq) = self.cursor {
            watches.pushed(&self.subscriber, seq, self.written, now);
        }
        if self.answered {
            watches.answered(&self.subscriber, now);
        }
        if self.detach
            && let Some(address) = &self.address
        {
            watches.detach_from(&self.subscriber, address);
        }
    }
}

/// Push everything owed to everyone attached, and ask after the rest.
///
/// Takes no lock and writes nothing: the store is read before and written
/// after, so a session that hangs costs this round and nothing else.
pub fn round(sessions: &dyn Sessions, watches: &Watches, clock: &dyn Clock) -> Vec<Outcome> {
    watches
        .attached()
        .into_iter()
        .map(|(subscriber, address, cursor)| {
            // Addressed, not merely newer: a session hears about the things
            // it is watching and nothing else, however many others are
            // running on this machine.
            let mut owed: Vec<&Event> = Vec::new();
            for event in addressed(&watches.events, cursor, subscriber) {
                if reach(event, subscriber) < Reach::Push {
                    continue;
                }
                match ripe(event, watches, clock.now()) {
                    Ripe::Push => owed.push(event),
                    Ripe::Pass => {}
                    Ripe::Hold => break,
                }
            }
            // A session is only ever told so much. What the budget withholds
            // stays in the feed for the next prompt, so this caps the turns
            // inkling can cost without dropping anything.
            let allowance = watches.allowance(subscriber, clock.now());
            if !owed.is_empty() && allowance == 0 {
                tracing::info!(
                    subscriber,
                    owed = owed.len(),
                    window_minutes = crate::adapters::watches_json::PUSH_WINDOW.num_minutes(),
                    "withheld; the rest waits for a prompt"
                );
            }
            let muted = watches.subscribers[subscriber].unsubscribed;
            let due: Vec<&Event> = match allowance {
                _ if muted => Vec::new(),
                0 => Vec::new(),
                _ => owed,
            };
            match due.is_empty() {
                true => probe(sessions, subscriber, address),
                false => push(sessions, subscriber, address, &due, clock),
            }
        })
        .collect()
}

fn push(
    sessions: &dyn Sessions,
    subscriber: &str,
    address: &SessionAddress,
    due: &[&Event],
    clock: &dyn Clock,
) -> Outcome {
    let mut outcome = Outcome::for_subscriber(subscriber, address);
    let last = due.last().map(|event| event.seq);
    let started = clock.now();
    let sent = sessions.deliver(address, &digest(due));
    let elapsed_ms = (clock.now() - started).num_milliseconds();

    match sent {
        Ok(Written) => {
            outcome.cursor = last;
            outcome.written = 1;
            tracing::info!(
                subscriber,
                seq = last,
                events = due.len(),
                outcome = "written",
                elapsed_ms,
                advanced = true,
                "pushed"
            );
        }
        Err(error) => {
            outcome.detach = error.drop_address();
            tracing::info!(
                subscriber,
                seq = last,
                events = due.len(),
                outcome = match outcome.detach {
                    true => "gone",
                    false => "transient",
                },
                elapsed_ms,
                advanced = false,
                %error,
                "pushed"
            );
        }
    }
    outcome
}

fn probe(sessions: &dyn Sessions, subscriber: &str, address: &SessionAddress) -> Outcome {
    let mut outcome = Outcome::for_subscriber(subscriber, address);
    outcome.probed = true;
    match sessions.probe(address) {
        Ok(()) => outcome.answered = true,
        Err(error) => {
            outcome.detach = error.drop_address();
            match outcome.detach {
                true => tracing::info!(subscriber, %error, "address dropped"),
                false => {
                    tracing::debug!(subscriber, %error, "probe did not land; keeping the address")
                }
            }
        }
    }
    outcome
}

/// Whether a resident server has any reason to exist: somewhere to push to,
/// and something that could still move.
///
/// The same predicate decides whether to start one and whether the one that is
/// running should stay, so the two can never disagree — and neither answer
/// needs a flag or a timer of its own.
pub fn should_serve(watches: &Watches, now: DateTime<Utc>) -> bool {
    watches
        .attached()
        .into_iter()
        .any(|(subscriber, _, _)| watches.has_live_watch(subscriber, now))
}

/// What inkling's resident server does each time round: tell whoever is
/// listening what the workers beside it have read, and say whether it is still
/// needed. It reads nothing upstream itself, so no source can hold up news
/// from another.
pub struct Tick<'a> {
    pub store: &'a WatchStore,
    pub sessions: &'a dyn Sessions,
    pub clock: &'a dyn Clock,
}

impl Work for Tick<'_> {
    fn tick(&self) -> Ticked {
        match self.beat() {
            Err(StoreError::FutureVersion { found }) => {
                tracing::warn!(
                    found,
                    supported = crate::adapters::watches_json::VERSION,
                    "the watch store is from a newer build"
                );
                Ok(Pulse::Superseded.into())
            }
            beat => Ok(beat?),
        }
    }
}

impl Tick<'_> {
    fn beat(&self) -> Result<Beat, StoreError> {
        let started = self.clock.now();
        let (beat, outcomes, attached) = self.deliver()?;

        tracing::debug!(
            attached,
            probed = outcomes.iter().filter(|o| o.probed).count(),
            written = outcomes.iter().map(|o| o.written).sum::<usize>(),
            detached = outcomes.iter().filter(|o| o.detach).count(),
            elapsed_ms = (self.clock.now() - started).num_milliseconds(),
            pulse = beat.pulse.as_str(),
            next = beat.next.map(|t| t.to_rfc3339()),
            "serve tick"
        );
        Ok(beat)
    }

    /// Tell everyone attached what they are owed, and say whether the
    /// server is still needed.
    fn deliver(&self) -> Result<(Beat, Vec<Outcome>, usize), StoreError> {
        // Delivery happens between the two store operations rather than
        // inside one: a connect is bounded in seconds, and the data lock is
        // what every prompt hook waits on.
        let watches = self.store.read();
        let attached = watches.attached().len();
        let outcomes = round(self.sessions, &watches, self.clock);

        let now = self.clock.now();
        let beat = self.store.update(now, |file| {
            for outcome in &outcomes {
                outcome.apply(file, now);
            }
            Beat {
                pulse: match should_serve(file, now) {
                    true => Pulse::Busy,
                    false => Pulse::Idle,
                },
                next: file.next_read(),
            }
        })?;
        Ok((beat, outcomes, attached))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::watches_json::{PUSH_BUDGET, PUSH_WINDOW, RETENTION};

    use crate::domain::watch::{Actors, FailedCheck, Receipt, Sighting, Standing, Transition};
    use crate::secret::Secret;
    use crate::testing::FixedClock;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::io;
    use std::path::PathBuf;

    /// What a fake session does when written to. Listening is the default, so
    /// a test only names the sessions that misbehave.
    #[derive(Clone, Copy)]
    enum Reaction {
        Gone,
        Busy,
    }

    #[derive(Default)]
    struct FakeSessions {
        reactions: RefCell<HashMap<PathBuf, Reaction>>,
        sent: RefCell<Vec<(PathBuf, String)>>,
        probes: RefCell<Vec<PathBuf>>,
    }

    impl FakeSessions {
        fn set(&self, path: &str, reaction: Reaction) {
            self.reactions
                .borrow_mut()
                .insert(PathBuf::from(path), reaction);
        }

        fn answer(&self, address: &SessionAddress) -> Result<(), DeliverError> {
            let path = address.path().to_path_buf();
            match self.reactions.borrow().get(&path).copied() {
                None => Ok(()),
                Some(Reaction::Gone) => Err(DeliverError::Gone {
                    path,
                    reason: "nobody home".into(),
                }),
                Some(Reaction::Busy) => Err(DeliverError::Transient {
                    path,
                    source: io::Error::from(io::ErrorKind::TimedOut),
                }),
            }
        }

        fn texts(&self) -> Vec<String> {
            self.sent.borrow().iter().map(|(_, t)| t.clone()).collect()
        }
    }

    impl Sessions for FakeSessions {
        fn deliver(&self, address: &SessionAddress, text: &str) -> Result<Written, DeliverError> {
            self.answer(address)?;
            self.sent
                .borrow_mut()
                .push((address.path().to_path_buf(), text.to_string()));
            Ok(Written)
        }

        fn probe(&self, address: &SessionAddress) -> Result<(), DeliverError> {
            self.probes.borrow_mut().push(address.path().to_path_buf());
            self.answer(address)
        }
    }

    fn now() -> DateTime<Utc> {
        "2026-09-20T12:00:00Z".parse().unwrap()
    }

    fn clock() -> FixedClock {
        FixedClock::at("2026-09-20T12:00:00Z")
    }

    fn pr(number: u64) -> Reference {
        Reference::GitHub {
            host: "github.com".into(),
            owner: "dpep".into(),
            repo: "inkling".into(),
            number,
        }
    }

    fn sighting(state: State, checks: Option<CheckState>) -> Sighting {
        Sighting::new(
            Standing::GitHub {
                state,
                checks,
                comments: None,
            },
            "Add the session socket sink",
        )
    }

    fn address(path: &str) -> SessionAddress {
        SessionAddress::new(path, Some(Secret::new("tok")))
    }

    fn forever() -> DateTime<Utc> {
        "2099-01-01T00:00:00Z".parse().unwrap()
    }

    /// One watch, asked for by `owners` and baselined open, with nothing yet
    /// to tell anyone.
    fn watched_by(owners: &[&str]) -> Watches {
        let mut watches = Watches::default();
        for owner in owners {
            watches.watch(&pr(3), owner, forever(), now());
        }
        watches.record(&[(pr(3), sighting(State::Open, None))], now());
        watches
    }

    fn watching() -> Watches {
        watched_by(&["s"])
    }

    fn moved(watches: &mut Watches, state: State) {
        watches.record(&[(pr(3), sighting(state, None))], now());
    }

    /// Run a round and fold it back in, the way a tick does.
    fn deliver(sessions: &FakeSessions, watches: &mut Watches) -> Vec<Outcome> {
        let clock = clock();
        let outcomes = round(sessions, watches, &clock);
        for outcome in &outcomes {
            outcome.apply(watches, now());
        }
        outcomes
    }

    #[test]
    fn how_far_each_kind_of_news_goes() {
        use Reach::{Feed, Prompt, Push};
        for (axis, from, to, others, own) in [
            (Axis::State, "open", "merged", Push, Feed),
            (Axis::State, "draft", "open", Prompt, Feed),
            (Axis::Checks, "pending", "failure", Push, Feed),
            (Axis::Checks, "success", "pending", Prompt, Feed),
            (Axis::Status, "To Do", "Done", Push, Feed),
            (Axis::Replies, "0", "1", Push, Feed),
            (Axis::Reactions, "1", "0", Prompt, Feed),
            (Axis::Messages, "0", "2", Push, Feed),
            (Axis::Comments, "0", "1", Push, Prompt),
        ] {
            let mut event = Event::new(1, now(), pr(3), Transition::new(axis, from, to));
            assert_eq!(reach(&event, "s"), others, "{axis} {from} → {to}");
            event.receipt_for.insert("s".into());
            assert_eq!(reach(&event, "s"), own, "own {axis} {from} → {to}");
        }
    }

    #[test]
    fn each_attached_session_is_told_what_it_alone_has_not_been_told() {
        let mut watches = watched_by(&["early"]);
        watches.attach("early", address("/tmp/a"), now());
        moved(&mut watches, State::Approved);
        // The second session arrives after the approval, so it starts at the
        // head and the merge is the only thing it is owed.
        watches.watch(&pr(3), "late", forever(), now());
        watches.attach("late", address("/tmp/b"), now());
        moved(&mut watches, State::Merged);

        let sessions = FakeSessions::default();
        deliver(&sessions, &mut watches);

        let sent = sessions.sent.borrow();
        let to = |path: &str| -> Vec<String> {
            sent.iter()
                .filter(|(p, _)| p == &PathBuf::from(path))
                .map(|(_, t)| t.clone())
                .collect()
        };
        assert_eq!(
            to("/tmp/a"),
            ["inkling: 2 changes\n\
              - github.com/dpep/inkling#3 | state open → approved\n\
              - github.com/dpep/inkling#3 | state approved → merged"]
        );
        assert_eq!(
            to("/tmp/b"),
            ["inkling: github.com/dpep/inkling#3 | state approved → merged"]
        );
    }

    #[test]
    fn a_pushed_transition_is_not_repeated_at_the_next_prompt() {
        // The promise the whole feed makes, now that there are two ways to
        // deliver: each transition reaches a subscriber once, by whichever
        // got there first.
        let mut watches = watching();
        watches.attach("s", address("/tmp/a"), now());
        moved(&mut watches, State::Approved);

        let sessions = FakeSessions::default();
        deliver(&sessions, &mut watches);
        assert_eq!(sessions.texts().len(), 1);

        assert!(
            watches.take("s", now()).is_empty(),
            "the prompt hook has nothing left to say"
        );
    }

    fn slack() -> Reference {
        Reference::SlackMessage {
            channel: "C0123ABCD".into(),
            ts: "1786596050.245879".into(),
            thread: None,
        }
    }

    fn conversation(reactions: &[(&str, u32)], replies: &[(&str, &str)]) -> Sighting {
        Sighting {
            discussion: None,
            standing: Standing::Message {
                reactions: reactions.iter().map(|(e, n)| (e.to_string(), *n)).collect(),
                replies: replies
                    .iter()
                    .map(|(ts, who)| (ts.to_string(), who.to_string()))
                    .collect(),
            },
            title: String::new(),
            failing: None,
            head: None,
            by: Actors {
                names: [("U1", "alice"), ("U9", "dpepper")]
                    .iter()
                    .map(|(id, name)| (id.to_string(), name.to_string()))
                    .collect(),
                me: Some("U9".into()),
                ..Actors::default()
            },
            issue: false,
        }
    }

    fn talking() -> Watches {
        let mut watches = Watches::default();
        watches.watch(&slack(), "s", forever(), now());
        watches.record(&[(slack(), conversation(&[], &[]))], now());
        watches.attach("s", address("/tmp/a"), now());
        watches
    }

    #[test]
    fn a_reply_says_who_and_how_many_and_never_what() {
        let mut watches = talking();
        watches.record(
            &[(
                slack(),
                conversation(&[("white_check_mark", 1)], &[("1.000001", "U1")]),
            )],
            now(),
        );
        let sessions = FakeSessions::default();
        deliver(&sessions, &mut watches);
        assert_eq!(
            sessions.texts(),
            ["inkling: 2 changes\n\
              - slack:C0123ABCD/1786596050.245879 | 1 reply from @alice\n\
              - slack:C0123ABCD/1786596050.245879 | 1 reaction :white_check_mark:"]
        );
    }

    #[test]
    fn what_one_reading_added_to_several_emoji_is_one_line() {
        let mut watches = talking();
        watches.record(
            &[(slack(), conversation(&[("dart", 2), ("+1", 1)], &[]))],
            now(),
        );
        let sessions = FakeSessions::default();
        deliver(&sessions, &mut watches);
        assert_eq!(
            sessions.texts(),
            ["inkling: slack:C0123ABCD/1786596050.245879 | 3 reactions :+1: :dart:"]
        );
    }

    fn event(axis: Axis, from: &str, to: &str, detail: &str) -> Event {
        Event {
            detail: Some(detail.into()).filter(|d: &String| !d.is_empty()),
            ..Event::new(1, now(), slack(), Transition::new(axis, from, to))
        }
    }

    fn on(reference: Reference, event: Event) -> Event {
        Event { reference, ..event }
    }

    #[test]
    fn emoji_from_several_readings_are_one_line_without_repeats() {
        let dart = |seq, from: &str, to: &str| Event {
            seq,
            ..event(Axis::Reactions, from, to, ":dart:")
        };
        let other = on(pr(1), event(Axis::State, "open", "merged", ""));
        let eyes_gone = event(Axis::Reactions, "1", "0", ":eyes:");
        let tada = event(Axis::Reactions, "0", "1", ":tada:");
        let events = [
            &dart(1, "0", "1"),
            &other,
            &dart(2, "1", "2"),
            &eyes_gone,
            &tada,
        ];
        let lines = super::lines(&events);
        assert_eq!(
            lines
                .iter()
                .map(|l| l.split(" (").next().unwrap())
                .collect::<Vec<_>>(),
            [
                "slack:C0123ABCD/1786596050.245879 | 3 reactions :dart: :tada:",
                "github.com/dpep/inkling#1 | state open → merged",
                "slack:C0123ABCD/1786596050.245879 | reactions 1 → 0 :eyes:",
            ]
        );
    }

    #[test]
    fn a_reply_deleted_as_another_arrives_still_says_who() {
        // One reading: a reply gone, another from @alice. The counts can't
        // say how many are new; each author named is at least one.
        assert_eq!(
            said(&event(Axis::Replies, "3", "3", "@alice")),
            "at least 1 reply from @alice"
        );
        assert_eq!(
            said(&event(Axis::Replies, "3", "2", "@alice, @bob")),
            "at least 2 replies from @alice and @bob"
        );
        assert_eq!(said(&event(Axis::Replies, "3", "2", "")), "replies 3 → 2");
    }

    #[test]
    fn past_three_names_bots_are_not_people() {
        assert_eq!(
            said(&event(
                Axis::Comments,
                "0",
                "4",
                "a (bot), b (bot), c (bot), @d"
            )),
            "4 comments from 1 person and 3 bots"
        );
    }

    #[test]
    fn only_a_watch_that_expired_is_offered_again() {
        let jira = Reference::JiraIssue { key: "AI-1".into() };
        let expired = Event::new(
            1,
            now(),
            jira.clone(),
            Transition::ended(&jira, End::Expired),
        );
        assert_eq!(
            more(&expired).as_deref(),
            Some("inkling watch 'AI-1' --ttl 7d")
        );
        // A workflow may name a status anything.
        let status = on(jira, event(Axis::Status, "Open", "expired", ""));
        assert_eq!(more(&status), None);
    }

    #[test]
    fn every_accumulating_line_names_the_read_that_shows_it() {
        let lookup = |event: &Event| super::more(event).unwrap_or_default();

        let comments = on(pr(42), event(Axis::Comments, "0", "3", "@a"));
        let view = "gh pr view 42 --repo github.com/dpep/inkling --comments";
        let lines = "gh api --hostname github.com --paginate repos/dpep/inkling/pulls/42/comments";
        assert_eq!(lookup(&comments), view);
        assert_eq!(
            lookup(&Event {
                lines: 3,
                ..comments.clone()
            }),
            lines
        );
        assert_eq!(
            lookup(&Event {
                lines: 2,
                ..comments
            }),
            format!("{view}; {lines}"),
            "no one command shows both"
        );

        // A reply is in the thread, or a later message in the conversation.
        assert_eq!(
            lookup(&event(Axis::Replies, "0", "1", "@a")),
            "slack_read_thread channel_id=C0123ABCD message_ts=1786596050.245879; \
             slack_read_channel channel_id=C0123ABCD oldest=1786596050.245879"
        );
        let reply = Reference::SlackMessage {
            channel: "C0123ABCD".into(),
            ts: "1786596050.245879".into(),
            thread: Some("1786596000.000001".into()),
        };
        assert_eq!(
            lookup(&on(reply.clone(), event(Axis::Replies, "0", "1", "@a"))),
            "slack_read_thread channel_id=C0123ABCD message_ts=1786596000.000001 \
             oldest=1786596050.245879; \
             slack_read_channel channel_id=C0123ABCD oldest=1786596050.245879"
        );
        assert_eq!(
            lookup(&on(reply, event(Axis::Reactions, "0", "1", ":dart:"))),
            "slack_read_thread channel_id=C0123ABCD message_ts=1786596000.000001"
        );

        // A channel shows `#name`; the read needs its id.
        let incidents = Reference::SlackChannel {
            channel: "C0E00000A".into(),
            name: Some("incidents".into()),
        };
        let posted = Event {
            after: Some("1794976101.418449".into()),
            ..on(incidents, event(Axis::Messages, "0", "2", "@a"))
        };
        assert_eq!(
            lookup(&posted),
            "slack_read_channel channel_id=C0E00000A oldest=1794976101.418449"
        );

        // The inbox is read back by the search that found it, in seconds.
        let dmed = Event {
            after: Some("1794976101.418449".into()),
            ..on(
                Reference::SlackInbox { mentions: false },
                event(Axis::Messages, "0", "1", "@a"),
            )
        };
        assert_eq!(
            super::message(&dmed),
            "inkling: slack:dms | 1 message from @a (after 1794976101.418449)"
        );
        assert_eq!(
            lookup(&dmed),
            "slack_search_public_and_private channel_types=im,mpim after=1794976101 \
             sort=timestamp"
        );
    }

    #[test]
    fn a_line_carries_only_what_reading_it_needs_and_the_reference_lacks() {
        let line = |event: Event| super::message(&event);
        let commented = |lines| Event {
            lines,
            ..on(pr(42), event(Axis::Comments, "0", "3", "@a"))
        };
        assert_eq!(
            line(commented(0)),
            "inkling: github.com/dpep/inkling#42 | 3 comments from @a"
        );
        assert_eq!(
            line(commented(1)),
            "inkling: github.com/dpep/inkling#42 | 3 comments from @a, 1 on a line"
        );
        assert_eq!(
            line(commented(3)),
            "inkling: github.com/dpep/inkling#42 | 3 comments from @a, 3 on lines"
        );

        let reply = Reference::SlackMessage {
            channel: "C0123ABCD".into(),
            ts: "1786596050.245879".into(),
            thread: Some("1786596000.000001".into()),
        };
        assert_eq!(
            line(on(reply, event(Axis::Replies, "0", "1", "@a"))),
            "inkling: slack:C0123ABCD/1786596050.245879 | 1 reply from @a \
             (thread 1786596000.000001)"
        );

        let channel = |name: Option<&str>, after: Option<&str>| Event {
            after: after.map(String::from),
            ..on(
                Reference::SlackChannel {
                    channel: "C0E00000A".into(),
                    name: name.map(String::from),
                },
                event(Axis::Messages, "0", "2", "@a"),
            )
        };
        assert_eq!(
            line(channel(Some("incidents"), Some("1.000002"))),
            "inkling: slack:#incidents | 2 messages from @a (C0E00000A, after 1.000002)"
        );
        assert_eq!(
            line(channel(None, Some("1.000002"))),
            "inkling: slack:C0E00000A | 2 messages from @a (after 1.000002)"
        );
        assert_eq!(
            line(channel(None, None)),
            "inkling: slack:C0E00000A | 2 messages from @a"
        );
    }

    #[test]
    fn an_accumulating_axis_says_how_many_new_and_from_whom() {
        let said = |e: &Event| super::said(e);
        assert_eq!(
            said(&event(Axis::Replies, "2", "3", "@a")),
            "1 reply from @a"
        );
        assert_eq!(
            said(&event(Axis::Comments, "0", "4", "@a, b (bot), @c")),
            "4 comments from @a, b (bot) and @c"
        );
        assert_eq!(
            said(&event(Axis::Comments, "0", "9", "@a, @b, @c, @d, @e")),
            "9 comments from 5 people",
            "past three, a count rather than a list"
        );
        assert_eq!(
            said(&Event {
                partial: true,
                ..event(Axis::Comments, "1", "41", "@bob")
            }),
            "at least 40 comments from @bob"
        );
        // Stored before the wording changed.
        assert_eq!(
            said(&event(Axis::Replies, "2", "4", "by @alice, @bob")),
            "2 replies from @alice and @bob"
        );
        // A shrink isn't new anything; state-like axes keep from → to.
        assert_eq!(
            said(&event(Axis::Reactions, "1", "0", ":eyes:")),
            "reactions 1 → 0 :eyes:"
        );
        assert_eq!(
            said(&event(Axis::State, "open", "merged", "by @dpep")),
            "state open → merged by @dpep"
        );
    }

    #[test]
    fn a_reply_from_the_reader_s_slack_id_that_the_session_never_posted_is_pushed() {
        // The Slack MCP posts as the user, so a person answering from their
        // phone and the agent share one id. Only a post the hook saw is a
        // receipt — and only one into this conversation.
        let mut watches = talking();
        let elsewhere = Receipt::Posted {
            channel: "C0OTHER000".into(),
            ts: "1.000001".into(),
        };
        watches.receipt("s", &elsewhere, now());
        watches.record(
            &[(slack(), conversation(&[], &[("1.000001", "U9")]))],
            now(),
        );
        let sessions = FakeSessions::default();
        deliver(&sessions, &mut watches);
        let texts = sessions.texts();
        assert_eq!(texts.len(), 1);
        assert!(
            texts[0]
                .starts_with("inkling: slack:C0123ABCD/1786596050.245879 | 1 reply from @dpepper"),
            "{texts:?}"
        );
    }

    fn sent(ts: &str) -> Receipt {
        Receipt::Posted {
            channel: "C0123ABCD".into(),
            ts: ts.into(),
        }
    }

    #[test]
    fn a_reply_the_session_posted_is_not_news_to_it() {
        // Its own post counts as told already, on every watch.
        let mut watches = talking();
        watches.receipt("s", &sent("1.000001"), now());
        watches.record(
            &[(slack(), conversation(&[], &[("1.000001", "U9")]))],
            now(),
        );
        let sessions = FakeSessions::default();
        deliver(&sessions, &mut watches);
        assert!(sessions.texts().is_empty());
        assert!(watches.take("s", now()).is_empty());

        // Anything it didn't post in the same reading makes it news.
        watches.record(
            &[(
                slack(),
                conversation(&[], &[("1.000001", "U9"), ("1.000002", "U9")]),
            )],
            now(),
        );
        deliver(&sessions, &mut watches);
        assert_eq!(sessions.texts().len(), 1);
    }

    #[test]
    fn a_reply_is_a_receipt_only_for_the_session_that_posted_it() {
        let mut watches = talking();
        watches.watch(&slack(), "t", forever(), now());
        watches.attach("t", address("/tmp/b"), now());
        watches.receipt("s", &sent("1.000001"), now());
        watches.record(
            &[(slack(), conversation(&[], &[("1.000001", "U9")]))],
            now(),
        );
        let sessions = FakeSessions::default();
        deliver(&sessions, &mut watches);
        let sent = sessions.sent.borrow();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, PathBuf::from("/tmp/b"));
    }

    #[test]
    fn a_removed_reaction_waits_in_the_feed() {
        let mut watches = talking();
        watches.record(&[(slack(), conversation(&[("eyes", 1)], &[]))], now());
        let sessions = FakeSessions::default();
        deliver(&sessions, &mut watches);
        assert_eq!(sessions.texts().len(), 1);

        watches.record(&[(slack(), conversation(&[], &[]))], now());
        deliver(&sessions, &mut watches);
        assert_eq!(sessions.texts().len(), 1, "a shrink is not worth a turn");
        assert_eq!(watches.take("s", now()).len(), 1, "but it is recorded");
    }

    #[test]
    fn a_reaction_the_session_added_waits_in_the_feed_and_only_once() {
        let mut watches = talking();
        let reacted = Receipt::Reacted {
            channel: "C0123ABCD".into(),
            ts: "1786596050.245879".into(),
            emoji: "eyes".into(),
        };
        watches.receipt("s", &reacted, now());
        watches.record(&[(slack(), conversation(&[("eyes", 1)], &[]))], now());
        let sessions = FakeSessions::default();
        deliver(&sessions, &mut watches);
        assert!(sessions.texts().is_empty());

        // The receipt is spent: the next :eyes: is somebody else's.
        let later = now() + chrono::TimeDelta::minutes(5);
        watches.record(&[(slack(), conversation(&[("eyes", 2)], &[]))], later);
        deliver(&sessions, &mut watches);
        let texts = sessions.texts();
        assert_eq!(texts.len(), 1);
        assert!(
            texts[0].starts_with("inkling: slack:C0123ABCD/1786596050.245879 | 1 reaction :eyes:"),
            "{texts:?}"
        );
    }

    #[test]
    fn a_merge_the_session_ran_waits_in_its_feed_and_is_pushed_to_the_rest() {
        let mut watches = watched_by(&["s", "t"]);
        watches.attach("s", address("/tmp/a"), now());
        watches.attach("t", address("/tmp/b"), now());
        let merged = Receipt::Moved {
            named: crate::domain::detect::Named::Number {
                number: 3,
                repo: None,
            },
            axis: Axis::State,
            to: "merged".into(),
        };
        watches.receipt("s", &merged, now());
        moved(&mut watches, State::Merged);

        let sessions = FakeSessions::default();
        deliver(&sessions, &mut watches);
        let sent = sessions.sent.borrow();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, PathBuf::from("/tmp/b"));
        assert_eq!(watches.take("s", now()).len(), 1, "but it is recorded");
    }

    fn commented(by: &[&str]) -> Sighting {
        let remarks = by
            .iter()
            .enumerate()
            .map(|(i, who)| crate::domain::watch::Remark {
                id: format!("c{i}"),
                at: now() + chrono::TimeDelta::seconds(i as i64),
                by: who.to_string(),
                lines: 0,
                body: true,
                approval: false,
            })
            .collect();
        Sighting {
            discussion: Some(crate::domain::watch::Discussion {
                remarks,
                total: by.len() as u64,
                ..Default::default()
            }),
            by: Actors {
                me: Some("@dpep".into()),
                ..Actors::default()
            },
            ..sighting(State::Open, None)
        }
    }

    #[test]
    fn a_comment_says_who_and_how_many() {
        let mut watches = Watches::default();
        watches.watch(&pr(42), "s", forever(), now());
        watches.record(&[(pr(42), commented(&["@dpep"]))], now());
        watches.attach("s", address("/tmp/a"), now());

        watches.record(
            &[(
                pr(42),
                commented(&["@dpep", "@alice", "coderabbitai (bot)"]),
            )],
            now(),
        );
        let sessions = FakeSessions::default();
        deliver(&sessions, &mut watches);
        assert_eq!(
            sessions.texts(),
            ["inkling: github.com/dpep/inkling#42 | 2 comments from @alice and coderabbitai (bot)"]
        );
    }

    #[test]
    fn a_comment_only_the_reader_wrote_waits_in_the_feed() {
        let mut watches = Watches::default();
        watches.watch(&pr(42), "s", forever(), now());
        watches.record(&[(pr(42), commented(&[]))], now());
        watches.attach("s", address("/tmp/a"), now());

        watches.record(&[(pr(42), commented(&["@dpep"]))], now());
        let sessions = FakeSessions::default();
        deliver(&sessions, &mut watches);
        assert!(sessions.texts().is_empty());
        assert_eq!(watches.take("s", now()).len(), 1);
    }

    fn posted(newest: &str, arrived: &[(&str, &str)]) -> Sighting {
        Sighting {
            standing: Standing::Channel {
                count: 0,
                newest: Some(newest.into()),
                arrived: arrived
                    .iter()
                    .map(|(ts, who)| (ts.to_string(), who.to_string()))
                    .collect(),
                more: false,
            },
            ..conversation(&[], &[])
        }
    }

    #[test]
    fn a_channel_says_who_posted_and_how_many_and_skips_what_the_session_posted() {
        let incidents = Reference::SlackChannel {
            channel: "C0123ABCD".into(),
            name: Some("incidents".into()),
        };
        let mut watches = Watches::default();
        watches.watch(&incidents, "s", forever(), now());
        watches.record(&[(incidents.clone(), posted("1.000001", &[]))], now());
        watches.attach("s", address("/tmp/a"), now());

        watches.receipt("s", &sent("1.000002"), now());
        watches.record(
            &[(incidents.clone(), posted("1.000002", &[("1.000002", "U9")]))],
            now(),
        );
        let sessions = FakeSessions::default();
        deliver(&sessions, &mut watches);
        assert!(sessions.texts().is_empty(), "only the session posted");

        watches.record(
            &[(
                incidents.clone(),
                posted("1.000004", &[("1.000003", "U1"), ("1.000004", "U9")]),
            )],
            now(),
        );
        deliver(&sessions, &mut watches);
        assert_eq!(
            sessions.texts(),
            [
                "inkling: slack:#incidents | 2 messages from @alice and @dpepper (C0123ABCD, after 1.000002)"
            ],
            "the read that shows them names the channel by id"
        );
    }

    fn checked(watches: &mut Watches, checks: CheckState) {
        watches.record(&[(pr(3), sighting(State::Open, Some(checks)))], now());
    }

    #[test]
    fn a_suite_that_has_only_started_waits_for_the_next_prompt() {
        let mut watches = watching();
        watches.attach("s", address("/tmp/a"), now());
        checked(&mut watches, CheckState::Pending);

        let sessions = FakeSessions::default();
        let outcomes = deliver(&sessions, &mut watches);

        assert!(sessions.texts().is_empty(), "{:?}", sessions.texts());
        assert!(
            outcomes[0].probed,
            "silence is still a reason to ask after it"
        );
        assert_eq!(
            watches.take("s", now()).len(),
            1,
            "still there to be pulled"
        );
    }

    #[test]
    fn a_verdict_is_pushed_without_the_start_that_led_to_it() {
        let mut watches = watching();
        watches.attach("s", address("/tmp/a"), now());
        checked(&mut watches, CheckState::Pending);
        checked(&mut watches, CheckState::Success);

        let sessions = FakeSessions::default();
        deliver(&sessions, &mut watches);

        let texts = sessions.texts();
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(texts[0].contains("pending → success"), "{texts:?}");
        assert!(
            watches.take("s", now()).is_empty(),
            "the verdict passes over the start; a prompt doesn't dig it back up"
        );
    }

    /// A draft, baselined, watched by `s` with an address.
    fn drafted() -> Watches {
        let mut watches = Watches::default();
        watches.watch(&pr(3), "s", forever(), now());
        watches.record(&[(pr(3), sighting(State::Draft, None))], now());
        watches.attach("s", address("/tmp/a"), now());
        watches
    }

    #[test]
    fn a_draft_marked_ready_waits_for_the_next_prompt() {
        // Regression: `gh pr ready` woke the session that ran it. Out of
        // draft is a start, like a suite starting; review is what follows.
        let mut watches = drafted();
        moved(&mut watches, State::Open);

        let sessions = FakeSessions::default();
        deliver(&sessions, &mut watches);

        assert!(sessions.texts().is_empty(), "{:?}", sessions.texts());
        assert_eq!(
            watches.take("s", now()).len(),
            1,
            "still there to be pulled"
        );
    }

    #[test]
    fn ready_then_merged_costs_one_push_whichever_tick_it_lands_in() {
        // Ready and merge in one tick read `draft → merged`; in two, they read
        // `draft → open`, `open → merged`. What arrives shouldn't depend on it.
        for split in [false, true] {
            let mut watches = drafted();
            if split {
                moved(&mut watches, State::Open);
            }
            moved(&mut watches, State::Merged);

            let sessions = FakeSessions::default();
            deliver(&sessions, &mut watches);

            let texts = sessions.texts();
            assert_eq!(texts.len(), 1, "split={split}: {texts:?}");
            assert!(texts[0].ends_with("→ merged"), "{texts:?}");
            assert!(watches.take("s", now()).is_empty(), "split={split}");
        }
    }

    #[test]
    fn a_pull_request_sent_back_to_draft_is_still_pushed() {
        // Only leaving draft is a start. Going back to it is somebody saying
        // the work isn't ready, which is something to know.
        let mut watches = watching();
        watches.attach("s", address("/tmp/a"), now());
        moved(&mut watches, State::Draft);

        let sessions = FakeSessions::default();
        deliver(&sessions, &mut watches);

        assert_eq!(sessions.texts().len(), 1, "{:?}", sessions.texts());
    }

    #[test]
    fn a_reference_that_flaps_stops_being_pushed() {
        // Measured 2026-09-20 against a live listener: a pull request whose
        // review decision oscillated put seven messages into one session in
        // 13 seconds, one per tick, and nothing was going to stop it until the
        // watch's deadline.
        let mut watches = watching();
        watches.attach("s", address("/tmp/a"), now());
        let sessions = FakeSessions::default();

        for turn in 0..12 {
            moved(
                &mut watches,
                match turn % 2 {
                    0 => State::Approved,
                    _ => State::Open,
                },
            );
            deliver(&sessions, &mut watches);
        }

        assert_eq!(
            sessions.texts().len(),
            PUSH_BUDGET,
            "{:?}",
            sessions.texts()
        );
        assert!(
            !watches.take("s", now()).is_empty(),
            "and what was withheld is still there to be pulled"
        );
    }

    #[test]
    fn the_budget_comes_back_once_the_window_has_passed() {
        let mut watches = watching();
        watches.attach("s", address("/tmp/a"), now());
        let sessions = FakeSessions::default();

        for _ in 0..=PUSH_BUDGET {
            moved(&mut watches, State::Approved);
            moved(&mut watches, State::Open);
            deliver(&sessions, &mut watches);
        }
        assert_eq!(
            sessions.texts().len(),
            PUSH_BUDGET,
            "the last round withheld"
        );

        // A window later the session is told what was withheld.
        let later = now() + PUSH_WINDOW + TimeDelta::seconds(1);
        let clock = FixedClock::at("2026-09-20T12:06:00Z");
        for outcome in round(&sessions, &watches, &clock) {
            outcome.apply(&mut watches, later);
        }
        assert_eq!(sessions.texts().len(), PUSH_BUDGET + 1);
        assert!(sessions.texts()[PUSH_BUDGET].starts_with("inkling: 2 changes"));
    }

    /// Green and attached, so the next reading is the only news.
    fn green_and_attached() -> Watches {
        let mut watches = Watches::default();
        watches.watch(&pr(3), "s", forever(), now());
        read(&mut watches, State::Open, CheckState::Success, 0);
        watches.attach("s", address("/tmp/a"), now());
        watches
    }

    fn read(watches: &mut Watches, state: State, checks: CheckState, seconds: i64) {
        let at = now() + TimeDelta::seconds(seconds);
        watches.record(&[(pr(3), sighting(state, Some(checks)))], at);
    }

    #[test]
    fn red_waits_for_a_second_reading_that_still_says_red() {
        let mut watches = green_and_attached();
        read(&mut watches, State::Open, CheckState::Failure, 10);
        read(&mut watches, State::Approved, CheckState::Failure, 20);

        let sessions = FakeSessions::default();
        deliver(&sessions, &mut watches);
        assert!(
            sessions.texts().is_empty(),
            "red not yet known to last, and the approval queues behind it: {:?}",
            sessions.texts()
        );

        // Read again a minute on, still red: now it is news.
        read(&mut watches, State::Approved, CheckState::Failure, 70);
        deliver(&sessions, &mut watches);
        let texts = sessions.texts();
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(texts[0].contains("success → failure"), "{texts:?}");
        assert!(texts[0].contains("open → approved"), "{texts:?}");
    }

    #[test]
    fn red_nothing_can_read_again_is_pushed_in_the_end() {
        let mut watches = green_and_attached();
        read(&mut watches, State::Open, CheckState::Failure, 0);
        let sessions = FakeSessions::default();
        let after = |watches: &Watches, wait: TimeDelta| {
            let clock = FixedClock::at(&now().to_rfc3339());
            clock.advance(wait);
            round(&sessions, watches, &clock);
            sessions.texts().len()
        };
        assert_eq!(after(&watches, RED_UNSETTLED), 0, "asleep, not unreadable");
        watches.failed(&[pr(3)]);
        assert_eq!(after(&watches, RED_UNSETTLED - TimeDelta::seconds(1)), 0);
        assert_eq!(after(&watches, RED_UNSETTLED), 1);
    }

    #[test]
    fn red_that_a_retry_cleared_is_never_pushed() {
        // Buildkite marks a build red while a retry is still running, and the
        // retry passing takes it back.
        let mut watches = green_and_attached();
        let sessions = FakeSessions::default();

        read(&mut watches, State::Open, CheckState::Failure, 10);
        deliver(&sessions, &mut watches);
        read(&mut watches, State::Open, CheckState::Pending, 70);
        deliver(&sessions, &mut watches);
        assert!(sessions.texts().is_empty(), "{:?}", sessions.texts());

        read(&mut watches, State::Open, CheckState::Success, 300);
        deliver(&sessions, &mut watches);
        assert_eq!(
            sessions.texts(),
            ["inkling: github.com/dpep/inkling#3 | checks pending → success"]
        );
    }

    #[test]
    fn red_on_a_watch_that_is_gone_is_pushed_rather_than_held_forever() {
        let mut watches = green_and_attached();
        read(&mut watches, State::Open, CheckState::Failure, 10);
        watches.watches.clear();

        let sessions = FakeSessions::default();
        deliver(&sessions, &mut watches);
        assert_eq!(sessions.texts().len(), 1, "{:?}", sessions.texts());
    }

    #[test]
    fn a_gone_address_is_detached_and_its_events_stay_pullable() {
        // A session that exited without detaching. The push is lost, the news
        // is not: it is still owed to that cursor when the session comes back.
        let mut watches = watching();
        watches.attach("s", address("/tmp/a"), now());
        moved(&mut watches, State::Approved);

        let sessions = FakeSessions::default();
        sessions.set("/tmp/a", Reaction::Gone);
        let outcomes = deliver(&sessions, &mut watches);

        assert!(outcomes[0].detach);
        assert!(watches.attached().is_empty(), "nowhere left to push");
        assert_eq!(
            watches.take("s", now()).len(),
            1,
            "and the transition survived the failed push"
        );
    }

    #[test]
    fn an_unsubscribed_session_is_probed_not_pushed() {
        let mut watches = watching();
        watches.attach("s", address("/tmp/a"), now());
        watches.unsubscribe("s");
        moved(&mut watches, State::Approved);

        let sessions = FakeSessions::default();
        deliver(&sessions, &mut watches);
        assert!(sessions.texts().is_empty(), "{:?}", sessions.texts());
        assert_eq!(sessions.probes.borrow().len(), 1);
        assert!(
            should_serve(&watches, now()),
            "its watches still need reading"
        );
        assert_eq!(watches.take("s", now()).len(), 1, "the prompt shows it");
    }

    #[test]
    fn a_busy_session_keeps_both_its_address_and_its_place() {
        // A timeout says nothing about whether the session is still there, so
        // the next tick tries the same message again.
        let mut watches = watching();
        watches.attach("s", address("/tmp/a"), now());
        moved(&mut watches, State::Approved);

        let sessions = FakeSessions::default();
        sessions.set("/tmp/a", Reaction::Busy);
        deliver(&sessions, &mut watches);

        assert_eq!(watches.attached().len(), 1);
        assert_eq!(watches.attached()[0].2, 0, "the cursor did not move");
    }

    #[test]
    fn delivery_stops_at_the_first_failure() {
        // The cursor is one number: writing the third message after the
        // second failed would mark the second delivered along with it.
        let mut watches = watching();
        watches.attach("s", address("/tmp/a"), now());
        moved(&mut watches, State::Approved);
        moved(&mut watches, State::Merged);

        let sessions = FakeSessions::default();
        sessions.set("/tmp/a", Reaction::Busy);
        deliver(&sessions, &mut watches);

        assert!(sessions.texts().is_empty());
        assert_eq!(
            watches.take("s", now()).len(),
            2,
            "both are still owed, in order"
        );
    }

    #[test]
    fn a_subscriber_owed_nothing_is_asked_after_rather_than_written_to() {
        let mut watches = watching();
        watches.attach("s", address("/tmp/a"), now());

        let sessions = FakeSessions::default();
        let outcomes = deliver(&sessions, &mut watches);

        assert!(outcomes[0].probed);
        assert_eq!(sessions.probes.borrow().len(), 1);
        assert!(
            sessions.texts().is_empty(),
            "a probe that said something would start a turn"
        );
    }

    #[test]
    fn a_session_that_answers_a_probe_is_alive() {
        // A session waiting on something is silent by definition; answering
        // is the sign of life it can give.
        let mut watches = watching();
        watches.attach("s", address("/tmp/a"), now() - TimeDelta::days(3));

        deliver(&FakeSessions::default(), &mut watches);
        assert_eq!(watches.subscribers["s"].seen_at, now());
    }

    #[test]
    fn a_probe_that_did_not_land_is_no_sign_of_life() {
        // A transient failure keeps the address but heard nothing back, or a
        // session that never answers would never be forgotten.
        let mut watches = watching();
        let then = now() - TimeDelta::days(3);
        watches.attach("s", address("/tmp/a"), then);
        let sessions = FakeSessions::default();
        sessions.set("/tmp/a", Reaction::Busy);

        deliver(&sessions, &mut watches);
        assert_eq!(watches.subscribers["s"].seen_at, then);
        assert_eq!(watches.attached().len(), 1);
    }

    #[test]
    fn a_stale_probe_does_not_detach_the_session_that_resumed_meanwhile() {
        // A tick probes a snapshot read outside the lock. If the session
        // crashed and `claude --resume` attached a new socket in between,
        // the old socket's silence says nothing about the new one.
        let mut watches = watching();
        watches.attach("s", address("/tmp/old"), now());
        let snapshot = watches.clone();
        let sessions = FakeSessions::default();
        sessions.set("/tmp/old", Reaction::Gone);
        let outcomes = round(&sessions, &snapshot, &clock());

        watches.attach("s", address("/tmp/new"), now());
        for outcome in &outcomes {
            outcome.apply(&mut watches, now());
        }

        assert_eq!(
            watches
                .attached()
                .first()
                .map(|(_, a, _)| a.path().to_path_buf()),
            Some(PathBuf::from("/tmp/new"))
        );
        assert!(!watches.paused(&watches.watches["github.com/dpep/inkling#3"]));
    }

    #[test]
    fn a_probe_that_finds_nobody_detaches_before_there_is_news_to_lose() {
        let mut watches = watching();
        watches.attach("s", address("/tmp/a"), now());

        let sessions = FakeSessions::default();
        sessions.set("/tmp/a", Reaction::Gone);
        deliver(&sessions, &mut watches);

        assert!(watches.attached().is_empty());
        assert!(
            watches.subscribers.contains_key("s"),
            "the cursor outlives the address"
        );
    }

    #[test]
    fn a_server_needs_both_a_listener_and_something_that_can_still_move() {
        let mut watches = watching();
        assert!(!should_serve(&watches, now()), "nobody is listening");

        watches.attach("s", address("/tmp/a"), now());
        assert!(should_serve(&watches, now()));

        // The pull request merges, so its watch drops itself.
        moved(&mut watches, State::Merged);
        assert!(
            !should_serve(&watches, now()),
            "nothing left that could move"
        );
    }

    #[test]
    fn an_expired_watch_is_not_a_reason_to_keep_serving() {
        let mut watches = Watches::default();
        watches.watch(&pr(3), "s", now() - TimeDelta::minutes(1), now());
        watches.attach("s", address("/tmp/a"), now());

        assert!(!should_serve(&watches, now()));
    }

    #[test]
    fn a_message_says_what_moved_and_nothing_anyone_else_wrote() {
        let mut watches = watching();
        moved(&mut watches, State::Approved);
        let text = message(&watches.events[0]);

        assert_eq!(
            text,
            "inkling: github.com/dpep/inkling#3 | state open → approved"
        );
        assert!(
            !text.contains("session socket"),
            "the title is somebody else's prose: {text}"
        );
    }

    #[test]
    fn an_approval_says_who_gave_it() {
        let mut watches = watching();
        watches.record(
            &[(
                pr(3),
                Sighting {
                    by: Actors {
                        approved: vec!["@alice".into(), "buildsworth (bot)".into()],
                        ..Default::default()
                    },
                    ..sighting(State::Approved, None)
                },
            )],
            now(),
        );
        assert_eq!(
            message(&watches.events[0]),
            "inkling: github.com/dpep/inkling#3 | state open → approved by @alice and buildsworth (bot)"
        );
    }

    fn went_red(job: Option<u64>) -> String {
        let mut watches = watching();
        watches.record(
            &[(pr(3), sighting(State::Open, Some(CheckState::Pending)))],
            now(),
        );
        watches.record(
            &[(
                pr(3),
                Sighting {
                    failing: Some(FailedCheck {
                        name: "test / build".into(),
                        job,
                    }),
                    ..sighting(State::Open, Some(CheckState::Failure))
                },
            )],
            now(),
        );
        message(watches.events.last().unwrap())
    }

    #[test]
    fn a_red_actions_job_names_the_job_whose_log_says_why() {
        assert_eq!(
            went_red(Some(106192233819)),
            "inkling: github.com/dpep/inkling#3 | checks pending → failure: test / build \
             (job 106192233819)"
        );
    }

    #[test]
    fn a_red_check_with_no_job_behind_it_names_only_the_check() {
        assert_eq!(
            went_red(None),
            "inkling: github.com/dpep/inkling#3 | checks pending → failure: test / build"
        );
    }

    #[test]
    fn a_green_suite_suggests_nothing_because_there_is_nothing_to_look_at() {
        let mut watches = watching();
        watches.record(
            &[(pr(3), sighting(State::Open, Some(CheckState::Pending)))],
            now(),
        );
        watches.record(
            &[(pr(3), sighting(State::Open, Some(CheckState::Success)))],
            now(),
        );

        let text = message(watches.events.last().unwrap());
        assert_eq!(
            text,
            "inkling: github.com/dpep/inkling#3 | checks pending → success"
        );
    }

    #[test]
    fn an_issue_reads_the_same_way_without_a_command() {
        let mut watches = Watches::default();
        let key = Reference::JiraIssue { key: "AI-1".into() };
        watches.watch(&key, "s", forever(), now());
        let issue = |status: &str| {
            Sighting::new(
                Standing::JiraIssue {
                    status: status.into(),
                    category: crate::domain::watch::Category::Indeterminate,
                },
                "Try the watch feature",
            )
        };
        watches.record(&[(key.clone(), issue("To Do"))], now());
        watches.record(&[(key, issue("In Review"))], now());

        assert_eq!(
            message(&watches.events[0]),
            "inkling: AI-1 | status To Do → In Review"
        );
    }

    #[test]
    fn a_detached_subscriber_keeps_its_cursor_for_a_week_of_silence() {
        // The idle session this feature is for: it pushed a PR and is waiting,
        // so it says nothing for hours. Its address must not age out from
        // under it on the event log's clock.
        let mut watches = watching();
        watches.attach("s", address("/tmp/a"), now());

        watches.collect_garbage(now() + RETENTION + TimeDelta::hours(1), RETENTION);
        assert_eq!(watches.attached().len(), 1);
    }
}
