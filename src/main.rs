//! `inkling` — tells an agent when a pull request, Jira issue or Slack message
//! it cares about changes.

use chrono::{DateTime, SubsecRound, TimeDelta, Utc};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use inkling::adapters::github::GitHubProvider;
use inkling::adapters::slack_claude;
use inkling::adapters::store_json::JsonStore;
use inkling::adapters::watches_json::{TERMINAL, Unwatched};
use inkling::config::Config;
use inkling::config_edit;
use inkling::obs;
use inkling::ports::{Clock, StoreError, SystemClock};
use inkling::secret::Secret;
use std::path::PathBuf;

mod hook;
use hook::{hook, inside_bridge, swallowing};

#[derive(Parser)]
#[command(
    name = "inkling",
    version,
    about = "Tell an agent when a pull request, issue or Slack message it cares about changes.",
    long_about = "Watches GitHub pull requests and issues, Jira issues, and Slack messages and channels, \
and reports each transition once: checks going red or green, an approval, a merge, a status \
change, a reply.\n\n\
`wait` blocks until a pull request gets somewhere; `watch` and `events` register \
interest and read what moved later; `subscribe` and `hook` push news into a \
Claude Code session as it happens.\n\n\
Start with `inkling wait <pr>`, or install the hooks from the README."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,

    #[command(flatten)]
    common: Common,
}

#[derive(Args)]
struct Common {
    /// Config file. Defaults to $XDG_CONFIG_HOME/inkling/config.toml
    #[arg(long, short, global = true)]
    config: Option<PathBuf>,
    /// The directory inkling keeps its files in: watches, the Slack lookup
    /// cache, the recall index, the server's lock, and logs. Defaults to
    /// $XDG_STATE_HOME/inkling
    #[arg(long, global = true, value_name = "DIR", value_parser = state_dir)]
    state: Option<PathBuf>,
    /// More detail; repeat for more (-vv).
    #[arg(long, short, global = true, action = clap::ArgAction::Count)]
    verbose: u8,
    /// Where daily log files go, kept for 30 days. Defaults to logs/ in the
    /// state directory; "off" disables file logging.
    #[arg(long, global = true)]
    log_dir: Option<String>,
}

impl Common {
    /// Every path flag made absolute against `cwd`, once, so everything
    /// downstream — including a spawned server, which runs from `/` — names
    /// the same files.
    fn anchored(mut self, cwd: &std::path::Path) -> Self {
        for path in [&mut self.config, &mut self.state].into_iter().flatten() {
            *path = cwd.join(&*path);
        }
        if let Some(dir) = self.log_dir.as_mut().filter(|dir| *dir != "off") {
            *dir = cwd.join(&*dir).display().to_string();
        }
        self
    }

    /// `--state`, or the default every file inkling writes lives in.
    fn state_dir(&self) -> PathBuf {
        self.state
            .clone()
            .unwrap_or_else(inkling::default_state_dir)
    }
}

/// `--state` once took the Slack cache's file; refuse a file, rather than
/// make a directory beside it and silently start from nothing.
fn state_dir(value: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(value);
    if path.is_file() || path.extension().is_some_and(|e| e == "json") {
        return Err(format!(
            "--state now names a directory, which holds watches.json, \
             state.json, recall.db and logs/; give the one {value} is in"
        ));
    }
    Ok(path)
}

#[derive(Subcommand)]
enum Command {
    /// Block until pull requests, or GitHub issues, move.
    ///
    /// By default that means any change at all — the next step, whatever it
    /// turns out to be. Name a condition with --until to wait for something
    /// specific.
    ///
    /// Exits 0 when the condition is met, 3 when it can no longer be met
    /// (closed while waiting for a merge, a red suite, no checks to wait for,
    /// or nothing left to change), 4 on timeout, and 5 when there is no such
    /// pull request or issue, or it isn't visible to you. Composes
    /// with the shell: `inkling wait --until merged 42 && deploy`.
    Wait {
        /// What to wait on — a pull request or issue's URL, `owner/repo#12`, or a shorter
        /// form matching something already watched. Several means all of them
        /// must satisfy the condition, or any one of them move for `changed`.
        targets: Vec<String>,
        /// What to wait for. The default, `changed`, returns on the next
        /// move in any direction. `done` is either terminal state, merged or
        /// closed; `checks` is CI finishing, green or red. Or a state to
        /// reach at least, in order: `draft`, `open`, `approved`, `merged`.
        /// An issue has no checks and is never approved or merged.
        #[arg(long, short, default_value = "changed", value_parser = parse_until)]
        until: inkling::domain::wait::Until,
        /// Give up after this long, e.g. 90s, 30m, 2h.
        #[arg(long, short, default_value = "30m", value_parser = inkling::config::parse_duration)]
        timeout: std::time::Duration,
        /// How often to look.
        #[arg(long, default_value = "15s", value_parser = inkling::config::parse_nonzero_duration)]
        interval: std::time::Duration,
        /// Emit the outcome as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Watch things, and learn later what changed.
    ///
    /// Registers interest and returns. For a subscribed session a resident
    /// server keeps reading; `inkling events` reads what has moved since it
    /// last looked, polling first if its readings have gone stale.
    ///
    /// With no arguments, lists what is being watched. A watch ends when what
    /// it watches finishes — a pull request merged or closed, an issue closed or done —
    /// or can no longer be found, or at its `--ttl`, whichever comes first.
    Watch {
        /// Pull requests and GitHub issues — a URL, `owner/repo#12`, or a
        /// shorter form matching something watched — and Jira issues, as a key
        /// like `AI-123` or a browse URL. Slack: a message's permalink, or a whole channel as
        /// `#name`, its id, or its link.
        targets: Vec<String>,
        /// Stop watching after this long, e.g. 2h, 24h, 7d, 30d. A standing
        /// channel watch usually wants days.
        // Must equal watches_json::WATCH_TTL; a test holds them together.
        #[arg(long, default_value = "72h", value_parser = inkling::config::parse_duration)]
        ttl: std::time::Duration,
        /// Emit the watch list as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Stop watching.
    Unwatch {
        /// What to stop watching, in any form `watch` accepts.
        targets: Vec<String>,
        /// Stop watching everything.
        #[arg(long)]
        all: bool,
    },
    /// Print what has changed since last time, and nothing when nothing has.
    ///
    /// Each event is a transition — which reference, from what to what, and
    /// when — never a snapshot.
    ///
    /// Every reader has its own stream: you are told about the things you are
    /// watching, and nothing else. The reader is the session you are in, or
    /// the terminal you are at, and Inkling keeps its place. `--since
    /// <cursor>` resumes from a cursor you kept instead, which `--json`
    /// prints on every row, and moves nobody's place.
    ///
    /// Exits 0 whether or not anything had changed.
    Events {
        /// Resume from a cursor a previous run printed, e.g. `cli:7`.
        #[arg(long, value_parser = parse_cursor)]
        since: Option<inkling::domain::watch::Cursor>,
        /// Emit the events as a JSON array.
        #[arg(long)]
        json: bool,
        /// Emit one JSON object per line.
        #[arg(long, conflicts_with = "json")]
        ndjson: bool,
    },
    /// Have this session told the moment something moves.
    ///
    /// Attaches the session's inbox — Claude Code exports the socket and
    /// token to its hooks and Bash commands — so a resident inkling can push
    /// a transition in rather than wait to be asked. Attach and detach, not
    /// create and delete: your cursor and your watches live on either way, so
    /// `claude --resume` picks up the net change since you left.
    Subscribe {
        /// The session id to attach to. Defaults to the one Claude Code
        /// exports.
        #[arg(long)]
        session: Option<String>,
    },
    /// Stop pushing to this session.
    ///
    /// It stays attached, so its watches keep being read and the prompt hook
    /// still shows what moved.
    Unsubscribe {
        /// The session id to stop pushing to. Defaults to the one Claude Code
        /// exports.
        #[arg(long)]
        session: Option<String>,
    },
    /// Claude Code's side of the wiring: reads a hook payload on stdin.
    ///
    /// One-line commands in settings.json instead of shell that picks
    /// the session id out of JSON. A hook never fails a session — whatever
    /// goes wrong, this logs it and exits 0 saying nothing.
    Hook {
        /// Which hook is calling.
        #[arg(value_enum)]
        event: HookEvent,
    },
    /// The resident server. Started when it is needed and gone when it
    /// isn't; nothing runs this by hand.
    #[command(hide = true)]
    Serve {
        /// Wake the running server, if any, and exit. For `make install`: a
        /// shell can't write to a FIFO without blocking when nobody reads it.
        #[arg(long)]
        ring: bool,
    },
    /// Look back over what Inkling has seen.
    ///
    /// Searches a local index of what readings returned — titles, states,
    /// who commented and when, every transition — and what this machine's
    /// sessions did and wrote, as the post-tool hook saw it. Nothing is
    /// fetched. Narrow by time, person and words; judge relevance yourself on
    /// what comes back. Prints nothing and exits 0 when nothing matches.
    Recall {
        /// Words to look for in titles, keys and what a session wrote. Any
        /// may match; parts of words do too, case-insensitively. A link to a
        /// pull request, issue or Slack message finds it. None lists by time.
        words: Vec<String>,
        /// Only what moved at or after this: a duration back from now
        /// (`2d`, `6h`), `today`, `yesterday`, a date or an RFC 3339 time.
        #[arg(long, value_parser = parse_when)]
        since: Option<DateTime<Utc>>,
        /// Only what moved before this, in the same forms as --since. A
        /// date means the start of that day.
        #[arg(long, value_parser = parse_when)]
        until: Option<DateTime<Utc>>,
        /// Only what this person commented on, replied to or moved: a login,
        /// a Slack name, or part of one.
        #[arg(long)]
        who: Option<String>,
        /// Only pull requests, issues or Slack.
        #[arg(long, value_parser = clap::builder::PossibleValuesParser::new(inkling::recall::SOURCES))]
        source: Option<String>,
        /// Only what a session on this machine opened, pushed, commented on,
        /// wrote or looked at.
        #[arg(long)]
        mine: bool,
        /// Only what this session did; a prefix of its id will do.
        #[arg(long, conflicts_with = "mine")]
        session: Option<String>,
        /// At most this many results.
        #[arg(long, default_value_t = 50,
              value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..))]
        limit: usize,
        /// Emit the results as a JSON array.
        #[arg(long)]
        json: bool,
        /// Emit one JSON object per line.
        #[arg(long, conflicts_with = "json")]
        ndjson: bool,
    },
    /// Show watches, the resident server, subscribers, credential status, and
    /// the files in use.
    Status,
    /// List every setting with its value and default, or get or set one.
    Config {
        #[command(subcommand)]
        action: Option<ConfigAction>,
    },
    /// Read the log files.
    Logs {
        /// How many lines to show.
        #[arg(long, short = 'n', default_value_t = 40)]
        lines: usize,
        /// Only lines containing this text, case-insensitively. A substring,
        /// not a regular expression — alternation and character classes are
        /// matched literally.
        #[arg(long, short = 'g')]
        grep: Option<String>,
        /// Keep printing as new lines arrive.
        #[arg(long, short)]
        follow: bool,
        /// Print the log directory and exit.
        #[arg(long)]
        path: bool,
    },
}

/// The hooks inkling answers, named as Claude Code names them.
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum HookEvent {
    /// SessionStart — attach this session's inbox.
    SessionStart,
    /// SessionEnd — detach it.
    SessionEnd,
    /// UserPromptSubmit — print anything the push didn't deliver.
    Prompt,
    /// PreToolUse — note a merge or transition the session is about to make.
    PreTool,
    /// PostToolUse, PostToolUseFailure — watch what the session just touched.
    PostTool,
}

impl HookEvent {
    fn as_str(self) -> &'static str {
        match self {
            HookEvent::SessionStart => "session-start",
            HookEvent::SessionEnd => "session-end",
            HookEvent::Prompt => "prompt",
            HookEvent::PreTool => "pre-tool",
            HookEvent::PostTool => "post-tool",
        }
    }
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Print one key's value, as written in the file.
    Get {
        /// Dotted path, e.g. github.token_command or serve.idle_after
        key: String,
    },
    /// Set one key, creating the file if need be. An empty value removes it.
    Set {
        /// Dotted path, e.g. github.token_command or serve.idle_after
        key: String,
        /// Type is inferred: true/false, whole numbers, comma-separated
        /// lists, otherwise a string. Pass "" to remove the key.
        value: String,
    },
}

fn main() {
    // Rust ignores SIGPIPE, so writing to a closed pipe returns EPIPE and
    // println! panics — `inkling logs | head` would abort with a backtrace
    // instead of stopping. Restore the default so it exits quietly, like
    // every other command in a pipeline.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };

    // Matches kept, not just the parse: the usage line names which flags
    // were given, which the parsed values can't tell from defaults.
    let matches = Cli::command().get_matches();
    let mut cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    if let Ok(cwd) = std::env::current_dir() {
        cli.common = cli.common.anchored(&cwd);
    }

    let directory = log_directory(&cli.common);
    if let Some(dir) = &directory {
        let _ = obs::prune(dir, obs::KEEP_DAYS);
    }
    let _logging = obs::init(&obs::Options {
        directory,
        verbosity: cli.common.verbose,
        // A command's output is printed on stdout; the terminal layer would
        // otherwise say everything twice.
        quiet: cli.common.verbose == 0,
    });

    let started = std::time::Instant::now();
    let mut counted = Counted::default();
    let code = match run(&cli, &mut counted) {
        Ok(code) => code,
        Err(error) => {
            // Both sinks, deliberately. A server spawned by a hook has its
            // stdio on /dev/null and no terminal to print to, so until this
            // line existed a `serve` that died on its first act — an
            // unresolvable token, most often — died without saying anything
            // anywhere, while every hook went on spawning another one.
            tracing::error!(error, "inkling failed");
            eprintln!("inkling: {error}");
            2
        }
    };
    // Hooks and the server log their own work; this counts what people and
    // agents run by hand, so a command nobody uses shows as such.
    if !matches!(cli.command, Command::Hook { .. } | Command::Serve { .. }) {
        let (command, flags) = usage(&matches);
        tracing::info!(
            command,
            flags = flags.join(","),
            code,
            elapsed_ms = started.elapsed().as_millis() as u64,
            words = counted.words,
            hits = counted.hits,
            truncated = counted.truncated,
            "ran"
        );
    }
    // process::exit skips destructors, which would strand whatever the
    // background log writer still holds — including any error that explains
    // the exit code.
    drop(_logging);
    std::process::exit(code);
}

/// What a run found, for its usage line, where a count is natural.
#[derive(Debug, Default)]
struct Counted {
    words: Option<usize>,
    hits: Option<usize>,
    truncated: Option<bool>,
}

/// The command run, subcommands and all, and the names of the flags and
/// arguments given on the command line. Never their values: a recall's words
/// or a config value can be anything, a token included.
fn usage(matches: &clap::ArgMatches) -> (String, Vec<String>) {
    let mut command = Vec::new();
    let mut matches = matches;
    // Argument ids only: derive also names a group after each subcommand.
    let mut definition = Cli::command();
    let mut args: Vec<String> = Vec::new();
    while let Some((name, sub)) = matches.subcommand() {
        args.extend(definition.get_arguments().map(|a| a.get_id().to_string()));
        definition = definition
            .find_subcommand(name)
            .cloned()
            .unwrap_or_default();
        command.push(name);
        matches = sub;
    }
    args.extend(definition.get_arguments().map(|a| a.get_id().to_string()));
    let mut flags: Vec<String> = matches
        .ids()
        .filter(|id| args.iter().any(|arg| arg == id.as_str()))
        .filter(|id| {
            matches.value_source(id.as_str()) == Some(clap::parser::ValueSource::CommandLine)
        })
        .map(|id| id.to_string())
        .collect();
    flags.sort();
    flags.dedup();
    (command.join(" "), flags)
}

/// Where the log files are, or nothing when logging is off.
fn log_directory(common: &Common) -> Option<PathBuf> {
    match common.log_dir.as_deref() {
        Some("off") => None,
        Some(dir) => Some(PathBuf::from(dir)),
        None => Some(common.state_dir().join("logs")),
    }
}

/// Where `inkling status` says logs go: the directory being written, or that
/// writing is off.
fn logs_shown(common: &Common) -> String {
    log_directory(common).map_or_else(|| "off".to_string(), |dir| tildify(&dir))
}

fn config_path(common: &Common) -> PathBuf {
    common.config.clone().unwrap_or_else(|| {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(std::env::temp_dir);
        base.join("inkling").join("config.toml")
    })
}

