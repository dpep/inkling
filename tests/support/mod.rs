//! The real binary, its hooks and its server, against a fake Jira, a fake
//! GitHub, a fake Gmail and a fake session, all on scratch paths.

use chrono::{TimeDelta, Utc};
use inkling::adapters::gmail_imap::fixture::{FakeImap, PASSWORD};
use inkling::adapters::watches_json::WatchStore;
use inkling::domain::watch::Event;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const SESSION: &str = "s1";

const BUILT: &str = env!("CARGO_BIN_EXE_inkling");

/// Longer than anything here should take, so only a failure waits it out.
const PATIENCE: Duration = Duration::from_secs(30);

pub struct World {
    dir: PathBuf,
    pub github: GitHub,
    pub mail: FakeImap,
    inbox: Arc<Mutex<Vec<String>>>,
}

impl World {
    /// A subscribed session, watching nothing yet.
    pub fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("ink-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("jira")).unwrap();

        let github = GitHub::start();
        let mail = FakeImap::start();
        let config = format!(
            "[github]\napi_url = \"{}\"\ntoken_command = \"echo token\"\n[serve]\ninterval = \"1s\"\n\
             [texts]\nmessages = \"{}\"\ncontacts = \"{}\"\n\
             [mail]\naccount = \"me@example.com\"\npassword_command = \"echo {PASSWORD}\"\nserver = \"{}\"\n",
            github.url,
            dir.join("chat.db").display(),
            dir.join("contacts").display(),
            mail.url,
        );
        std::fs::write(dir.join("config.toml"), config).unwrap();

        let world = Self {
            inbox: listen(&dir.join("inbox")),
            github,
            mail,
            dir,
        };
        world.hook("session-start", json!({"source": "startup"}));
        world
    }

    /// Install a new build, and run inkling from there on. Only for a test that
    /// replaces a build: macOS scans each copy the first time it runs, and
    /// kills some runs of a hard link. `cp`, so this process never holds the
    /// file open for writing while another test's fork would inherit it and
    /// make it unrunnable (ETXTBSY).
    pub fn install(&self) {
        let fresh = self.dir.join("inkling.new");
        let copied = Command::new("cp").arg(BUILT).arg(&fresh).status();
        assert!(copied.unwrap().success());
        std::fs::rename(fresh, self.dir.join("inkling")).unwrap();
    }

    /// Run inkling as the session does, and return what it printed.
    pub fn inkling(&self, args: &[&str], stdin: &str) -> String {
        let path = |name: &str| self.dir.join(name);
        let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/bin");
        let installed = path("inkling");
        let mut command = Command::new(match installed.exists() {
            true => &installed,
            false => Path::new(BUILT),
        });
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("CLAUDE") {
                command.env_remove(name);
            }
        }
        let mut child = command
            .args(args)
            .arg("--config")
            .arg(path("config.toml"))
            .arg("--state")
            .arg(&self.dir)
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .env("FAKE_JIRA", path("jira"))
            .env("CLAUDE_CODE_SESSION_ID", SESSION)
            .env("CLAUDE_CODE_MESSAGING_SOCKET", path("inbox"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "inkling {args:?}: {}{}",
            String::from_utf8_lossy(&output.stderr),
            self.logs()
        );
        String::from_utf8(output.stdout).unwrap()
    }

    pub fn hook(&self, event: &str, mut payload: Value) -> String {
        payload["session_id"] = SESSION.into();
        self.inkling(&["hook", event], &payload.to_string())
    }

    /// The session's shell is about to run `command`.
    pub fn starts(&self, command: &str) {
        self.hook("pre-tool", bash(command, json!({})));
    }

    /// It ran, and exited 0.
    pub fn ends(&self, command: &str) {
        let answer = json!({"tool_response": {"stdout": "", "stderr": ""}});
        self.hook("post-tool", bash(command, answer));
    }

    /// It ran, and exited 1: Claude Code sends another payload for that.
    pub fn fails(&self, command: &str) {
        self.hook(
            "post-tool",
            bash(command, json!({"error": "Exit code 1\n"})),
        );
    }

