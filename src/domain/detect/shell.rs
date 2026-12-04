//! Where a shell command line runs commands: enough of the shell's grammar to
//! tell `gh pr view <url>` run from the same words quoted as an argument.
//!
//! A command word is one in command position outside quotes: at the start,
//! after `;`, `&`, `|`, a newline, `(`, `$(` or a backtick, or after an
//! assignment or a reserved word like `then`. Also the string a shell runs
//! with `-c`, which is a command line of its own. Never a heredoc's body or a
//! comment. Commands run through a wrapper (`xargs`, `timeout`, `env`) don't
//! count; they never did.

/// Reserved words after which the next word is still a command.
const RESERVED: [&str; 10] = [
    "if", "then", "else", "elif", "while", "until", "do", "!", "{", "time",
];

/// Shells whose `-c` string is itself a command line.
const SHELLS: [&str; 4] = ["sh", "bash", "zsh", "dash"];

/// How deep `bash -c "sh -c '…'"` is followed.
const MAX_DEPTH: usize = 4;

/// Byte offsets in `line` where a command word starts.
pub(super) fn command_starts(line: &str) -> Vec<usize> {
    let mut starts = Vec::new();
    scan(line, 0, 0, &mut starts);
    starts
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !name.starts_with(|c: char| c.is_ascii_digit())
    })
}

enum Frame {
    Code(Code),
    Double,
}

/// Commands, at the top or inside `(…)`, `$(…)` or backticks.
struct Code {
    /// What closes it: `)` or a backtick; `None` at the top.
    closer: Option<u8>,
    /// Whether the next word is in command position.
    expect: bool,
    word: Option<Word>,
    shell: Shell,
}

struct Word {
    start: usize,
    command: bool,
}

/// How far through `bash -c '…'` the current simple command is.
#[derive(Clone, Copy, PartialEq)]
enum Shell {
    No,
    Named,
    DashC,
}

impl Code {
    fn new(closer: Option<u8>) -> Self {
        Self {
            closer,
            expect: true,
            word: None,
            shell: Shell::No,
        }
    }

    fn begin(&mut self, at: usize, offset: usize, starts: &mut Vec<usize>) {
        if self.word.is_none() {
            self.word = Some(Word {
                start: at,
                command: self.expect,
            });
            if self.expect {
                starts.push(offset + at);
            }
        }
    }

    fn end(&mut self, line: &str, at: usize, offset: usize, depth: usize, starts: &mut Vec<usize>) {
        let Some(word) = self.word.take() else {
            return;
        };
        let text = &line[word.start..at];
        if word.command {
            if is_assignment(text) || RESERVED.contains(&text) {
                return;
            }
            self.expect = false;
            let name = text.rsplit('/').next().unwrap_or(text);
            self.shell = match SHELLS.contains(&name) {
                true => Shell::Named,
                false => Shell::No,
            };
            return;
        }
        self.shell = match self.shell {
            Shell::Named
                if text.starts_with('-') && !text.starts_with("--") && text.contains('c') =>
            {
                Shell::DashC
            }
            Shell::Named if text.starts_with('-') => Shell::Named,
            Shell::DashC => {
                let quoted = text.len() >= 2
                    && (text.starts_with('\'') && text.ends_with('\'')
                        || text.starts_with('"') && text.ends_with('"'));
                if quoted && depth < MAX_DEPTH {
                    let inner = &text[1..text.len() - 1];
                    scan(inner, offset + word.start + 1, depth + 1, starts);
                }
                Shell::No
            }
            _ => Shell::No,
        };
    }

    fn separate(&mut self) {
        self.expect = true;
        self.shell = Shell::No;
    }
}