fn run(cli: &Cli, counted: &mut Counted) -> Result<i32, String> {
    let path = config_path(&cli.common);

    match &cli.command {
        // Reading logs shouldn't depend on the config being loadable — a
        // broken config is exactly when you want to read them.
        Command::Logs {
            lines,
            grep,
            follow,
            path: show_path,
        } => {
            let Some(directory) = log_directory(&cli.common) else {
                println!("logging is off (--log-dir off)");
                return Ok(0);
            };
            if *show_path {
                println!("{}", directory.display());
                return Ok(0);
            }
            return logs(&directory, *lines, grep.as_deref(), *follow);
        }
        // Reads one local file; the config only for GitHub hosts, and a broken
        // one mustn't stop a search.
        Command::Recall {
            words,
            since,
            until,
            who,
            source,
            mine,
            session,
            limit,
            json,
            ndjson,
        } => {
            let hosts = Config::load(&path).unwrap_or_default().github.hosts;
            let (query_words, links) = recall_words(words, &hosts)?;
            let query = inkling::recall::Query {
                words: query_words,
                links,
                since: *since,
                until: *until,
                who: present("--who", who.as_deref().map(|w| w.trim_start_matches('@')))?,
                source: source.clone(),
                mine: *mine,
                session: present("--session", session.as_deref())?,
                // One more than asked for, so the log can count cut-short searches.
                limit: limit.saturating_add(1),
            };
            if let (Some(since), Some(until)) = (since, until)
                && until <= since
            {
                return Err("--until must be after --since".into());
            }
            let recall = recall_store(&cli.common);
            counted.words = Some(words.len());
            let mut hits = recall.search(&query)?;
            counted.truncated = Some(hits.len() > *limit);
            hits.truncate(*limit);
            if hits.is_empty() && !matches!(recall.summary(), Ok(Some(s)) if s.items > 0) {
                match recall.uncreatable() {
                    Some(error) => eprintln!("inkling: the recall index is empty: {error}"),
                    None => eprintln!(
                        "inkling: the recall index is empty; it fills as readings and the post-tool hook run"
                    ),
                }
            }
            counted.hits = Some(hits.len());
            recall_out(&hits, *json, *ndjson)?;
            return Ok(0);
        }
        // A broken config mustn't fail the install that rings.
        Command::Serve { ring: true } => {
            inkling::serve::ring(&inkling::serve::Config::in_dir(cli.common.state_dir()).doorbell);
            return Ok(0);
        }
        // Before the config load, so a config that won't parse is this hook's
        // failure rather than the session's — see `swallowing`.
        Command::Hook { event } => {
            if inside_bridge(std::env::var_os(slack_claude::BRIDGE_ENV)) {
                return Ok(0);
            }
            return Ok(swallowing(*event, || {
                let config = Config::load(&path).map_err(|e| e.to_string())?;
                hook(*event, &config, &cli.common)
            }));
        }
        Command::Config {
            action: Some(ConfigAction::Get { key }),
        } => {
            let document = config_edit::load(&path).map_err(|e| e.to_string())?;
            println!(
                "{}",
                config_edit::get(&document, key).map_err(|e| match e {
                    config_edit::EditError::NoSuchKey(_) => format!(
                        "{e}\n  the file only holds what you've changed; \
                         anything absent takes its default"
                    ),
                    e => e.to_string(),
                })?
            );
            return Ok(0);
        }
        Command::Config {
            action: Some(ConfigAction::Set { key, value }),
        } => {
            let mut document = config_edit::load(&path).map_err(|e| e.to_string())?;
            if value.is_empty() {
                // Nothing removed, nothing written: not even an empty file.
                let removed = config_edit::remove(&mut document, key);
                if removed {
                    config_edit::save(&path, &document).map_err(|e| e.to_string())?;
                }
                println!("{}", removal_out(key, removed));
                return Ok(0);
            }
            config_edit::set(&mut document, key, value).map_err(|e| e.to_string())?;
            config_edit::save(&path, &document).map_err(|e| e.to_string())?;
            println!(
                "{key} = {}",
                config_edit::get(&document, key).unwrap_or_default()
            );
            return Ok(0);
        }
        _ => {}
    }

    // A missing file is not an error: every field has a working default.
    let config = Config::load(&path).map_err(|e| e.to_string())?;
    let store = JsonStore::new(cli.common.state_dir().join("state.json"));

    match &cli.command {
        // Handled above, before the config load they don't need.
        Command::Logs { .. } => unreachable!(),
        // Get and Set returned above.
        Command::Config { .. } => {
            settings_out(&config.settings());

            let document = config_edit::load(&path).map_err(|e| e.to_string())?;
            let retired = config_edit::retired_present(&document);
            if !retired.is_empty() {
                println!();
                println!("retired    these keys have no effect; to remove them:");
                for key in retired {
                    println!("  inkling config set {key} \"\"");
                }
            }
            Ok(0)
        }
        Command::Subscribe { session } => {
            let id = session_id(session.as_deref())?;
            let replaced = subscribe(&id, &config, &cli.common, true)?;
            println!(
                "{} {}",
                match replaced {
                    true => "re-attached",
                    false => "subscribed",
                },
                short(&id)
            );
            Ok(0)
        }
        Command::Unsubscribe { session } => {
            let id = session_id(session.as_deref())?;
            match unsubscribe(&id, &cli.common, true)? {
                true => println!("unsubscribed {}", short(&id)),
                false => println!("{}: not subscribed; nothing to unsubscribe", short(&id)),
            }
            Ok(0)
        }
        // Handled above, before the config load they must not depend on.
        Command::Hook { .. } | Command::Serve { ring: true } | Command::Recall { .. } => {
            unreachable!()
        }
        Command::Serve { ring: false } => {
            hook::log_panics();
            let watches = watch_store(&cli.common);
            let github = GitHubOnDemand(&config.github);
            let jira = inkling::adapters::jira_acli::JiraProvider::new();
            let texts = inkling::adapters::texts_db::TextsDb::new(
                config.texts.messages(),
                config.texts.contacts(),
            );
            // Fails here rather than on the worker, where no one would see it.
            slack_threads(&config, store.path())?;
            let clock = SystemClock;
            let recall = recall_store(&cli.common);
            // Each source is read by a worker of its own, so none waits on
            // another and the loop is always free to deliver.
            let gmail = gmail(&config);
            let poller = || inkling::watch::Poller {
                store: &watches,
                github: &github,
                jira: None,
                slack: None,
                texts: Some(&texts),
                mail: None,
                clock: &clock,
                recall: Some(&recall),
            };
            let work = inkling::push::Tick {
                store: &watches,
                sessions: &inkling::push::RealSessions,
                clock: &clock,
            };
            let serving = serve_config(&config, &cli.common);
            let interval = serving.interval;
            let state = store.path().to_path_buf();
            let github_worker = |beside: &inkling::serve::Beside| {
                let poller = poller();
                keep_reading(beside, interval, |_| {
                    poller.poll_if_stale(TimeDelta::zero(), "serve")
                });
            };
            let jira_worker = |beside: &inkling::serve::Beside| {
                let poller = inkling::watch::Poller {
                    jira: Some(&jira),
                    ..poller()
                };
                keep_reading(beside, interval, |stop| {
                    poller.poll_jira("serve-jira", stop)
                });
            };
            let mail_worker = |beside: &inkling::serve::Beside| {
                let Some(gmail) = &gmail else {
                    return;
                };
                let poller = inkling::watch::Poller {
                    mail: Some(gmail),
                    ..poller()
                };
                keep_reading(beside, interval, |stop| {
                    poller.poll_mail("serve-mail", stop)
                });
            };
            // Built on its own thread: the reader caches who you are in a
            // RefCell, which can't be shared.
            let slack_worker = |beside: &inkling::serve::Beside| {
                let Ok(slack) = slack_threads(&config, &state) else {
                    return;
                };
                let poller = inkling::watch::Poller {
                    slack: Some(&slack),
                    ..poller()
                };
                keep_reading(beside, interval, |stop| {
                    poller.poll_slack("serve-slack", stop)
                });
            };

            match inkling::serve::run(
                serving,
                &work,
                &[&github_worker, &jira_worker, &mail_worker, &slack_worker],
            )
            .map_err(|e| e.to_string())?
            {
                inkling::serve::Outcome::AlreadyRunning => Ok(0),
                inkling::serve::Outcome::Served(_) => Ok(0),
            }
        }
        Command::Status => {
            let now = Utc::now();
            // A newer build's store reads as empty, and zeros here would send
            // someone to watch everything again.
            let watched = watch_store(&cli.common).read_current();
            match &watched {
                Ok(watched) => {
                    let live = watched
                        .watches
                        .values()
                        .filter(|w| w.deadline > now)
                        .count();
                    let paused = watched
                        .watches
                        .values()
                        .filter(|w| w.deadline > now && watched.paused(w))
                        .count();
                    println!("watching    {live}");
                    if paused > 0 {
                        println!("  paused    {paused} (every reader's session has ended)");
                    }
                    let today = watched.moved_within(TimeDelta::hours(24), now);
                    println!("  events    {today} in the last day");
                }
                Err(error) => println!("watching    unknown: {}", refused_store(error)),
            }
            println!(
                "recall      {}",
                recall_summary(&recall_store(&cli.common), Utc::now())
            );

            println!();
            serve_out(&inkling::serve::read_status(&serve_config(
                &config,
                &cli.common,
            )));

            if let Ok(watched) = &watched {
                println!();
                subscribers_out(watched, now);
            }

            println!();
            println!("github      {}", credentials(&config));

            println!();
            let absent = match path.exists() {
                true => "",
                false => "   (absent — using defaults)",
            };
            println!("config      {}{absent}", tildify(&path));
            println!("state       {}", tildify(&cli.common.state_dir()));
            println!("logs        {}", logs_shown(&cli.common));

            println!();
            match log_directory(&cli.common) {
                Some(directory) => last_day_out(&directory, now),
                None => println!("last 24h    unknown: logging is off (--log-dir off)"),
            }

            Ok(0)
        }
        Command::Watch { targets, ttl, json } => {
            let watches = watch_store(&cli.common);
            let clock = SystemClock;
            let mut refused = Vec::new();
            let mut unreadable = false;
            let owner = reader(TERMINAL, &watches.read());

            if !targets.is_empty() {
                let known = known(&watches.read());
                let references;
                let bridge = slack_claude::from_config(&config).map_err(|e| e.to_string())?;
                let named = |handle: &str| named(handle, &config, &bridge, &store);
                (references, refused) =
                    watch_targets(targets, "watch", &config.github.hosts, &known, &named);
                for problem in &refused {
                    println!("{problem}");
                }
                // Whole seconds, where the value is built: a deadline a day
                // out has no microseconds' worth of meaning, and printing
                // them anywhere downstream would invent some.
                let deadline = (clock.now()
                    + TimeDelta::from_std(*ttl).map_err(|_| "--ttl is too long".to_string())?)
                .trunc_subsecs(0);

                watches
                    .update(clock.now(), |file| {
                        for reference in &references {
                            file.watch(reference, &owner, deadline, clock.now());
                        }
                    })
                    .map_err(|e| e.to_string())?;

                // Read them now rather than leaving the baseline to whenever
                // `events` next runs: a transition in that gap would be
                // swallowed into the baseline, which is the one thing the
                // caller just asked not to happen.
                if !references.is_empty() {
                    let slack = slack_threads(&config, store.path())?;
                    let gmail = gmail(&config);
                    let these = Reading::These(&references);
                    let slow = Slow {
                        slack: Some(&slack),
                        mail: gmail.as_ref().map(|g| g as _),
                    };
                    match poll(
                        &config,
                        &watches,
                        &recall_store(&cli.common),
                        &clock,
                        these,
                        slow,
                        "watch",
                    ) {
                        Ok(polled) => {
                            for line in finished_already(&references, &polled, &watches.read()) {
                                println!("{line}");
                            }
                            for line in unread(&references, &polled, &watches.read()) {
                                println!("could not read {line}");
                                unreadable = true;
                            }
                            let typos = typos(&references, &polled, &watches.read());
                            if !typos.is_empty() {
                                watches
                                    .update(clock.now(), |file| {
                                        for reference in &typos {
                                            file.unwatch(reference, &owner);
                                        }
                                    })
                                    .map_err(|e| e.to_string())?;
                            }
                            for reference in &typos {
                                tracing::info!(%reference, owner, "watch refused; not there");
                                println!("not watching {reference}");
                            }
                        }
                        Err(error) => {
                            println!("could not read them just now: {error}");
                            println!("  the next `inkling events` will pick them up");
                        }
                    }
                }
                // Only what the first reading kept, not one it found missing
                // or finished: `status` counts these lines as watches.
                let kept = watches.read();
                for reference in references
                    .iter()
                    .filter(|r| kept.watches.contains_key(&r.key()))
                {
                    tracing::info!(
                        %reference,
                        owner,
                        deadline = stamp(deadline),
                        "watch registered"
                    );
                }
            }

            // Here as well as in `subscribe`, because the two halves of a
            // reason to serve arrive in either order: a session subscribes
            // before it has watched anything, and a watch outlives the server
            // that stood down when the last one finished.
            ensure_serving(&config, &cli.common, "watch");

            let listed = watches.read_current().map_err(|e| refused_store(&e))?;
            watch_out(&listed, &owner, clock.now(), *json)?;
            // The good references are watched either way; the exit code is
            // where a script learns that one of its arguments was not, or
            // couldn't be read.
            Ok(match refused.is_empty() && !unreadable {
                true => 0,
                false => 1,
            })
        }
        Command::Unwatch { targets, all } => {
            if targets.is_empty() && !all {
                return Err("unwatch needs something to stop watching, or --all".into());
            }
            let watches = watch_store(&cli.common);
            let clock = SystemClock;
            let owner = reader(TERMINAL, &watches.read());

            if *all {
                let dropped = watches
                    .update(clock.now(), |file| file.unwatch_all(&owner))
                    .map_err(|e| e.to_string())?;
                println!("stopped watching {dropped}");
                return Ok(0);
            }

            let known = known(&watches.read());
            let bridge = slack_claude::from_config(&config).map_err(|e| e.to_string())?;
            let named = |handle: &str| named(handle, &config, &bridge, &store);
            let (references, refused) =
                watch_targets(targets, "unwatch", &config.github.hosts, &known, &named);
            for problem in &refused {
                println!("{problem}");
            }
            let removed = watches
                .update(clock.now(), |file| {
                    references
                        .iter()
                        .map(|reference| (reference.clone(), file.unwatch(reference, &owner)))
                        .collect::<Vec<_>>()
                })
                .map_err(|e| e.to_string())?;

            for (reference, outcome) in removed {
                match outcome {
                    Unwatched::Removed => {
                        tracing::info!(%reference, owner, "watch removed");
                        println!("stopped watching {reference}");
                    }
                    // Somebody else asked for it too, and one poll serves
                    // both — so saying "stopped watching" without the caveat
                    // would misdescribe what is still on the list.
                    Unwatched::StillWatched => {
                        tracing::info!(%reference, owner, "watch released");
                        println!("stopped watching {reference} (another reader still is)");
                    }
                    Unwatched::Absent => println!("{reference}: you aren't watching that"),
                }
            }
            Ok(match refused.is_empty() {
                true => 0,
                false => 1,
            })
        }
        Command::Events {
            since,
            json,
            ndjson,
        } => {
            let watches = watch_store(&cli.common);
            let clock = SystemClock;

            // Only when the readings have aged: resolving the GitHub token
            // shells out, and this runs on every prompt.
            if watches.read().due(clock.now(), FRESH_FOR) {
                // A provider that can't be reached is a log line, not a
                // failure — a blip must not cost an agent its turn.
                let serving = serve_config(&config, &cli.common);
                let slack = slack_unless_serving(&config, &serving, store.path())?;
                // What the server reads anyway, like Slack.
                let gmail = gmail(&config).filter(|_| slack.is_some());
                let slow = Slow {
                    slack: slack.as_ref().map(|s| s as _),
                    mail: gmail.as_ref().map(|g| g as _),
                };
                if let Err(error) = poll(
                    &config,
                    &watches,
                    &recall_store(&cli.common),
                    &clock,
                    Reading::Stale(FRESH_FOR),
                    slow,
                    "events",
                ) {
                    tracing::warn!(%error, "could not refresh watches");
                }
            }

            // Two ways to name a reader and a place in its stream: a cursor
            // the caller kept, or one inkling keeps for it. Neither is a way
            // to read somebody else's.
            let (owner, events) = match since {
                Some(cursor) => {
                    let file = watches.read_current().map_err(|e| e.to_string())?;
                    let owner = reader_named(&file, &cursor.owner)?;
                    let due = inkling::domain::watch::addressed(&file.events, cursor.seq, &owner)
                        .into_iter()
                        .cloned()
                        .collect();
                    (owner, due)
                }
                None => {
                    let owner = reader(TERMINAL, &watches.read());
                    let due = watches
                        .update(clock.now(), |file| file.take(&owner, clock.now()))
                        .map_err(|e| e.to_string())?;
                    (owner, due)
                }
            };

            events_out(&owner, &events, *json, *ndjson)?;
            Ok(0)
        }
        Command::Wait {
            targets,
            until,
            timeout,
            interval,
            json,
        } => {
            if targets.is_empty() {
                return Err("wait needs at least one pull request".into());
            }
            let token = Secret::resolve(
                config.github.token_env.as_deref(),
                config.github.token_command.as_deref(),
            )
            .map_err(|e| e.to_string())?;

            // Read-only, and no lock: a wait never writes the watches. It
            // reads them only to expand short references like `inkling#2`.
            let known = known(&watch_store(&cli.common).read());
            let references = wait_targets(targets, &config.github.hosts, &known)?;

            let github = GitHubProvider::from_config(&config.github, token);

            let watching = references.len();
            let report = inkling::wait::Wait {
                references,
                until: *until,
                timeout: *timeout,
                interval: *interval,
                settle: inkling::wait::SETTLE,
                observer: &github,
                clock: &SystemClock,
                sleeper: &inkling::ports::RealSleeper,
            }
            .execute()
            .map_err(|e| e.to_string())?;

            // One line per wait, to the log file rather than stdout.
            tracing::info!(
                until = %report.until,
                outcome = report.outcome.as_str(),
                waited_seconds = report.waited.as_secs(),
                polls = report.polls,
                watching,
                incomplete = report.incomplete,
                failures = report.failures,
                "wait finished"
            );

            wait_out(&report, *json)?;
            Ok(report.exit_code())
        }
    }
}

