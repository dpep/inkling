# Inkling

[![CI](https://github.com/dpep/inkling/actions/workflows/rust.yml/badge.svg)](https://github.com/dpep/inkling/actions/workflows/rust.yml)

Tells a Claude Code session when a pull request, GitHub or Jira issue, or Slack message it cares
about changes.

Think inotify or watchman, but for things that live on someone else's server. CI goes red or
green, a reviewer approves, a pull request merges, a Jira issue moves column, somebody replies to
the Slack message you posted or posts in a channel you're watching. The news lands in the session
as one line, mid-turn, without anyone asking:

```
inkling: github.com/dpep/inkling#7 | checks pending → failure: test / build (job 106193645679)
```

You don't have to say what to watch, either. Hooks pick up whatever the session touches: the pull
request it opened, the branch it pushed, the Slack message it posted.

It works just as well for a script or a person at a terminal: `wait` blocks until a pull request
gets somewhere, and `watch` plus `events` lets you check back later.

Inkling observes; it never acts. What to do about the news is up to whoever reads it.

## Requires

- macOS or Linux. Inkling talks to Claude Code over Unix sockets, so Windows isn't supported.
- A Rust toolchain, 1.89 or later, to build it.
- Claude Code, for news pushed into a session. `wait`, `watch` and `events` work without it.
- For GitHub: [`gh`](https://cli.github.com), authenticated (`gh auth login`).
- For Jira: Atlassian's `acli`, on `PATH` and authenticated.
- For Slack: Claude Code logged in with its Slack connector. Each Slack read is a `claude -p` call
  through it, roughly 2¢.
- For texts: macOS, with Full Disk Access for your terminal.
- For mail: a Gmail account with an app password ([Mail](#mail)).

You only need the ones for what you watch.

## Install

```sh
brew install dpep/tools/inkling
```

Or with Cargo, `cargo install inkling-dev`: the package carries a suffix because `inkling` on
crates.io is an unrelated crate, but the command it installs is `inkling`. To build from source,
clone the repository and run `cargo install --path .`. However you install it, `inkling` must be
on your `PATH`: the hooks call it by name.

## Quick start

Inkling reaches a session through six Claude Code hooks.

### With the plugin (recommended)

In Claude Code:

```
/plugin marketplace add dpep/claude
/plugin install inkling@dpep
```

That installs the hooks and the inkling skill, which tells an agent what each pushed line
means and how to read more. Then open a pull request or push to one with `gh` or `git`, and its
next transition arrives in the session on its own.

### By hand

Add the hooks to Claude Code's `settings.json`. For GitHub and Jira:

```json
{
  "hooks": {
    "SessionStart":     [{ "hooks": [{ "type": "command", "command": "inkling hook session-start" }] }],
    "SessionEnd":       [{ "hooks": [{ "type": "command", "command": "inkling hook session-end" }] }],
    "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "inkling hook prompt" }] }],
    "PreToolUse":       [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "inkling hook pre-tool", "async": true }] }],
    "PostToolUse":      [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "inkling hook post-tool", "async": true }] }],
    "PostToolUseFailure": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "inkling hook post-tool", "async": true }] }]
  }
}
```

For Slack, widen the `PostToolUse` matcher to name the Slack tools too:

```json
"matcher": "Bash|mcp__claude_ai_Slack__slack_send_message|mcp__claude_ai_Slack__slack_add_reaction"
```

Naming the send tool is what makes posting a message watch it, and naming the react tool keeps the
session's own reactions from waking it. With a different `[slack.mcp]` server, name its tools
instead.

The manual route doesn't include the inkling skill; [claude/INSTALL.md](claude/INSTALL.md) says
how to install it by hand. Without it, pushed lines still arrive, and `inkling events` shows the
command to read more beside each one.

No config file is needed either way: GitHub credentials come from `gh auth token`, Jira goes
through `acli`, and Slack through Claude Code's connector.

### What each hook does

- `session-start` subscribes the session, so transitions are pushed into it.
- `session-end` detaches it.
- `prompt` prints anything the push didn't deliver. It is the safety net, not the main path.
- `pre-tool` notes a merge or Jira transition as its command starts, so a reading that catches it
  half way isn't news to the session making it. Keep it `async`: Claude Code holds the command
  for a `PreToolUse` hook that isn't, and blocks it if the hook fails, as an `inkling` too old to
  know `pre-tool` does.
- `post-tool` watches whatever pull request or issue a command was about, and any Slack message
  the session posted, so you never run `inkling watch` yourself. Optional, but it is what makes
  Inkling disappear into the background. `PostToolUseFailure` runs it too: Claude Code sends a
  command that exits nonzero there, and `gh pr merge 42 && make test` merged even if the tests
  failed.

Each hook reads the payload on stdin and takes the session id from it. A hook never fails a
session: whatever goes wrong, it writes a line to the log and exits 0 saying nothing.

## Waiting

`inkling wait` blocks until a pull request gets somewhere:

```sh
inkling wait you/repo#42                           # until it moves, whatever the next step is
inkling wait --until merged you/repo#42 && deploy  # something specific
inkling wait --until checks you/repo#42            # CI finished; 0 green, 3 red
inkling wait --until approved you/repo#42 you/repo#43  # both of them
inkling wait --until done you/repo#42 -t 2h        # merged or closed, either way
```

The default answers the question you usually have, *what happens next*, without guessing the
answer in advance. A pull request with nothing left to change (merged or closed), or one that
doesn't exist, says so on the first reading rather than waiting out the timeout. That reading
comes 5s in: just after a push GitHub still reports the commit it replaced, so every wait lets
that settle first.

| exit | meaning |
| --- | --- |
| 0 | condition met |
| 2 | error: config, credentials, GitHub unreachable |
| 3 | can no longer be met: closed while waiting to merge, CI red, no checks to wait for, or nothing left to change |
| 4 | timed out, still undecided |
| 5 | no such pull request or issue, or not visible with these credentials |

A timeout still prints the last reading, so there's something to act on. Several pull requests
must all satisfy the condition; by default, any one of them moving is enough. `--json` emits the outcome for a script.

Each wait asks GitHub for itself, once per `--interval` (15s by default), about 1 point of
GitHub's 5,000 an hour per poll. Nothing to start or manage.

## Watching

`watch` doesn't block. It registers interest and returns; `events` tells you later what changed.

```sh
inkling watch you/repo#42 AI-123    # a pull request or GitHub issue, and a Jira issue
inkling watch https://acme.slack.com/archives/C0123ABCD/p1786596050245879
inkling watch '#incidents' --ttl 7d  # a whole Slack channel
inkling watch slack:dms --ttl 7d     # every DM to you; or slack:mentions
inkling watch text:Pat --ttl 7d     # texts from a contact (macOS)
inkling watch mail:Pat --ttl 7d     # Gmail from a contact, at any of their addresses
inkling watch you/repo#44 --ttl 2h  # default is 72h; watching again can only extend it
inkling watch                       # what's watched, and how long each has left before its TTL
inkling unwatch 42                  # short forms work once it is watched; or --all
inkling events                      # what's moved, and nothing when nothing has
```

One line per transition: from what, to what, and who caused it or which check went red. What only
accumulates — comments, replies, reactions, a channel's messages — says how many and from whom
instead. Each line is worded as its push is, and ends in the read that shows what it announced, or
else the title:

```
github.com/dpep/inkling#3  checks    pending → failure: buildkite/main  (gh pr checks 3 --repo github.com/dpep/inkling)
github.com/dpep/inkling#3  comments  2 comments from @alice and coderabbitai (bot)  (gh pr view 3 --repo github.com/dpep/inkling --comments)
github.com/dpep/inkling#3  state     open → merged by @dpep  Fix the thing
AI-123                     status    To Do → In Progress  Ship the widget
slack:C0123ABCD/1786596050.245879  replies    2 replies from @alice and @bob  (slack_read_thread channel_id=C0123ABCD message_ts=1786596050.245879; slack_read_channel channel_id=C0123ABCD oldest=1786596050.245879)
slack:#incidents                   messages   3 messages from @john and @jane  (slack_read_channel channel_id=C0E00000A oldest=1794976101.418449)
```

Up to three people are named; past that they are counted, bots apart: `12 comments from 5 people
and 2 bots`. `inkling watch` counts in the same words: `open, checks success, 3 comments`,
`1 reply, 2 reactions :dart:`.

An event is a transition, never a snapshot. A watch's first reading sets a baseline and reports
nothing: you just asked about it, so where it sits is not news.

A watch ends in one of two ways. Whatever it watches can finish — a pull request merges or
closes, an issue closes or reaches Done, a Slack message is deleted (`watched → gone`) — and the watch
stops after that last event. Otherwise it expires at its TTL. Nothing else cleans up.

### Naming a pull request or issue

`watch`, `wait` and `unwatch` take the same forms:

- A URL, `github.com/owner/repo#12`, or `owner/repo#12` names a pull request or GitHub
  issue completely. The two share their numbers, so inkling finds out which it is.
- `repo#12`, `#12`, or a bare `12` is filled in from what's already watched, and must match
  exactly one. Ambiguity is an error, not a guess.

Jira issues are a key (`AI-123`) or an `.atlassian.net/browse/` URL.

### What a pull request reports

Three axes, each moving on its own:

- `state`: draft, open, approved, merged or closed, and who put it there.
- `checks`: pending, success or failure, and which check went red.
- `comments`: how many, and who wrote the new ones. Conversation comments, line comments, and
  reviews with something to say all count; bots say `(bot)`. Never what anybody wrote: to read
  it, run the command its `events` row ends in.

An edited comment isn't new, so a coverage bot rewriting its comment on every push stays quiet,
and a deleted one is never news. Comments only you wrote are in `events` but aren't pushed. An
approval that moves the state is said once, on `state`; one that doesn't (a second approval still
required) arrives as a comment if it has a body.

### What a GitHub issue reports

`state`, which is open or closed, with the reason and who closed it; and `comments`, as above. Its
lines say `(issue)`:

```
inkling: github.com/dpep/inkling#9 (issue) | state open → closed as not planned by @alice
```

Closing ends the watch, so a later reopening isn't reported; `gh issue reopen`, given a URL or a
number with `-R`, watches it again.
An issue never merges and has no checks, so `inkling wait --until merged` (or `checks`) on one exits
3 at once, and `--until done` waits for it to close.

### Slack messages

A Slack message is its permalink (Slack's *Copy link*), always in full:
`https://<workspace>.slack.com/archives/<channel>/p<digits>`, with `?thread_ts=…` when it is a
reply. Inkling names it back as `slack:<channel>/<ts>`, which `unwatch` also takes and Slack's own
tools read.

It reports new replies and who wrote them, and each emoji whose count changes. In
`inkling events`, each row ends in the Slack MCP call that shows it, written
`(tool key=value …)`: a reaction in `slack_read_thread` on the message, a reply in that and
`slack_read_channel` from the message's ts, since a reply can be in either.

A reply is a message in its thread — after it, if it is itself a reply — or a later message in
the same conversation: any at all in a DM, where the next message is the answer, and one that
@mentions you in a channel. Never what anybody wrote: that is somebody else's prose, and to read
it you use Slack. Reactions are counts, so they can't say who reacted.

A reply the session posted itself is not news to it on any watch; a reaction it added, or a
message it posted in a watched channel, is in `events` but isn't pushed. That is judged by what
the `post-tool` hook saw the session do, not by author: the Slack connector posts as you, so your
reply from your phone has the same author as the agent's and is pushed, as it should be. A reply
another session posted is news to this one. A removed reaction is in `events` but isn't pushed; a
deleted reply stays counted.

Each reading is a `claude -p` call through Claude Code's Slack connector: about 2¢, and anywhere
from a few seconds to a minute. So a Slack message is read at most every 5 minutes, and only by
the resident server, by `watch` for the messages it was just given, and by `events` when no server
is running — never by the prompt hook, which can't wait that long. `wait` doesn't take one.

### Slack channels

A whole channel is watched for any new top-level message. Only when you ask for it, by name:
`'#incidents'` (quoted, or the shell eats it), its id (`C0123ABCD`; a `D` id watches a DM), or its
link, `https://<workspace>.slack.com/archives/C0123ABCD`. The `post-tool` hook never watches a
channel, and `wait` doesn't take one. A `#name` costs one lookup the first time and is
remembered; the watch is then `slack:#incidents`, which `unwatch` takes back.

The news is who posted and how many — `slack:#incidents | 3 messages from @john and @jane
(C0E00000A, after 1794976101.418449)`, or `12 messages from 7 people` — never what they wrote. The
channel's id and the newest message seen before are what a read of exactly that round needs. A
round where only this session posted is in `events` but isn't pushed. Replies inside a thread
don't count: watch that message for them. A stretch busier than one page (100 messages) says
`at least 100`.

A channel never finishes, so a standing watch wants a longer `--ttl` than the 72h default:
`--ttl 7d`, `--ttl 30d`. There is no forever; watching again extends it, and running out says so:
`slack:#incidents | state watched → expired`. A busy channel is read
every 5 minutes, which can add up to a few dollars a day; a quiet one drops to hourly once it has
sat still for a day.

`slack:dms` watches every DM and group DM to you, and `slack:mentions` every message that
@mentions you, anywhere. Both are a Slack search per read, so they are read like a channel, and
their news says who wrote: `slack:dms | 1 message from @pat (after 1794976101.418449)`. Your own
messages don't count.

### Texts

On a Mac, texts from one person, iMessage and SMS, in any conversation: `text:Pat` (a contact, by
any part of their name), `text:+14155550100` or `text:pat@example.com`. A name takes every
number and address the contact has; a name that matches more than one contact is refused with
the matches, so give more of it.

The watch is shown as it was asked for, with what Contacts adds. A name gets its phone numbers,
`text:Pat Doe (+14155550100)`; its addresses are watched but not shown. A number or address gets
the name when exactly one contact has it, `text:+14155550100 (Pat Doe)`. Numbers match on their
last ten digits, so a name's numbers are shown as US `+1` numbers. `unwatch` takes the printed
form back, or just `text:Pat Doe`.

`'text:*'` watches texts from anyone, and `text:unknown` from anyone Contacts doesn't have: a
new number, a contractor, a delivery. Their news says who wrote, by name or by number:
`text:unknown | 1 message from +12125550199`. Quote the `*` from the shell.

The news is how many, never what they said: `text:Pat Doe (+14155550100) | 2 messages`. Read
them however the session reads texts. Tapbacks and your own messages don't count. Texts are read
from the Messages app's database every minute, which costs nothing, so a text is news within
about a minute however long they've been quiet. Like a channel, a texts watch never finishes:
give it a longer `--ttl`.

Inkling reads `~/Library/Messages/chat.db` and the Contacts databases, read-only, which needs Full
Disk Access for the app inkling runs under, usually your terminal. Without it, `watch` says it
could not read them.

### Mail

Gmail from one person: `mail:Pat` (a contact, matched by name as texts are) or
`mail:pat@example.com`. A name takes every email address on the contact's card, and is shown
with all of them, `mail:Pat Doe (pat@example.com, pat@work.example)`; an address gets the name
when exactly one contact has it, `mail:pat@example.com (Pat Doe)`. `unwatch` takes the printed
form back, or just `mail:Pat Doe`.

The news is how many, never what they wrote:
`mail:Pat Doe (pat@example.com, pat@work.example) | 2 messages`. Read them however the session
reads Gmail. Inkling fetches only each new message's `From` header and keeps only its address,
so a subject, a body or a display name a sender wrote never reaches a session. It reads All Mail,
so archived and filtered mail counts; spam and trash don't.

Mail is read every five minutes, with one login for every mail watch, over IMAP with TLS. Inkling
only reads: it opens All Mail read-only (`EXAMINE`) and fetches headers without marking anything
read (`BODY.PEEK`); it never sends, moves, deletes or flags. A read that fails, a wrong password
say, waits five minutes, then ten, up to an hour, so it never hammers the account. Like a
channel, a mail watch never finishes: give it a longer `--ttl`.

Setup, once: turn on 2-Step Verification for the Google account, make an
[app password](https://myaccount.google.com/apppasswords), and keep it in the Keychain, where
inkling looks for it:

```sh
security add-generic-password -s inkling-gmail -a you@gmail.com -T /usr/bin/security -w
inkling config set mail.account you@gmail.com
```

`-T /usr/bin/security` lets inkling read it without a Keychain dialog. Without `mail.account`,
`watch mail:…` says to set it.

### Everyone in their own lane

Every watch belongs to a reader: the session you registered it from, or `cli` if you were at a
terminal. Each transition goes to the readers watching when it happened, so with several sessions
running you hear about your own things and nobody else's. Two sessions watching one pull request
still cost one poll, and both hear about it.

A cursor names the stream as well as the position, so it can't point at somebody else's:

```sh
inkling events                          # what's new for me
inkling events --since abc-123:12       # what's new since a cursor you kept; moves nobody's place
inkling events --json                   # every row carries the cursor it leaves you at, and `lookup`
inkling events --ndjson                 # one object per line
```

Nothing changed means nothing printed and exit 0, in every format.

## Being told, rather than asking

`events` is a pull, so something has to run it. Readings can be a refresh window old when you ask,
and a session that is waiting rather than working never asks at all. Subscribing closes both gaps:

```sh
inkling subscribe      # from inside a Claude Code session
inkling unsubscribe
```

The `session-start` hook subscribes for you, and `session-end` detaches the session when it ends.

A subscribed session gets each transition pushed in as a line starting `inkling:`. Everything due
at once arrives as one message, a line per change, so a merge queue landing fifteen pull requests
costs one turn.

A push costs the session a turn, so only what it can act on is pushed. Everything else waits for
the next prompt:

- A start: CI beginning (`… → pending`) or a draft marked ready (`draft → open`). The verdict that
  follows is pushed.
- Comments only you wrote. If something else is pushed first, only `inkling events --since` shows
  them.
- Less of something: a removed reaction.
- Anything past five messages in five minutes to one session.

What the session did itself isn't told at all: a merge or Jira transition it ran, a reaction it
added, a channel round only it posted in. `inkling events --since <cursor>` still shows those.

A red check is held for one more reading, about a minute, and dropped if the checks moved on: some
CI marks a build red while a retry is still running.

A line carries what reading the news needs and the reference doesn't say, not the command. A red
Actions job names its job (`(job 106193645679)`), whose log GitHub serves as soon as that job
ends. New comments say how many are line comments (`3 comments from @a, 1 on a line`), which
`gh pr view --comments` doesn't show. A reply to a threaded Slack message names the thread root,
and a channel its id and where the round began. The commands for each are in the inkling skill (in
the plugin), and in `inkling events`, whose rows still end in them.

The line is built only from what Inkling decided: the reference, what moved, who caused it, and
which check went red. Never the pull request's title, a comment, or the Jira summary. That is
prose somebody else wrote, and this lands inside an agent's turn.

Push and pull share one cursor, so a transition arrives once either way. Subscribing attaches; it
doesn't create. Ending a session detaches it and leaves your watches and your place alone, so
`claude --resume` picks up the net change since you left rather than a replay or a silence.

`unsubscribe` mutes: nothing more is pushed, and everything else carries on. Your watches keep
being read, Slack included, and the prompt hook and `events` still show what moved. It lasts until
you `subscribe` or resume the session; a compaction doesn't undo it. `/clear` starts a new session,
which subscribes as any new one does.

While you're gone, watches only your ended sessions hold are paused: not read, and not keeping the
server up. Their deadlines still run. Resuming makes them due at once, and the first reading
reports what moved while you were away. A watch that is also yours at a terminal (`cli`), or
belongs to a session without the hooks, keeps being read: nothing tells Inkling those have gone.
So does a whole-channel watch: you asked for it by name, so its messages keep accruing for you to
read on your return. `inkling watch` marks paused watches `(paused)`, and `inkling status` counts
them and lists their session as `ended`.

### The resident server

One `inkling` per machine does the polling, for subscribed sessions only. `subscribe` or `watch`
starts it once a subscribed session is watching something that can still move, and it exits
about five minutes after none is. Nothing to install, start, or restart; `inkling status` says
whether one is up.

A `watch` from a plain terminal starts nothing in the background. There, `inkling events` does the
reading itself: before it answers, it reads upstream any watch that is due and whose last reading
is more than a minute old.

A watch is read at 1/24 of how long it has been quiet: every minute while it is moving, hourly
once it has sat still for a day. It goes back to every minute the moment a session touches it
again (`gh pr …`, a `git push` to its branch). A Slack message is never read more often than every
5 minutes. `inkling status` counts upstream reads beside the transitions they caught, Slack's with
what they cost.

Two caveats:

- The session socket sends no acknowledgement. A successful push means the message reached a live
  session, no more. If the session drops it, it won't reappear at the next prompt;
  `inkling events --since <cursor>` keeps it recoverable for 72 hours.
- The wire format is read off Claude Code's debug log, not a published contract, so it may change.
  The pull feed is the guarantee.

### What `post-tool` watches

It is deliberately narrow: being wrong means a session told about something nobody asked for.
A command counts only where the shell runs it: on its own, after `;`, `&&`, `|` or `(`, inside
`$(…)` or `bash -c '…'`, or behind a wrapper that runs it as it is (`timeout 60`, `env NAME=…`,
`command`, `sudo`, a full path like `/opt/homebrew/bin/gh`). One quoted as another program's
argument doesn't, nor does one in a heredoc or a comment.

- `gh pr create|view|checks|ready|merge|edit|comment|review`: the pull request named in the
  command's own arguments, plus the URL `gh pr create` prints. A URL counts, and so does a number
  given first with its repository: `gh pr view 33 --repo you/repo` or `-R github.com/you/repo 33`.
  A bare `gh pr view 33` doesn't, since which repository gh means depends on the checkout. A link
  in a `--body`, `--title` or `--subject` doesn't count either: it names some other pull request.
- `gh issue create|view|edit|comment|reopen`, by the same rules.
- `gh pr list` and `gh issue list` are not read at all: they name everybody's.
- `acli jira workitem`: a Jira key only where it is an argument. Never a key-shaped word in
  output, where `UTF-8`, `SHA-256` and `CVE-2024` all qualify.
- A Jira browse URL that is an argument by itself: `open https://you.atlassian.net/browse/AI-123`.
  Not inside a longer argument, and not to `git` or `gh`, where it is prose.
- The Slack send tool (`mcp__claude_ai_Slack__slack_send_message`, or your `[slack.mcp]`
  server's): the message it posted, by the permalink in its result into the channel it was told
  to post to. A link inside the message doesn't count.
- `curl … chat.postMessage`: the `channel` and `ts` of the Web API's JSON reply, when it says
  `"ok": true`. The `slack` CLI isn't recognized.
- Either way, the post is also recorded as the session's own, so a reply it posts into a
  conversation it watches isn't news to it.
- The Slack react tool (`mcp__claude_ai_Slack__slack_add_reaction`): watches nothing, but records
  the reaction, so the next reading of that message doesn't push the session its own emoji.
- `gh pr merge|close|reopen|ready`, `gh pr review --approve|--request-changes`, `gh issue
  close|reopen`, and `acli jira workitem transition --key …`: recorded as the session's own on the one watch of its they name (a
  URL, a number, a head branch, or no argument for the branch checked out), so the session isn't
  pushed the merge or transition it just made. It is still in `inkling events`; everyone else
  watching is told. `gh pr merge --auto` records nothing: that merge happens later.
- `git push`: every open pull request whose head is exactly the repository and branch git reports
  it pushed to. A fork's pull request upstream counts; a stranger's branch of the same name never
  does. `--dry-run` (`-n`) pushed nothing, so it watches nothing.

For a push, a branch the session already watches is touched without asking. A new branch GitHub
offers to open a pull request for is skipped. Anything else costs one GitHub request (~0.5s,
capped at 10s). That lookup is the hook's only network call, which is why the `PostToolUse` entry
is best marked `"async": true`. Otherwise the hook costs a few milliseconds
([measured](docs/watching.md#watching-what-a-session-touched)).

Running the same command again refreshes the deadline and says nothing. Something already merged,
closed or Done is dropped at its first reading without a word.

The prompt hook is cheap in the common case: a local file read, with no network unless the last
reading is older than 60s and no server is running.

## Recall

`inkling recall` answers "what was that PR we worked on the other day?" from a local index of
what Inkling has already seen: each title and state, every transition, who commented, reviewed,
posted or merged and when, and what this machine's sessions did and wrote (the pull requests they
opened, pushed, reviewed and commented on, with their titles and bodies, and what they posted to
Slack). Nothing is fetched, so it remembers only what it saw.

```sh
inkling recall                          # newest activity first
inkling recall web services             # any word, parts of words, any case
inkling recall --since yesterday --mine # what our sessions did yesterday
inkling recall --who sarah --source github
inkling recall --session 1f3a --json    # --ndjson too
inkling recall https://github.com/acme/api/pull/7   # a link finds what it names
```

- `--since` and `--until` take `2d`, `today`, `yesterday`, a date or an RFC 3339 time. A date
  means the start of that day, so `--until` excludes it.
- `--who` matches the people who acted (a login, a Slack name, or part of one), and `--mine` what
  your sessions did. With `--since` or `--until`, both mean within that window.
- `--session` takes a prefix of a session id; one that matches two sessions is refused.
- `--limit` (50) caps the results.

Each result gives the reference, URL, state and title; what your sessions did with it; who was
involved; and up to three excerpts, each naming where the words matched (`title`, `wrote`, `key`
or `event`) with the match in `[brackets]`. Results are ordered by when something last happened,
not when Inkling last read it. Nothing matching prints nothing (`[]` with `--json`) and exits 0.

The CLI only narrows by time, person and words. Deciding what is relevant is up to whoever asks;
the plugin's skill teaches Claude to search wide and judge for itself.

It never stores someone else's prose: no comment bodies, Slack message text or command output.
The only text it keeps is titles and what a session wrote itself
([why](docs/watching.md#recall)). The index starts empty and fills as the `post-tool` hook and
readings run; `inkling status` shows how much it holds, when it was last written, and why it
can't be written if it can't.

## Status and logs

```sh
inkling status              # watches, the server, who's subscribed, credentials, files in use
inkling logs -f             # -n, -g (a substring, not a regex), --path
```

Logs are kept for 30 days. Output is local time; log files are UTC. `TZ` is respected, and
[tztr](https://github.com/dpep/tztr) converts the logs:

```sh
inkling logs | tztr
```

## Config

Every field has a working default. To see them, or change one:

```sh
inkling config              # every setting: its value and its default
inkling config get github.token_command
inkling config set github.ignore_checks 'merge-lock, label-policy'
inkling config set github.token_env ''   # empty removes the key
```

The file is `$XDG_CONFIG_HOME/inkling/config.toml` (usually `~/.config/inkling/config.toml`;
`inkling status` names the one in use). `get` and `set` operate on it, and it holds only what you've
changed: `set` creates it. Types are inferred (`true`/`false`, integers, comma-separated or
bracketed lists, otherwise a string, which is what durations like `20m` need). Comments survive
edits, and an edit that would make the config invalid is refused.

The settings worth knowing:

- `github.token_command` (default `gh auth token`) or `github.token_env` names where the token
  comes from; never the token itself.
- `github.ignore_checks`: exact check names that never turn a pull request red or hold it pending.
- `serve.interval` (`15s`): the resident server's shortest nap; otherwise it sleeps until a watch
  is due. `serve.idle_after` (`5m`): how long with nothing to do before it stands down.
  `serve.max_lifetime` (`24h`): how long one process runs before a fresh one takes over.

Texts need no config. Their databases can be moved, for testing:

```toml
[texts]
# messages = "~/Library/Messages/chat.db"
# contacts = "~/Library/Application Support/AddressBook"
```

Mail needs an account, and finds its app password with a command, never in the file:

```toml
[mail]
account = "you@gmail.com"
# password_command = "security find-generic-password -s inkling-gmail -a {account} -w"
# server = "imaps://imap.gmail.com:993"   # imap:// only to a loopback address, for a test server
```

Slack needs no config. Two optional settings, for when the defaults don't fit:

```toml
[slack]
# user_id = "U012ABC345"  # you, for spotting @mentions; looked up and cached when omitted

# [slack.mcp]             # read through this MCP server instead of Claude Code's connector
# server  = "my-slack"    # its tools are then mcp__my-slack__<tool>
# url     = "https://…/mcp"
# headers = { Authorization = "Bearer ${SLACK_TOKEN}" }  # ${VAR} reads the environment
```

With `[slack.mcp]` set, name its send and react tools in the `PostToolUse` matcher instead of
the connector's. Its config, headers included, reaches `claude` as a file only you can read,
removed after each call, never on the command line.

## State

Everything lives in `$XDG_STATE_HOME/inkling/` (usually `~/.local/state/inkling/`):

- `watches.json` holds watches, events, readers and their cursors. It is written `0600` because it
  holds session tokens. Deleting it forgets every watch and every place.
- `state.json` caches your Slack identity and channel names.
- `recall.db` is the [recall](#recall) index, written `0600` because it holds what your sessions
  wrote. It is disposable: `rm recall.db*` starts it over, forgetting the history and nothing
  else.

The resident server's lock and status file, and `logs/`, sit there too. `--state DIR` moves all of
it; `--log-dir` moves the logs on their own.

## Design notes

- [docs/waiting.md](docs/waiting.md): the design behind `inkling wait`.
- [docs/watching.md](docs/watching.md): the design behind `watch`, `events`, and push, and what
  Inkling won't do.
- [docs/deferred.md](docs/deferred.md): what was decided against, and what would change the
  answer.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). MIT licensed; see [LICENSE](LICENSE).
