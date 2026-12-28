# Changelog

## Unreleased

**Upgrading.** `watches.json` becomes version 9 on its first write; an older build then leaves it
alone and says so. Update every copy of `inkling` on the machine.

### New

- **Mail** (Gmail): `inkling watch mail:Pat` pushes
  `mail:Pat Doe (pat@example.com, pat@work.example) | 1 message` within about five minutes of
  Pat writing from any address on their contact card; or watch one address, `mail:pat@example.com`.
  Only the sender's address is read, never a subject, a body or a display name, and nothing is
  marked read. To set up: make a Gmail app password, keep it in the Keychain as service
  `inkling-gmail`, and `inkling config set mail.account you@gmail.com` (README, Mail).

## 0.8.0 — 2026-12-26

**Upgrading.** `watches.json` becomes version 8 on its first write; an older build then leaves it
alone and says so. Update every copy of `inkling` on the machine. `--watches` and `--recall` are
gone, and `--state` now names a directory: pass the directory a script's files are in.
`config show`, `config path` and `config init` are gone: `inkling status` names the files in use
and whether GitHub credentials resolve, and `inkling config` lists every setting.

### New

- **A standing watch says when it expires:** a channel, `slack:dms`, `slack:mentions` or texts
  watch that runs out its `--ttl` tells its owners `state watched → expired`.
- **Every Slack DM, or every mention:** `inkling watch slack:dms` or `slack:mentions`, read by
  Slack search like a channel. The news names who wrote, never what.
- **Texts** (macOS): `inkling watch text:Pat` pushes `text:Pat Doe (+14155550100) | 1 message`
  within about a minute of Pat texting, in any conversation, iMessage or SMS. Name a contact or
  give a number or address, or `'text:*'` for anyone and `text:unknown` for anyone not in Contacts,
  whose news names who wrote. The message itself is never pushed. Needs Full Disk Access for your
  terminal.

### Changed

- **`--state DIR` is the one place inkling writes**: `watches.json`, `state.json`, `recall.db`, the
  server's files and `logs/`. It defaults to `~/.local/state/inkling`, where they already are. A
  `--state` that names a file is refused.
- **`inkling config` lists every setting**, with its value and its default. `inkling status` now
  names the config file, the state directory and the logs in use.

### Fixed

- **`[slack.mcp]` headers stay off the command line:** the MCP config, credentials included,
  reaches `claude` as an owner-only file removed after each call, not as an argument `ps` can see.

## 0.7.1 — 2026-12-17

### Changed

- **`inkling wait` asks GitHub for itself.** Waits on the same pull request no longer share a
  poll: in practice they almost never overlapped, and the sharing was where `wait`'s recent bugs
  came from. Each costs about 1 point of GitHub's 5,000 an hour per poll. **`--waits` is gone**:
  drop it if a script passes it. `waits.json` is no longer used; delete it from
  `~/.local/state/inkling/` if you like.

## 0.7.0 — 2026-12-17

**Upgrading.** `watches.json` becomes version 7 on its first write; an older build then leaves it
alone and says so. Update every copy of `inkling` on the machine before running more than one, and
let a running `inkling wait` finish before waiting on an issue: an older one polls for both.

### New

- **GitHub issues**, watched as pull requests are: `inkling watch owner/repo#9`, an issue's URL, or
  on its own after `gh issue create|view|edit|comment|reopen`. Comments and closing are news, with
  the reason and who closed it; your own `gh issue close` isn't pushed back to you. An issue's
  number used to be reported as `watched → gone`.
- `inkling events --json` rows carry `issue`, true for a GitHub issue.

### Changed

- **Logs are kept for 30 days**, not 14.
- **`--log-json` and `--log-keep-days` are gone.** Drop them if a script passes them: they are now an
  unknown option. `--log-dir` stays.
- **`events --subscriber` and `events --refresh` are gone.** Reading another session's stream with
  `--subscriber` marked its news as read, so that session could miss it; `events --since <id>:0`
  shows the same and marks nothing. `--refresh` could only make readings rarer than the schedule.

### Fixed

- **Building needs Rust 1.89 or later**, which `rust-version` now says. It said 1.88, and 0.6.0
  didn't build with that or with 1.89.
- **A watch that can't be read is tried less and less often.** A Jira key that doesn't resolve cost
  an `acli` every 30 seconds for as long as it was watched, and a Slack connector that was logged
  out a paid call every five minutes. The wait now doubles with each failure, up to 10 minutes for
  Jira and an hour for Slack, and any reading resets it. After fixing a login, `inkling watch <it>`
  reads it without waiting out the rest; Slack is still read at most every five minutes.
- **Mentioning a Jira link no longer watches the issue.** A browse URL anywhere in a command started
  a watch, including in a commit message, a pull request body or a heredoc. Now it counts only as an
  argument of a command that runs, like `open <url>`.
- **Every `gh pr …` and `acli jira workitem` on a line is watched**, not just the first of each, and
  recall keeps what each wrote.
