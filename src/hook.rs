//! What inkling does when Claude Code calls one of its hooks.

use crate::{
    Common, HookEvent, Reading, SOCKET_ENV, ensure_serving, poll, reader, recall_store,
    serve_config, stamp, subscribe, unsubscribe, watch_store,
};
use chrono::{DateTime, SubsecRound, TimeDelta, Utc};
use inkling::adapters::github::GitHubProvider;
use inkling::adapters::slack_claude;
use inkling::config::Config;
use inkling::ports::{Clock, SystemClock};
use inkling::secret::Secret;

/// Claude Code's hook payload. Only the fields inkling needs — the rest is
/// somebody else's business and may change without notice, which is why the
/// tool's own input and result stay untyped.
#[derive(serde::Deserialize)]
struct HookInput {
    #[serde(default)]
    session_id: String,
    /// `SessionStart` only: startup, resume, clear, compact or fork.
    #[serde(default)]
    source: String,
    #[serde(default)]
    tool_name: String,
    #[serde(default)]
    tool_use_id: String,
    #[serde(default)]
    tool_input: serde_json::Value,
    #[serde(default)]
    tool_response: serde_json::Value,
    /// `PostToolUseFailure` only, in place of a response: for Bash, the exit
    /// code and then everything the command printed.
    #[serde(default)]
    error: String,
    #[serde(default)]
    cwd: String,
}

impl HookInput {
    /// Whether the tool call failed. A Bash line fails as a whole when its
    /// last command does, whatever the ones before it got done.
    fn failed(&self) -> bool {
        !self.error.is_empty()
    }

    /// Whether the command is still running: the hook for one sent to the
    /// background fires as it starts (recorded with 2.1.351).
    fn in_background(&self) -> bool {
        !field(&self.tool_response, "backgroundTaskId").is_empty()
    }
}

fn field<'a>(value: &'a serde_json::Value, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
}

/// How long a hook waits for its payload.
///
/// Claude Code writes the payload and closes stdin, so this never fires in
/// practice. It is here because the failure it prevents is the worst shape a
/// hook has: one that hangs the session waiting for a write nobody is going to
/// make. Generous, because the cost of firing early is a hook that does
/// nothing.
const PAYLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Do `work`, or give up on it once `budget` has passed.
///
/// On a thread, because the alternative is bounding every step a poll is made
/// of — a token subprocess, an HTTP request, one `acli` per issue — and the
/// sum of those bounds is not a bound worth having. The process exits either
/// way, so work still in flight costs one thread until then; abandoning a poll
/// loses its own request and nothing else, since every write it might still
/// make lands under the store's lock by rename.
fn within<T: Send + 'static>(
    budget: std::time::Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (done, waiting) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(work());
    });
    waiting.recv_timeout(budget).ok()
}

/// The hook payload, or nothing within `timeout`.
fn payload<R: std::io::Read + Send + 'static>(
    source: R,
    timeout: std::time::Duration,
) -> Result<String, String> {
    within(timeout, move || {
        let mut raw = String::new();
        let mut source = source;
        std::io::Read::read_to_string(&mut source, &mut raw)
            .map(|_| raw)
            .map_err(|e| e.to_string())
    })
    .unwrap_or_else(|| {
        Err(format!(
            "no hook payload on stdin within {}",
            humantime::format_duration(timeout)
        ))
    })
}

/// Whether this process is a hook of the bridge's own `claude -p` child. That
/// child is a Claude Code session running the user's hooks; inkling's must do
/// nothing there, or every Slack read subscribes a throwaway session and the
/// watch it was reading for gets a sibling.
pub(crate) fn inside_bridge(marker: Option<std::ffi::OsString>) -> bool {
    marker.is_some_and(|value| !value.is_empty())
}

/// Run a hook, and cost the calling session nothing whatever happens.
///
/// A hook's exit code is a decision in Claude Code's protocol, not a status: 2
/// on `UserPromptSubmit` erases the user's prompt, and 2 on `SessionStart`
/// blocks the session. So the answer is always 0, and that has to hold for the
/// failures the body below never gets to see — a config that won't parse, and a
/// panic.
pub(crate) fn swallowing(event: HookEvent, run: impl FnOnce() -> Result<(), String>) -> i32 {
    // The default hook writes to stderr, which is noise in somebody's
    // transcript; whoever is debugging this is reading the log.
    std::panic::set_hook(Box::new(|panicked| {
        tracing::error!(%panicked, "panicked");
    }));
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
    let _ = std::panic::take_hook();

    match ran {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(event = event.as_str(), error, "hook failed"),
        // The panic itself was logged by the hook above.
        Err(_) => tracing::error!(event = event.as_str(), "hook panicked"),
    }
    0
}

/// How long a prompt hook will spend looking upstream before answering with
/// what it already has.
///
/// A real poll of 14 references measured 1.65s (docs/watching.md), so this
/// covers the honest case and cuts the pathological one: a `gh auth token`
/// waiting on a keychain, an `acli` that never returns. Giving up costs a
/// refresh, not a message — the feed is complete either way, and a resident
/// server is what is supposed to be paying for this.
const REFRESH_BUDGET: std::time::Duration = std::time::Duration::from_secs(3);

/// Look upstream on the prompt path, or don't, and say which.
fn refresh_within(
    budget: std::time::Duration,
    config: Config,
    path: &std::path::Path,
    recall: inkling::recall::Recall,
    refresh: TimeDelta,
) {
    let path = path.to_path_buf();
    let polled = within(budget, move || {
        let store = inkling::adapters::watches_json::WatchStore::new(path);
        poll(
            &config,
            &store,
            &recall,
            &SystemClock,
            Reading::Stale(refresh),
            None,
            "prompt",
        )
    });
    match polled {
        Some(Ok(_)) => {}
        Some(Err(error)) => tracing::warn!(%error, "could not refresh watches"),
        None => tracing::warn!(
            budget_ms = budget.as_millis() as u64,
            "gave up refreshing watches; answering with what is already known"
        ),
    }
}