fn scan(line: &str, offset: usize, depth: usize, starts: &mut Vec<usize>) {
    let b = line.as_bytes();
    let mut stack = vec![Frame::Code(Code::new(None))];
    let mut heredocs: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let mut push = None;
        let mut pop = false;
        match stack.last_mut() {
            None => break,
            Some(Frame::Double) => match c {
                b'"' => pop = true,
                b'\\' => i += 1,
                b'$' if b.get(i + 1) == Some(&b'(') => {
                    i += 1;
                    push = Some(Frame::Code(Code::new(Some(b')'))));
                }
                b'`' => push = Some(Frame::Code(Code::new(Some(b'`')))),
                _ => {}
            },
            Some(Frame::Code(code)) => match c {
                b' ' | b'\t' => code.end(line, i, offset, depth, starts),
                b'\n' => {
                    code.end(line, i, offset, depth, starts);
                    code.separate();
                    if !heredocs.is_empty() {
                        i = past_heredocs(line, i + 1, &mut heredocs);
                        continue;
                    }
                }
                b';' | b'|' => {
                    code.end(line, i, offset, depth, starts);
                    code.separate();
                }
                b'&' => {
                    code.end(line, i, offset, depth, starts);
                    // `2>&1` and `>&2` redirect; they don't separate.
                    if i == 0 || !matches!(b[i - 1], b'<' | b'>') {
                        code.separate();
                    }
                }
                b'<' if b.get(i + 1) == Some(&b'<') && b.get(i + 2) != Some(&b'<') => {
                    code.end(line, i, offset, depth, starts);
                    let (delimiter, after) = heredoc(line, i + 2);
                    if !delimiter.is_empty() {
                        heredocs.push(delimiter);
                    }
                    i = after;
                    continue;
                }
                b'<' | b'>' => code.end(line, i, offset, depth, starts),
                b'(' => push = Some(Frame::Code(Code::new(Some(b')')))),
                b')' | b'`' if code.closer == Some(c) => {
                    code.end(line, i, offset, depth, starts);
                    pop = true;
                }
                // A `case` pattern's close: a command follows.
                b')' => {
                    code.end(line, i, offset, depth, starts);
                    code.separate();
                }
                b'`' => {
                    code.begin(i, offset, starts);
                    push = Some(Frame::Code(Code::new(Some(b'`'))));
                }
                b'\'' => {
                    code.begin(i, offset, starts);
                    match line[i + 1..].find('\'') {
                        Some(close) => i += close + 1,
                        None => break,
                    }
                }
                b'"' => {
                    code.begin(i, offset, starts);
                    push = Some(Frame::Double);
                }
                b'\\' => {
                    code.begin(i, offset, starts);
                    i += 1;
                }
                b'#' if code.word.is_none() => {
                    i = line[i..].find('\n').map_or(b.len(), |n| i + n);
                    continue;
                }
                _ => code.begin(i, offset, starts),
            },
        }
        if pop {
            stack.pop();
        }
        stack.extend(push);
        i += 1;
    }
    if let Some(Frame::Code(code)) = stack.last_mut() {
        code.end(line, line.len(), offset, depth, starts);
    }
}

/// The delimiter of the heredoc whose `<<` ends just before `at`, and where
/// the rest of its line resumes.
fn heredoc(line: &str, at: usize) -> (&str, usize) {
    let rest = &line[at..];
    let rest = rest.strip_prefix('-').unwrap_or(rest);
    let skipped = rest.len() - rest.trim_start_matches([' ', '\t']).len();
    let start = line.len() - rest.len() + skipped;
    let len = line[start..]
        .find(|c: char| c.is_whitespace() || ";|&<>()".contains(c))
        .unwrap_or(line.len() - start);
    let word = line[start..start + len].trim_matches(['\'', '"', '\\']);
    (word, start + len)
}

/// Where the line after the last pending heredoc's delimiter starts.
fn past_heredocs(line: &str, mut at: usize, pending: &mut Vec<&str>) -> usize {
    for delimiter in pending.drain(..) {
        loop {
            if at >= line.len() {
                return line.len();
            }
            let end = line[at..].find('\n').map_or(line.len(), |n| at + n + 1);
            let found = line[at..end].trim() == delimiter;
            at = end;
            if found {
                break;
            }
        }
    }
    at
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words_run(line: &str) -> Vec<&str> {
        command_starts(line)
            .into_iter()
            .map(|at| {
                line[at..]
                    .split([' ', ';', '\n', '\''])
                    .next()
                    .unwrap_or("")
            })
            .collect()
    }

    #[test]
    fn command_words_are_told_from_arguments() {
        for (line, expected) in [
            ("a b; c d", vec!["a", "c"]),
            ("X=1 a 'b; c' && d", vec!["X=1", "a", "d"]),
            ("a \"$(b c)\" `d`", vec!["a", "b", "d`"]),
            ("a 2>&1 | b", vec!["a", "b"]),
            ("if a; then b; fi", vec!["if", "a", "then", "b", "fi"]),
            ("cat <<EOF\na; b\nEOF\nc", vec!["cat", "c"]),
            ("a # b; c\nd", vec!["a", "d"]),
            ("bash -c 'a; b' c", vec!["bash", "a", "b"]),
            ("a 'unclosed; b", vec!["a"]),
        ] {
            assert_eq!(words_run(line), expected, "{line}");
        }
    }

    #[test]
    fn nesting_ten_thousand_deep_is_scanned_without_recursion() {
        let line = format!("{}a{}", "$(".repeat(10_000), ")".repeat(10_000));
        assert_eq!(command_starts(&line).last(), Some(&20_000));
        let shells = "bash -c '".repeat(10_000);
        assert!(command_starts(&shells).len() <= MAX_DEPTH + 2);
    }
}