- **`inkling wait --until done` on several waits for all of them.** One closed was enough.
- **`inkling wait --until checks` no longer passes on a commit that was just replaced.** With another
  wait running on the same pull request, or one killed in the last 30 seconds, it took that one's
  reading, even from before your push, and could exit 0 for CI that never ran. A wait's first reading
  is now its own.
- **A short `inkling wait` beside another one gets an answer.** It could time out having read nothing.
- **`inkling wait` on several returns when any one of them moves**, whatever the others hold at, and
  even while another can't be read. One already closed made it give up at once with exit 3, and some
  moves went unnoticed.
- **`inkling wait --interval 0s` is refused** instead of asking GitHub without pause.
- **A link given to `inkling recall` finds only what it links.** `…/pull/7` also found #70, and could
  list it first.
- **A `gh pr …` and a `gh issue …` on one line are both read.** 0.6.0 knew only the first kind.
- **Cleaning up old logs leaves other files alone.** In a shared `--log-dir`, anything old named
  `inkling…log…` went, such as `inkling-catalog.csv`.
- **A pull request link in another command's output isn't watched.** `git log -1 && git push`, or a
  build after `gh pr edit`, could watch whatever a commit message or changelog cited. A link now
  counts alone on its line, except after `gh pr create`, whose link can be echoed in a sentence.
- **Recall no longer files one issue's or pull request's words under another** when one of several
  `create`s on a line fails. It keeps none of them, since the output doesn't say which failed.
- **`[serve]` durations of zero are refused.** `interval = "0s"` spun a core, and `max_lifetime =
  "0s"` started one server after another.
- **`inkling status` counts the last day's events** where it says "in the last day". It counted all
  it keeps, which is three days'.
- **A duration too long for a date is refused** instead of crashing: `watch --ttl`, `wait --timeout`,
  `recall --since` and the config's durations take at most 100 years.
- **A crash while reading one source no longer leaves a server that looks healthy and never reads it
  again.** It is logged with where it happened, and the source is read again next time.
- **Upgrading one of two installs no longer leaves an idle session with no server.** A newer build at
  another path upgraded the store, and the old server stood down with nothing to take its place.
  Any prompt now brings back a server that stopped or was killed.
- **A failed check that can't be read again no longer holds back all other news.** It waits at most
  five minutes for the second reading.
- **`inkling watch slack:C…/<ts>` on a reply already watched reads it when one is due**, as watching
  it by its permalink does. And a reply first watched in that form learns its thread from a later
  permalink, so its replies are found. A channel asked for by its id is read too.

## 0.6.0 — 2026-12-16

**Upgrading.** Update `inkling`, then the Claude Code plugin. If you wired the hooks by hand, add the
`PreToolUse` and `PostToolUseFailure` entries from the README. `watches.json` becomes version 6 on
its first write; an older build then leaves it alone and says so.

### New

- **`inkling hook pre-tool`**, for `PreToolUse`, notes a merge or transition as its command starts.

### Fixed

- **Your own merge or Jira transition isn't pushed back when a reading catches it mid-command.**
  It counted only if the command had finished before the reading began, so a slow `acli`, or a long
  line after the merge, lost the race. Now it counts if the command had begun by the time the
  reading ended. This covers a merge sent to the background, and one that deletes the branch that
  named it.
- **Somebody else's move right after yours is pushed.** You approved, a teammate merged before the
  next reading, and the merge was taken for yours. Only the state your command leads to is.
- **Every merge and transition on a line is yours**, not just the first: `gh pr merge 42 && gh pr
  merge 43` pushed the second back to you.
- **A merge or transition is yours even when a later command on the same line fails.** `gh pr merge
  42 && make test` with failing tests left no receipt, so your own merge was pushed back to you.
  A pull request such a line opened or pushed to is watched, too.

### Changed

- **The prompt hook leaves out what the session did itself**, as pushes do. `inkling events --since`
  still lists it. Comments from your account are still shown, since you may have written them.
- **A slow or unreachable Jira no longer delays pull request news, nor GitHub Jira's.** The
  resident server reads each source on its own thread, and Jira four issues at a time, so one that
  hangs holds up at most three others.
- **`acli` gets 10 seconds to answer, up from 5.** On a slow Jira site many reads were cut short.

## 0.5.1 — 2026-12-04

### Changed

- **`inkling recall --limit N` just prints N results.** It no longer adds a stderr line when there
  were more, which read like an error.

## 0.5.0 — 2026-12-03

**Upgrading.** Nothing to do: `watches.json` is unchanged, and `recall.db` is created on its first
write. Update the Claude Code plugin to get the skill's recall section.

### New

- **`inkling recall` looks back over what Inkling has seen.** "What was that PR we worked on the
  other day?" now has somewhere to look. It searches each title and state, every transition, who
  commented, reviewed, posted or merged and when, and what this machine's sessions did and wrote:
  pull request titles and bodies (including the `--body "$(cat <<'EOF' … EOF)"` form), comments,
  reviews and Slack posts. Search by words or by a link; narrow with `--since`, `--until`, `--who`,
  `--source`, `--mine` and `--session`; cap with `--limit`; add `--json` or `--ndjson` for a
  script. Nothing extra is fetched, and no one else's prose is stored. The index starts empty and
  fills as readings and the `post-tool` hook run, so what sessions did needs that hook.