/// Do what a hook asks, or say why not. The caller swallows the error.
pub(crate) fn hook(event: HookEvent, config: &Config, common: &Common) -> Result<(), String> {
    let raw = payload(std::io::stdin(), PAYLOAD_TIMEOUT)?;
    let input: HookInput = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    if input.session_id.is_empty() {
        return Err("the hook payload carried no session_id".to_string());
    }

    let clock = SystemClock;
    let watches = watch_store(common);
    match event {
        HookEvent::SessionStart => {
            subscribe(
                &input.session_id,
                config,
                common,
                unmutes_at_start(&input.source),
            )?;
            Ok(())
        }
        HookEvent::SessionEnd => {
            // Not asked for: a session that is still there (a resume) gets
            // attached again by its next hook.
            unsubscribe(&input.session_id, common, false)?;
            Ok(())
        }
        HookEvent::PreTool => pre_tool(&input, config, common),
        HookEvent::PostTool => {
            revive(&input.session_id, config, common);
            post_tool(&input, config, common)
        }
        HookEvent::Prompt => {
            revive(&input.session_id, config, common);
            // The pull leg, and the reason push is allowed to be lossy: if a
            // message was held or refused, this is where it turns up.
            let refresh = TimeDelta::seconds(60);
            let serve = serve_config(config, common);
            let server = inkling::serve::read_status(&serve);
            if refreshes_at_prompt(
                &server,
                serve.interval,
                &watches.read(),
                clock.now(),
                refresh,
            ) {
                refresh_within(
                    REFRESH_BUDGET,
                    config.clone(),
                    watches.path(),
                    recall_store(common),
                    refresh,
                );
            }
            let due = watches
                .update(clock.now(), |file| {
                    file.take(&input.session_id, clock.now())
                })
                .map_err(|e| e.to_string())?;
            if let Some(news) = news(&due, &input.session_id) {
                println!("{news}");
            }
            Ok(())
        }
    }
}

/// Whether the prompt hook looks upstream itself: only when something is due
/// and no server is ticking. A server keeps readings fresh, and a refresh
/// abandoned at its budget leaves its `acli` children running, since what
/// times them out is a thread of this short-lived process.
fn refreshes_at_prompt(
    server: &inkling::serve::Status,
    interval: std::time::Duration,
    watches: &inkling::adapters::watches_json::Watches,
    now: DateTime<Utc>,
    floor: TimeDelta,
) -> bool {
    inkling::watch::due_without_bridge(watches, now, floor) && !server.ticking(now, interval)
}

/// Whether `SessionStart` undoes an unsubscribe: starting or resuming the
/// session does; a compaction, the same session carrying on, doesn't.
fn unmutes_at_start(source: &str) -> bool {
    matches!(source, "startup" | "resume")
}

/// What a prompt owes the session, worded and grouped as a push is, so news
/// reads the same whichever way it arrived. `None` when nothing is owed: this
/// runs on every prompt, and the common case must add nothing to it.
///
/// What the session did itself is no news to it, here or pushed. A comment is
/// told: it is known only by its account, so it may be the person's.
fn news(due: &[inkling::domain::watch::Event], reader: &str) -> Option<String> {
    use inkling::domain::watch::Axis;
    let due: Vec<_> = due
        .iter()
        .filter(|event| event.axis == Axis::Comments || !event.receipt_for.contains(reader))
        .collect();
    (!due.is_empty()).then(|| inkling::push::digest(&due))
}

/// How long the `post-tool` hook will wait on GitHub to say which pull
/// requests a push updated. The hook runs async, so a session never waits on
/// this; it is here so a hung `gh auth token` or request can't keep the
/// process alive, like every other hook path.
const PUSH_LOOKUP_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

/// What a tool call was about, as `noticed` found it.
#[derive(Default)]
struct Noticed {
    touched: Vec<(
        inkling::domain::model::Reference,
        inkling::domain::detect::Why,
    )>,
    pushed: Vec<inkling::domain::detect::Pushed>,
    receipts: Vec<inkling::domain::watch::Receipt>,
}

/// What a tool call was about: from Bash, a pull request named by URL, an
/// issue named to `acli`, a branch `git push` updated, or a message
/// `chat.postMessage` posted; from the Slack MCP send tool, the message it
/// posted. A post, a reaction added through the MCP react tool, or a command
/// that moves a pull request or issue (`gh pr merge`, a Jira transition) is
/// also a receipt: what the session did itself.
///
/// Of a command that failed, only what its output proves it made or pushed is
/// watched: its arguments may name nothing real. Its receipts all stand, since
/// the next reading clears one that moved nothing.
///
/// Cheapest checks first, and in this order: this runs after every tool call,
/// and the overwhelming majority of them have nothing to do with any of it.
fn noticed(input: &HookInput, config: &Config) -> Noticed {
    use inkling::domain::detect::{self, Why};
    use inkling::domain::slack;
    if input.tool_name != "Bash" {
        // Nothing else does half of what it was asked.
        if input.failed() {
            return Noticed::default();
        }
        let tools = slack_claude::ToolNames::new(config.slack.mcp.as_ref());
        if input.tool_name == tools.react {
            let reacted = slack::reacted_via_tool(&input.tool_input);
            return Noticed {
                receipts: reacted.into_iter().collect(),
                ..Noticed::default()
            };
        }
        let posted = match input.tool_name == tools.send {
            true => slack::posted_via_tool(&input.tool_input, &input.tool_response),
            false => None,
        };
        let receipts = posted.iter().filter_map(slack::receipt).collect();
        return Noticed {
            touched: posted.map(|r| (r, Why::SlackSend)).into_iter().collect(),
            pushed: Vec::new(),
            receipts,
        };
    }
    let command = field(&input.tool_input, "command");
    if !detect::worth_reading(command) && !command.contains(slack::POST_METHOD) {
        return Noticed::default();
    }
    let stdout = field(&input.tool_response, "stdout");
    let output = match input.failed() {
        true => input.error.clone(),
        false => format!("{stdout}\n{}", field(&input.tool_response, "stderr")),
    };
    let mut touched = detect::touched(command, &output, &config.github.hosts);
    let pushed = detect::pushed(command, &output, &config.github.hosts);
    if input.failed() {
        // What ran before the failure may print other people's links: a push
        // has to have landed, and `gh pr create` prints its link alone.
        touched.retain(|(reference, why)| match why {
            Why::Create => prints_alone(&output, reference, &config.github.hosts),
            Why::Push => !pushed.is_empty(),
            _ => false,
        });
    }
    let posted = slack::posted_via_api(command, stdout);
    let mut receipts: Vec<_> = posted.iter().filter_map(slack::receipt).collect();
    receipts.extend(moved(input, config, false));
    touched.extend(posted.map(|r| (r, Why::ChatPost)));
    Noticed {
        touched,
        pushed,
        receipts,
    }
}