fn logs(
    directory: &std::path::Path,
    lines: usize,
    grep: Option<&str>,
    follow: bool,
) -> Result<i32, String> {
    let recent = obs::tail(directory, lines, grep);
    if recent.is_empty() && !follow {
        // An empty directory and a filter that matched nothing look the same
        // in the output, so say which one happened.
        let hint = match grep {
            Some(needle) => format!("no log lines matching {needle:?}"),
            None => format!("no logs yet in {}", directory.display()),
        };
        println!("{hint}");
        return Ok(0);
    }
    for line in recent {
        println!("{line}");
    }
    if !follow {
        return Ok(0);
    }

    // Poll rather than watch: a log that appends a few lines per run doesn't
    // justify a filesystem-notification dependency. Tracking a byte offset in
    // the newest file keeps this to "read what arrived since last time".
    let mut current = obs::log_files(directory).pop();
    let mut offset = current
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map_or(0, |m| m.len() as usize);

    loop {
        std::thread::sleep(std::time::Duration::from_millis(500));

        let newest = obs::log_files(directory).pop();
        if newest != current {
            // Rotated at midnight, or the first file appeared.
            current = newest;
            offset = 0;
        }
        let Some(path) = &current else { continue };
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        // Truncated out from under us; start over rather than slice past the end.
        if text.len() < offset {
            offset = 0;
        }
        for line in text[offset..].lines() {
            if grep.is_none_or(|n| line.to_lowercase().contains(&n.to_lowercase())) {
                println!("{line}");
            }
        }
        offset = text.len();
    }
}

/// What `config set <key> ""` did.
fn removal_out(key: &str, removed: bool) -> String {
    match (removed, config_edit::retired(key)) {
        (false, _) => format!("{key} wasn't set; nothing to remove"),
        (true, true) => format!("removed {key} (retired, no effect)"),
        (true, false) => format!("removed {key} — now using the default"),
    }
}

/// Nobody knows their own Slack ID off-hand, so an omitted `slack.user_id` is
/// resolved from the credentials and cached — it costs a bridge call, and it
/// can't change for a given set of credentials.
fn resolve_identity<R: slack_claude::Runner>(
    slack: &slack_claude::SlackClaude<R>,
    store: &JsonStore,
    now: DateTime<Utc>,
) -> Result<String, String> {
    let known = store.load().map_err(|e| e.to_string())?;
    if let Some(id) = known.user_id {
        return Ok(id);
    }
    let retry = inkling::adapters::watches_json::SLACK_READ_FLOOR;
    if let Some(at) = known.user_id_failed_at.filter(|at| now - *at < retry) {
        return Err(format!(
            "it failed at {at}; asking again after {}",
            at + retry
        ));
    }
    let me = match slack.whoami() {
        Ok(me) => me,
        Err(error) => {
            let _ = store.update(|snapshot| snapshot.user_id_failed_at = Some(now));
            return Err(error.to_string());
        }
    };

    let cached = store.update(|snapshot| {
        snapshot.user_id = Some(me.id.clone());
        snapshot.user_id_failed_at = None;
    });
    if let Err(error) = cached {
        tracing::warn!(%error, "could not cache who you are in slack; asking again next time");
    }
    Ok(me.id)
}

/// Everything a short reference can select among: what is watched.
fn known(
    watches: &inkling::adapters::watches_json::Watches,
) -> Vec<inkling::domain::model::Reference> {
    watches
        .watches
        .values()
        .map(|w| w.reference.clone())
        .collect()
}

/// Fill in the parts of a reference the caller left out.
///
/// The one rule, for every command that takes a reference: `owner/repo#N`
/// names a pull request completely once the host defaults, and only the forms
/// shorter than that — `repo#N`, `#N`, `N` — need a watch, where a short
/// form genuinely selects among what is watched.
///
/// One rule for every command: with a rule per command, `watch` learned the
/// first half and `wait` did not, and both suites stayed green.
fn complete(
    owner: Option<String>,
    repo: Option<String>,
    number: u64,
    hosts: &[String],
    known: &[inkling::domain::model::Reference],
) -> Result<inkling::domain::model::Reference, String> {
    match (owner, repo) {
        (Some(owner), Some(repo)) => match hosts.first() {
            Some(host) => Ok(inkling::domain::model::Reference::github(
                host, &owner, &repo, number,
            )),
            None => Err(format!(
                "{owner}/{repo}#{number}: no github host is configured — give the full reference"
            )),
        },
        (owner, repo) => resolve(&owner, &repo, number, known),
    }
}

/// Find the one watch a short reference selects. Exactly one match or
/// nothing: acting on the wrong pull request is worse than being asked for a
/// fuller reference.
fn resolve(
    owner: &Option<String>,
    repo: &Option<String>,
    number: u64,
    known: &[inkling::domain::model::Reference],
) -> Result<inkling::domain::model::Reference, String> {
    let mut matches = matching(owner, repo, number, known);

    let given = match (owner, repo) {
        (Some(o), Some(r)) => format!("{o}/{r}#{number}"),
        (_, Some(r)) => format!("{r}#{number}"),
        _ => format!("#{number}"),
    };
    match matches.len() {
        1 => Ok(matches.remove(0)),
        0 => Err(format!(
            "{given}: nothing watched matches it — give the full reference, \
             e.g. github.com/owner/repo#{number}"
        )),
        _ => {
            let names: Vec<String> = matches.iter().map(ToString::to_string).collect();
            Err(format!("{given} is ambiguous: {}", names.join(", ")))
        }
    }
}

/// The watched pull requests a reference, short or full, could mean.
fn matching(
    owner: &Option<String>,
    repo: &Option<String>,
    number: u64,
    known: &[inkling::domain::model::Reference],
) -> Vec<inkling::domain::model::Reference> {
    use inkling::domain::model::Reference::GitHub;

    let mut matches: Vec<_> = known
        .iter()
        .filter(|reference| {
            // A partial reference is always a pull request; a Jira key can
            // only be given in full, so there is nothing to fill in.
            let GitHub {
                owner: o,
                repo: r,
                number: n,
                ..
            } = reference
            else {
                return false;
            };
            *n == number
                && repo
                    .as_ref()
                    .is_none_or(|want| want.eq_ignore_ascii_case(r))
                && owner
                    .as_ref()
                    .is_none_or(|want| want.eq_ignore_ascii_case(o))
        })
        .cloned()
        .collect();
    matches.sort();
    matches.dedup();
    matches
}

/// clap needs an owned error; `Until`'s own is already one.
fn parse_until(arg: &str) -> Result<inkling::domain::wait::Until, String> {
    arg.parse()
        .map_err(|e: inkling::domain::wait::UnknownUntil| e.to_string())
}

/// Pull requests only — there is no such thing as waiting for a channel, and
/// reading one as a typo'd pull request is kinder than polling something that
/// will never resolve.
fn wait_targets(
    targets: &[String],
    hosts: &[String],
    known: &[inkling::domain::model::Reference],
) -> Result<Vec<inkling::domain::model::Reference>, String> {
    use inkling::domain::detect::{Target, parse_target};
    use inkling::domain::model::Reference;

    let watch_instead = |target: &dyn std::fmt::Display| {
        format!(
            "{target}: wait takes pull requests and GitHub issues — use \
             `inkling watch {target}` and `inkling events`"
        )
    };
    let mut references = Vec::new();
    let mut unwaitable = None;
    for target in targets {
        let refusal = match parse_target(target, hosts)? {
            Target::Reference(reference) => {
                references.push(reference);
                continue;
            }
            Target::Partial {
                owner,
                repo,
                number,
            } => {
                references.push(complete(owner, repo, number, hosts, known)?);
                continue;
            }
            Target::Texts(who) => watch_instead(&format!("text:{who}")),
            Target::Mail(who) => watch_instead(&format!("mail:{who}")),
            Target::Channel(handle) => {
                format!("{handle}: wait takes pull requests and GitHub issues, not channels")
            }
            Target::Unknown(word) => format!(
                "{word}: not a pull request or GitHub issue — wait takes a URL, owner/repo#12, \
                 or a shorter form matching something watched"
            ),
        };
        unwaitable.get_or_insert(refusal);
    }
    if let Some(refusal) = unwaitable {
        return Err(refusal);
    }
    // Ranked, so the refusal for a mix of kinds doesn't depend on their order.
    let refused = references.iter().filter_map(|reference| match reference {
        Reference::GitHub { .. } => None,
        Reference::SlackChannel { .. } => Some((
            0,
            format!("{reference}: wait takes pull requests and GitHub issues, not channels"),
        )),
        Reference::SlackInbox { .. }
        | Reference::Texts { .. }
        | Reference::AllTexts { .. }
        | Reference::Mail { .. } => Some((0, watch_instead(reference))),
        Reference::SlackMessage { .. } => Some((
            1,
            format!(
                "{reference}: wait takes pull requests and GitHub issues — for a Slack message use \
                 `inkling watch` and `inkling events`"
            ),
        )),
        // A Jira issue has no merge ladder to threshold against, so `--until`
        // could say nothing about one. Watching it is the answer that exists.
        Reference::JiraIssue { .. } => Some((
            2,
            format!(
                "{reference}: wait takes pull requests and GitHub issues — for a Jira issue use \
                 `inkling watch {reference}` and `inkling events`"
            ),
        )),
    });
    if let Some((_, refusal)) = refused.min_by_key(|(rank, _)| *rank) {
        return Err(refusal);
    }
    Ok(references)
}

/// What Claude Code exports to a session's hooks and its Bash commands.
/// Verified on 2.1.278; the messaging pair appears only in the CLI's debug
/// log, so treat both as unstable.
const SOCKET_ENV: &str = "CLAUDE_CODE_MESSAGING_SOCKET";
const SESSION_ENV: &str = "CLAUDE_CODE_SESSION_ID";

/// Which reader this invocation is.
///
/// A session's Bash carries the messaging socket in its environment, and the
/// subscriber attached to that socket is the session that will actually be
/// pushed to — which is the identity that matters, rather than whatever id
/// the calling process holds. (A subagent's Bash has its own session id and
/// its parent's socket.) Failing that, the session id Claude Code exports.
/// Failing that, the person at the terminal.
fn reader(fallback: &str, watches: &inkling::adapters::watches_json::Watches) -> String {
    if let Some(socket) = std::env::var_os(SOCKET_ENV)
        && let Some(subscriber) = watches.subscriber_at(std::path::Path::new(&socket))
    {
        return subscriber.to_string();
    }
    std::env::var(SESSION_ENV)
        .ok()
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

const TOKEN_ENV: &str = "CLAUDE_CODE_MESSAGING_TOKEN";

/// Which session this is — for attaching and detaching, where the answer has
/// to be the session itself rather than whichever reader happens to be
/// nearest.
fn session_id(explicit: Option<&str>) -> Result<String, String> {
    explicit
        .map(str::to_string)
        .or_else(|| std::env::var(SESSION_ENV).ok())
        .filter(|id| !id.is_empty())
        .ok_or_else(|| format!("no session id — pass --session, or run where {SESSION_ENV} is set"))
}

/// Enough of a session id to tell two apart on a line, which is all a status
/// table needs. Never a token.
fn short(id: &str) -> String {
    id.chars().take(8).collect()
}

/// The reader a cursor names: its whole id, or the start of one, which is
/// what `inkling status` shows — so long as only one reader starts that way.
fn reader_named(
    watches: &inkling::adapters::watches_json::Watches,
    name: &str,
) -> Result<String, String> {
    if watches.knows(name) {
        return Ok(name.to_string());
    }
    let matching: Vec<&String> = watches
        .subscribers
        .keys()
        .filter(|id| id.starts_with(name))
        .collect();
    match matching.as_slice() {
        [one] => Ok(one.to_string()),
        [] => Err(format!(
            "{name}: no reader's id is or starts with that. One silent for {} days is \
             forgotten; `inkling events` without --since starts from what is new",
            inkling::adapters::watches_json::SUBSCRIBER_RETENTION.num_days(),
        )),
        many => Err(format!(
            "{name}: {} readers' ids start with that; give more of it",
            many.len()
        )),
    }
}

/// Where the server keeps its lock and its status file.
///
/// In the state directory rather than at a fixed path, so pointing `--state`
/// at a scratch directory moves the whole server with it instead of leaving a
/// test talking to the real one's lock.
fn serve_config(config: &Config, common: &Common) -> inkling::serve::Config {
    inkling::serve::Config {
        interval: config.serve.interval,
        idle_after: config.serve.idle_after,
        max_lifetime: config.serve.max_lifetime,
        ..inkling::serve::Config::in_dir(common.state_dir())
    }
}

/// Wake the running server, or start one if there is now a reason for one.
///
/// The reason is the same predicate a running server uses to decide whether
/// to stay, so one is never spawned only to stand straight back down, and
/// never missing while there is something to deliver. Failing to start one
/// is a log line: the pull feed still works.
fn ensure_serving(config: &Config, common: &Common, why: &str) {
    // First, and whether or not this caller has a reason to start one: the
    // watch list just changed, and a running server may be asleep until an
    // hour from now on a plan that predates it.
    inkling::serve::ring(&serve_config(config, common).doorbell);
    let store = watch_store(common);
    if !inkling::push::should_serve(&store.read(), Utc::now()) {
        return;
    }
    // The child re-enters through the same flags, so a scratch state
    // directory survives the spawn.
    let args = serve_args(common);
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    if let Err(error) =
        inkling::serve::ensure_running(&serve_config(config, common), &borrowed, why)
    {
        tracing::warn!(%error, "could not start a server");
    }
}

/// Attach a session's inbox. Reports whether it replaced an address that was
/// already there — a resumed session, with a new process and a new socket.
///
/// `unmute` undoes an `inkling unsubscribe`; otherwise a muted session stays so.
///
/// One local write under the lock, plus a spawn when there is something to
/// serve. A SessionEnd hook runs on a short timeout in a session that is
/// closing, and its sibling here has to be the same shape.
fn subscribe(id: &str, config: &Config, common: &Common, unmute: bool) -> Result<bool, String> {
    let socket = std::env::var_os(SOCKET_ENV).ok_or_else(|| {
        format!("{SOCKET_ENV} is not set — subscribe runs inside a Claude Code session")
    })?;
    let socket = PathBuf::from(socket);

    // Captured now, while the session that asked is known to be the one at
    // the path. Socket paths are per-pid and outlive their session, so
    // without this a stored address can later point at a stranger's inbox.
    let identity = inkling::adapters::session_socket::SocketIdentity::capture(&socket)
        .map_err(|e| format!("{}: {e}", socket.display()))?;
    let address = inkling::adapters::session_socket::SessionAddress::new(
        &socket,
        std::env::var(TOKEN_ENV).ok().map(Secret::new),
    )
    .expecting(identity);

    let clock = SystemClock;
    let replaced = watch_store(common)
        .update(clock.now(), |file| {
            if unmute {
                file.unmute(id);
            }
            file.attach(id, address, clock.now())
        })
        .map_err(|e| e.to_string())?;

    tracing::info!(
        subscriber = id,
        socket = %socket.display(),
        reattached = replaced,
        "subscribed"
    );
    ensure_serving(config, common, "subscribe");
    Ok(replaced)
}

/// `asked` is a person's `inkling unsubscribe`: a mute, which keeps the
/// address. Otherwise the session ended: detach the address, and only the
/// address, so whatever it is still owed stays owed.
fn unsubscribe(id: &str, common: &Common, asked: bool) -> Result<bool, String> {
    let clock = SystemClock;
    let detached = watch_store(common)
        .update(clock.now(), |file| match asked {
            true => file.unsubscribe(id),
            false => file.detach(id),
        })
        .map_err(|e| e.to_string())?;
    tracing::info!(subscriber = id, detached, asked, "unsubscribed");
    Ok(detached)
}

/// clap wants an owned error; `Cursor`'s own is already one.
fn parse_cursor(arg: &str) -> Result<inkling::domain::watch::Cursor, String> {
    arg.parse()
        .map_err(|e: inkling::domain::watch::UnknownCursor| e.to_string())
}

/// A timestamp for a log line: RFC 3339, whole seconds. Nothing inkling
/// schedules is meaningful below one.
fn stamp(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// A duration at the resolution someone waiting actually cares about.
fn humanize(wait: TimeDelta) -> String {
    let minutes = wait.num_minutes();
    match minutes {
        0 => "under a minute".to_string(),
        m if m < 60 => format!("{m}m"),
        m if m < 60 * 24 => format!("{}h{:02}m", m / 60, m % 60),
        m => format!("{}d", m / (60 * 24)),
    }
}

/// Columns of the terminal, or a reasonable width when output isn't a tty.
fn terminal_width() -> usize {
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    // Ask the terminal directly; COLUMNS isn't exported to children by most
    // shells, so it can't be relied on.
    let ok = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } == 0;
    match ok && size.ws_col > 0 {
        true => size.ws_col as usize,
        false => 100,
    }
}

/// Cut to `max` characters, marking that something was removed. Counts
/// characters rather than bytes so a multi-byte title isn't split mid-glyph.
fn ellipsize(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", kept.trim_end())
}

/// Shorten a path under $HOME to `~/…`. These are printed to be read, and a
/// full home path is mostly a prefix you already know.
fn tildify(path: &std::path::Path) -> String {
    let text = path.display().to_string();
    match std::env::var_os("HOME") {
        Some(home) if !home.is_empty() => {
            let home = std::path::Path::new(&home).display().to_string();
            match text.strip_prefix(&home) {
                Some(rest) => format!("~{rest}"),
                None => text,
            }
        }
        _ => text,
    }
}

/// Why the watch store can't be shown, in the terms that say what to do.
fn refused_store(error: &StoreError) -> String {
    match error {
        StoreError::FutureVersion { found } => format!(
            "the watch store was written by a newer build (v{found}); this is v{}",
            inkling::adapters::watches_json::VERSION
        ),
        other => other.to_string(),
    }
}

/// `2d`, `today`, `yesterday`, `2026-12-01` (local midnight) or RFC 3339.
fn parse_when(arg: &str) -> Result<DateTime<Utc>, String> {
    parse_when_at(arg, chrono::Local::now())
}

fn parse_when_at(arg: &str, now: DateTime<chrono::Local>) -> Result<DateTime<Utc>, String> {
    let midnight = |date: chrono::NaiveDate| {
        date.and_hms_opt(0, 0, 0)
            .and_then(|t| t.and_local_timezone(chrono::Local).earliest())
            .map(|t| t.with_timezone(&Utc))
            .ok_or_else(|| format!("{arg}: no such local time"))
    };
    match arg {
        "today" => return midnight(now.date_naive()),
        "yesterday" => return midnight(now.date_naive() - TimeDelta::days(1)),
        _ => {}
    }
    if humantime::parse_duration(arg).is_ok() {
        let back = inkling::config::parse_duration(arg)?;
        let back = TimeDelta::from_std(back).map_err(|e| e.to_string())?;
        return Ok(now.with_timezone(&Utc) - back);
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(arg, "%Y-%m-%d") {
        return midnight(date);
    }
    DateTime::parse_from_rfc3339(arg)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|_| {
            format!("{arg}: expected a duration (2d), today, yesterday, a date or an RFC 3339 time")
        })
}

/// What recall found. Every field that came from elsewhere — a title,
/// something a session wrote — is flattened to one line of printable text, and
/// each result starts with its reference, so nothing here can pass for a
/// pushed `inkling:` line or break the layout.
fn recall_out(hits: &[inkling::recall::Hit], json: bool, ndjson: bool) -> Result<(), String> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(hits).map_err(|e| e.to_string())?
        );
        return Ok(());
    }
    if ndjson {
        for hit in hits {
            println!("{}", serde_json::to_string(hit).map_err(|e| e.to_string())?);
        }
        return Ok(());
    }
    // Piped, nobody's screen sets the width: a reader gets whole titles.
    let width = match std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        true => terminal_width(),
        false => usize::MAX,
    };
    for line in recall_lines(hits, width) {
        println!("{line}");
    }
    Ok(())
}

