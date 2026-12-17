# Waiting

Status: built. This is the design as it was argued; [Where the build departed
from the design](#where-the-build-departed-from-the-design) records what
changed on contact with GitHub.

The idea: `inkling wait <pr>` blocks until a condition on that pull request is
met, then exits with a code that says how it resolved. Callers are people,
agents, and scripts — agents especially, which otherwise fake this with
polling loops around `gh pr view`.

The two motivating uses, verbatim:

- "wait for some PR to merge"
- "wait for CI to finish (or fail) so i can respond"

## What this is, conceptually

A wait is about a GitHub *reference*, a pull request or an issue, and nothing else. No Slack — a
wait never touches the claude → Slack bridge, which is the slow and flaky part
(docs/deferred.md measured ~15s per call, 29 of 35 failures on first attempt).
The pieces a wait reuses are the ones already pure and adapter-free:
`Reference`, `State` and its ordering (src/domain/model.rs), the batched
`StatusProvider` (src/ports.rs, src/adapters/github.rs), and the reference
parsing every command shares (src/main.rs).

So the core abstraction, in a sentence: **a wait is a bounded observation loop
over references, evaluating an ordered-threshold predicate against each
observation.** It is the same observation everything else in Inkling makes,
applied eagerly on behalf of someone who is blocked.

What a wait is *not*: an action. It performs nothing on completion — no
`--then <cmd>`, no hooks, no callbacks. The shell already composes:
`inkling wait 42 && deploy`. The moment a wait can run a command, Inkling is a
generic automation platform, which it will not become (see [Observe, never
act](watching.md#observe-never-act)). Callbacks stay "maybe one day," and one
day may never come.

## The actual hard problem: the concurrency model

The blocking API is trivial — a loop, a sleep, a deadline. The hard part is
that Inkling was a single-writer, short-lived process, and "N callers block
until a condition is met" breaks both of those adjectives. Its state file had
no lock at all: its safety was atomic rename plus the fact that two runs
rarely overlapped. Whole-snapshot load-modify-save with no lock means two
concurrent writers silently last-writer-win.

Three shapes were considered:

**A daemon.** Waiters connect to a long-lived process that owns all polling.
This is the textbook answer and the wrong one here: it adds a second mode of
operation (start it, health-check it, restart it), a client/server protocol,
and lifecycle management — for a CLI whose whole operational story was "run
it, and the state file is hand-readable at 2am." docs/deferred.md
already rejected a persistent process once for the bridge, partly because
fresh processes *are* the recovery mechanism. Same reasoning applies.

**N full processes contending on the store.** Each waiter polls for itself
and writes the shared state. This fails the dedup requirement outright (N
waiters = N× polling), and it puts N writers on a snapshot that has no lock
and no merge.

**Cooperative short-lived processes — chosen.** Waiters are ordinary CLI
processes that coordinate through a small shared file of their own,
`waits.json`:

- Each waiter registers a *watch*: references, predicate, deadline.
- One waiter at a time holds a *poller lease* (pid + heartbeat timestamp in
  the same file). The lease holder polls GitHub for **all** active watches in
  one request — the existing provider already batches N references into one
  aliased GraphQL query, so "poll once for everyone" is literally
  `provider.lookup(&all_watched_refs)`. It writes the observations back.
- A waiter takes its first reading itself, since one from before it began may
  be of a commit a push has replaced. After that, non-holders read the latest
  observations from the file (a local read, cheap at any frequency) and
  evaluate their own predicate. One the file can't answer asks GitHub for its
  own references, so nobody waits on a holder that was killed or doesn't know
  of them yet.
- A lease whose heartbeat is older than ~2 poll intervals is stale and taken
  over. A watch past its deadline is garbage, collected by whoever next holds
  the file. Crashed waiters therefore need no reaper: the deadline that every
  wait must have anyway *is* the cleanup mechanism — the orphan-record error
  is defined out of existence rather than handled.

All `waits.json` access is load-modify-save under a real file lock. Writes
are tiny and infrequent: register, heartbeat, observations, deregister.

Why a file of its own: nothing in it is authoritative — every entry is
rebuilt by the next poll — so it can have its own freshness and locking story
without infecting state that has to survive. The cost is a second source of
truth about "current state of a PR", accepted because a wait genuinely wants
different freshness: someone is blocked *right now*.

What would change this: if waits become numerous, hours-long, and
machine-spawned, N sleeping processes plus a lease dance starts to look like
a worse daemon, and an actual daemon (or a push-driven design where webhooks
replace polling entirely) becomes right. The
wait loop is shaped for that future: its single seam is an `observe()` step,
and webhook delivery would slot in behind it.

Inkling did later grow a resident server, for pushing news into sessions
([watching.md](watching.md#who-polls)). It isn't the daemon rejected here:
nobody installs, starts or restarts it, it stands down when idle, and all its
state is on disk. Waits don't depend on it. They still coordinate among
themselves through `waits.json`, so `inkling wait` works the same with or
without one running.

## The predicate vocabulary

Resist the DSL. The smallest vocabulary covering the stated cases is one
flag, one word:

```
inkling wait <pr>... [--until changed|merged|approved|open|draft|done|checks] [--timeout 30m]
```

- `--until changed`, the default, resolves on the first move in any direction
  from where the wait began. It is the one condition that needs no guess
  about what comes next, which is why it is the default. Any one of several
  moving is enough, unlike every other condition. Something already merged or
  closed has nothing left to change, so once all of them are, it resolves
  precluded rather than waiting out the timeout.
- `--until <state>` means "reached **at least** `<state>`." `State` is an
  ordered enum whose declaration order is the ordering, so this predicate is
  `observed >= threshold` — nearly free. `--until merged` is `>= Merged`,
  i.e. `== Merged`, since Merged is the top.
- Several PRs means all of them: fold with `min`, then compare once. `min(states) >= threshold` is
  "every reference has reached the threshold." No new machinery.
- **Precluded** falls out of the same ordering: an observation that is
  terminal but below the threshold can never satisfy it. Since Merged is the
  top and Closed the bottom, precluded means exactly "a PR closed while you
  waited for something better." No special case — the enum's shape does the
  work, which is the strongest sign the predicate matches the domain.
- `--until closed` is deliberately not offered: `>= Closed` is trivially true
  (Closed ranks lowest), so the threshold form can't express it. The honest
  spelling of "wait for it to end either way" is `--until done` — the
  reference reached a terminal state, reported as which one. This is also
  exactly the shape CI needs, which is not a coincidence.
- `--until checks` is the CI case, below.

That is the whole language. No `--filter` expressions, no boolean operators,
no field comparisons. A threshold, terminality, CI and "anything at all"
cover both stated uses; anything more is the rules engine that turns this
into the automation platform the non-goals rule out. If a third predicate
shape ever demands entry, it should have to argue its way into this section.

## CI, honestly

"Wait for CI" is the motivating example and Inkling models no CI state at
all. `State` has no rung for it and couldn't: check status is not a position
on the merge ladder (a PR can be approved with failing checks). It is a second
axis, not another rung, and needs its own tiny lifecycle:

```
CheckState { Pending, Failure, Success }     // terminal: Failure, Success
```

Costs, itemized:

- **Provider**: the head commit's `statusCheckRollup.state` rides on the same
  GraphQL query — one more field, no extra round trip. `RefStatus` grows an
  `Option<CheckState>` (`None`: repo has no checks configured — a wait on it
  should fail fast, not spin for the full timeout). Exact response shapes —
  no checks, queued, in-progress, a re-run — need recorded fixtures first.
- **Domain**: the enum, its terminality, and the predicate arm. Small.
- **A real semantic wrinkle**: check terminality is not permanent. A new push
  or a re-run takes a red rollup back to pending. The pull request
  lifecycle's invariant — terminal means stop polling forever — does not hold
  for checks. Confined to the ephemeral wait loop, the wrinkle costs nothing
  (each poll evaluates the current observation; the first terminal one ends
  the wait, which is right for "so I can respond"). Anything that stores
  check state has to treat its terminality as provisional.
- **Not modelled**: individual checks. `--until checks` answers "did CI
  finish, and green or red" via the rollup. "Wait for the deploy job
  specifically" is out of scope; the rollup is the line.
- **The rollup's own `state` field is not the answer for red.** It sums every
  run ever recorded on the commit, including ones a re-run superseded, so it
  reports red for checks that are now green. Inkling reads red back off the
  latest run of each check instead — see [watching.md](watching.md#red-that-a-re-run-already-answered).
  This stays a three-state lifecycle: a cancelled run that nothing replaced is
  red, like everywhere else that reports on it, and so `--until checks`
  resolves `precluded` rather than waiting out its timeout on a run that will
  never finish.

So yes — CI is a bigger lift than the PR-lifecycle case, mostly in fixtures
and the terminality caveat rather than code volume. It gets its own
milestone rather than padding the first one.

## Exit codes and output

Agents and scripts must distinguish outcomes without parsing prose.
The top-level error path exits 2 (src/main.rs), and 1 means a partial
result; `wait` keeps 0 and 2 meaning the same and claims new codes rather
than overloading 1:

| code | meaning |
| --- | --- |
| 0 | condition met (`--until checks`: checks green) |
| 2 | error — config, credentials, GitHub unreachable past retries |
| 3 | precluded — resolved terminally against the condition: PR closed while waiting for merged/approved; checks red; nothing left to change |
| 4 | timed out, still undecided |
| 5 | reference vanished — 404/not-visible; fails fast on the first poll rather than burning the timeout on a typo |

With `--json`, stdout is one JSON object: outcome, final
observed state per reference, checks state when asked for, seconds waited
(whole seconds — a poll-interval-derived duration has no sub-second
precision), polls made. Progress chatter goes to the log layer, not stdout.
On timeout the last observation still prints — the consolation prize the
caller can act on. `--timeout` has a default (30m) rather than being
optional-and-infinite; an unbounded wait is a hung agent.

## What it cost the rest of Inkling

- **Code**: nothing existing changed. New: a pure `domain/wait.rs` (predicate
  and fold), the wait loop in `src/wait.rs`, `CheckState`, one provider field,
  and the `waits.json` adapter.
- **The missing lock got urgent.** Once `inkling` processes routinely run for
  minutes, overlapping ones are the normal case. The waits file had a lock
  from day one; `state.json` got one as its own small change.
- **Logs interleave.** Several processes append to the same daily log file
  (src/obs.rs), so `inkling logs` sorts by timestamp rather than trusting
  file order.
- **Rate budget** is shared but roomy: a batched single-PR query costs ~1
  point of GitHub's 5000/hr; a 30-minute wait at the default 15s interval is
  ~120 points, and the lease means fan-out adds waiters, not queries.
- **Conceptual surface.** The pitch grew a clause: Inkling observes external
  lifecycles, and lets you block on one. A real widening, but it stays on the
  observe side of the observe/act line.

Not building one piece stays on the table: if real usage is always one waiter
per PR, the lease machinery is coordination without load, and `wait` should
be a self-contained polling loop.

## How it was built

Four steps, each landing on its own: fixtures, `wait` on the PR lifecycle,
`--until checks`, then shared polling. Shared polling is on by default rather
than behind a flag: with one waiter it is the same query plus a lock and a
small write.

The fixtures came first. All four rollup shapes were recorded from the live
API and kept as constants in `src/adapters/github.rs`'s tests: `SUCCESS`
(dpep/inkling#1), `PENDING` (rust-lang/rust#161731), `FAILURE`
(rust-lang/rust#161685), and `null` — no checks configured — from an old
pre-Actions PR (sinatra/sinatra#100). The rollup rides on
`commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }`;
`commits.nodes` can also be empty, so both emptinesses read as "no checks".
A 3-reference batch *including* the rollup measured **1 point** of GitHub's
5000/hour, so batching more references into a wait is free.

### Where the build departed from the design

- **The lock is `flock` via `libc`, not `fs2`.** The plan named `fs2`, but
  `libc` is already a direct dependency and the mechanism is a dozen lines.
  It also gets the property a hand-rolled lockfile misses: the kernel
  releases the lock when the process dies, so a `kill -9` can't leave a stale
  one. `state.json` got the same lock, as its own change.
- **A partial reading is not judged**, except by `changed`, which one
  reference moving settles. Not in the design, and load-bearing: a
  waiter whose shared readings cover only some of its references would fold
  `min` over the subset and could report met while the missing reference is
  nowhere near. The loop now distinguishes "fewer readings than references"
  from "nothing to judge".
- **`ERROR` joins `FAILURE`.** A check that failed to *run* is the same news
  as one that failed, for someone waiting to respond. Any unrecognized rollup
  state reads as pending, so an unfamiliar value makes a wait keep waiting
  rather than announce a result GitHub didn't give.
- **"No rollup" is not "no checks" on its own.** The design read a null
  rollup as a repository without CI. It is also what a repository *with* CI
  reports for the few seconds after a push, before its first check run
  exists, so a wait started then precluded at 0s (dpep/inkling#13). Measured
  on a scratch probe repository (since deleted): after a push the head had no rollup for 2–4s, then
  `PENDING`; across 52 PR openings in dpep repos the Actions suite appeared
  2–7s after, with one at 54s. The discriminator is the repository's history:
  each batch asks every repository once for its last five pull requests'
  head rollups, and a null rollup reads as pending if any of them had one.
  A repository without CI still answers on the first poll. Asked once per
  repository rather than per reference because it's free that way — 40
  references over five repositories stayed at 1 point, where asking per
  reference cost 3. Rejected:
  - *the PR's previous commit* — a force-pushed single-commit PR has none;
  - *the base branch's head* — repos whose CI runs only on `pull_request`
    (the probe) have no rollup on main;
  - *check suites on the head* — Codecov and Claude park a `QUEUED` suite on
    every commit, CI or not;
  - *`.github/workflows`* — misses non-Actions CI, and a path filter means
    a workflow exists that won't run;
  - *a grace window* — costs every repository without CI its length, and a
    window sized to the typical 2–7s would still preclude falsely on a slow
    queue;
  - *the head commit's age* — an old commit pushed now looks settled.

  What this costs: a CI repository where this PR's checks will never run
  (`[skip ci]`, a path filter, an ancient pre-CI PR) now waits for the
  timeout and exits 4 instead of 3. That's the honest answer — nothing
  decided — and a false "precluded" is the worse error, since a caller stops
  waiting on it.
- **A wait holds off 5s before its first reading** (`SETTLE` in
  `src/wait.rs`). For 0–2s after a push GitHub still serves the *previous*
  head, whose rollup can be settled — a wait started then answered
  `precluded` about the commit just replaced, and a green one would have
  been a false `met`. Nothing in the response tells the two apart. This is a
  grace window, which the rejection above argues against, but a different
  one: fixed at 5s (2.5× the worst seen) rather than sized to a CI queue, so
  it costs every wait 5s, not every CI-less repository up to a minute. Rejected for now:
  - *checking the head sha against what was pushed* — exact, but only the
    caller knows the sha, so it means a `--sha` flag callers forget, or the
    post-tool hook parsing `git push` output and keeping per-PR state.
    Revisit if a wait is ever seen judging a replaced head despite the
    settle, e.g. on a slower GitHub day than the one measured.
- **A waiter's identity carries a counter**, not just pid and timestamp — two
  observers constructed in the same millisecond otherwise collide, and each
  would think it already held the other's lease.

## Measuring whether this earns itself

Every wait writes one summary line to the log, which is where the open
question gets settled by counting rather than by recollection:

```
wait finished until=changed outcome="timed_out" waited_seconds=20 polls=5
  watching=1 polled=5 shared=0 peak_watches=2 peak_batch=1
  takeovers=0 incomplete=0 failures=0
```

What each field is there to answer:

- **`peak_watches`** — the one that decides whether shared polling stays. Stuck at 1 across real
  usage means the lease is coordination without load; delete it and keep
  `wait` a self-contained poll loop.
- **`polled` vs `shared`** — the saving, per waiter. A waiter with
  `polled=1, shared=4` made one GitHub request, its first; the other four
  readings came from somebody else's.
- **`peak_batch` vs `watching`** — whether a poll covered more than its own
  waiter's references. Equal means no dedup happened even when several
  waiters were present, i.e. they were watching disjoint things.
- **`until` and `outcome`** — which predicates people actually reach for, and
  whether waits resolve or expire. Mostly `timed_out` would say the default
  30m is too short, or that the wrong thing is being waited on.
- **`waited_seconds`** against `polls` — what a real wait costs, which is
  what the `--timeout` and `--interval` defaults should be tuned from rather
  than guessed at.
- **`takeovers`** and **`failures`** — how often a holder dies mid-wait and
  how often GitHub blips. Both are meant to be rare; neither being rare is
  its own finding.

Read them with `inkling logs -g "wait finished"`.

## What would tell us this is wrong

- **Waits cluster on Slack-side conditions.** If what people actually ask is
  "wait until someone reacts / replies," the GitHub-only design missed the
  point — and the answer is probably still no, because a 15s flaky bridge is
  a terrible substrate for a tight poll loop; that demand feeds [a real Slack
  app](deferred.md#becoming-a-real-slack-app) instead.
- **One waiter per PR, always.** Then shared polling never earns itself: drop the lease,
  keep `wait` a self-contained loop, delete this doc's hardest section.
- **Dozens of concurrent long waits.** The cooperative model is the wrong
  side of the daemon line; revisit alongside a push-driven design rather
  than growing a bespoke daemon here.
- **Predicate pressure.** Repeated asks for a specific check, an author
  filter, a label — evidence the one-word vocabulary is too small. The
  answer is a named flag per proven case, never an expression language; if a
  flag can't express it, that's the signal this belongs in a different tool.
- **`--then` requests keep coming.** Hold the line: the shell composes. If
  agents genuinely can't (no persistent shell), that's a fact about agent
  harnesses worth designing for deliberately — as a proposed change to
  [Observe, never act](watching.md#observe-never-act), not a quiet flag.