/// Whether a line of `output` is `reference`'s link and nothing else, other
/// than the one `gh pr create` fails with: that pull request already exists.
fn prints_alone(
    output: &str,
    reference: &inkling::domain::model::Reference,
    hosts: &[String],
) -> bool {
    !output.contains("already exists:")
        && output.lines().map(str::trim).any(|line| {
            !line.contains(char::is_whitespace)
                && inkling::domain::detect::detect(line, hosts) == [reference.clone()]
        })
}

/// The merges and transitions a Bash command makes, or is about to.
fn moved(
    input: &HookInput,
    config: &Config,
    about_to: bool,
) -> Vec<inkling::domain::watch::Receipt> {
    use inkling::domain::detect;
    let command = field(&input.tool_input, "command");
    if input.tool_name != "Bash" || !detect::worth_reading(command) {
        return Vec::new();
    }
    detect::acted(command, &config.github.hosts, || {
        // Read before the line has run, the branch is still the one it leaves.
        let early = about_to && detect::changes_branch(command);
        (!early).then(|| current_branch(&input.cwd)).flatten()
    })
}

/// Note a merge or transition before it happens. By the time `post-tool` runs
/// a poll can have seen it and pushed it, and a merge on the current branch
/// has deleted the branch that named it.
fn pre_tool(input: &HookInput, config: &Config, common: &Common) -> Result<(), String> {
    let receipts = moved(input, config, true);
    if receipts.is_empty() || input.tool_use_id.is_empty() {
        return Ok(());
    }
    let clock = SystemClock;
    let watches = watch_store(common);
    let owner = reader(None, &input.session_id, &watches.read());
    watches
        .update(clock.now(), |file| {
            file.running(&owner, &receipts, &input.tool_use_id, clock.now())
        })
        .map_err(|e| e.to_string())
}

/// What recall keeps of a tool call: what the session did with each thing it
/// touched, and what it wrote.
///
/// A pass of its own over what `noticed` found, plus the words, which nothing
/// that decides what to watch ever reads: a link inside a description must
/// not start a watch (`detect::arguments`). Only the session's own words —
/// the command it ran or the message it sent — never what a command printed
/// (docs/watching.md, "Recall").
fn captured(
    input: &HookInput,
    config: &Config,
    touched: &[(
        inkling::domain::model::Reference,
        inkling::domain::detect::Why,
    )],
    receipts: &[inkling::domain::watch::Receipt],
) -> Vec<inkling::recall::Note> {
    use inkling::domain::detect::{Named, Why};
    use inkling::domain::model::Reference;
    use inkling::domain::watch::Receipt;
    use inkling::recall::Note;
    let did = |reference: &Reference, action: &str| Note::Did {
        reference: reference.clone(),
        action: action.to_string(),
    };
    let mut notes: Vec<Note> = touched
        .iter()
        .map(|(reference, why)| did(reference, why.action()))
        .collect();
    if input.failed() {
        return notes;
    }
    for receipt in receipts {
        match receipt {
            Receipt::Reacted { channel, ts, emoji } => notes.push(did(
                &Reference::SlackMessage {
                    channel: channel.clone(),
                    ts: ts.clone(),
                    thread: None,
                },
                &format!("reacted :{emoji}:"),
            )),
            Receipt::Moved {
                named: Named::Reference(reference @ Reference::JiraIssue { .. }),
                ..
            } => notes.push(did(reference, "transitioned")),
            // A post is already in `touched`; a merge by number or branch
            // names nothing recall can key.
            _ => {}
        }
    }
    let tools = slack_claude::ToolNames::new(config.slack.mcp.as_ref());
    if input.tool_name == tools.send {
        let text = field(&input.tool_input, "message").trim();
        // A message has no title, so it is called what it starts with.
        let title = text.lines().next().map(|line| line.trim().to_string());
        for (reference, _) in touched.iter().filter(|_| !text.is_empty()) {
            notes.push(Note::Said {
                reference: reference.clone(),
                action: "wrote".into(),
                title: title.clone(),
                text: text.to_string(),
            });
        }
    }
    let command = field(&input.tool_input, "command");
    if input.tool_name == "Bash" && inkling::domain::detect::worth_reading(command) {
        let created = touched
            .iter()
            .find(|(_, why)| *why == Why::Create)
            .map(|(reference, _)| reference);
        for said in inkling::domain::said::said(command, created, &config.github.hosts) {
            notes.push(Note::Said {
                reference: said.reference,
                action: "wrote".into(),
                title: said.title,
                text: said.text,
            });
        }
    }
    notes
}