- **The recall index is `recall.db`**, beside `watches.json`: it moves with `--watches`, or on its
  own with `--recall`. It is disposable: `rm recall.db*` starts it over. `inkling status` shows
  how much it holds, since when, when it was last written, and why it can't be written if it
  can't.
- **The inkling skill teaches agents to use recall**: search wide, judge relevance themselves,
  and answer with references and URLs.

### Changed

These need the `post-tool` hook.

- **More of what a session touches is watched.**
  - A pull request named by number and repository: `gh pr view 33 --repo you/repo`,
    `gh pr comment -R github.com/you/repo 33 …`, when the number is the first argument. A bare
    number still isn't, since which repository gh means depends on the checkout.
  - A pull request the session reviews: `gh pr review --approve|--request-changes|--comment`.
  - A `gh` command behind a wrapper: `timeout 60 gh …`, `command gh …`, `env GH_TOKEN=… gh …`,
    `/opt/homebrew/bin/gh …`, as `git push` behind one already was.
  - A pull request named after a body: `gh pr comment --body "…" <url>`.
- **Less of what it didn't touch is.**
  - Only a command the shell runs counts: on its own, after `;`, `&&`, `|`, a newline, `(`, `$(` or
    a backtick, or inside `bash -c '…'`. One quoted as another program's argument
    (`python3 x.py 'gh pr comment <url>'`) watches nothing.
  - A link in a `--body`, `--title` or `--subject` starts no watch:
    `gh pr merge 5 --subject "Revert <url>"` watches #5 only.
  - `git push --dry-run` (`-n`) pushed nothing, so it watches nothing and stirs no watch.
- **A merge is the session's own however it is spelled**, so the session isn't pushed the merge it
  just ran: continued across lines with `\`, with an escaped `\"` in its `--body`, followed by a
  `# comment`, inside `(…)` or `bash -c '…'`, or behind a wrapper. A pull request or `--repo` given
  as a shell variable is no receipt.
- **Works behind a TLS-intercepting proxy.** GitHub requests trust the OS's certificate store (and
  `SSL_CERT_FILE` on Linux), as `gh` does.
- **Every command run by hand logs one `ran` line**: the command, which flags were given (names,
  never values), its exit code and how long it took. A usage error stops before the command runs
  and logs none.

## 0.4.2 — 2026-11-20

- **A session isn't pushed what it just did.** When a session merges, closes, reopens, readies or
  approves a pull request (`gh pr merge|close|reopen|ready`, `gh pr review --approve|--request-changes`)
  or transitions a Jira issue (`acli jira workitem transition --key …`) that it watches, that
  transition no longer starts a turn in it. It is still in `inkling events` (`own` in `--json`),
  and everyone else watching is told. `gh pr merge --auto` is unchanged: that merge is pushed when
  it lands. A merge a subagent runs counts as its parent's. Needs the `post-tool` hook.
- **Upgrading:** the watch store moves to version 5 on its first write; nothing to do. A downgrade
  refuses `watches.json` until this build is back.

## 0.4.1 — 2026-11-19

- **Install with Homebrew**: `brew install dpep/tools/inkling`.
- **Relative paths work.** `--config`, `--state`, `--watches`, `--waits` and `--log-dir` are
  resolved against the directory you ran from. Before, a relative path sent the resident server to
  a file under `/`, and push silently never happened.
- **`--log-dir off` means off for reading too.** `status` and `logs` say logging is off instead of
  reporting on the default log directory.