    /// Where an issue stands in Jira, whoever moved it there.
    pub fn issue(&self, key: &str, status: &str) {
        let category = match status {
            "To Do" => "new",
            "Done" => "done",
            _ => "indeterminate",
        };
        let issue = self.dir.join("jira").join(key);
        let draft = issue.with_extension("new");
        std::fs::write(&draft, format!("{status}\n{category}\n")).unwrap();
        std::fs::rename(draft, issue).unwrap();
    }

    /// From now on, `acli` doesn't answer.
    pub fn jira_hangs(&self) {
        std::fs::write(self.dir.join("jira/hang"), "").unwrap();
    }

    pub fn jira_is_hanging(&self) -> bool {
        self.dir.join("jira/hanging").exists()
    }

    /// Have the server read everything now: a watch is read at most every
    /// five minutes, so make each look that old, then wake it.
    fn read(&self) {
        let now = Utc::now();
        let then = now - TimeDelta::minutes(6);
        self.store()
            .update(now, |watches| {
                for watch in watches.watches.values_mut() {
                    watch.tried_at = None;
                    watch.stirred_at = Some(then);
                    if let Some(seen) = &mut watch.seen {
                        seen.at = then;
                    }
                }
            })
            .unwrap();
        self.inkling(&["serve", "--ring"], "");
    }

    /// Keep the server reading until `n` changes have been recorded in all.
    /// Contacts, as `(first, last, phones and addresses)`.
    pub fn contacts(&self, people: &[(&str, &str, &[&str])]) {
        inkling::adapters::texts_db::fixture::contacts(&self.dir.join("contacts"), people);
    }

    /// A Messages database knowing these handles, by row id.
    pub fn handles(&self, handles: &[(i64, &str)]) {
        inkling::adapters::texts_db::fixture::messages(&self.dir.join("chat.db"), handles);
    }

    /// A text from the handle with this row id, or from me when `None`.
    pub fn text(&self, handle: Option<i64>) {
        inkling::adapters::texts_db::fixture::text(&self.dir.join("chat.db"), handle);
    }

    pub fn read_until(&self, n: usize) -> Vec<Event> {
        self.eventually(&format!("{n} events"), || self.events().len() >= n);
        self.events()
    }

    /// Keep the server reading until the session is pushed `text`. Returns how
    /// long that took.
    pub fn told(&self, text: &str) -> Duration {
        self.eventually(text, || self.pushed().contains(text))
    }

    pub fn events(&self) -> Vec<Event> {
        self.store().read().events
    }

    /// Everything pushed into the session so far.
    pub fn pushed(&self) -> String {
        self.inbox.lock().unwrap().join("\n")
    }

    pub fn server(&self) -> Option<u32> {
        let record = std::fs::read(self.dir.join("serve.json")).ok()?;
        let record: Value = serde_json::from_slice(&record).ok()?;
        record["pid"].as_u64().map(|pid| pid as u32)
    }