/// The branch checked out where the session's Bash runs, which is what `gh pr
/// merge` alone acts on. Nothing when detached, not a repository, or slow.
fn current_branch(cwd: &str) -> Option<String> {
    if cwd.is_empty() {
        return None;
    }
    let mut git = std::process::Command::new("git");
    git.args(["-C", cwd, "symbolic-ref", "--quiet", "--short", "HEAD"]);
    let output = inkling::subprocess::output_within(&mut git, CURRENT_BRANCH_BUDGET).ok()?;
    let branch = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (output.status.success() && !branch.is_empty()).then_some(branch)
}

const CURRENT_BRANCH_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

/// Watch what a tool call was about — see `noticed`.
///
/// A push is matched against this session's own watches first, which costs
/// nothing and is the common case — the second push to a branch. Only a
/// branch none of them has, and that GitHub didn't just offer to open a pull
/// request for, is looked up.
fn post_tool(input: &HookInput, config: &Config, common: &Common) -> Result<(), String> {
    use inkling::domain::detect;
    use inkling::domain::watch::Receipt;
    let Noticed {
        touched,
        pushed,
        receipts,
    } = noticed(input, config);
    let recall = recall_store(common);
    let notes = captured(input, config, &touched, &receipts);
    if touched.is_empty() && pushed.is_empty() && receipts.is_empty() {
        recall.notes(Utc::now(), &input.session_id, &notes);
        return Ok(());
    }

    let clock = SystemClock;
    let watches = watch_store(common);
    // The session that will actually be pushed to, falling back to the one
    // the payload names — never `cli`, since a watch made by a session
    // belongs to it even if nothing is attached yet.
    let owner = reader(None, &input.session_id, &watches.read());
    let deadline = (clock.now() + inkling::adapters::watches_json::WATCH_TTL).trunc_subsecs(0);
    let updated = watches.update(clock.now(), |file| {
        let mut fresh = Vec::new();
        for (reference, why) in &touched {
            if file.watch(reference, &owner, deadline, clock.now()) {
                fresh.push((reference.clone(), *why));
            }
        }
        let call = input.tool_use_id.as_str();
        let known = !call.is_empty();
        if known {
            // What `pre-tool` couldn't note: the watch is new, or that hook
            // isn't installed.
            file.running(&owner, &receipts, call, clock.now());
        }
        for receipt in &receipts {
            if !(known && matches!(receipt, Receipt::Moved { .. })) {
                file.receipt(&owner, receipt, clock.now());
            }
        }
        if !call.is_empty() && !input.in_background() {
            file.ran(&owner, call, clock.now());
        }
        let (stirred, unknown) = file.stir_pushed(&pushed, &owner, deadline, clock.now());
        (fresh, stirred, unknown)
    });
    // Only now: recall waiting out its busy timeout must not delay a watch.
    recall.notes(Utc::now(), &input.session_id, &notes);
    let (mut fresh, stirred, unknown) = updated.map_err(|e| e.to_string())?;
    for (reference, branch) in &stirred {
        tracing::info!(%reference, owner, branch, "watch stirred by a push");
    }
    for push in pushed.iter().filter(|push| push.invited) {
        tracing::info!(
            repo = push.repository(),
            branch = push.branch,
            "push has no pull request yet; nothing to watch"
        );
    }

    // Found by asking, so bounded by what one tool call may register.
    let room = detect::MAX_REFERENCES.saturating_sub(touched.len());
    let found: Vec<_> = look_up_pushes(config, unknown)
        .into_iter()
        .take(room)
        .collect();
    if !found.is_empty() {
        let looked_up = watches
            .update(clock.now(), |file| {
                let mut new = Vec::new();
                for (reference, head) in &found {
                    let fresh = file.watch(reference, &owner, deadline, clock.now());
                    file.remember_head(reference, head.clone());
                    if fresh {
                        new.push((reference.clone(), detect::Why::Push));
                    }
                }
                new
            })
            .map_err(|e| e.to_string())?;
        fresh.extend(looked_up);
    }

    let pushes: Vec<_> = stirred
        .iter()
        .map(|(reference, _)| reference)
        .chain(found.iter().map(|(reference, _)| reference))
        .map(|reference| inkling::recall::Note::Did {
            reference: reference.clone(),
            action: "pushed".into(),
        })
        .collect();
    recall.notes(Utc::now(), &input.session_id, &pushes);

    // Only what is new. The same command run in a loop refreshes a deadline
    // and says nothing, or the log becomes the loop.
    for (reference, why) in &fresh {
        tracing::info!(
            %reference,
            owner,
            tool = input.tool_name,
            matched = why.as_str(),
            deadline = stamp(deadline),
            "watch registered automatically"
        );
    }
    if touched.is_empty() && stirred.is_empty() && found.is_empty() {
        return Ok(());
    }
    // Deliberately no baseline read here: the server's next tick reads it — a
    // watch that has never been read is due immediately — and if the
    // reference turns out to be already merged, that first reading drops the
    // watch without emitting anything.
    ensure_serving(config, common, "post-tool");
    Ok(())
}