- **`config set <key> ""` removes without creating.** Removing an absent key no longer writes empty
  parent tables (which broke the `slack.mcp.tools.search` cleanup below with "missing field
  server") or an empty config file; removing a table's last key drops the table, keeping the
  file's opening comment. It says when the key wasn't set, or was retired.
- **`inkling config` names retired keys** still in your file, with the command that removes each;
  `config get` on one says it's retired instead of printing its value.
- **`inkling config` shows every file in use**, `watches.json` and `waits.json` included.
- **Refusals name the right command and reason.** `unwatch zzz` no longer says "watch takes…";
  `wait nonsense` says it isn't a pull request rather than calling it a channel; `unwatch 42` for
  something not watched says so instead of asking for a fuller reference.
- **Help text:** `wait --help` lists every `--until` value (`draft`, `open`, `approved`, `merged`
  as well as `changed`, `done`, `checks`); `unsubscribe` no longer contradicts itself about
  detaching.
- **The log never quotes a Slack reply.** A malformed bridge reply is logged by its length and
  where its shape went wrong; before, the warning carried up to 120 characters of it, which could be
  what somebody wrote.
- **A duration without a unit says so**: `serve.interval = 5` is refused with "expected a duration
  with a unit, e.g. 5s or 2m".
- **`status` counts only watches that were kept.** A `watch` of a pull request that doesn't exist
  or has already finished is no longer logged as registered.
- **An unknown config key lists only the sections that exist**, not the retired Slack-reaction
  ones.

## 0.4.0 — 2026-11-18

**Upgrading.** An old config still loads: keys only the Slack reactions read (`[window]`,
`[tracking]`, `[filters]`, `[status]`, `[run]`, `slack.personal`, `slack.channels`,
`slack.mcp.tools.search`) are ignored. `make install` no longer installs `slackmcp`, so delete a
leftover `~/.claude/bin/slackmcp` (or wherever your `BIN_DIR` points) by hand. If you installed the
Claude Code plugin from anywhere but `dpep/claude`, uninstall that copy first, or every hook fires
twice.

### Changed

- **The Claude Code plugin has a public home.** `/plugin marketplace add dpep/claude`, then
  `/plugin install inkling@dpep`, gets the four hooks and the inkling skill.
- **Published on crates.io as `inkling-dev`**: `cargo install inkling-dev`. The command is still
  `inkling`; the plain name on crates.io belongs to an unrelated crate.
- **Building needs Rust 1.88 or later**, now declared as `rust-version` in `Cargo.toml`.
- **`state.json` only caches Slack lookups**: channel name to id, and your own Slack user id. An
  older file still loads; the rest of it is dropped on the next write.
- **The docs describe Inkling as it is.** The README starts from requirements and install.
  `DESIGN.md`, `PLAN.md`, the dogfood log and the Slack-app notes are gone from the tree (git
  history keeps them); the reasoning that still applies lives in `docs/`.

### Removed

- **The Slack reactions**: `inkling run`, the `slackmcp` binary, and their config. Hidden and
  undocumented since 0.3.0. Watching a Slack message or channel is unaffected.
- **The `test-support` Cargo feature.** Only the reactions' integration tests used it.

## 0.3.0 — 2026-11-18

**Upgrading.** The watch store moves to version 4 on its first write; nothing to do. An older
build now refuses a store a newer one wrote instead of wiping it, and a resident server running one
stands down for the newer build, so `make install` hands over cleanly. Builds from before 0.3.0
can't tell, so don't run 0.2.x against a store 0.3.0 has written. To have posting a Slack message
watch it, add the Slack tools to the `PostToolUse` matcher (below).

### New

- **Watch a Slack message for replies and reactions.** `inkling watch <permalink>` reports
  `2 replies from @alice and @bob` and `1 reaction :white_check_mark:` — who and how many, never
  what anybody wrote. A reply is a message in its thread, or a later one in the same conversation:
  any in a DM, one that @mentions you in a channel. Each reply is told to each session once, on
  whichever of its watches reads it first. A reply or reaction the session posted itself isn't
  pushed — judged by what the hook saw it post, not by author, so your own reply from your phone
  still wakes it. A deleted message ends its watch (`state watched → gone`) after three reads in a
  row. Reads go through Claude Code's Slack connector (`claude -p`, about 2¢ each), at most every 5
  minutes, on a thread of their own so GitHub and Jira news never waits for them. **To have posting
  a message watch it, add the Slack send and react tools to the `PostToolUse` matcher:**
  `"matcher": "Bash|mcp__claude_ai_Slack__slack_send_message|mcp__claude_ai_Slack__slack_add_reaction"`
  (the Claude Code plugin's `hooks.json` has it). A `curl` to `chat.postMessage` is watched through
  the existing `Bash` matcher.
- **Watch a whole Slack channel.** `inkling watch '#incidents' --ttl 7d` (or its id, or its link)
  reports each round of new top-level messages as `3 messages from @john and @jane`. Explicit only:
  the `post-tool` hook never watches a channel. Thread replies don't count; a round only the
  session posted in isn't pushed; more than a page (100) says `at least 100`. A channel never
  finishes, so give it a longer `--ttl` than the 72h default.
- **A watched pull request reports new comments.** `github.com/you/repo#42 | 2 comments from
  @alice and coderabbitai (bot), 1 on a line`. Conversation comments, line comments and reviews
  with a body count; an edited comment doesn't, so a coverage bot rewriting its comment stays
  quiet. Comments only you wrote stay in `events` without a push. A watch registered before this
  reports only comments that come after.
- **An ended session's watches are paused until it comes back.** Once every session watching
  something has ended, Inkling stops reading it, so a closed session stops paying for Slack reads.
  `claude --resume` makes them due at once and the first reading reports the net change. The
  deadline keeps running. Terminal watches and channel watches are never paused. `inkling watch`
  marks paused watches `(paused)`; `inkling status` counts them.
- **`github.ignore_checks`.** Checks named here — a merge lock, a label policy — never turn a pull
  request red or hold it pending: `ignore_checks = ["merge-lock"]`.
- **A state change says who made it**: `state draft → merged by @you`, `open → approved by @alice
  and review-bot (bot)`. A pull request reads `approved` only once GitHub's review requirement is
  met.
- **Commit statuses are read, not just check runs.** CI that reports as a commit status (Buildkite)
  is named when red (`checks success → failure: buildkite/main`), and a pending one keeps the
  checks pending.

### Changed

- **Pushed lines carry facts, not commands.** A line keeps only what reading the news needs and
  the reference doesn't say: `(job 106193645679)` for a red Actions check instead of the `gh api
  …/logs` command, nothing for a red check from another app instead of `gh pr checks`, `1 on a
  line` for comments, `(thread <root ts>)`, `(C0E00000A, after <ts>)`. The commands are in the
  inkling skill; `inkling events` rows still end in them, and `--json` carries them as `lookup`,
  plus `partial` and `own`.
- **One push per round.** Everything due to a session at once arrives as one message, a line per
  change, so a merge queue landing fifteen pull requests costs one turn. News picked up at a prompt
  reads the same way.
- **Red is pushed only once a second reading agrees.** CI that marks a build red while a retry is
  still running used to push a failure gone a minute later. A red push now waits about a minute
  and is dropped if the checks moved on. Pull and `wait` are unchanged.
- **`inkling unsubscribe` is a mute.** It stops pushes and nothing else: the session's watches keep
  being read and shown at its prompt.
- **`inkling events` and `inkling watch` word things as the push does**: `open → merged by @x`,
  `at least 40 comments from @bob`, `1 reply, 2 reactions :dart:`. Past three names, bots are
  counted apart from people: `from 5 people and 2 bots`.
- **`inkling status` leads with watches, the server and who is subscribed**, and counts Slack reads
  and their cost in `upstream`.
- **`run` is hidden from `--help`, and the Slack reactions are no longer documented.** Inkling is
  the event feed for agents now; the reactions are parked (docs/deferred.md). Nothing changes for
  anyone still running `run` or `slackmcp`.
- **A second `github.hosts` entry is a config error.** Every host was read from the one `api_url`,
  so a pull request on an enterprise host was reported as the same number on github.com.

### Fixed

- **The `post-tool` hook watches only what a command works on.** A pull request linked from a
  description, a comment or `gh pr view`'s output, or named inside a commit message, quoted JSON or
  a heredoc, was watched as if you were working on it. Now `gh pr …` and `acli jira workitem` must
  run as a command, and only their own arguments count (plus the URL `gh pr create` prints).
  `gh pr view` with no argument no longer registers the current branch's pull request; `git push`
  still does.
- **`42`, `#42` and `repo#42` find what you are watching.** They only matched pull requests the
  Slack reactions had seen, so `inkling wait 42` failed for one watched by its full name.
- **No GitHub login no longer means nothing is read.** A missing or slow `gh auth token` stopped
  every poll, Jira included, and `inkling serve` refused to start. The token is now fetched only
  when a pull request is due, and the server picks up a login made after it started.
- **A command's time limit holds.** A token command, `acli` or `claude -p` that left a background
  process holding its output kept Inkling waiting past its limit. A command that runs out of time
  is now killed with everything it started, and a prompt no longer leaves `acli` processes behind.
- **One slow Jira issue no longer costs the others their reading.** Only the issue that timed out
  fails, and issues are read four at a time.
- **One pull request typed in two letter cases is one watch.** Pull requests are named in
  lowercase; a watch made before this keeps its old spelling until it ends.
- **A long watch no longer forgets its reader after a quiet week.** A reader is kept while it owns
  a watch or is owed news, so a `--ttl 30d` watch keeps its news.
- **`inkling watch` reads only what it was given**, and says why a reference couldn't be read
  (exit 1), rather than reading every other due watch.
- **`inkling events --since <id>:<n>` takes the eight-character id `status` shows.**
- **Inkling's hooks do nothing inside its own `claude -p` bridge**, and the bridge's call is bounded
  by its timeout.

## 0.2.1 — 2026-09-23

- **A pull request no longer goes red because an older run of a check did.** GitHub's check rollup
  reports one entry per check *run*, so a workflow that was cancelled as superseded and re-run on
  the same commit leaves both entries behind, and GitHub's summary of them stays `FAILURE` for a
  pull request that `gh pr checks` calls green and the merge box calls clean. Inkling now keeps
  the newest run of each check — same app, workflow, triggering event and name — and only believes
  red while those still back it; the failing check it names, and the log link beside it, come from
  the same set, so they can no longer point at a run whose logs have been collected. A rollup it
  can't read in full still counts as red. It also reads up to 100 checks on a commit rather than
  20, so the check it names on a pull request with many of them is the one that actually failed.
  Nothing to do on upgrade.

## 0.2.0 — 2026-09-20

Two things to know when upgrading from 0.1.0: run `make install` once more, and watches now last
72 hours unless you say otherwise.

- **`make install` copies the binary instead of symlinking it — re-run it once after upgrading.** A
  release build on a branch used to go live behind every session's hooks; now only `make install`
  does. The first install replaces the old symlink. The server already running is 0.1.0's and
  doesn't know to step aside: it keeps serving the old code until it goes idle or reaches its 24h
  cap, or until you stop it by the pid `inkling status` shows. Every install after that takes
  effect within seconds (below).
- **Watches last 72 hours by default, and events are kept for 72 hours**, up from 24. A session
  resumed after a weekend still reads what moved on Friday. `--ttl` still sets a watch's own
  deadline; existing watches keep the one they were given.
- **A `git push` to an existing pull request now watches it.** The push prints no URL, so the
  `post-tool` hook used to register nothing. It now takes the repository and branch git reports and
  watches every open pull request whose head is exactly that — upstream of a fork included, never a
  stranger's branch of the same name. `git -C <dir> push` counts too. A branch the session already
  watches is picked up without asking GitHub; otherwise the hook looks once, capped at 10s, and
  that is its only network call. If you wired `PostToolUse` from the README rather than the
  plugin, add `"async": true` to it.
- **Installing a new build takes over within seconds, with no gap in polling.** The resident server
  now notices a new build installed over the one it runs, starts it as its successor, and exits;
  `make install` wakes it so this happens at once rather than at its next reading. It hands off the
  same way at its 24h cap if anyone is still watching — before, nothing polled until a hook
  happened to start a server, and an idle session waiting on CI fires none.
- **Quiet watches are read less often, and the server sleeps between readings.** A watch is read at
  1/24 of how long it has been quiet, between once a minute and once an hour: every minute while
  it moves, hourly after a day of nothing. Touching it again (`gh pr …`, a `git push` to it,
  `inkling watch`) puts it back on every minute, so new CI on an old PR is still caught fast. The
  server sleeps until the next watch is due instead of ticking every 15s, and registering a watch
  wakes it. The cost: news on a PR nobody has touched for a day can be up to an hour late.
  `events --refresh` is now a floor under that schedule, not a schedule of its own, and
  `inkling status` has an `upstream` line counting reads against transitions.
- **`inkling wait --until checks` straight after a push waits for your commit's checks.** Two things
  used to cut it short: for a second or two GitHub still reports the commit you replaced, and a new
  head has no checks for a few seconds, which read as "this repository runs no CI" and exited 3 at
  once. Every wait now holds off 5s before its first reading, even one already satisfied, and "no
  CI" now means none of the repository's last five pull requests had checks, so a repo without CI
  still answers after the hold. In a repo with CI, a PR whose checks never start (`[skip ci]`, a
  path filter) now times out (exit 4) rather than exiting 3, and watches see such a head as
  `pending` rather than `none`.
- **A red Actions job points at its log, and a draft marked ready is no longer pushed.** The red
  line used to end in `gh pr checks`, whose next step, `gh run view --log-failed`, refuses until
  every job in the run has finished — minutes after the one that failed. It now ends in
  `gh api … /actions/jobs/<id>/logs`, which GitHub serves the moment the job ends; checks from other
  apps still get `gh pr checks`. `inkling events --json` rows carry the same `job`.
  `state draft → open` now waits in `inkling events` like `checks → pending` does: it starts
  review, and there is nothing to do about it.

## 0.1.0 — 2026-09-20

First tagged release, installed from source with `make install`; there is no Homebrew formula and
nothing on crates.io. The hooks ship as a Claude Code plugin.

- **A hook can no longer cost you a prompt.** If `config.toml` didn't parse, every hook exited 2 —
  which on `UserPromptSubmit` erases the prompt you just typed and on `SessionStart` blocks the
  session. Hooks now exit 0 whatever happens, including a panic, and say why in `inkling logs`. If
  you have been losing prompts and have a hand-edited config, this was it.
- **Nothing a session waits on is unbounded any more.** A prompt hook spends at most 3s looking
  upstream and 250ms waiting for the store, so its worst case is ~3.3s rather than however long
  `gh auth token`, `acli`, GitHub or another inkling took — previously measured still running at
  25s. Giving up skips a refresh, not a message: the feed still has everything for 24 hours. The
  numbers and what they cost are in docs/watching.md.
- **A flapping pull request can no longer fill your session.** At most five pushed messages per
  session per five minutes; the rest wait in `inkling events` for your next prompt. Before this, a
  review decision that oscillated pushed one message per tick — four a minute, for a day.
- **`inkling status` has a `last 24h` block** — sessions subscribed, watches registered,
  transitions, pushed/withheld/pulled, and what went wrong. Health in one command instead of five
  greps through the log.
- **One tool call can register at most eight watches.** A command whose output listed pull request
  URLs registered 1,586 of them, and the poll that followed asked GitHub about all of them at once
  — which fails, taking every other watch with it. Nothing you do by hand hits this cap.
- **`acli` and `gh auth token` are killed if they stop answering** (5s and 2s). A hung `acli` used
  to hang the resident server's tick for good, so nothing was delivered to anyone until it was
  restarted.

- **A suite that has only started is no longer pushed into a session.** A push costs a turn, and
  `checks … → pending` leaves nothing to do. It stays in `inkling events`, where a prompt made while
  CI runs still sees it; otherwise the verdict is pushed and passes over it.
- **A push no longer costs you two useless events.** The head commit briefly has no check rollup,
  and a reading without one now keeps the rollup it had instead of reporting `checks success → none`
  and `none → pending` ahead of the `pending → success` that was the news. A first rollup is still
  reported, so a pull request watched before its first check existed can't go red silently, and
  `wait --until checks` still answers straight away in a repository that runs no checks.
- **New: `inkling subscribe` / `inkling unsubscribe`.** A Claude Code session attaches its inbox,
  and a resident Inkling pushes each transition of something that session is watching into it the
  moment a poll finds it — one line starting `inkling:`, built only from the reference, what moved,
  and which check went red. Push and pull share one cursor, so a transition arrives once either
  way. Subscribing *attaches*: `unsubscribe` detaches the address and leaves your watches and your
  place alone, so `claude --resume` picks up the net change since you left.
- **New: `inkling hook post-tool`** (optional, a `PostToolUse` hook on `Bash`) watches the pull
  request or issue a command was about, so you never run `inkling watch` yourself. Deliberately
  narrow: `gh pr create|view|checks|ready|merge|edit|comment` and `git push`, references taken only
  from URLs, and a Jira key only where it was an argument to `acli jira workitem` — never a
  key-shaped word in output, where `UTF-8` and `CVE-2024` qualify. It makes no network call, so a
  push whose output carries no URL watches nothing rather than going to look; the first reading is
  left to the server's next tick. Measured at 0.2ms over the process itself for a command that
  isn't a candidate and 3ms when it is.
- **New: `inkling hook <session-start|session-end|prompt>`**, which reads Claude Code's hook payload
  on stdin. Three one-line commands in `settings.json` and no shell that picks a session id out of
  JSON — see the README. A hook never fails a session: on any error it logs and exits 0 saying
  nothing.
- **A resident server**, started by `subscribe` and `watch` when there is something to serve and
  gone about five minutes after there isn't. Nothing to install or restart. It polls on its own
  interval rather than the 60s prompt-refresh window, which is the staleness it exists to remove.
  `[serve]` configures `interval`, `idle_after` and `max_lifetime`.
- **`inkling status` shows the server and the readers** — whether one is running (from the lock,
  so a `kill -9` doesn't read as healthy), its pid, uptime, ticks and failures, and for each reader
  whether it is attached, where it has got to, and how many watches it owns. Never the token. A
  reader nothing can reach — detached, watching nothing, owed nothing — is counted as dormant rather
  than listed; its cursor is still kept for a week in case that session comes back.
- **You must do something: every watch now has an owner, and every read names one.** With several
  sessions running, one session's CI result arriving in another's turn is noise it can't act on.
  A watch registered from a session's Bash belongs to that session; from a terminal it belongs to
  `cli`. You are told about your own things and nothing else — two sessions watching one pull
  request still cost one poll and both hear about it. **`events --since 12` no longer works**: a
  cursor now names the stream as well as the position, and looks like `abc-123:12`. Pass the token
  `--json` prints on every row, or use `--subscriber <id>`. A bare number is refused rather than
  read as a position in whoever's stream happens to be asking. Bare `inkling events` now means
  "what's new for me" rather than the whole log, and `unwatch` withdraws your interest rather than
  removing a watch somebody else also has.
- **`watches.json` is written `0600`**, because it now holds session tokens. An existing file keeps
  its old permissions until the next write.
- **`owner/repo#N` works without the host, in every command that takes a reference.** It names a
  pull request completely once the host defaults, so `watch`, `unwatch`, `wait` and `run` all accept
  it. Only the shorter forms — `repo#N`, `#N`, `N` — still need a tracked record to select among,
  which is the one thing a short form is for.
- **One unresolvable reference no longer stops the rest.** `watch` and `unwatch` report what they
  couldn't resolve, act on what they could, and exit 1. `wait` deliberately keeps its all-or-nothing
  rule.
- **`inkling logs` sorts by timestamp** rather than assuming file order is time order, which stopped
  being true once a resident server appended to the same daily file. A watch deadline is also
  rounded to whole seconds where it is built, instead of claiming microseconds a 24h TTL never had.

- **New: `inkling watch` and `inkling events`.** `watch <ref>...` registers interest and returns;
  `events` prints what has moved since it last looked, and nothing at all when nothing has. An
  event is a transition — which reference, from what to what, when — never a snapshot, and the
  first reading of a watch is a baseline that reports nothing. Bare `inkling watch` lists what is
  being watched, `unwatch` stops. Every watch expires at its `--ttl` (24h), and anything that
  merges, closes, or reaches Done stops being watched after its last event.
- **`events --subscriber <id>`** keeps the cursor for you, for a caller with nowhere to put one,
  and delivers each transition to each subscriber exactly once. A subscriber seen for the first
  time starts from now rather than inheriting another session's backlog. Without it,
  `--since <cursor>` works from a cursor you keep — the last `seq` printed. `--json` emits an
  array, `--ndjson` one object per line; an empty result prints nothing in every format.
  Intended for a Claude Code `UserPromptSubmit` hook — see the README.
- **Jira issues are a second kind of reference**, watchable as a key (`AI-123`) or an
  `.atlassian.net/browse/` URL. Status comes from `acli`, which must be on `PATH` and
  authenticated; there is no token to configure. Jira keys are recognized on the command line
  only, never in Slack messages, so nothing new enters the reaction loop.
- **A red checks event names the job that failed.** It rides on the query already being made —
  measured, a three-reference batch costs one rate-limit point either way.
- **Watches live in `watches.json`**, beside `state.json`; `--watches` overrides the path.
  Deleting it forgets every watch and every cursor. Events are kept for 24 hours.
- **New: `inkling wait`.** Blocks until pull requests reach a state, then exits with a code saying
  how it resolved — 0 met, 3 precluded (closed while you waited for a merge), 4 timed out, 5 no
  such reference. `--until merged|approved|open|draft|done`, `--timeout`, `--interval`, `--json`.
  Several pull requests means all of them. Composes with the shell:
  `inkling wait --until merged 42 && deploy`.
- **`wait` defaults to `--until changed`** — the next move, whatever it turns out to be. It's the
  condition you can ask for without knowing the answer in advance. Something with nothing left to
  change (merged, or closed) resolves immediately rather than waiting out the timeout. Scripts that
  meant "until it merges" should say `--until merged`.
- **`inkling wait --until checks`** waits for CI to finish, exiting 0 green and 3 red. A repository
  that runs no checks resolves on the first poll rather than waiting out the timeout.
- **Every wait logs a summary line** — which predicate, how it resolved, how long it took, and
  whether sharing a poller actually saved anything (`polled` vs `shared`, `peak_watches`,
  `peak_batch`). Read with `inkling logs -g "wait finished"`.
- **Waiters share one poll.** Several `inkling wait` processes watching overlapping pull requests
  now coordinate through `waits.json`: one holds a lease and queries GitHub for everyone, the rest
  read its results. A killed holder is taken over after a couple of intervals, and every watch is
  cleaned up by the deadline its `--timeout` already implies. `--waits` overrides the path.

- **Overlapping runs can no longer clobber each other.** `inkling run` now takes an advisory lock
  on the state file, as the design always specified but the code never did; a second run finds it
  held, says so, and exits 0. Without it two concurrent runs each rewrote the whole snapshot, and
  the loser's ownership ledger was gone for good.

- **Merged now defaults to `:rocket:`, not `:purple_heart:`**, and `:done:` moved from approved to
  merged. A heart said nothing about shipping; a rocket is what engineers already use, and "done"
  means finished, which is merged rather than approved. Update with
  `inkling config set status.merged.canonical rocket`.
- **`:eyes:` is no longer treated as approval.** It conventionally means "I'm looking at this", so
  accepting it as evidence kept Inkling silent on a PR someone had merely glanced at — and it
  stayed silent when that PR was actually approved. If you have it in your own
  `status.approved.aliases`, remove it: `inkling config set status.approved.aliases '...'`.

- Project scaffold: library + binary crate, CI running tests, fmt, and clippy.
- Domain model — messages, references, and the lifecycle `State` whose ordering drives aggregation.
- Reference detection: GitHub pull-request links in Slack message text, including Slack's
  `<url|label>` wrapping, with non-PR GitHub links and lookalike hosts rejected.
- Configuration, with the emoji vocabulary fully config-owned and validation that rejects bad
  mappings at load rather than at 3am from cron.
- The discovery search window, and the age-based re-check schedule that backs off as a message ages.
- Reconciliation engine, plus fakes so the whole pipeline is testable without a network.
- GitHub pull-request status over GraphQL, batched one request per run.
- Slack via the MCP server, driven by a `claude` subprocess, with per-call tool allowlisting and
  bounded retries. Also shipped as the standalone `slackmcp` CLI.
- JSON state store, carrying the tracked records, the ownership ledger, and a channel-ID cache.
- `inkling run` / `status` / `check`, with `--dry-run` and `--json`.
- **A first run now looks back 24h, not 2h**, matching `window.max_lookback` — 24h was already the
  most Inkling would ever look back, so a shorter first run was an arbitrary extra limit. Searches
  now read oldest-first and a capped page advances the mark only as far as it actually read, so a
  busy channel catches up over successive runs instead of losing the remainder.
- **Discovery progress is now tracked per scope.** Previously one watermark covered every scope, so
  adding a channel to a running setup told it the recent past was already searched — it would find
  nothing until someone posted again. Each scope now gets its own mark, and a new one gets a
  first-run window. Existing state upgrades silently; the first run after upgrading re-scans
  `window.initial_lookback` per scope, which is harmless because tracking is idempotent.