fn recall_lines(hits: &[inkling::recall::Hit], width: usize) -> Vec<String> {
    let flat = |text: &str| {
        text.chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let when = |at: &str| {
        DateTime::parse_from_rfc3339(at)
            .map(|t| {
                t.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_else(|_| at.to_string())
    };
    let mut lines = Vec::new();
    for hit in hits {
        let head = format!(
            "{}  {}  {}",
            hit.reference,
            when(&hit.last_activity),
            match hit.state.as_str() {
                "" => "seen".to_string(),
                state => state.to_string(),
            }
        );
        let title = flat(&hit.title);
        lines.push(match title.is_empty() {
            true => head,
            false => ellipsize(&format!("{head}  {title}"), width),
        });
        if let Some(url) = &hit.url {
            lines.push(format!("    {url}"));
        }
        let mut about = Vec::new();
        if !hit.did.is_empty() {
            about.push(format!("you {}", hit.did.join(", ")));
        }
        if !hit.people.is_empty() {
            about.push(hit.people.join(", "));
        }
        if !about.is_empty() {
            lines.push(ellipsize(
                &format!("    {}", flat(&about.join(" · "))),
                width,
            ));
        }
        for excerpt in &hit.excerpts {
            let (field, text) = (excerpt.field.as_str(), flat(&excerpt.text));
            lines.push(ellipsize(&format!("    > {field}: {text}"), width));
        }
    }
    lines
}

/// The flags a spawned server re-enters with, so a scratch state directory
/// survives the spawn — every path a reading writes to among them.
fn serve_args(common: &Common) -> Vec<String> {
    let path = |p: &Option<PathBuf>| p.as_ref().map(|p| p.display().to_string());
    let mut args = vec!["serve".to_string()];
    for (flag, value) in [
        ("--config", path(&common.config)),
        ("--state", path(&common.state)),
        ("--log-dir", common.log_dir.clone()),
    ] {
        if let Some(value) = value {
            args.push(flag.to_string());
            args.push(value);
        }
    }
    args
}

/// The words to search for, and each link as the key recall files it under.
/// Words given but all blank are refused: an empty shell variable shouldn't
/// turn a search into a listing.
fn recall_words(words: &[String], hosts: &[String]) -> Result<(Vec<String>, Vec<String>), String> {
    use inkling::domain::detect::{Target, parse_target};
    use inkling::domain::model::Reference;
    if !words.is_empty() && words.iter().all(|word| word.trim().is_empty()) {
        return Err("the words are blank; give none to list by time".into());
    }
    let (mut plain, mut links) = (Vec::new(), Vec::new());
    for word in words {
        match parse_target(word, hosts) {
            // A channel's messages are filed under keys that begin with its.
            Ok(Target::Reference(reference @ Reference::SlackChannel { .. }))
                if word.contains("://") =>
            {
                plain.push(reference.key())
            }
            Ok(Target::Reference(reference)) if word.contains("://") => links.push(reference.key()),
            _ => plain.push(word.clone()),
        }
    }
    Ok((plain, links))
}

/// A filter's value, refused when given blank: `--who ""` would match anyone.
fn present(flag: &str, value: Option<&str>) -> Result<Option<String>, String> {
    match value.map(str::trim) {
        Some("") => Err(format!("{flag}: blank; leave it out to match anyone")),
        other => Ok(other.map(str::to_string)),
    }
}

/// One line on the recall index: how much it holds, since when, when it was
/// last written, and where — or why it can't be written.
fn recall_summary(recall: &inkling::recall::Recall, now: DateTime<Utc>) -> String {
    let at = tildify(recall.path());
    match recall.summary() {
        Ok(None) => match recall.uncreatable() {
            Some(error) => format!("can't write: {error} ({at})"),
            None => format!("empty ({at})"),
        },
        Ok(Some(inkling::recall::Summary {
            unwritable: Some(error),
            ..
        })) => format!("can't write: {error} ({at})"),
        Ok(Some(summary)) => {
            let since = summary
                .since
                .as_deref()
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|t| {
                    format!(
                        " since {}",
                        t.with_timezone(&chrono::Local).format("%Y-%m-%d")
                    )
                })
                .unwrap_or_default();
            let written = summary
                .last_written
                .as_deref()
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|t| format!(", last written {} ago", humanize(now - t.to_utc())))
                .unwrap_or_default();
            format!(
                "{} items, {} written by sessions{since}, {} KiB{written} ({at})",
                summary.items,
                summary.written,
                summary.bytes.div_ceil(1024)
            )
        }
        // Names the path itself.
        Err(error) => error,
    }
}

fn recall_store(common: &Common) -> inkling::recall::Recall {
    inkling::recall::Recall::new(common.state_dir().join("recall.db"))
}

fn watch_store(common: &Common) -> inkling::adapters::watches_json::WatchStore {
    inkling::adapters::watches_json::WatchStore::new(common.state_dir().join("watches.json"))
}

/// The same targets `wait` takes, plus Jira issues, Slack messages, Slack
/// channels and texts. A channel is named explicitly — `#name`, its id, or its
/// link — and a person's texts as `text:who`; `named` turns either into a
/// reference. A bare word is refused, since a typo would otherwise cost a
/// bridge call and watch nothing.
///
/// Returns what resolved and what didn't, rather than stopping at the first
/// failure: watching is per-reference, so a typo in one argument must not
/// cost the caller the watch on the one beside it. The refusals are still
/// reported, and still change the exit code.
fn watch_targets(
    targets: &[String],
    verb: &str,
    hosts: &[String],
    known: &[inkling::domain::model::Reference],
    named: &dyn Fn(&str) -> Result<inkling::domain::model::Reference, String>,
) -> (Vec<inkling::domain::model::Reference>, Vec<String>) {
    let mut references = Vec::new();
    let mut refused = Vec::new();
    for target in targets {
        match watch_target(target, verb, hosts, known, named) {
            Ok(reference) => references.push(reference),
            Err(problem) => refused.push(problem),
        }
    }
    (references, refused)
}

/// Resolve one target to watch.
///
/// Its own function rather than `classify` only because the answer is one
/// reference and a channel is resolved; the rule that completes a short
/// reference is `complete`, shared with every other command.
/// `verb` is the command asking — `watch` or `unwatch` — for its refusals.
fn watch_target(
    target: &str,
    verb: &str,
    hosts: &[String],
    known: &[inkling::domain::model::Reference],
    named: &dyn Fn(&str) -> Result<inkling::domain::model::Reference, String>,
) -> Result<inkling::domain::model::Reference, String> {
    use inkling::domain::detect::{Target, parse_target};
    use inkling::domain::model::Reference;

    let target = target.trim();
    match parse_target(target, hosts)? {
        Target::Texts(who) => person(&format!("text:{who}"), known, named),
        Target::Mail(who) => person(&format!("mail:{who}"), known, named),
        Target::Channel(handle) => named(&handle),
        Target::Unknown(word) => Err(format!(
            "{word}: {verb} takes pull requests, Jira issues, Slack messages, \
             Slack channels, slack:dms, slack:mentions, texts and mail — a channel is #name, \
             its id, or its link; texts are text:name, text:number or text:address; \
             mail is mail:name or mail:address"
        )),
        Target::Reference(Reference::SlackChannel { channel: id, .. }) => named(&id),
        Target::Reference(reference) => Ok(reference),
        // What isn't watched can't be unwatched, however fully it's named.
        Target::Partial {
            owner,
            repo,
            number,
        } if verb == "unwatch" && matching(&owner, &repo, number, known).is_empty() => {
            Err(format!("{target}: you aren't watching that"))
        }
        Target::Partial {
            owner,
            repo,
            number,
        } => complete(owner, repo, number, hosts, known),
    }
}

/// Someone's texts or mail, by the form inkling prints it in or the one it
/// says to watch it by, taken back as it is watched: the person's contact may
/// have changed since. Otherwise what `named` resolves.
fn person(
    target: &str,
    known: &[inkling::domain::model::Reference],
    named: &dyn Fn(&str) -> Result<inkling::domain::model::Reference, String>,
) -> Result<inkling::domain::model::Reference, String> {
    let printed = known.iter().find(|r| {
        r.to_string().eq_ignore_ascii_case(target) || r.target().eq_ignore_ascii_case(target)
    });
    printed.cloned().map_or_else(|| named(target), Ok)
}

/// What a target names rather than spells out: a person's texts or mail by
/// `text:who` or `mail:who`, or a Slack channel by `#name` or id.
fn named<R: slack_claude::Runner>(
    handle: &str,
    config: &Config,
    slack: &slack_claude::SlackClaude<R>,
    store: &JsonStore,
) -> Result<inkling::domain::model::Reference, String> {
    if let Some(who) = handle.strip_prefix("mail:") {
        return mail_from(who, config);
    }
    match handle.strip_prefix("text:") {
        Some(who) => texts_from(who, config),
        None => slack_channel(handle, slack, store),
    }
}

/// A person's mail, by name from Contacts, or by address. Like a number for
/// texts, an address needs Contacts only for its name.
fn mail_from(who: &str, config: &Config) -> Result<inkling::domain::model::Reference, String> {
    use inkling::domain::texts::mail_from;
    if config.mail.account.is_none() {
        return Err(format!(
            "mail:{who}: no Gmail account to read; set one with \
             `inkling config set mail.account you@gmail.com` (README, Mail)"
        ));
    }
    match inkling::adapters::texts_db::people(&config.texts.contacts()) {
        Ok(people) => mail_from(who, &people),
        Err(error) => {
            mail_from(who, &[]).map_err(|_| format!("mail:{who}: can't read Contacts: {error}"))
        }
    }
}

/// A person's texts, by name from Contacts, or by number or address. Contacts
/// that can't be read only cost a number its name; a name can't be watched
/// without them.
fn texts_from(who: &str, config: &Config) -> Result<inkling::domain::model::Reference, String> {
    use inkling::domain::texts::texts_from;
    match inkling::adapters::texts_db::people(&config.texts.contacts()) {
        Ok(people) => texts_from(who, &people),
        // Only a name needs Contacts; anything else is just not named.
        Err(error) => {
            texts_from(who, &[]).map_err(|_| format!("text:{who}: can't read Contacts: {error}"))
        }
    }
}

/// A Slack channel by `#name` or by id, named when that is known.
///
/// The name is display only: a watch is keyed by the id, so `#general` and
/// `C0E00000A` are one watch whichever came first. An id takes the name the
/// cache has for it. A name nobody has resolved yet costs one bridge call, kept in
/// `state.json` with the rest of the channel cache.
fn slack_channel<R: slack_claude::Runner>(
    handle: &str,
    slack: &slack_claude::SlackClaude<R>,
    store: &JsonStore,
) -> Result<inkling::domain::model::Reference, String> {
    use inkling::domain::model::Reference;

    let snapshot = store.load().unwrap_or_default();
    let Some(name) = handle.strip_prefix('#') else {
        let name = snapshot
            .channels
            .iter()
            .find(|(_, id)| *id == handle)
            .map(|(name, _)| name.clone());
        return Ok(Reference::SlackChannel {
            channel: handle.to_string(),
            name,
        });
    };
    let name = name.to_lowercase();
    slack.seed_channels(snapshot.channels.clone());
    let id = slack
        .resolve_channel(&name)
        .map_err(|error| format!("#{name}: {error}"))?;
    if snapshot.channels.get(&name) != Some(&id) {
        // Best-effort: a cache that can't be written costs a lookup next time.
        let _ = store.update(|s| s.channels.insert(name.clone(), id.clone()));
    }
    Ok(Reference::SlackChannel {
        channel: id,
        name: Some(name),
    })
}

/// One server worker: read what is due from its source, round after round, and
/// wake the loop to deliver. `read` asks `stop` between one slow read and the
/// next, which is also when what it has recorded so far can go out.
fn keep_reading(
    beside: &inkling::serve::Beside,
    interval: std::time::Duration,
    read: impl Fn(&dyn Fn() -> bool) -> Result<inkling::watch::Polled, inkling::ports::StoreError>,
) {
    let stop = || {
        beside.wake();
        beside.stopping()
    };
    beside.rounds(interval, || match read(&stop) {
        Ok(polled) if !polled.events.is_empty() => beside.wake(),
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "could not read watches"),
    });
}