    /// Keep the server reading until `done`, or fail with its log. Not one
    /// read: one already under way may have looked before the test's change.
    pub fn eventually(&self, what: &str, done: impl Fn() -> bool) -> Duration {
        let start = Instant::now();
        loop {
            self.read();
            let asked = Instant::now();
            while asked.elapsed() < Duration::from_secs(1) {
                if done() {
                    return start.elapsed();
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(
                start.elapsed() < PATIENCE,
                "never saw {what}\npushed: {}\n{}",
                self.pushed(),
                self.logs()
            );
        }
    }

    fn store(&self) -> WatchStore {
        WatchStore::new(self.dir.join("watches.json"))
    }

    fn logs(&self) -> String {
        std::fs::read_dir(self.dir.join("logs"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|file| std::fs::read_to_string(file.path()).ok())
            .collect()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if let Some(pid) = self.server() {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn bash(command: &str, more: Value) -> Value {
    let mut payload = json!({
        "tool_name": "Bash",
        "tool_use_id": command,
        "tool_input": {"command": command},
    });
    for (key, value) in more.as_object().unwrap() {
        payload[key] = value.clone();
    }
    payload
}

/// A session's inbox. A connection that sends nothing is inkling asking
/// whether the session is still there.
fn listen(socket: &Path) -> Arc<Mutex<Vec<String>>> {
    let listener = UnixListener::bind(socket).unwrap();
    let heard = Arc::new(Mutex::new(Vec::new()));
    let hearing = heard.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                hearing.lock().unwrap().push(line);
            }
        }
    });
    heard
}

/// GitHub's GraphQL endpoint, where every pull request stands the same, or
/// every number is an issue.
pub struct GitHub {
    url: String,
    merged: Arc<AtomicBool>,
    issue: Arc<Mutex<Option<Value>>>,
    hangs: Arc<AtomicBool>,
    hanging: Arc<AtomicUsize>,
}

impl GitHub {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let github = Self {
            url: format!("http://{}/graphql", listener.local_addr().unwrap()),
            merged: Default::default(),
            issue: Default::default(),
            hangs: Default::default(),
            hanging: Default::default(),
        };
        let (merged, issue, hangs, hanging) = (
            github.merged.clone(),
            github.issue.clone(),
            github.hangs.clone(),
            github.hanging.clone(),
        );
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for mut stream in listener.incoming().flatten() {
                let query = request(&mut stream);
                if hangs.load(Ordering::SeqCst) {
                    held.push(stream);
                    hanging.store(held.len(), Ordering::SeqCst);
                    continue;
                }
                let item = issue
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| pull_request(merged.load(Ordering::SeqCst)));
                let body = answer(&query, &item).to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        github
    }

    /// Somebody else merges.
    pub fn merge(&self) {
        self.merged.store(true, Ordering::SeqCst);
    }

    /// Every number is an issue: open, or closed by `closed`, with a comment
    /// from each of `comments`.
    pub fn issue(&self, closed: Option<&str>, comments: &[&str]) {
        let user = |login: &str| json!({"__typename": "User", "login": login});
        let nodes: Vec<_> = comments
            .iter()
            .enumerate()
            .map(|(i, who)| {
                let at = format!("2026-12-16T12:00:{i:02}Z");
                json!({"id": format!("IC_{i}"), "createdAt": at, "author": user(who)})
            })
            .collect();
        *self.issue.lock().unwrap() = Some(json!({
            "issueState": if closed.is_some() { "CLOSED" } else { "OPEN" },
            "stateReason": closed.map(|_| "NOT_PLANNED"),
            "title": "an issue",
            "comments": {"totalCount": nodes.len(), "nodes": nodes},
            "closing": {"nodes": closed.map(|who| json!({"actor": user(who)})).into_iter().collect::<Vec<_>>()},
        }));
    }

    /// From now on, GitHub accepts a request and doesn't answer.
    pub fn hang(&self) {
        self.hangs.store(true, Ordering::SeqCst);
    }

    pub fn is_hanging(&self) -> bool {
        self.hanging.load(Ordering::SeqCst) > 0
    }
}

fn request(stream: &mut TcpStream) -> String {
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap_or(0) > 2 {
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap();
        }
        line.clear();
    }
    let mut body = vec![0; length];
    let _ = reader.read_exact(&mut body);
    String::from_utf8_lossy(&body).into_owned()
}

fn pull_request(merged: bool) -> Value {
    json!({
        "isDraft": false,
        "state": if merged { "MERGED" } else { "OPEN" },
        "mergedBy": merged.then(|| json!({"__typename": "User", "login": "teammate"})),
        "title": "a pull request",
    })
}

/// The query aliases each reference `r0`, `r1`, …
fn answer(query: &str, item: &Value) -> Value {
    let mut data = json!({"viewer": {"__typename": "User", "login": "me"}});
    for i in (0..).take_while(|i| query.contains(&format!("r{i}:"))) {
        data[format!("r{i}")] = json!({ "pullRequest": item });
    }
    json!({ "data": data })
}