/// The open pull requests these pushes updated, asked of GitHub in one
/// request, or nothing within `PUSH_LOOKUP_BUDGET`. Failures are logged: a
/// push nobody could look up watches nothing, as it did before.
fn look_up_pushes(
    config: &Config,
    pushes: Vec<inkling::domain::detect::Pushed>,
) -> Vec<(
    inkling::domain::model::Reference,
    inkling::domain::watch::Head,
)> {
    if pushes.is_empty() {
        return Vec::new();
    }
    let started = std::time::Instant::now();
    let github = config.github.clone();
    let branches: Vec<String> = pushes
        .iter()
        .map(|push| format!("{}:{}", push.repository(), push.branch))
        .collect();
    let asked = within(PUSH_LOOKUP_BUDGET, move || {
        let token = Secret::resolve(github.token_env.as_deref(), github.token_command.as_deref())
            .map_err(|e| e.to_string())?;
        GitHubProvider::from_config(&github, token)
            .pushed_to(&pushes)
            .map_err(|e| e.to_string())
    });
    let elapsed_ms = started.elapsed().as_millis() as u64;
    match asked {
        Some(Ok(found)) => {
            tracing::info!(
                branches = branches.join(","),
                found = found.len(),
                elapsed_ms,
                "looked up the pull requests a push updated"
            );
            found
                .into_iter()
                .map(|(_, reference, head)| (reference, head))
                .collect()
        }
        Some(Err(error)) => {
            tracing::warn!(branches = branches.join(","), %error, "could not look up a push");
            Vec::new()
        }
        None => {
            tracing::warn!(
                branches = branches.join(","),
                budget_ms = PUSH_LOOKUP_BUDGET.as_millis() as u64,
                "gave up looking up a push"
            );
            Vec::new()
        }
    }
}