/// How old a reading may be before `events` or a prompt reads again.
const FRESH_FOR: TimeDelta = TimeDelta::seconds(60);

/// Which watches a `poll` reads.
enum Reading<'a> {
    /// Whatever the schedule says is due, and nothing younger than this,
    /// under the poll lock.
    Stale(TimeDelta),
    /// What `watch` just registered, which must not lose to a lock.
    These(&'a [inkling::domain::model::Reference]),
}

/// The readers a caller may choose to wait on: a Slack read is a bridge call
/// of up to a minute, and a mail read a login over the network.
#[derive(Default, Clone, Copy)]
struct Slow<'a> {
    slack: Option<&'a dyn inkling::ports::MessageProvider>,
    mail: Option<&'a dyn inkling::ports::MailProvider>,
}

/// The Gmail account mail watches read, when one is set.
fn gmail(config: &Config) -> Option<inkling::adapters::gmail_imap::Gmail> {
    Some(inkling::adapters::gmail_imap::Gmail::new(
        config.mail.server.clone(),
        config.mail.account.clone()?,
        config.mail.password_command()?,
    ))
}

/// Bring the watches up to date.
fn poll(
    config: &Config,
    store: &inkling::adapters::watches_json::WatchStore,
    recall: &inkling::recall::Recall,
    clock: &SystemClock,
    reading: Reading,
    slow: Slow,
    why: &str,
) -> Result<inkling::watch::Polled, String> {
    let poller = inkling::watch::Poller {
        store,
        github: &GitHubOnDemand(&config.github),
        jira: Some(&inkling::adapters::jira_acli::JiraProvider::new()),
        slack: slow.slack,
        mail: slow.mail,
        texts: Some(&inkling::adapters::texts_db::TextsDb::new(
            config.texts.messages(),
            config.texts.contacts(),
        )),
        clock,
        recall: Some(recall),
    };
    match reading {
        Reading::Stale(refresh) => poller.poll_if_stale(refresh, why),
        Reading::These(these) => poller.poll_these(these, why),
    }
    .map_err(|e| e.to_string())
}

/// What `events` reads Slack with: nothing while a server is serving. The
/// server reads it anyway, and a bridge call would hold the command for a
/// minute or more.
fn slack_unless_serving(
    config: &Config,
    serving: &inkling::serve::Config,
    state: &std::path::Path,
) -> Result<Option<inkling::adapters::slack_thread::SlackThreads<slack_claude::ClaudeRunner>>, String>
{
    match inkling::serve::read_status(serving).running {
        true => Ok(None),
        false => slack_threads(config, state).map(Some),
    }
}

/// GitHub, with the token resolved at each lookup: only a due pull request
/// pays for `gh auth token`, a token that can't be had fails GitHub alone, and
/// a resident server picks up a login made after it started.
struct GitHubOnDemand<'a>(&'a inkling::config::GitHub);

impl inkling::ports::StatusProvider for GitHubOnDemand<'_> {
    fn lookup(
        &self,
        references: &[inkling::domain::model::Reference],
    ) -> Result<Vec<inkling::ports::Lookup>, inkling::ports::ProviderError> {
        let token = Secret::resolve(self.0.token_env.as_deref(), self.0.token_command.as_deref())
            .map_err(|e| inkling::ports::ProviderError::Transport(e.to_string()))?;
        GitHubProvider::from_config(self.0, token).lookup(references)
    }
}

/// Slack messages, read through the claude → Slack MCP bridge. Building it
/// costs nothing; who the reader is in Slack is found out, and cached in
/// `state.json`, only when a message is actually read.
fn slack_threads(
    config: &Config,
    state: &std::path::Path,
) -> Result<inkling::adapters::slack_thread::SlackThreads<slack_claude::ClaudeRunner>, String> {
    let slack = slack_claude::from_config(config).map_err(|e| e.to_string())?;
    let config = config.clone();
    let state = state.to_path_buf();
    Ok(inkling::adapters::slack_thread::SlackThreads::new(
        slack,
        move || {
            if let Some(id) = &config.slack.user_id {
                return Some(id.clone());
            }
            let slack = slack_claude::from_config(&config).ok()?;
            resolve_identity(&slack, &JsonStore::new(state.clone()), SystemClock.now())
                .map_err(|error| {
                    tracing::warn!(
                        error,
                        "could not find out who you are in slack; a channel message mentioning you will not count as a reply"
                    )
                })
                .ok()
        },
    ))
}

/// One line's worth of where a watched thing stands, counted in the words a
/// transition on it would use.
fn standing(standing: Option<&inkling::domain::watch::Standing>) -> String {
    use inkling::domain::watch::Standing;
    use inkling::push::{COMMENT, MESSAGE, REACTION, REPLY, tally};
    let counted = |count: u64, noun| tally(count, noun, false, &[], &[]);
    match standing {
        None => "unread".to_string(),
        Some(Standing::GitHub {
            state,
            checks,
            comments,
        }) => {
            let mut said = vec![state.to_string()];
            said.extend(checks.map(|checks| format!("checks {checks}")));
            said.extend(comments.as_ref().map(|c| counted(c.count, COMMENT)));
            said.join(", ")
        }
        Some(Standing::JiraIssue { status, .. }) => status.clone(),
        Some(Standing::Message { reactions, replies }) => {
            let mut said = vec![counted(replies.len() as u64, REPLY)];
            said.extend(reactions.iter().map(|(emoji, n)| {
                tally(
                    u64::from(*n),
                    REACTION,
                    false,
                    &[],
                    &[&format!(":{emoji}:")],
                )
            }));
            said.join(", ")
        }
        // Since the watch began: the running count, which no line says.
        Some(
            Standing::Channel { count, .. }
            | Standing::Texts { count, .. }
            | Standing::Mail { count, .. },
        ) => {
            format!("{} since watched", counted(*count, MESSAGE))
        }
    }
}

/// Say so when something the caller just asked for was over before the watch
/// began.
///
/// A finished reference has its watch dropped by the first reading, so it
/// never appears in the list — and "watching nothing" is a poor answer to
/// "watch this pull request".
///
/// Only what was asked for. One poll reads every live watch, so it finishes
/// other readers' as well, and their housekeeping is the log's business rather
/// than this command's output.
fn finished_already(
    asked: &[inkling::domain::model::Reference],
    polled: &inkling::watch::Polled,
    watches: &inkling::adapters::watches_json::Watches,
) -> Vec<String> {
    polled
        .sightings
        .iter()
        .filter(|(reference, _)| {
            asked.iter().any(|asked| asked.same(reference))
                && !watches.watches.contains_key(&reference.key())
        })
        .map(|(reference, sighting)| {
            format!(
                "{reference}: already {} — nothing left to watch",
                standing(Some(&sighting.standing))
            )
        })
        .collect()
}

/// Why the references just asked for couldn't be read, if they couldn't —
/// not the other watches the same poll happened to read. One that has no line
/// of its own and wasn't read fell with its whole provider, whose line it gets.
fn unread(
    asked: &[inkling::domain::model::Reference],
    polled: &inkling::watch::Polled,
    watches: &inkling::adapters::watches_json::Watches,
) -> Vec<String> {
    let mut own = Vec::new();
    let mut whole: Vec<(&str, Vec<String>)> = Vec::new();
    for reference in asked {
        // A failure names the watch, which may know a channel's name.
        let reference = watches
            .watches
            .get(&reference.key())
            .map_or(reference, |watch| &watch.reference);
        let mine = format!("{reference}: ");
        if let Some(line) = polled.failures.iter().find(|l| l.starts_with(&mine)) {
            own.push(line.clone());
            continue;
        }
        if polled
            .sightings
            .iter()
            .any(|(seen, _)| seen.same(reference))
        {
            continue;
        }
        let prefix = inkling::ports::ProviderError::prefix(reference);
        let Some(line) = polled.failures.iter().find(|l| l.starts_with(prefix)) else {
            continue;
        };
        match whole.iter_mut().find(|(l, _)| *l == line.as_str()) {
            Some((_, references)) => references.push(reference.to_string()),
            None => whole.push((line, vec![reference.to_string()])),
        }
    }
    own.extend(
        whole
            .into_iter()
            .map(|(line, references)| format!("{}: {line}", references.join(", "))),
    );
    own
}

/// What was just asked for and read as not there at its first reading: a
/// typo, most likely, with nothing to wait for. A watch read before keeps
/// waiting out its misses, since one reading can be wrong.
fn typos(
    asked: &[inkling::domain::model::Reference],
    polled: &inkling::watch::Polled,
    watches: &inkling::adapters::watches_json::Watches,
) -> Vec<inkling::domain::model::Reference> {
    asked
        .iter()
        .filter(|reference| polled.missing.iter().any(|gone| gone.same(reference)))
        .filter(|reference| {
            watches
                .watches
                .get(&reference.key())
                .is_some_and(|watch| watch.seen.is_none())
        })
        .cloned()
        .collect()
}

