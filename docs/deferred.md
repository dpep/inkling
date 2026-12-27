# Deferred

Things deliberately not built, each with what was measured and what would
change the answer. The point is to avoid re-deriving the evidence — most of
these were decided against with numbers, not taste.

## Removed: Slack reactions (v0.1–0.3)

Inkling started as `inkling run`: a cron job that found pull-request links in
Slack messages and reacted to each message with its state (`:rocket:` for
merged, and so on), plus a standalone `slackmcp` CLI for the Slack bridge. It
worked end to end. Usage showed no demand — the binary went uninstalled for
weeks and nothing scheduled it — while the event feed for agents became the
product. It was hidden in 0.3.0 and deleted after it, because keeping it
compiling had a real cost: `ignore_checks` and the commit-status work both had
to keep reactions working. Git history keeps it.

What survived is the claude → Slack bridge, now used as a *source*: a Slack
message or channel is something to watch ([watching.md](watching.md#slack-messages)).

**Revisit when** someone wants Inkling to write to Slack rather than read it.
That is a different product, and it crosses [Observe, never
act](watching.md#observe-never-act) — argue it there first.

## Kept: Slack and Jira watching, despite zero local use

**Decided 2026-12-04.** A pruning review found no Slack or Jira reads and no
`acli` or Slack-send hook matches in thirteen days of one machine's logs, and
Slack is the largest source of upkeep (about 2.4k lines). Both stay: they are
used regularly on another machine, which these logs can't see. Local logs
are one machine's view; a zero there proves nothing about the others. Jira has
been read on this one too since 2026-12-16, while testing Inkling on itself.

**Revisit when** the per-command `ran` log line (and the `slack=`/`jira=`
counts on each `polled watches`) show no use on any machine that runs Inkling,
in two looks a month apart. Logs are kept 30 days, so the two cover both months.

**Look one, 2026-12-27, this machine:** no `slack=` reads in 23 days; every Jira read was a
sandbox self-test. The other machine is unread: `inkling logs -g "polled watches"` there, counting
`slack=` and `jira=` above zero, settles it. **Look two: late January 2027**, on both machines.
`slack:dms` and `slack:mentions` (#60) are the first Slack features to judge then, being the
newest and least used.

## Tuning how often a watch is read

**Placeholder, 2026-09-20.** A watch is read at 1/24 of how long it has been
quiet, clamped to [1m, 60m] (`watches_json::read_every`; the reasoning is in
[watching.md](watching.md#how-often-a-watch-is-read)). Chosen as "probably
still too much, but ok for now", not derived from data, because there was
none.

What was known when it was chosen:

| | |
| --- | --- |
| watch and event lifetime | 72h |
| reads of one watch, old fixed 60s refresh | 4,320 over 72h |
| reads of one watch that never moves, this rule | ~170 over 72h |
| GitHub cost of a tick | one batched query, ~1 rate-limit point |
| Jira cost of a tick | one `acli` per issue, ~1.5s each |
| resident server, before | awake every 15s for as long as a watch lived |

So the saving that mattered was the server sleeping, not GitHub's bill.

**Measured, 2026-12-04: kept as is.** Thirteen days of logs (Nov 22 – Dec 4)
held 2,776 upstream reads for 233 transitions, about 12 reads per transition.
A tick took 970ms at p50 and 1.5s at p95. That is far from the hundreds that
would argue for slowing reads. The caveat: most of those watches were pull
requests that merged quickly, so the ratio says little yet about a watch that
stays quiet for days.

**Revisit when** news on a quiet pull request arrives too late (the cost this
rule chose): speed it, or make more things count as a touch. Or when the
ratio climbs into the hundreds on long-lived watches: slow it. Jira watches
outnumbering pull requests would argue for a slower ceiling there
specifically, since each of those reads is a subprocess.

## Keeping a claude session alive for the bridge

**Deferred.** Measured 2026-08-19:

| | |
| --- | --- |
| `claude` startup, no connectors | 2.6s |
| with connectors loaded | 4.4s |
| a real Slack tool call | ~15s |
| bridge calls in a typical poll, when measured | **1** |

A persistent session saves the ~4.4s of startup and handshake, not the 15s —
the Slack round-trip and inference happen either way. And with one bridge
call per poll there is nothing to amortize across.

Token spend is already handled: the prompt cache carries between separate
`claude -p` invocations ($0.018 warm vs $0.059 cold, 76k cache-read tokens),
so a session would push an already-small number lower.

There is also a design conflict. Fresh processes are the current recovery
mechanism — 29 of 35 bridge failures were on attempt 1 and recovered on a
retry with a new connector handshake. A long-lived session that boots with an
incomplete tool list stays broken for its lifetime, so this is "daemon plus
health detection plus recycle-on-failure", not just "daemon".

Mechanism if revisited: `--input-format stream-json` with
`--output-format stream-json` streams messages into one process.

**Revisit when** many Slack watches are live at once, so a poll makes several
bridge calls and 15s each starts to matter.

## Writing the MCP config to a file instead of argv

**Open, small.** `[slack.mcp]` headers are expanded and passed via
`--mcp-config <json>`, so a token-bearing header is visible in `ps` while the
subprocess runs. `--mcp-config` also accepts a path, so a 0600 temp file
closes it. Worth doing before anyone points a real credential at it.

## Driving Slack from the calling Claude session

**Open, unresolved.** Instead of spawning a `claude -p` subprocess for each
read, let the session that already has Slack loaded do the reading. That
dissolves the per-call cost, the context-limit risk, and the connector-load
race in one go.

The catch is that it trades away the resident server: a poll on a schedule
has no session to borrow, and a session that is waiting rather than working
reads nothing. It would mean two modes — read-in-session and headless — which
is more surface, not less.

**Revisit if** Slack reads turn out to be wanted only "when I ask" rather
than on a schedule.

## Becoming a real Slack app

**The big one.** Every Slack read today is a `claude -p` call through Claude
Code's Slack connector: about 2¢, up to a minute, and occasionally a connector
that didn't load. An internal single-workspace Slack app with its own token
would replace that bridge entirely, and with it the prompt-injection surface,
the JSON-parsing failure modes, the per-call cost and the connector-load
flakiness. It would also say *who* reacted (`reactions.get`), which the bridge
can't.

The cost is a token Inkling would own and have to protect, and an app each
user installs into their workspace.

**Revisit when** the bridge's cost or flakiness shows up for Slack watches —
`inkling logs -g polled` counts `slack=` reads, and failures land beside them.

## Recall: the rest of the spec

**2026-12-04.** V1 of `inkling recall` ([watching.md](watching.md#recall))
shipped narrower than its spec. Each cut below is safe while recall stores only
the session's own words.

- **What a session read.** This means the output of `gh pr view --comments`,
  `gh pr checks` and `acli jira workitem view`, plus the Slack read tools added
  to the `PostToolUse` matcher. All of it is other people's prose. It needs
  redaction first (Launder, once it is on crates.io) and an argument in
  watching.md. The matcher has a cost too: it would spawn a process on every
  Slack read.
- **A `people` table** mapping handles to display names. `--who` matches
  whatever spelling the log holds today, `@login` or a Slack name.
- **Edits and deletions.** Inkling never sees comment text, so it can't see the
  text change or go away.
- **Retention.** No `[recall] retention` setting. Rows are small; revisit when
  someone's file is big enough to notice.
- **Highlighted excerpts beyond `[brackets]`**, and recall counts in
  `inkling status`.
- **Semantic search** (sqlite-vec plus local embeddings). Revisit only once an
  agent judging relevance on the results feels too limited.

**Revisit when** a recall that should have found something didn't, because the
words were only in something the session read.

**Keep recall itself while** it is asked a handful of times a week across machines. On
2026-12-27 it had been run twice in eleven days on this one, against about 2.9k lines and an
index written on every Bash call. Judge it at the late-January look with Slack and Jira: below
the bar there, it is the next pruning candidate; the rest of its spec stays frozen until then.

## Quadratic re-lexing in `detect::run`

**Accepted, 2026-12-03.** Pathological command lines take 1–5s per
`post-tool` call: 12KB or more of unclosed or nested `$(` / `$((`, or
`"$(cat <<E"` repeated. Each unclosed substitution is a command that runs to
the end of the line, and `run()` re-lexes every one of them for each verb it
checks (about 18), so the cost grows with the square of the line.

It stays because nobody pays it. The hook runs async, so a slow call delays
no turn, and agents don't write these shapes.

**Revisit when** a real command shows up slow in the logs. The fix is to lex
each line once in `run()` and cache its commands and words for every verb.

## Declined for 0.5.0

Each was raised in review and judged not worth its cost yet.

- **A pull request numbered after flags** (`gh pr merge --squash 7 -R o/r`).
  Telling `7` from a flag's value needs a complete table of every `gh pr`
  verb's flags and which take values, and that table drifts with each gh
  release. A gap in it watches the wrong pull request, which is worse than
  watching none. The number-first form covers how agents write it.
- **Redacting an invalid `config set` value from the TOML error.** The value
  reaches the ERROR log line inside toml's own message (`config_edit.rs`,
  `WouldBeInvalid`), and blanking it there would also blank unrelated text
  when the value is short. It matters because `[slack.mcp] headers` can hold
  a literal token. Revisit by logging the error's kind and position instead
  of toml's snippet.
- **A structured `by` on `Event`.** Who caused a transition lives in the `to`
  text (`merged by @dpep`). Splitting it out changes event wording and the
  store, so it belongs with the next change to event wording, not on its own.