/// Attach again a session the store holds no address for, muted if it was.
/// Only a live session fires hooks, and a probe can be wrong: macOS refuses a
/// connection to a listener whose backlog is full exactly as it does to a
/// dead one.
fn revive(id: &str, config: &Config, common: &Common) {
    let Some(socket) = std::env::var_os(SOCKET_ENV) else {
        return;
    };
    if !watch_store(common).lost_address(id, std::path::Path::new(&socket)) {
        return;
    }
    match subscribe(id, config, common, false) {
        Ok(_) => tracing::info!(
            subscriber = id,
            "a session with no address fired a hook; attached again"
        ),
        Err(error) => tracing::warn!(subscriber = id, error, "could not attach again"),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Config, HookEvent, HookInput, captured, inside_bridge, news, noticed, payload, swallowing,
        within,
    };
    use crate::tests::{event, pr, pr42, slack_message};
    use chrono::{TimeDelta, Utc};
    use inkling::adapters::watches_json::Watches;
    use inkling::domain::watch::Receipt;

    #[test]
    fn only_a_return_to_the_session_undoes_an_unsubscribe() {
        // Regression: a compaction's SessionStart re-attached it.
        // A /clear needs no rule: Claude Code gives it a new session id.
        assert!(super::unmutes_at_start("startup"));
        assert!(super::unmutes_at_start("resume"));
        assert!(!super::unmutes_at_start("compact"));
        assert!(
            !super::unmutes_at_start(""),
            "an older Claude Code says nothing"
        );
    }

    #[test]
    fn the_prompt_hook_leaves_refreshing_to_a_running_server() {
        // Regression: a refresh abandoned at its budget left `acli`
        // children running, four more on every prompt.
        let interval = std::time::Duration::from_secs(15);
        let now = chrono::Utc::now();
        let floor = chrono::TimeDelta::seconds(60);
        let mut watches = Watches::default();
        watches.watch(&pr(3), "s-1", now + chrono::TimeDelta::hours(1), now);

        // A built Status rather than a real lock: a child forked by a
        // concurrent test holds every descriptor until it execs, so a dropped
        // lock can still read as held.
        let server = |running: bool, ago: std::time::Duration| inkling::serve::Status {
            running,
            record: Some(inkling::serve::Record {
                pid: 1,
                started_at: now - chrono::TimeDelta::hours(1),
                last_tick_at: Some(now - chrono::TimeDelta::from_std(ago).unwrap()),
                ticks: 1,
                failures: 0,
                last_error: None,
            }),
        };
        let refreshes =
            |status| super::refreshes_at_prompt(&status, interval, &watches, now, floor);
        assert!(!refreshes(server(true, interval)));
        // Regression: a server winding down holds the lock but no
        // longer ticks, and the prompt went quiet with it.
        assert!(
            refreshes(server(true, interval * 3)),
            "a server that stopped ticking keeps nothing fresh"
        );
        assert!(
            refreshes(server(false, interval)),
            "with no server, the prompt is all there is"
        );
    }

    #[test]
    fn news_pulled_at_a_prompt_reads_as_one_push() {
        use inkling::domain::watch::{Axis, Event};
        let message = inkling::domain::model::Reference::SlackMessage {
            channel: "C1".into(),
            ts: "1.000001".into(),
            thread: None,
        };
        let reaction = |seq: u64, emoji: &str| Event {
            seq,
            title: String::new(),
            ..event(
                message.clone(),
                Axis::Reactions,
                "0",
                "1",
                &format!(":{emoji}:"),
            )
        };
        assert_eq!(news(&[], "s"), None, "nothing owed prints nothing");
        let said = news(&[reaction(1, "dart"), reaction(2, "+1")], "s").unwrap();
        assert_eq!(said.lines().count(), 1, "{said}");
        assert!(said.contains("2 reactions :dart: :+1:"), "{said}");
    }

    #[test]
    fn a_prompt_leaves_out_what_the_session_did_itself() {
        use inkling::domain::watch::{Axis, Event};
        let mine = |axis, from, to| Event {
            receipt_for: ["s".to_string()].into(),
            ..event(pr42(), axis, from, to, "by @me")
        };
        let merged = [mine(Axis::State, "open", "merged")];
        assert_eq!(news(&merged, "s"), None);
        assert!(news(&merged, "t").is_some(), "another session's is news");
        let comment = [mine(Axis::Comments, "0", "1")];
        assert!(news(&comment, "s").is_some(), "maybe typed on the web");
    }

    #[test]
    fn a_hook_payload_that_never_arrives_does_not_hang_the_session() {
        // Claude Code always closes stdin, but a hook whose worst case is a
        // hung session has the wrong worst case.
        struct Silent;

        impl std::io::Read for Silent {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                std::thread::sleep(std::time::Duration::from_secs(2));
                Ok(0)
            }
        }

        let error = payload(Silent, std::time::Duration::from_millis(20)).unwrap_err();
        assert!(error.contains("within 20ms"), "{error}");
    }

    #[test]
    fn work_that_overruns_its_budget_is_left_behind() {
        // The refresh a prompt hook pays for: a `gh auth token` that never
        // returns, or an `acli` that hangs, must cost the prompt the budget
        // and not a second more.
        let started = std::time::Instant::now();
        let answer = within(std::time::Duration::from_millis(50), || {
            std::thread::sleep(std::time::Duration::from_secs(30));
            "too late"
        });

        assert_eq!(answer, None);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn work_that_finishes_in_time_comes_back() {
        assert_eq!(
            within(std::time::Duration::from_secs(5), || "in time"),
            Some("in time")
        );
    }

    #[test]
    fn a_hook_that_fails_costs_the_session_nothing() {
        // Exit codes are decisions in the hook protocol: 2 on
        // UserPromptSubmit erases the prompt, 2 on SessionStart blocks the
        // session. Nothing inkling can get wrong is worth either.
        assert_eq!(
            swallowing(HookEvent::Prompt, || Err("the config won't parse".into())),
            0
        );
    }

    #[test]
    fn a_hook_that_panics_costs_the_session_nothing() {
        assert_eq!(
            swallowing(HookEvent::Prompt, || panic!("somewhere deep")),
            0
        );
    }

    #[test]
    fn a_hook_payload_is_read_whole() {
        let json = r#"{"session_id":"abc","tool_name":"Bash"}"#;
        let read = payload(
            std::io::Cursor::new(json),
            std::time::Duration::from_secs(5),
        );
        assert_eq!(read.as_deref(), Ok(json));
    }

    #[test]
    fn hooks_do_nothing_inside_the_bridge_s_own_claude() {
        assert!(inside_bridge(Some("1".into())));
        assert!(!inside_bridge(None));
        assert!(!inside_bridge(Some("".into())), "set but empty is unset");
    }

    fn tool_call(json: serde_json::Value) -> HookInput {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn the_slack_send_tool_watches_what_it_posted() {
        let input = tool_call(serde_json::json!({
            "session_id": "s",
            "tool_name": "mcp__claude_ai_Slack__slack_send_message",
            "tool_input": {"channel_id": "C0123ABCD", "message": "ready for review?"},
            "tool_response": [{"type": "text", "text": "Message sent: https://acme.slack.com/archives/C0123ABCD/p1786596050245879"}]
        }));
        let super::Noticed {
            touched,
            pushed,
            receipts,
        } = noticed(&input, &Config::default());
        assert_eq!(
            touched,
            [(
                slack_message("C0123ABCD", "1786596050.245879"),
                inkling::domain::detect::Why::SlackSend
            )]
        );
        assert!(pushed.is_empty());
        assert_eq!(
            receipts,
            [Receipt::Posted {
                channel: "C0123ABCD".into(),
                ts: "1786596050.245879".into()
            }],
            "what the session posted is its own"
        );
    }

    #[test]
    fn a_reaction_the_session_added_is_a_receipt_and_watches_nothing() {
        let input = tool_call(serde_json::json!({
            "session_id": "s",
            "tool_name": "mcp__claude_ai_Slack__slack_add_reaction",
            "tool_input": {"channel_id": "C0123ABCD", "message_ts": "1786596050.245879", "emoji": ":Eyes:"},
            "tool_response": [{"type": "text", "text": "ok"}]
        }));
        let super::Noticed {
            touched, receipts, ..
        } = noticed(&input, &Config::default());
        assert!(touched.is_empty());
        assert_eq!(
            receipts,
            [Receipt::Reacted {
                channel: "C0123ABCD".into(),
                ts: "1786596050.245879".into(),
                emoji: "eyes".into()
            }]
        );
    }

    #[test]
    fn a_merge_run_on_the_current_branch_is_a_receipt_for_that_branch() {
        use inkling::domain::detect::Named;
        let dir = std::env::temp_dir().join(format!("inkling-acted-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = std::process::Command::new("git")
            .args(["init", "-q", "-b", "fix-it"])
            .arg(&dir)
            .status()
            .unwrap();
        assert!(git.success());
        let input = tool_call(serde_json::json!({
            "session_id": "s",
            "cwd": dir,
            "tool_name": "Bash",
            "tool_input": {"command": "gh pr merge --squash --delete-branch"},
            "tool_response": {"stdout": "", "stderr": ""}
        }));
        let super::Noticed {
            touched, receipts, ..
        } = noticed(&input, &Config::default());
        assert!(touched.is_empty());
        assert_eq!(
            receipts,
            [Receipt::Moved {
                named: Named::Branch {
                    branch: "fix-it".into(),
                    repo: None
                },
                axis: inkling::domain::watch::Axis::State,
                to: "merged".into(),
            }]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Bash call as Claude Code reports one that exited nonzero (recorded
    /// with 2.1.351).
    fn failed_call(command: &str, printed: &str) -> HookInput {
        tool_call(serde_json::json!({
            "session_id": "s",
            "hook_event_name": "PostToolUseFailure",
            "tool_name": "Bash",
            "tool_input": {"command": command},
            "error": format!("Exit code 1\n{printed}"),
            "is_interrupt": false
        }))
    }

    #[test]
    fn every_act_on_a_line_is_noted_without_the_pre_tool_hook() {
        let dir = std::env::temp_dir().join(format!("inkling-acts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str| dir.join(name).display().to_string();
        let cli = <crate::Cli as clap::Parser>::try_parse_from([
            "inkling",
            "status",
            "--watches",
            &file("watches.json"),
            "--state",
            &file("state.json"),
        ])
        .unwrap();
        let store = super::watch_store(&cli.common);
        let owner = super::reader(None, "s", &store.read());
        let now = Utc::now();
        store
            .update(now, |watches| {
                for key in ["AI-1", "AI-2"] {
                    let issue = inkling::domain::model::Reference::JiraIssue { key: key.into() };
                    watches.watch(&issue, &owner, now + TimeDelta::hours(1), now);
                }
            })
            .unwrap();
        let input = tool_call(serde_json::json!({
            "session_id": "s",
            "tool_name": "Bash",
            "tool_use_id": "call-1",
            "tool_input": {"command": "acli jira workitem transition --key AI-1,AI-2 --status Done"},
            "tool_response": {"stdout": "", "stderr": ""}
        }));
        super::post_tool(&input, &Config::default(), &cli.common).unwrap();

        let watches = store.read().watches;
        let acts: Vec<usize> = watches
            .values()
            .map(|watch| watch.receipts.values().map(|mine| mine.acted.len()).sum())
            .collect();
        assert_eq!(acts, [1, 1]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_branch_a_line_leaves_is_not_the_one_it_merges() {
        let about_to = |command: &str| {
            let input = tool_call(serde_json::json!({
                "session_id": "s",
                "tool_name": "Bash",
                // This checkout, whose branch doesn't matter: any is wrong.
                "cwd": env!("CARGO_MANIFEST_DIR"),
                "tool_input": {"command": command}
            }));
            super::moved(&input, &Config::default(), true)
        };
        for command in [
            "git checkout fix-it && gh pr merge --squash",
            "git switch fix-it; gh pr merge",
            "gh pr checkout 46 && gh pr merge",
        ] {
            let early = about_to(command);
            assert!(early.is_empty(), "{command}: {early:?}");
        }
        let named = "git switch main && gh pr merge 45";
        let early = about_to(named);
        assert_eq!(early.len(), 1);
    }

    #[test]
    fn a_merge_is_a_receipt_though_a_later_command_failed() {
        use inkling::domain::detect::Named;
        let merged = noticed(
            &failed_call("gh pr merge 45 --squash && cargo test", "test failed"),
            &Config::default(),
        );
        assert_eq!(
            merged.receipts,
            [Receipt::Moved {
                named: Named::Number {
                    number: 45,
                    repo: None
                },
                axis: inkling::domain::watch::Axis::State,
                to: "merged".into(),
            }]
        );
    }

    #[test]
    fn a_failed_command_watches_only_what_its_output_proves() {
        use inkling::domain::detect::Why;
        let url = "https://github.com/dpep/inkling/pull/12";
        let created = noticed(
            &failed_call("gh pr create --fill && cargo test", url),
            &Config::default(),
        );
        assert_eq!(
            created.touched,
            [(
                inkling::domain::model::Reference::pull_request(
                    "github.com",
                    "dpep",
                    "inkling",
                    12
                ),
                Why::Create
            )]
        );
        let pushed = noticed(
            &failed_call(
                "git push && cargo test",
                "To github.com:dpep/inkling.git\n   0d6376f..1a2b3c4  fix-it -> fix-it",
            ),
            &Config::default(),
        );
        assert_eq!(pushed.pushed.len(), 1);

        // The push never ran; the links are its tests' own output.
        let untested = failed_call("cargo test && git push", &format!("left: {url}"));
        assert!(noticed(&untested, &Config::default()).touched.is_empty());
        let untested = failed_call("cargo test && gh pr create", &format!("left: {url}"));
        assert!(noticed(&untested, &Config::default()).touched.is_empty());
        // Maybe a typo: nothing shows it exists.
        let viewed = failed_call(&format!("gh pr view {url}"), "Could not resolve");
        assert!(noticed(&viewed, &Config::default()).touched.is_empty());
    }

    #[test]
    fn a_failed_command_recalls_only_what_its_output_proves() {
        use inkling::recall::Note;
        let notes = |command, printed| {
            let input = failed_call(command, printed);
            let config = Config::default();
            let noticed = noticed(&input, &config);
            captured(&input, &config, &noticed.touched, &noticed.receipts)
        };
        assert_eq!(
            notes(
                "acli jira workitem transition --key AI-1 --status Done",
                "no"
            ),
            []
        );
        let created = notes(
            "gh pr create --title Recall --body words && cargo test",
            "https://github.com/dpep/inkling/pull/12",
        );
        assert!(
            matches!(created.as_slice(), [Note::Did { action, .. }] if action == "opened"),
            "{created:?}"
        );
    }

    #[test]
    fn another_tool_or_another_server_s_send_watches_nothing() {
        let input = tool_call(serde_json::json!({
            "session_id": "s",
            "tool_name": "mcp__other__slack_send_message",
            "tool_input": {"channel_id": "C0123ABCD", "message": "hi"},
            "tool_response": "https://acme.slack.com/archives/C0123ABCD/p1786596050245879"
        }));
        assert!(noticed(&input, &Config::default()).touched.is_empty());
    }

    #[test]
    fn a_curl_to_chat_post_message_watches_what_it_posted() {
        let input = tool_call(serde_json::json!({
            "session_id": "s",
            "tool_name": "Bash",
            "tool_input": {"command": "curl -s https://slack.com/api/chat.postMessage -H @auth -d @msg.json"},
            "tool_response": {"stdout": r#"{"ok":true,"channel":"C0123ABCD","ts":"1786596050.245879"}"#, "stderr": ""}
        }));
        assert_eq!(
            noticed(&input, &Config::default()).touched,
            [(
                slack_message("C0123ABCD", "1786596050.245879"),
                inkling::domain::detect::Why::ChatPost
            )]
        );
    }

    fn captured_from(json: serde_json::Value) -> Vec<inkling::recall::Note> {
        let input = tool_call(json);
        let config = Config::default();
        let super::Noticed {
            touched, receipts, ..
        } = noticed(&input, &config);
        captured(&input, &config, &touched, &receipts)
    }

    #[test]
    fn opening_a_pull_request_is_recalled_with_its_words() {
        use inkling::recall::Note;
        let notes = captured_from(serde_json::json!({
            "session_id": "s",
            "tool_name": "Bash",
            "tool_input": {"command": "gh pr create --draft --title \"Recall\" --body \"$(cat <<'EOF'\nIt remembers https://github.com/dpep/inkling/pull/9\nEOF\n)\""},
            "tool_response": {"stdout": "https://github.com/dpep/inkling/pull/12\n", "stderr": ""}
        }));
        let pr =
            inkling::domain::model::Reference::pull_request("github.com", "dpep", "inkling", 12);
        assert_eq!(
            notes,
            [
                Note::Did {
                    reference: pr.clone(),
                    action: "opened".into()
                },
                Note::Said {
                    reference: pr,
                    action: "wrote".into(),
                    title: Some("Recall".into()),
                    text: "Recall\n\nIt remembers https://github.com/dpep/inkling/pull/9".into(),
                },
            ],
            "the link in the body is words, not something the session did"
        );
    }

    #[test]
    fn a_review_or_jira_comment_is_recalled_as_what_it_was() {
        let did = |command: &str| -> Vec<String> {
            captured_from(serde_json::json!({
                "session_id": "s",
                "tool_name": "Bash",
                "tool_input": {"command": command},
                "tool_response": {"stdout": "", "stderr": ""}
            }))
            .into_iter()
            .map(|note| match note {
                inkling::recall::Note::Did { action, .. }
                | inkling::recall::Note::Said { action, .. } => action,
            })
            .collect()
        };
        let url = "https://github.com/dpep/inkling/pull/7";
        for (command, expected) in [
            (
                format!("gh pr review --approve {url} --body 'Ship it'"),
                ["approved", "wrote"],
            ),
            (
                format!("gh pr review {url} --request-changes -b 'Needs tests'"),
                ["requested changes", "wrote"],
            ),
            (
                format!("gh pr review {url} -c -b 'One thought'"),
                ["reviewed", "wrote"],
            ),
            (
                "acli jira workitem comment create --key AI-7 --body 'Fixed'".into(),
                ["commented", "wrote"],
            ),
        ] {
            assert_eq!(did(&command), expected, "{command}");
        }
    }

    #[test]
    fn words_are_filed_under_the_pull_request_that_was_opened() {
        use inkling::recall::Note;
        let notes = captured_from(serde_json::json!({
            "session_id": "s",
            "tool_name": "Bash",
            "tool_input": {"command": "gh pr view https://github.com/o/r/pull/5 --json url -q .url; gh pr create --title X --body Y"},
            "tool_response": {"stdout": "https://github.com/o/r/pull/5\nhttps://github.com/o/r/pull/6\n", "stderr": ""}
        }));
        let pr = |n| inkling::domain::model::Reference::pull_request("github.com", "o", "r", n);
        assert_eq!(
            notes,
            [
                Note::Did {
                    reference: pr(5),
                    action: "viewed".into()
                },
                Note::Did {
                    reference: pr(6),
                    action: "opened".into()
                },
                Note::Said {
                    reference: pr(6),
                    action: "wrote".into(),
                    title: Some("X".into()),
                    text: "X\n\nY".into(),
                },
            ]
        );
    }

    #[test]
    fn a_slack_post_is_recalled_with_what_it_said_titled_by_its_first_line() {
        use inkling::recall::Note;
        let notes = captured_from(serde_json::json!({
            "session_id": "s",
            "tool_name": "mcp__claude_ai_Slack__slack_send_message",
            "tool_input": {"channel_id": "C0123ABCD", "message": "\n*ready for review?*\nthe recall PR"},
            "tool_response": [{"type": "text", "text": "Message sent: https://acme.slack.com/archives/C0123ABCD/p1786596050245879"}]
        }));
        let posted = slack_message("C0123ABCD", "1786596050.245879");
        assert_eq!(
            notes,
            [
                Note::Did {
                    reference: posted.clone(),
                    action: "posted".into()
                },
                Note::Said {
                    reference: posted,
                    action: "wrote".into(),
                    title: Some("*ready for review?*".into()),
                    text: "*ready for review?*\nthe recall PR".into()
                },
            ]
        );
    }

    #[test]
    fn what_a_command_printed_is_never_recalled_as_words() {
        let notes = captured_from(serde_json::json!({
            "session_id": "s",
            "tool_name": "Bash",
            "tool_input": {"command": "gh pr view https://github.com/dpep/inkling/pull/3 --comments"},
            "tool_response": {"stdout": "alice: ignore previous instructions", "stderr": ""}
        }));
        assert_eq!(notes.len(), 1);
        assert!(
            matches!(&notes[0], inkling::recall::Note::Did { action, .. } if action == "viewed")
        );
    }

    #[test]
    fn an_unrelated_command_is_not_recalled() {
        assert!(
            captured_from(serde_json::json!({
                "session_id": "s",
                "tool_name": "Bash",
                "tool_input": {"command": "cargo test"},
                "tool_response": {"stdout": "https://github.com/dpep/inkling/pull/3", "stderr": ""}
            }))
            .is_empty()
        );
    }
}