fn watch_out(
    watches: &inkling::adapters::watches_json::Watches,
    owner: &str,
    now: DateTime<Utc>,
    json: bool,
) -> Result<(), String> {
    let mut live: Vec<_> = watches
        .watches
        .values()
        .filter(|watch| watch.deadline > now)
        .collect();
    live.sort_by_key(|watch| watch.reference.to_string());

    if json {
        let out: Vec<_> = live
            .iter()
            .map(|watch| {
                serde_json::json!({
                    "reference": watch.reference.to_string(),
                    "standing": standing(watch.seen.as_ref().map(|seen| &seen.standing)),
                    "since": watch.since,
                    "deadline": watch.deadline,
                    "title": watch.seen.as_ref().map(|s| s.title.clone()).unwrap_or_default(),
                    "owners": watch.owners,
                    "mine": watch.owners.contains(owner),
                    "paused": watches.paused(watch),
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
        );
        return Ok(());
    }

    if live.is_empty() {
        println!("watching nothing");
        return Ok(());
    }

    let rows: Vec<_> = live
        .iter()
        .map(|watch| {
            let state = standing(watch.seen.as_ref().map(|seen| &seen.standing));
            (
                watch.reference.to_string(),
                // Not read until a reader comes back, so the standing is as of
                // when it paused — the answer to "why wasn't I told".
                match watches.paused(watch) {
                    true => format!("{state} (paused)"),
                    false => state,
                },
                humanize(watch.deadline - now),
                watch
                    .seen
                    .as_ref()
                    .map(|s| s.title.clone())
                    .unwrap_or_default(),
            )
        })
        .collect();
    let (name_width, standing_width) = widths(&rows);
    let budget = terminal_width()
        .saturating_sub(2 + name_width + 2 + standing_width + 2 + 8 + 2)
        .max(24);

    // The list is everything inkling is watching, for everyone; a mark says
    // which of them are yours. One character rather than a column, because
    // the answer is a yes or a no.
    for (watch, (name, state, left, title)) in live.iter().zip(&rows) {
        let mine = match watch.owners.contains(owner) {
            true => "*",
            false => " ",
        };
        let title = ellipsize(title, budget);
        println!("{mine} {name:<name_width$}  {state:<standing_width$}  {left:<8}  {title}");
    }
    Ok(())
}

/// Column widths for a table whose first two columns are arbitrary-length.
fn widths(rows: &[(String, String, String, String)]) -> (usize, usize) {
    let width = |pick: fn(&(String, String, String, String)) -> &String| {
        rows.iter().map(|row| pick(row).len()).max().unwrap_or(0)
    };
    (width(|row| &row.0), width(|row| &row.1))
}

/// Nothing changed, nothing printed — in every format. A hook injects this
/// into a prompt, so silence has to be the cheap and literal default.
fn events_out(
    owner: &str,
    events: &[inkling::domain::watch::Event],
    json: bool,
    ndjson: bool,
) -> Result<(), String> {
    if events.is_empty() {
        return Ok(());
    }

    if json || ndjson {
        let rows: Vec<_> = events
            .iter()
            .map(|event| event_json(owner, event))
            .collect();
        // Every row carries the cursor it leaves you at, so a self-managing
        // caller resumes from the last one it handled without building a
        // token itself — and a partly-processed batch resumes correctly.
        // Text output doesn't: it goes into a prompt, where a token is noise.
        for line in match ndjson {
            true => rows
                .iter()
                .map(|row| serde_json::to_string(row).map_err(|e| e.to_string()))
                .collect::<Result<Vec<_>, _>>()?,
            false => vec![serde_json::to_string_pretty(&rows).map_err(|e| e.to_string())?],
        } {
            println!("{line}");
        }
        return Ok(());
    }

    for line in event_lines(events, terminal_width()) {
        println!("{line}");
    }
    Ok(())
}

/// One event for a machine: everything stored that says what it means, and
/// the read that shows it, so a caller needn't rebuild either.
fn event_json(owner: &str, event: &inkling::domain::watch::Event) -> serde_json::Value {
    use inkling::domain::watch::Axis;
    // Names on an accumulating axis, without the "by " older events carried.
    let detail = match event.axis {
        Axis::Comments | Axis::Replies | Axis::Messages if event.detail.is_some() => {
            Some(inkling::push::names(event).join(", "))
        }
        _ => event.detail.clone(),
    };
    serde_json::json!({
        "seq": event.seq,
        "cursor": inkling::domain::watch::Cursor::new(owner, event.seq).to_string(),
        "at": event.at,
        "reference": event.reference.to_string(),
        "axis": event.axis.as_str(),
        "from": event.from,
        "to": event.to,
        "title": event.title,
        "issue": event.issue,
        "detail": detail,
        "job": event.job,
        "partial": event.partial,
        "own": event.receipt_for.contains(owner),
        "lookup": inkling::push::more(event),
    })
}

/// The text table: what moved worded as a push words it, then the read that
/// shows it where there is one, and otherwise the title.
fn event_lines(events: &[inkling::domain::watch::Event], width: usize) -> Vec<String> {
    let rows: Vec<_> = events
        .iter()
        .map(|event| {
            let tail = match inkling::push::more(event) {
                Some(command) => format!("({command})"),
                None => event.title.clone(),
            };
            (
                event.reference.to_string(),
                event.axis.to_string(),
                inkling::push::change(event),
                tail,
            )
        })
        .collect();
    let (name_width, axis_width) = widths(&rows);
    let move_width = rows
        .iter()
        .map(|row| row.2.chars().count())
        .max()
        .unwrap_or(0);
    let budget = width
        .saturating_sub(name_width + 2 + axis_width + 2 + move_width + 2)
        .max(24);

    rows.iter()
        .zip(events)
        .map(|((name, axis, moved, tail), event)| {
            // chars, not bytes: the arrow is three bytes wide and one column.
            let pad = " ".repeat(move_width - moved.chars().count());
            // A command is never cut: half of one runs as something else.
            let tail = match inkling::push::more(event) {
                Some(_) => tail.clone(),
                None => ellipsize(tail, budget),
            };
            format!("{name:<name_width$}  {axis:<axis_width$}  {moved}{pad}  {tail}")
                .trim_end()
                .to_string()
        })
        .collect()
}

/// What the resident server is doing, if anything.
///
/// "Running" comes from the lock, because that is the only claim the kernel
/// stands behind; the record beside it is what the last server wrote about
/// itself, and may be a corpse's.
fn serve_out(status: &inkling::serve::Status) {
    let local = |t: DateTime<Utc>| {
        t.with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M %Z")
            .to_string()
    };
    match (status.running, &status.record) {
        (true, Some(record)) => {
            println!("serving     yes (pid {})", record.pid);
            println!("  uptime    {}", humanize(Utc::now() - record.started_at));
            println!("  ticks     {} ({} failed)", record.ticks, record.failures);
            println!(
                "  last tick {}",
                record.last_tick_at.map_or("never".into(), local)
            );
            if let Some(error) = &record.last_error {
                println!("  last error {error}");
            }
        }
        (true, None) => println!("serving     yes (no record yet)"),
        (false, Some(record)) => println!(
            "serving     no (last one ran {} ticks, until {})",
            record.ticks,
            record.last_tick_at.map_or("never".into(), local)
        ),
        (false, None) => println!("serving     no"),
    }
}

/// What the last day cost and produced, read back out of the log.
///
/// "Is inkling being used, and is it working" was five greps: the counts are
/// spread across a hook, a resident server and a terminal, and only the log
/// sees all three. This is the one place that adds them up. Every line here
/// names the `inkling logs -g` that shows the detail behind it.
/// What each transition caught cost upstream — the number that says whether
/// the reading schedule is too eager. Two significant figures at most: it is a
/// ratio of two daily counts.
fn per_transition(reads: usize, transitions: usize) -> String {
    if transitions == 0 {
        return String::new();
    }
    let ratio = reads as f64 / transitions as f64;
    match ratio >= 10.0 {
        true => format!(" — {ratio:.0} reads per transition"),
        false => format!(" — {ratio:.1} reads per transition"),
    }
}

/// Every provider's reads, and the money Slack's cost, since a Slack read is
/// the only one that costs any.
fn upstream(tally: &obs::Tally) -> String {
    let slack = match tally.slack_usd > 0.0 {
        // Cents: the bridge reports more digits than a day's sum deserves.
        true => format!(
            "{} slack reads (${:.2})",
            tally.slack_reads, tally.slack_usd
        ),
        false => format!("{} slack reads", tally.slack_reads),
    };
    format!(
        "{} pull request reads in {} github queries, {} jira reads, {slack}{}",
        tally.pull_requests_read,
        tally.github_queries,
        tally.issues_read,
        per_transition(
            tally.pull_requests_read + tally.issues_read + tally.slack_reads,
            tally.transitions
        )
    )
}

fn last_day_out(directory: &std::path::Path, now: DateTime<Utc>) {
    let from = (now - TimeDelta::hours(24))
        .format("%Y-%m-%dT%H:%M:%S")
        .to_string();
    let lines = obs::since(directory, &from);
    let tally = obs::Tally::of(lines.iter().map(String::as_str));

    println!("last 24h    {} sessions subscribed", tally.subscribed);
    println!(
        "  watches   {} registered, {} transitions",
        tally.watches, tally.transitions
    );
    println!(
        "  delivered {} pushed, {} withheld, {} pulled",
        tally.pushed, tally.withheld, tally.pulls
    );
    println!("  upstream  {}", upstream(&tally));
    println!(
        "  trouble   {} hook failures, {} references unread, {} errors",
        tally.hook_failures, tally.unread, tally.errors
    );
}

/// Who is reading, where each one has got to, and whether it can be pushed
/// to. Never the token, and never the socket path — neither is anybody's
/// business at a glance.
fn subscribers_out(watches: &inkling::adapters::watches_json::Watches, now: DateTime<Utc>) {
    // A reader nothing can reach — detached, watching nothing, owed nothing —
    // is a cursor waiting out its retention, and a row about it says the same
    // nothing every day. Counted, so it is still accounted for.
    let (live, dormant): (Vec<_>, Vec<_>) = watches
        .subscribers
        .iter()
        .partition(|(id, _)| watches.reachable(id, now));

    println!(
        "subscribers {}{}",
        live.len(),
        match dormant.len() {
            0 => String::new(),
            n => format!(" ({n} dormant)"),
        }
    );
    for (id, subscriber) in live {
        let watching = watches
            .watches
            .values()
            .filter(|watch| watch.deadline > now && watch.owners.contains(id))
            .count();
        println!(
            "  {:<8}  {:<12}  cursor {:<5}  watching {watching:<3}  last seen {}",
            short(id),
            connection(subscriber),
            subscriber.cursor,
            humanize(now - subscriber.seen_at),
        );
    }
}

/// Whether a reader can be pushed to, and if not, why not.
fn connection(subscriber: &inkling::adapters::watches_json::Subscriber) -> &'static str {
    // "ended" is a session we saw go, which is what pauses watches;
    // "detached" never attached, so nothing says it has gone.
    match (
        subscriber.address.is_some(),
        subscriber.departed,
        subscriber.unsubscribed,
    ) {
        (true, _, true) => "unsubscribed",
        (true, _, false) => "attached",
        (false, true, _) => "ended",
        (false, false, _) => "detached",
    }
}

/// `inkling config`: every setting, a column each for its value and default.
fn settings_out(settings: &[inkling::config::Setting]) {
    let shown = |value: &Option<String>| value.clone().unwrap_or_else(|| "-".into());
    let rows: Vec<[String; 3]> = settings
        .iter()
        .map(|s| [s.key.clone(), shown(&s.value), shown(&s.default)])
        .collect();
    let header = ["KEY".to_string(), "VALUE".into(), "DEFAULT".into()];
    let width = |i: usize| {
        std::iter::once(&header)
            .chain(&rows)
            .map(|row| row[i].chars().count())
            .max()
            .unwrap_or(0)
    };
    let (key_width, value_width) = (width(0), width(1));
    for [key, value, default] in std::iter::once(&header).chain(&rows) {
        println!("{key:<key_width$}  {value:<value_width$}  {default}");
    }
}

fn credentials(config: &Config) -> String {
    match Secret::resolve(
        config.github.token_env.as_deref(),
        config.github.token_command.as_deref(),
    ) {
        Ok(secret) if secret.is_empty() => "configured but empty".into(),
        Ok(_) => "ok".into(),
        Err(error) => format!("unavailable ({error})"),
    }
}

fn wait_out(report: &inkling::wait::Report, json: bool) -> Result<(), String> {
    let waited = report.waited.as_secs();

    if json {
        let out = serde_json::json!({
            "outcome": report.outcome.as_str(),
            "until": report.until.to_string(),
            // Whole seconds: a poll-interval-derived duration has no finer
            // precision, and printing more would invent some.
            "waited_seconds": waited,
            "polls": report.polls,
            "references": report.observations.iter().map(|o| serde_json::json!({
                "reference": o.reference.to_string(),
                "state": o.state.as_str(),
                "checks": o.checks.map(|c| c.as_str()),
                "title": o.title,
            })).collect::<Vec<_>>(),
            "vanished": report.vanished.iter().map(ToString::to_string).collect::<Vec<_>>(),
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
        );
        return Ok(());
    }

    for reference in &report.vanished {
        println!("{reference}: not found, or not visible with these credentials");
    }

    let width = report
        .observations
        .iter()
        .map(|o| o.reference.to_string().len())
        .max()
        .unwrap_or(0);
    let budget = terminal_width()
        .saturating_sub(2 + 10 + 2 + width + 2)
        .max(24);

    for observation in &report.observations {
        let name = observation.reference.to_string();
        // The check state is the answer when that's what was asked for, and
        // noise otherwise.
        let state = match (report.until, observation.checks) {
            (inkling::domain::wait::Until::Checks, Some(checks)) => checks.to_string(),
            (inkling::domain::wait::Until::Checks, None) => "no checks".to_string(),
            _ => observation.state.to_string(),
        };
        let title = ellipsize(&observation.title, budget);
        println!("  {state:<10}  {name:<width$}  {title}");
    }

    println!();
    println!(
        "{} after {} ({} {})",
        report.outcome.as_str().replace('_', " "),
        humantime::format_duration(std::time::Duration::from_secs(waited)),
        report.polls,
        if report.polls == 1 { "poll" } else { "polls" }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn status_shows_the_log_directory_in_use() {
        use clap::Parser;
        let shown = |args: &[&str]| {
            let cli = super::Cli::try_parse_from(args).unwrap();
            super::logs_shown(&cli.common)
        };
        assert_eq!(
            shown(&["inkling", "status", "--log-dir", "/private/tmp/scrub/logs"]),
            "/private/tmp/scrub/logs"
        );
        assert_eq!(shown(&["inkling", "status", "--log-dir", "off"]), "off");
        assert_eq!(
            shown(&["inkling", "status"]),
            super::tildify(&inkling::default_state_dir().join("logs"))
        );
    }

    #[test]
    fn logging_off_reads_no_log_directory() {
        // Not the default one: `status` and `logs` would report on files
        // this invocation has nothing to do with.
        use clap::Parser;
        let cli = super::Cli::try_parse_from(["inkling", "logs", "--log-dir", "off"]).unwrap();
        assert_eq!(super::log_directory(&cli.common), None);
    }

    #[test]
    fn relative_path_flags_are_anchored_to_the_working_directory() {
        // A spawned server runs from `/`, so a relative path would name a
        // different file there.
        use clap::Parser;
        let cli = super::Cli::try_parse_from([
            "inkling",
            "status",
            "--config=c.toml",
            "--state=/abs/state",
            "--log-dir=logs",
        ])
        .unwrap();
        let common = cli.common.anchored(std::path::Path::new("/work"));
        let path = |p: &Option<std::path::PathBuf>| p.as_ref().unwrap().display().to_string();
        assert_eq!(path(&common.config), "/work/c.toml");
        assert_eq!(path(&common.state), "/abs/state");
        assert_eq!(common.log_dir.as_deref(), Some("/work/logs"));

        let off = super::Cli::try_parse_from(["inkling", "status", "--log-dir=off"]).unwrap();
        let common = off.common.anchored(std::path::Path::new("/work"));
        assert_eq!(common.log_dir.as_deref(), Some("off"));
    }

    #[test]
    fn wait_help_names_every_until_it_accepts() {
        use clap::CommandFactory;
        let mut cli = super::Cli::command();
        let help = cli
            .find_subcommand_mut("wait")
            .unwrap()
            .render_long_help()
            .to_string();
        for name in inkling::domain::wait::Until::NAMES {
            assert!(help.contains(&format!("`{name}`")), "{name}: {help}");
        }
    }

    #[test]
    fn unsubscribe_help_says_the_session_stays_attached() {
        use clap::CommandFactory;
        let mut cli = super::Cli::command();
        let unsubscribe = cli.find_subcommand_mut("unsubscribe").unwrap();
        // One line in `inkling --help`; the rest only in its own.
        assert_eq!(
            unsubscribe.get_about().unwrap().to_string(),
            "Stop pushing to this session"
        );
        let help = unsubscribe.render_long_help().to_string();
        assert!(!help.contains("detach"), "{help}");
    }

    #[test]
    fn removing_a_key_says_what_it_changed() {
        use super::removal_out;
        assert_eq!(
            removal_out("serve.interval", true),
            "removed serve.interval — now using the default"
        );
        // A retired key has no default to fall back to.
        assert_eq!(
            removal_out("slack.personal", true),
            "removed slack.personal (retired, no effect)"
        );
        assert_eq!(
            removal_out("slack.personal", false),
            "slack.personal wasn't set; nothing to remove"
        );
    }

    use super::{
        ellipsize, finished_already, parse_when_at, present, recall_lines, recall_words, unread,
        wait_targets, watch_target, watch_targets,
    };
    use chrono::{DateTime, TimeDelta, Utc};
    use inkling::adapters::watches_json::Watches;
    use inkling::domain::watch::{Sighting, Standing};
    use inkling::watch::Polled;

    fn hosts() -> Vec<String> {
        vec!["github.com".to_string()]
    }

    #[test]
    fn status_tells_an_unsubscribed_session_from_one_that_ended() {
        let now = chrono::Utc::now();
        let mut watches = Watches::default();
        let address = || {
            inkling::adapters::session_socket::SessionAddress::new(
                std::path::Path::new("/tmp/s"),
                None,
            )
        };
        let connection = |w: &Watches| super::connection(&w.subscribers["s-1"]);
        watches.attach("s-1", address(), now);
        assert_eq!(connection(&watches), "attached");
        watches.unsubscribe("s-1");
        assert_eq!(connection(&watches), "unsubscribed");
        watches.detach("s-1");
        assert_eq!(connection(&watches), "ended");
    }

    pub(crate) fn event(
        reference: inkling::domain::model::Reference,
        axis: inkling::domain::watch::Axis,
        from: &str,
        to: &str,
        detail: &str,
    ) -> inkling::domain::watch::Event {
        use inkling::domain::watch::{Event, Transition};
        let at = "2026-11-17T12:00:00Z".parse().unwrap();
        Event {
            title: "Fix the thing".into(),
            detail: Some(detail.to_string()).filter(|d| !d.is_empty()),
            ..Event::new(1, at, reference, Transition::new(axis, from, to))
        }
    }

    pub(crate) fn pr42() -> inkling::domain::model::Reference {
        inkling::domain::model::Reference::GitHub {
            host: "github.com".into(),
            owner: "dpep".into(),
            repo: "inkling".into(),
            number: 42,
        }
    }

    #[test]
    fn events_text_says_what_a_push_says_and_the_read_that_shows_it() {
        use inkling::domain::watch::Axis;
        let events = [
            inkling::domain::watch::Event {
                partial: true,
                ..event(pr42(), Axis::Comments, "1", "41", "@bob")
            },
            event(pr42(), Axis::State, "open", "merged", "by @alice"),
        ];
        let lines = super::event_lines(&events, 200);
        assert_eq!(
            lines,
            [
                "github.com/dpep/inkling#42  comments  at least 40 comments from @bob  \
                 (gh pr view 42 --repo github.com/dpep/inkling --comments)",
                "github.com/dpep/inkling#42  state     open → merged by @alice         \
                 Fix the thing",
            ]
        );
        let untitled = inkling::domain::watch::Event {
            title: String::new(),
            ..events[1].clone()
        };
        assert!(
            super::event_lines(&[untitled], 200)
                .iter()
                .all(|line| !line.ends_with(' ')),
            "no padding after the last column"
        );
    }

    #[test]
    fn events_json_carries_what_the_text_does() {
        use inkling::domain::watch::Axis;
        let floor = inkling::domain::watch::Event {
            partial: true,
            receipt_for: ["s".to_string()].into(),
            ..event(pr42(), Axis::Replies, "1", "3", "by @alice, @bob")
        };
        let row = super::event_json("s", &floor);
        assert_eq!(row["partial"], true, "a floor, not an exact count");
        assert_eq!(row["own"], true);
        assert_eq!(row["detail"], "@alice, @bob", "the old prefix is gone");
        let state = super::event_json("s", &event(pr42(), Axis::State, "open", "merged", "by @x"));
        assert_eq!(state["detail"], "by @x", "a state's detail is its own");
        assert_eq!(state["lookup"], serde_json::Value::Null);
    }

    #[test]
    fn a_standing_counts_in_the_words_a_line_would_use() {
        let message = Standing::Message {
            reactions: [("dart".to_string(), 1)].into(),
            replies: [("1.000001".to_string(), "U1".to_string())].into(),
        };
        assert_eq!(
            super::standing(Some(&message)),
            "1 reply, 1 reaction :dart:"
        );
        let channel = Standing::Channel {
            count: 3,
            newest: Some("1786596050.245879".into()),
            arrived: Default::default(),
            more: false,
        };
        assert_eq!(super::standing(Some(&channel)), "3 messages since watched");
    }

    #[test]
    fn a_cursor_may_name_its_reader_as_status_shows_it() {
        let mut watches = Watches::default();
        let now = "2026-11-17T12:00:00Z".parse().unwrap();
        watches.take("4f2a91c0-aaaa", now);
        watches.take("4f2a91c0-bbbb", now);
        watches.take("9e1d0000-cccc", now);
        assert_eq!(
            super::reader_named(&watches, "9e1d0000"),
            Ok("9e1d0000-cccc".into())
        );
        let ambiguous = super::reader_named(&watches, "4f2a91c0").unwrap_err();
        assert!(ambiguous.contains("2 readers"), "{ambiguous}");
        let unknown = super::reader_named(&watches, "deadbeef").unwrap_err();
        assert!(!unknown.contains("was collected after"), "{unknown}");
    }

    #[test]
    fn upstream_counts_slack_reads_and_what_they_cost() {
        let tally = inkling::obs::Tally {
            pull_requests_read: 4,
            github_queries: 2,
            slack_reads: 3,
            slack_usd: 0.0234,
            ..Default::default()
        };
        assert_eq!(
            super::upstream(&tally),
            "4 pull request reads in 2 github queries, 0 jira reads, 3 slack reads ($0.02)"
        );
    }

    #[test]
    fn reads_per_transition_claims_no_more_precision_than_it_has() {
        use super::per_transition;
        assert_eq!(per_transition(120, 0), "", "nothing caught, no ratio");
        assert_eq!(per_transition(1000, 3), " — 333 reads per transition");
        assert_eq!(per_transition(20, 3), " — 6.7 reads per transition");
    }

    /// One argument, put through every command that takes a reference.
    ///
    /// Runs a target through every command, so one learning a form the others
    /// don't fails here rather than passing in each command's own suite.
    fn each_command(
        target: &str,
        known: &[inkling::domain::model::Reference],
    ) -> Vec<(&'static str, Result<String, String>)> {
        let one = [target.to_string()];
        let names = |references: Vec<inkling::domain::model::Reference>| {
            references
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        };
        vec![
            (
                "watch",
                watch_target(target, "watch", &hosts(), known, &named).map(|r| r.to_string()),
            ),
            ("wait", wait_targets(&one, &hosts(), known).map(names)),
        ]
    }

    #[test]
    fn a_watch_lasts_as_long_as_its_events_are_kept_however_it_was_made() {
        // `inkling watch` takes its default from clap, the post-tool hook from
        // the constant: two spellings of one number.
        use clap::Parser;
        let cli = super::Cli::try_parse_from(["inkling", "watch", "42"]).unwrap();
        let super::Command::Watch { ttl, .. } = cli.command else {
            unreachable!()
        };
        let default = inkling::adapters::watches_json::WATCH_TTL;
        assert_eq!(ttl, default.to_std().unwrap());
        assert!(default <= inkling::adapters::watches_json::RETENTION);
    }

    #[test]
    fn config_set_creates_the_file_and_its_directory() {
        use clap::Parser;
        let dir = std::env::temp_dir().join(format!("inkling-set-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = dir.join("nested").join("config.toml");
        let cli = super::Cli::try_parse_from([
            "inkling".as_ref(),
            "config".as_ref(),
            "set".as_ref(),
            "serve.interval".as_ref(),
            "90s".as_ref(),
            "--config".as_ref(),
            config.as_os_str(),
            "--log-dir".as_ref(),
            "off".as_ref(),
        ])
        .unwrap();
        let ran = super::run(&cli, &mut super::Counted::default());
        let written = std::fs::read_to_string(&config);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(ran, Ok(0));
        assert!(written.unwrap().contains("interval = \"90s\""));
    }

    #[test]
    fn ringing_the_server_needs_neither_a_server_nor_a_config() {
        // `make install` rings after installing, and must never fail for it.
        use clap::Parser;
        let dir = std::env::temp_dir().join(format!("inkling-ring-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.toml");
        std::fs::write(&config, "this is [not toml").unwrap();

        let cli = super::Cli::try_parse_from([
            "inkling".as_ref(),
            "serve".as_ref(),
            "--ring".as_ref(),
            "--config".as_ref(),
            config.as_os_str(),
            "--state".as_ref(),
            dir.as_os_str(),
        ])
        .unwrap();
        let started = std::time::Instant::now();
        assert_eq!(super::run(&cli, &mut super::Counted::default()), Ok(0));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert!(
            !dir.join("serve.wake").exists(),
            "ringing makes no doorbell; a server does"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_command_accepts_the_same_reference() {
        // Regression: `watch dpep/inkling#7` was accepted and
        // `wait dpep/inkling#7` refused. `owner/repo#N` names a
        // pull request completely once the host defaults, and which command
        // you are running has nothing to do with it.
        for target in [
            "https://github.com/dpep/inkling/pull/3",
            "github.com/dpep/inkling/pull/3",
            "github.com/dpep/inkling#3",
            "dpep/inkling#3",
        ] {
            for (command, resolved) in each_command(target, &[]) {
                assert_eq!(
                    resolved.as_deref(),
                    Ok("github.com/dpep/inkling#3"),
                    "{command} {target}"
                );
            }
        }
    }

    #[test]
    fn one_pull_request_typed_in_any_case_is_one_reference() {
        // GitHub ignores case in owner and repo; two keys would be two
        // watches reporting every transition twice.
        for target in [
            "https://GitHub.com/DPep/Inkling/pull/3",
            "github.com/dpep/INKLING#3",
            "DPEP/inkling#3",
        ] {
            for (command, resolved) in each_command(target, &[]) {
                assert_eq!(
                    resolved.as_deref(),
                    Ok("github.com/dpep/inkling#3"),
                    "{command} {target}"
                );
            }
        }
    }

    #[test]
    fn a_shorter_form_still_needs_something_watched_to_match() {
        // The other half of the one rule, and the reason it isn't "accept
        // everything": `inkling#3` leaves out the owner, and guessing one
        // would watch somebody else's pull request. Only here does a short
        // form select among what is already known.
        for target in ["inkling#3", "#3", "3"] {
            for (command, resolved) in each_command(target, &[]) {
                let error = resolved.expect_err(target);
                assert!(error.contains("nothing watched"), "{command}: {error}");
            }
        }
    }

    #[test]
    fn a_shorter_form_selects_what_is_already_watched() {
        // Regression: short forms once matched only what the Slack
        // reactions tracked, so `wait 3` never worked.
        let now = chrono::Utc::now();
        let mut watches = Watches::default();
        watches.watch(&pr(3), "cli", now + chrono::TimeDelta::hours(1), now);
        let known = super::known(&watches);

        for target in ["inkling#3", "#3", "3"] {
            for (command, resolved) in each_command(target, &known) {
                assert_eq!(
                    resolved.as_deref(),
                    Ok("github.com/dpep/inkling#3"),
                    "{command} {target}"
                );
            }
        }
    }

    #[test]
    fn one_unresolvable_reference_does_not_stop_the_others() {
        // Regression: a typo in the second argument cost the watch
        // on the first one, which was the whole reason for running it.
        let targets = ["dpep/inkling#3".to_string(), "42".to_string()];
        let (references, refused) = watch_targets(&targets, "watch", &hosts(), &[], &named);

        assert_eq!(references.len(), 1);
        assert_eq!(references[0].to_string(), "github.com/dpep/inkling#3");
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(refused[0].contains("#42"), "{refused:?}");
    }

    pub(crate) fn pr(number: u64) -> inkling::domain::model::Reference {
        inkling::domain::model::Reference::GitHub {
            host: "github.com".into(),
            owner: "dpep".into(),
            repo: "inkling".into(),
            number,
        }
    }

    /// A reading of a merged pull request — one whose watch the poll dropped.
    fn merged(number: u64) -> (inkling::domain::model::Reference, Sighting) {
        (
            pr(number),
            Sighting::new(
                Standing::GitHub {
                    state: inkling::domain::model::State::Merged,
                    checks: None,
                    comments: None,
                },
                "Add the serve lifecycle",
            ),
        )
    }

    #[test]
    fn watching_one_thing_reports_only_on_that_thing() {
        // Regression: watching a new pull request printed "already
        // merged — nothing left to watch" for two older ones the same poll
        // happened to finish. One poll reads every live watch, so it does
        // somebody else's housekeeping too; the log already says so.
        let polled = Polled {
            sightings: vec![merged(3), merged(5), merged(7)],
            ..Polled::default()
        };
        let said = finished_already(&[pr(7)], &polled, &Watches::default());

        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].starts_with("github.com/dpep/inkling#7: already merged"));
    }

    #[test]
    fn watching_something_unreadable_says_why_about_it_alone() {
        let polled = Polled {
            failures: vec![
                "github.com/dpep/inkling#7: not found or not visible".into(),
                "github.com/dpep/inkling#70: rate limited".into(),
                "github unreachable".into(),
            ],
            ..Polled::default()
        };
        assert_eq!(
            unread(&[pr(7)], &polled, &Watches::default()),
            ["github.com/dpep/inkling#7: not found or not visible"]
        );
    }

    #[test]
    fn a_watch_missing_at_its_first_reading_is_a_typo_not_a_wait() {
        // Regression: a mistyped pull request was reported unreadable
        // and kept, to end as `gone` a few polls later.
        let now = chrono::Utc::now();
        let mut watches = Watches::default();
        for n in [7, 8] {
            watches.watch(&pr(n), "cli", now + chrono::TimeDelta::hours(1), now);
        }
        let (_, mut open) = merged(8);
        if let Standing::GitHub { state, .. } = &mut open.standing {
            *state = inkling::domain::model::State::Open;
        }
        watches.record(&[(pr(8), open)], now);
        let polled = Polled {
            missing: vec![pr(7), pr(8), pr(9)],
            ..Polled::default()
        };
        assert_eq!(
            super::typos(&[pr(7), pr(8)], &polled, &watches),
            [pr(7)],
            "one that has been read before waits out its misses"
        );
    }

    #[test]
    fn what_became_of_a_watch_is_told_however_it_was_asked_for() {
        // A channel prints as its name once that is known.
        let channel = |name: Option<&str>| inkling::domain::model::Reference::SlackChannel {
            channel: "C0E00000A".into(),
            name: name.map(Into::into),
        };
        let now = chrono::Utc::now();
        let mut watches = Watches::default();
        let deadline = now + chrono::TimeDelta::hours(1);
        watches.watch(&channel(Some("general")), "cli", deadline, now);
        let asked = [channel(None)];
        let failed = Polled {
            failures: vec!["slack:#general: not found or not visible".into()],
            missing: vec![channel(Some("general"))],
            ..Polled::default()
        };
        assert_eq!(
            unread(&asked, &failed, &watches),
            ["slack:#general: not found or not visible"]
        );
        assert_eq!(super::typos(&asked, &failed, &watches).len(), 1);

        let read = Polled {
            sightings: vec![(channel(Some("general")), merged(7).1)],
            failures: vec!["slack read failed: timed out".into()],
            ..Polled::default()
        };
        assert!(unread(&asked, &read, &watches).is_empty(), "it was read");
        assert_eq!(
            finished_already(&asked, &read, &Watches::default()).len(),
            1
        );
    }

    #[test]
    fn watching_something_whose_whole_provider_failed_says_why() {
        let jira = |key: &str| inkling::domain::model::Reference::JiraIssue { key: key.into() };
        let polled = Polled {
            sightings: vec![merged(7)],
            failures: vec![
                "github request failed: HTTP 401".into(),
                "jira request failed: running `acli`: no answer within 5s".into(),
            ],
            ..Polled::default()
        };
        assert_eq!(
            unread(
                &[jira("AI-1"), jira("AI-2"), pr(7)],
                &polled,
                &Watches::default()
            ),
            ["AI-1, AI-2: jira request failed: running `acli`: no answer within 5s"]
        );
    }

    pub(crate) fn slack_message(channel: &str, ts: &str) -> inkling::domain::model::Reference {
        inkling::domain::model::Reference::SlackMessage {
            channel: channel.into(),
            ts: ts.into(),
            thread: None,
        }
    }

    #[test]
    fn a_slack_message_can_be_watched_but_not_waited_on() {
        let permalink = "https://acme.slack.com/archives/C0123ABCD/p1786596050245879";
        assert_eq!(
            watch_target(permalink, "watch", &hosts(), &[], &named),
            Ok(slack_message("C0123ABCD", "1786596050.245879"))
        );
        let error = wait_targets(&[permalink.to_string()], &hosts(), &[]).unwrap_err();
        assert!(error.contains("inkling watch"), "{error}");
    }

    /// Stands in for the bridge: `#eng` is C0ENG0001, an id stays unnamed.
    fn named(handle: &str) -> Result<inkling::domain::model::Reference, String> {
        Ok(match handle.strip_prefix('#') {
            Some(name) => inkling::domain::model::Reference::SlackChannel {
                channel: "C0ENG0001".into(),
                name: Some(name.into()),
            },
            None => inkling::domain::model::Reference::SlackChannel {
                channel: handle.into(),
                name: None,
            },
        })
    }

    #[test]
    fn each_target_form_resolves_the_same_way_in_watch_unwatch_and_wait() {
        // `ok` is what it names; `!` starts a refusal. The fake `named` shows
        // what went to a lookup as `slack:<what>`.
        let known = [
            inkling::domain::model::Reference::Texts {
                handles: vec!["4155550100".into()],
                name: Some("Pat Doe".into()),
                asked: None,
            },
            inkling::domain::model::Reference::Texts {
                handles: vec!["4155550101".into()],
                name: Some("Sam Roe".into()),
                asked: Some("+14155550101".into()),
            },
            inkling::domain::model::Reference::Mail {
                addresses: vec!["pat@example.com".into(), "pat@work.example".into()],
                name: Some("Pat Doe".into()),
                asked: None,
            },
        ];
        let watch_instead = |t: &str| {
            format!("!{t}: wait takes pull requests and GitHub issues — use `inkling watch {t}`")
        };
        let malformed_slack = |t: &str| format!("!{t}: looks like a Slack message but isn't one");
        let takes = |t: &str, verb: &str| format!("!{t}: {verb} takes pull requests, Jira issues");
        let not_channels =
            |t: &str| format!("!{t}: wait takes pull requests and GitHub issues, not channels");
        let not_a_pr = |t: &str| format!("!{t}: not a pull request or GitHub issue");
        let same = |watched: &str| (watched.to_string(), watched.to_string());
        let cases: Vec<(&str, (String, String), String)> = vec![
            (
                "text:Pat",
                same("slack:text:Pat"),
                watch_instead("text:Pat"),
            ),
            (
                " text:Pat ",
                same("slack:text:Pat"),
                watch_instead("text:Pat"),
            ),
            (
                "TEXT:Pat",
                same("slack:text:Pat"),
                watch_instead("text:Pat"),
            ),
            ("text:*", same("slack:text:*"), watch_instead("text:*")),
            (
                "text:unknown",
                same("slack:text:unknown"),
                watch_instead("text:unknown"),
            ),
            ("text:", same("slack:text:"), watch_instead("text:")),
            // Taken back as inkling printed it, or by the name in it.
            (
                "text:Pat Doe",
                same("text:Pat Doe (+14155550100)"),
                watch_instead("text:Pat Doe"),
            ),
            (
                "text:pat doe",
                same("text:Pat Doe (+14155550100)"),
                watch_instead("text:pat doe"),
            ),
            (
                "text:Pat Doe (+14155550100)",
                same("text:Pat Doe (+14155550100)"),
                watch_instead("text:Pat Doe (+14155550100)"),
            ),
            (
                "text:+14155550101 (Sam Roe)",
                same("text:+14155550101 (Sam Roe)"),
                watch_instead("text:+14155550101 (Sam Roe)"),
            ),
            (
                "text:+14155550101",
                same("text:+14155550101 (Sam Roe)"),
                watch_instead("text:+14155550101"),
            ),
            (
                "text:Sam Roe",
                same("slack:text:Sam Roe"),
                watch_instead("text:Sam Roe"),
            ),
            (
                "mail:pat@example.com",
                same("slack:mail:pat@example.com"),
                watch_instead("mail:pat@example.com"),
            ),
            (
                "Mail:pat doe",
                same("mail:Pat Doe (pat@example.com, pat@work.example)"),
                watch_instead("mail:pat doe"),
            ),
            (
                "mail:Pat Doe (pat@example.com, pat@work.example)",
                same("mail:Pat Doe (pat@example.com, pat@work.example)"),
                watch_instead("mail:Pat Doe (pat@example.com, pat@work.example)"),
            ),
            ("slack:dms", same("slack:dms"), watch_instead("slack:dms")),
            ("SLACK:DMS", same("slack:dms"), watch_instead("slack:dms")),
            (
                "slack:Mentions",
                same("slack:mentions"),
                watch_instead("slack:mentions"),
            ),
            (
                "slack:inbox",
                (
                    malformed_slack("slack:inbox"),
                    malformed_slack("slack:inbox"),
                ),
                malformed_slack("slack:inbox"),
            ),
            ("slack:#eng", same("slack:#eng"), not_channels("#eng")),
            ("#eng", same("slack:#eng"), not_channels("#eng")),
            (
                "C0123ABCD",
                same("slack:C0123ABCD"),
                not_channels("C0123ABCD"),
            ),
            (
                "slack:C0123ABCD",
                same("slack:C0123ABCD"),
                not_channels("slack:C0123ABCD"),
            ),
            (
                "eng",
                (takes("eng", "watch"), takes("eng", "unwatch")),
                not_a_pr("eng"),
            ),
            (
                "text",
                (takes("text", "watch"), takes("text", "unwatch")),
                not_a_pr("text"),
            ),
            (
                "AI-1",
                same("AI-1"),
                "!AI-1: wait takes pull requests and GitHub issues — for a Jira issue".into(),
            ),
        ];
        let shown = |resolved: Result<String, String>| match resolved {
            Ok(named) => named,
            Err(refusal) => format!("!{refusal}"),
        };
        for (target, (watch, unwatch), wait) in cases {
            let one = |verb| {
                shown(watch_target(target, verb, &hosts(), &known, &named).map(|r| r.to_string()))
            };
            let waited = shown(
                wait_targets(&[target.to_string()], &hosts(), &known).map(|r| format!("{r:?}")),
            );
            for (verb, got, want) in [
                ("watch", one("watch"), watch),
                ("unwatch", one("unwatch"), unwatch),
                ("wait", waited, wait),
            ] {
                let matched = match want.starts_with('!') {
                    true => got.starts_with(&want),
                    false => got == want,
                };
                assert!(matched, "{verb} {target:?}: {got}");
            }
        }
    }

    #[test]
    fn a_channel_named_explicitly_is_watched_but_not_waited_on() {
        for (target, watched) in [
            ("#eng", "slack:#eng"),
            ("slack:#eng", "slack:#eng"),
            ("C0123ABCD", "slack:C0123ABCD"),
            (
                "https://acme.slack.com/archives/C0123ABCD",
                "slack:C0123ABCD",
            ),
        ] {
            assert_eq!(
                watch_target(target, "watch", &hosts(), &[], &named).map(|r| r.to_string()),
                Ok(watched.to_string()),
                "{target}"
            );
        }
        let error = watch_target("eng", "watch", &hosts(), &[], &named).unwrap_err();
        assert!(error.contains("#name"), "a bare word is a typo: {error}");
        for target in ["#eng", "https://acme.slack.com/archives/C0123ABCD"] {
            let error = wait_targets(&[target.to_string()], &hosts(), &[]).unwrap_err();
            assert!(error.contains("not channels"), "{error}");
        }
    }

    #[test]
    fn wait_refuses_a_mix_of_kinds_the_same_way_in_any_order() {
        let (jira, message) = ("AI-1", "slack:C0123ABCD/1786596050.245879");
        let channel = "https://acme.slack.com/archives/C0123ABCD";
        let refused = |targets: &[&str]| {
            let targets: Vec<String> = targets.iter().map(ToString::to_string).collect();
            wait_targets(&targets, &hosts(), &[]).unwrap_err()
        };
        assert!(refused(&[jira, message]).starts_with(message));
        assert!(refused(&[message, jira]).starts_with(message));
        assert!(refused(&[jira, message, channel]).contains("not channels"));
    }

    #[test]
    fn a_refusal_names_the_command_and_the_real_reason() {
        let error = watch_target("zzz", "unwatch", &hosts(), &[], &named).unwrap_err();
        assert!(error.contains("zzz: unwatch takes"), "{error}");

        // Not a channel, so don't call it one.
        let error = wait_targets(&["nonsense".to_string()], &hosts(), &[]).unwrap_err();
        assert!(error.contains("nonsense: not a pull request"), "{error}");
        assert!(!error.contains("channel"), "{error}");

        // Nothing matches because nothing is watched: a fuller reference
        // wouldn't help.
        for target in ["42", "inkling#42", "dpep/inkling#42"] {
            let error = watch_target(target, "unwatch", &hosts(), &[], &named).unwrap_err();
            assert!(error.contains("you aren't watching that"), "{error}");
        }
        let error = watch_target("42", "watch", &hosts(), &[], &named).unwrap_err();
        assert!(error.contains("give the full reference"), "{error}");
    }

    #[test]
    fn a_channel_cached_by_name_is_one_watch_however_it_is_named() {
        let dir = std::env::temp_dir().join(format!("inkling-channel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = super::JsonStore::new(dir.join("state.json"));
        let mut snapshot = store.load().unwrap_or_default();
        snapshot
            .channels
            .insert("general".into(), "C0E00000A".into());
        store.save(&snapshot).unwrap();
        // Never run: both forms are answered from the cache.
        let slack =
            super::slack_claude::SlackClaude::new(super::slack_claude::ClaudeRunner::default());

        let by_name = super::slack_channel("#General", &slack, &store).unwrap();
        let by_id = super::slack_channel("C0E00000A", &slack, &store).unwrap();
        assert_eq!(by_name, by_id);
        assert_eq!(by_id.to_string(), "slack:#general");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn long_titles_are_cut_rather_than_wrapped() {
        // A wrapped row stops being a row: the columns stop lining up, and
        // the tail reads as a stray label on its own line.
        // Cut at the limit rather than a word boundary — a table column
        // wants as much of the title as fits.
        assert_eq!(ellipsize("Tighten result ranking", 10), "Tighten r…");
        assert_eq!(ellipsize("short", 10), "short");
        assert_eq!(ellipsize("exactly-10", 10), "exactly-10");
    }

    #[test]
    fn cutting_counts_characters_not_bytes() {
        // Truncating by byte would split a multi-byte glyph in half.
        assert_eq!(ellipsize("émoji—dash ok", 6), "émoji…");
    }

    #[test]
    fn a_failed_whoami_is_not_asked_again_by_the_next_process_inside_the_window() {
        use inkling::adapters::slack_claude::{Runner, RunnerError, SlackClaude};
        use std::cell::Cell;
        use std::rc::Rc;
        struct Refuses(Rc<Cell<usize>>);
        impl Runner for Refuses {
            fn run(&self, _: &str, _: &[&str], _: usize) -> Result<String, RunnerError> {
                self.0.set(self.0.get() + 1);
                // A timeout isn't retried, so no retry delay to sleep through.
                Err(RunnerError::TimedOut {
                    command: "claude".into(),
                    timeout: std::time::Duration::from_secs(180),
                })
            }
        }
        let dir = std::env::temp_dir().join(format!("inkling-whoami-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = super::JsonStore::new(dir.join("state.json"));
        let calls = Rc::new(Cell::new(0));
        // A fresh bridge each time, as each CLI process builds its own.
        let ask = |now| {
            let slack = SlackClaude::new(Refuses(calls.clone()));
            super::resolve_identity(&slack, &store, now)
        };
        let now: chrono::DateTime<chrono::Utc> = "2026-11-17T12:00:00Z".parse().unwrap();

        assert!(ask(now).is_err());
        let paid = calls.get();
        assert!(ask(now + chrono::TimeDelta::minutes(1)).is_err());
        assert_eq!(calls.get(), paid, "inside the window, nothing is paid");
        assert!(ask(now + chrono::TimeDelta::minutes(6)).is_err());
        assert!(calls.get() > paid, "asked again once it has passed");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Every message reads the same; a test only needs a reading to land.
    struct Quiet;

    impl inkling::ports::MessageProvider for Quiet {
        fn read(
            &self,
            messages: &[inkling::domain::model::Reference],
        ) -> Result<Vec<inkling::ports::MessageLookup>, inkling::ports::ProviderError> {
            Ok(messages
                .iter()
                .map(|r| (r.clone(), Ok(Default::default())))
                .collect())
        }
    }

    #[test]
    fn without_a_github_token_the_other_watches_are_still_read() {
        // A Slack-only user with no `gh` login had nothing read at all.
        let dir = std::env::temp_dir().join(format!("inkling-token-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = inkling::config::Config::with_defaults();
        config.github.token_env = Some("INKLING_TEST_NO_SUCH_TOKEN".into());
        let store = inkling::adapters::watches_json::WatchStore::new(dir.join("watches.json"));
        let message = inkling::domain::model::Reference::SlackMessage {
            channel: "D0123ABCD".into(),
            ts: "1786596050.245879".into(),
            thread: None,
        };
        let pull = super::watch_target(
            "dpep/inkling#3",
            "watch",
            &hosts(),
            &[],
            &|_: &str| unreachable!(),
        )
        .unwrap();
        let now = chrono::Utc::now();
        store
            .update(now, |w| {
                w.watch(&message, "test", now + chrono::TimeDelta::hours(1), now);
                w.watch(&pull, "test", now + chrono::TimeDelta::hours(1), now);
            })
            .unwrap();

        let polled = super::poll(
            &config,
            &store,
            &inkling::recall::Recall::new(dir.join("recall.db")),
            &super::SystemClock,
            super::Reading::Stale(chrono::TimeDelta::zero()),
            super::Slow {
                slack: Some(&Quiet),
                mail: None,
            },
            "test",
        )
        .unwrap();

        assert_eq!(polled.sightings.len(), 1, "the message was read");
        assert!(
            polled
                .failures
                .iter()
                .any(|f| f.contains("INKLING_TEST_NO_SUCH_TOKEN")),
            "{:?}",
            polled.failures
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn events_leaves_slack_to_a_running_server() {
        // `events` blocked on a bridge call the server was there to make.
        let dir = std::env::temp_dir().join(format!("inkling-events-slack-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = inkling::config::Config::with_defaults();
        let serving = inkling::serve::Config::in_dir(&dir);
        let state = dir.join("state.json");

        assert!(
            super::slack_unless_serving(&config, &serving, &state)
                .unwrap()
                .is_some()
        );
        let held = inkling::adapters::lock::FileLock::try_acquire(&serving.lock).unwrap();
        assert!(held.is_some());
        assert!(
            super::slack_unless_serving(&config, &serving, &state)
                .unwrap()
                .is_none()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recall_times_read_as_people_write_them() {
        let now = "2026-12-04T15:30:00Z"
            .parse::<DateTime<Utc>>()
            .unwrap()
            .with_timezone(&chrono::Local);
        let utc = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        assert_eq!(
            parse_when_at("2d", now).unwrap(),
            utc("2026-12-02T15:30:00Z")
        );
        assert_eq!(
            parse_when_at("6h", now).unwrap(),
            utc("2026-12-04T09:30:00Z")
        );
        assert_eq!(
            parse_when_at("2026-12-01T08:00:00Z", now).unwrap(),
            utc("2026-12-01T08:00:00Z")
        );
        let yesterday = parse_when_at("yesterday", now).unwrap();
        let today = parse_when_at("today", now).unwrap();
        assert_eq!(today - yesterday, TimeDelta::days(1));
        assert!(today <= now.with_timezone(&Utc));
        assert!(parse_when_at("2026-12-01", now).is_ok());
        assert!(parse_when_at("last tuesday", now).is_err());
        let error = parse_when_at("300000years", now).unwrap_err();
        assert!(error.contains("too long"), "{error}");
    }

    #[test]
    fn a_duration_no_date_can_hold_is_a_usage_error() {
        for args in [
            ["watch", "AI-1", "--ttl"],
            ["wait", "42", "--timeout"],
            ["wait", "42", "--interval"],
        ] {
            let parsed = |duration: &str| {
                let args = ["inkling"].iter().chain(&args).chain([&duration]);
                <super::Cli as clap::Parser>::try_parse_from(args)
            };
            assert!(parsed("30d").is_ok(), "{args:?}");
            for long in ["300000years", "300000000years"] {
                let error = parsed(long).err().expect("refused");
                assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
                assert!(error.to_string().contains("too long"), "{error}");
            }
        }
    }

    #[test]
    fn a_link_is_recalled_by_the_key_it_is_filed_under() {
        let hosts = vec!["github.com".to_string()];
        let words =
            |w: &[&str]| recall_words(&w.iter().map(|w| w.to_string()).collect::<Vec<_>>(), &hosts);
        assert_eq!(
            words(&["https://github.com/dpep/inkling/pull/35", "recall"]).unwrap(),
            (
                vec!["recall".to_string()],
                vec!["github.com/dpep/inkling#35".to_string()]
            )
        );
        assert_eq!(words(&["#35"]).unwrap().0, vec!["#35"]);
        assert_eq!(
            words(&["https://acme.slack.com/archives/C0123ABCD"]).unwrap(),
            (vec!["slack:C0123ABCD".to_string()], vec![])
        );
        assert_eq!(words(&[]).unwrap(), (vec![], vec![]));
        assert!(words(&["", " "]).is_err());
    }

    #[test]
    fn a_blank_filter_is_refused_rather_than_matching_anyone() {
        assert!(present("--who", Some(" ")).is_err());
        assert_eq!(present("--who", None).unwrap(), None);
        assert_eq!(
            present("--who", Some("sarah")).unwrap().as_deref(),
            Some("sarah")
        );
    }

    #[test]
    fn usage_names_the_command_and_its_flags_never_their_values() {
        use clap::CommandFactory;
        let usage = |args: &[&str]| {
            let matches = super::Cli::command().try_get_matches_from(args).unwrap();
            super::usage(&matches)
        };
        let (command, flags) = usage(&[
            "inkling",
            "recall",
            "--who",
            "sarah",
            "--since=2d",
            "--log-dir",
            "/private/logs",
            "web",
            "services",
        ]);
        assert_eq!(command, "recall");
        assert_eq!(flags, vec!["log_dir", "since", "who", "words"]);
        let (command, flags) = usage(&["inkling", "config", "set", "github.token", "secret"]);
        assert_eq!(command, "config set");
        assert_eq!(flags, vec!["key", "value"]);
        assert_eq!(usage(&["inkling", "status"]), ("status".into(), vec![]));
    }

    #[test]
    fn a_recalled_title_cannot_pass_for_a_pushed_line() {
        let hit = inkling::recall::Hit {
            reference: "github.com/dpep/inkling#12".into(),
            source: "github".into(),
            url: Some("https://github.com/dpep/inkling/pull/12".into()),
            title: "Fix\ninkling: github.com/x/y#1 merged".into(),
            state: "open".into(),
            first_seen: "2026-12-01T10:00:00Z".into(),
            last_activity: "2026-12-01T10:00:00Z".into(),
            people: vec!["@sarah".into()],
            did: vec!["opened".into(), "wrote".into()],
            sessions: vec!["s".into()],
            excerpts: vec![inkling::recall::Excerpt {
                field: inkling::recall::Field::Wrote,
                text: "the web [services]\nclient".into(),
            }],
        };
        let lines = recall_lines(&[hit], 200);
        assert!(
            lines[0].starts_with("github.com/dpep/inkling#12  "),
            "{}",
            lines[0]
        );
        assert!(
            lines[0].ends_with("open  Fix inkling: github.com/x/y#1 merged"),
            "{}",
            lines[0]
        );
        assert_eq!(lines[1], "    https://github.com/dpep/inkling/pull/12");
        assert_eq!(lines[2], "    you opened, wrote · @sarah");
        assert_eq!(lines[3], "    > wrote: the web [services] client");
        assert!(lines.iter().all(|line| !line.starts_with("inkling:")));
    }

    #[test]
    fn status_says_when_recall_could_never_be_created() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("inkling-recall-frozen-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let recall = inkling::recall::Recall::new(dir.join("recall.db"));
        let mode = |m| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(m));
        mode(0o500).unwrap();
        let line = super::recall_summary(&recall, Utc::now());
        mode(0o700).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(line.starts_with("can't write: "), "{line}");
        assert!(line.contains("isn't writable"), "{line}");
    }

    #[test]
    fn status_says_when_recall_was_written_and_when_it_cannot_be() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("inkling-recall-status-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("recall.db");
        let _ = std::fs::remove_file(&path);
        let recall = inkling::recall::Recall::new(&path);
        let then: DateTime<Utc> = "2026-12-01T09:00:00Z".parse().unwrap();
        recall.notes(
            then,
            "s",
            &[inkling::recall::Note::Did {
                reference: pr(1),
                action: "viewed".into(),
            }],
        );
        let line = super::recall_summary(&recall, then + TimeDelta::hours(2));
        assert!(line.contains(", last written 2h00m ago ("), "{line}");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        let line = super::recall_summary(&recall, then);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            line.starts_with("can't write: recall.db is read-only; make it writable"),
            "{line}"
        );
    }

    #[test]
    fn every_file_sits_in_the_state_directory() {
        let cli =
            <super::Cli as clap::Parser>::parse_from(["inkling", "--state", "/scratch", "status"]);
        let common = &cli.common;
        let serving = super::serve_config(&inkling::config::Config::default(), common);
        let paths = [
            super::watch_store(common).path().to_path_buf(),
            super::recall_store(common).path().to_path_buf(),
            super::log_directory(common).unwrap(),
            serving.lock,
        ];
        for path in paths {
            assert_eq!(
                path.parent(),
                Some(std::path::Path::new("/scratch")),
                "{path:?}"
            );
        }
    }

    #[test]
    fn a_state_file_is_refused_now_that_state_is_a_directory() {
        let parse = |state: &str| {
            <super::Cli as clap::Parser>::try_parse_from(["inkling", "--state", state, "status"])
                .map(|cli| cli.common.state)
        };
        let error = parse("/scratch/state.json").err().unwrap().to_string();
        assert!(error.contains("--state now names a directory"), "{error}");
        let file = std::env::temp_dir().join(format!("inkling-state-{}", std::process::id()));
        std::fs::write(&file, "{}").unwrap();
        let refused = parse(file.to_str().unwrap()).is_err();
        let _ = std::fs::remove_file(&file);
        assert!(refused, "an existing file is refused, whatever its name");
        assert_eq!(parse("/scratch").unwrap(), Some("/scratch".into()));
    }

    #[test]
    fn a_spawned_server_writes_where_its_spawner_does() {
        let cli = <super::Cli as clap::Parser>::parse_from([
            "inkling",
            "--state",
            "/scratch",
            "--log-dir",
            "off",
            "status",
        ]);
        assert_eq!(
            super::serve_args(&cli.common),
            ["serve", "--state", "/scratch", "--log-dir", "off"]
        );
    }
}
