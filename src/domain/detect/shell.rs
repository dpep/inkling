//! Where a shell command line runs commands: enough of the shell's grammar to
//! tell `gh pr view <url>` run from the same words quoted as an argument.
//!
//! A command word is one in command position outside quotes: at the start,
//! after `;`, `&`, `|`, a newline, `(`, `$(` or a backtick, or after an
//! assignment or a reserved word like `then`. Also the string a shell runs
//! with `-c`, which is a command line of its own. Never a heredoc's body or a
//! comment. And the words of a simple command, read once for every caller.

/// Reserved words after which the next word is still a command.
const RESERVED: [&str; 10] = [
    "if", "then", "else", "elif", "while", "until", "do", "!", "{", "time",
];

/// Shells whose `-c` string is itself a command line.
const SHELLS: [&str; 4] = ["sh", "bash", "zsh", "dash"];

use std::borrow::Cow;
use std::cell::OnceCell;
use std::ops::Range;

/// How deep `bash -c "sh -c '…'"` is followed.
const MAX_DEPTH: usize = 4;

/// The text of each simple command in `line`, from its command word to where
/// it ends: a separator, a newline, a comment, the `)` or backtick closing
/// it, or the end of the `-c` string it is in. In order of where they start.
pub(super) fn commands(line: &str) -> Vec<Cow<'_, str>> {
    found(line)
        .into_iter()
        .map(|(range, text)| text.map_or(Cow::Borrowed(&line[range]), Cow::Owned))
        .collect()
}

fn found(line: &str) -> Found {
    let mut found = Vec::new();
    scan(line, 0, 0, &mut found);
    found.sort_by_key(|(range, _)| range.start);
    found
}

/// A command's words past the wrappers that run the rest as it is: `command`,
/// `exec`, `nohup`, `builtin`, `time`, `sudo`, `timeout <duration>` and `env
/// [NAME=value…]`, each past its own `-` options.
pub(crate) fn unwrapped(mut words: &[Word]) -> &[Word] {
    while let Some((first, mut rest)) = words.split_first() {
        let wrapper = first.literal().map(command_name);
        let takes_duration = match wrapper {
            Some("command" | "exec" | "nohup" | "builtin" | "time" | "sudo" | "env") => false,
            Some("timeout") => true,
            _ => break,
        };
        while let Some(word) = rest.first().and_then(Word::literal)
            && (word.starts_with('-') || wrapper == Some("env") && is_assignment(word))
        {
            // `command -v` and `-V` say what a name is; they run nothing.
            if wrapper == Some("command") && word.contains(['v', 'V']) {
                return &[];
            }
            rest = &rest[1..];
        }
        if takes_duration {
            rest = rest.get(1..).unwrap_or_default();
        }
        words = rest;
    }
    words
}

/// The name a command word runs, whatever directory it was named in.
pub(crate) fn command_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// Whether a command's text begins with a reserved word or an assignment,
/// which comes before the command word.
pub(super) fn leads(text: &str) -> bool {
    text.split_whitespace()
        .next()
        .is_some_and(|word| RESERVED.contains(&word) || is_assignment(word))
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
    word: Option<Begun>,
    shell: Shell,
    /// Where the command words of the simple command so far start.
    starts: Vec<usize>,
}

struct Begun {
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
            starts: Vec::new(),
        }
    }

    fn begin(&mut self, at: usize, offset: usize) {
        if self.word.is_none() {
            self.word = Some(Begun {
                start: at,
                command: self.expect,
            });
            if self.expect {
                self.starts.push(offset + at);
            }
        }
    }

    fn end(&mut self, line: &str, at: usize, offset: usize, depth: usize, found: &mut Found) {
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
                let at = offset + word.start + 1;
                match quoted && depth < MAX_DEPTH {
                    false => {}
                    true if text.starts_with('\'') => {
                        scan(&text[1..text.len() - 1], at, depth + 1, found)
                    }
                    // What the shell runs is the string with its quoting
                    // undone, so that is what is read.
                    true => {
                        let inner = unescaped(&text[1..text.len() - 1]);
                        let mut nested = Vec::new();
                        scan(&inner, 0, depth + 1, &mut nested);
                        found.extend(nested.into_iter().map(|(range, text)| {
                            let text = text.unwrap_or_else(|| inner[range.clone()].to_string());
                            (at + range.start..at + range.start, Some(text))
                        }));
                    }
                }
                Shell::No
            }
            _ => Shell::No,
        };
    }

    /// The simple command ends at `at`.
    fn separate(&mut self, at: usize, offset: usize, found: &mut Found) {
        self.expect = true;
        self.shell = Shell::No;
        found.extend(
            self.starts
                .drain(..)
                .map(|start| (start..offset + at, None)),
        );
    }
}

/// Where each simple command starts and ends in the line scanned, or for one
/// in a double-quoted `-c` string, where it starts and its unquoted text.
type Found = Vec<(Range<usize>, Option<String>)>;

/// A double-quoted string's text as the shell reads it: a backslash before
/// `$`, `` ` ``, `"`, `\` or a newline is dropped, with the newline.
fn unescaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (c, chars.clone().next()) {
            ('\\', Some('\n')) => {
                chars.next();
            }
            ('\\', Some(next @ ('$' | '`' | '"' | '\\'))) => {
                out.push(next);
                chars.next();
            }
            (c, _) => out.push(c),
        }
    }
    out
}

fn scan(line: &str, offset: usize, depth: usize, found: &mut Found) {
    let b = line.as_bytes();
    let mut stack = vec![Frame::Code(Code::new(None))];
    let parens = OnceCell::new();
    // Each pending heredoc's delimiter, and whether it was `<<-`.
    let mut heredocs: Vec<(&str, bool)> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'$'
            && let Some(end) = arithmetic(line, i, &parens)
        {
            if let Some(Frame::Code(code)) = stack.last_mut() {
                code.begin(i, offset);
            }
            i = end + 1;
            continue;
        }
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
                b' ' | b'\t' | b'\r' => code.end(line, i, offset, depth, found),
                b'\n' => {
                    code.end(line, i, offset, depth, found);
                    code.separate(i, offset, found);
                    if !heredocs.is_empty() {
                        i = past_heredocs(line, i + 1, &mut heredocs);
                        continue;
                    }
                }
                // `>|`, `2>&1`, `<&3` and `&>` redirect; they don't separate.
                b'|' | b'&' if i > 0 && b[i - 1] == b'>' => code.end(line, i, offset, depth, found),
                b'&' if i > 0 && b[i - 1] == b'<' || b.get(i + 1) == Some(&b'>') => {
                    code.end(line, i, offset, depth, found)
                }
                b';' | b'|' | b'&' => {
                    code.end(line, i, offset, depth, found);
                    code.separate(i, offset, found);
                }
                // A here-string: its word is an argument, not a delimiter.
                b'<' if line[i..].starts_with("<<<") => {
                    code.end(line, i, offset, depth, found);
                    i += 2;
                }
                b'<' if b.get(i + 1) == Some(&b'<') => {
                    code.end(line, i, offset, depth, found);
                    let (delimiter, after) = heredoc(line, i + 2);
                    if !delimiter.is_empty() {
                        heredocs.push((delimiter, line[i + 2..].starts_with('-')));
                    }
                    i = after;
                    continue;
                }
                b'<' | b'>' => code.end(line, i, offset, depth, found),
                // `f()`: a function, whose body's first word is a command.
                b'(' if code.word.is_some() && b[i - 1] != b'$' && b.get(i + 1) == Some(&b')') => {
                    code.end(line, i, offset, depth, found);
                    code.expect = true;
                    i += 1;
                }
                b'(' => push = Some(Frame::Code(Code::new(Some(b')')))),
                // ANSI-C quoting, where `\'` doesn't close it.
                b'$' if b.get(i + 1) == Some(&b'\'') => {
                    code.begin(i, offset);
                    match ansi_c(b, i + 2) {
                        Some(close) => i = close,
                        None => break,
                    }
                }
                b')' | b'`' if code.closer == Some(c) => {
                    code.end(line, i, offset, depth, found);
                    code.separate(i, offset, found);
                    pop = true;
                }
                // A `case` pattern's close: a command follows.
                b')' => {
                    code.end(line, i, offset, depth, found);
                    code.separate(i, offset, found);
                }
                b'`' => {
                    code.begin(i, offset);
                    push = Some(Frame::Code(Code::new(Some(b'`'))));
                }
                b'\'' => {
                    code.begin(i, offset);
                    match line[i + 1..].find('\'') {
                        Some(close) => i += close + 1,
                        None => break,
                    }
                }
                b'"' => {
                    code.begin(i, offset);
                    push = Some(Frame::Double);
                }
                b'\\' if b.get(i + 1) == Some(&b'\n') => i += 1,
                b'\\' => {
                    code.begin(i, offset);
                    i += 1;
                }
                b'#' if code.word.is_none() => {
                    code.separate(i, offset, found);
                    i = line[i..].find('\n').map_or(b.len(), |n| i + n);
                    continue;
                }
                _ => code.begin(i, offset),
            },
        }
        if pop {
            stack.pop();
        }
        stack.extend(push);
        i += 1;
    }
    if let Some(Frame::Code(code)) = stack.last_mut() {
        code.end(line, line.len(), offset, depth, found);
    }
    // Whatever is still open ends with the line.
    for frame in &mut stack {
        if let Frame::Code(code) = frame {
            code.separate(line.len(), offset, found);
        }
    }
}

/// Where the `))` closing the `$((` at `at` ends: arithmetic, whose `<<` is
/// a shift and not a heredoc. `None` when its parentheses close one at a
/// time, as `$((cd r && x) 2>&1)` does: a command substitution of a subshell.
/// `parens` is where each `(` in `line` closes, found once for the line.
fn arithmetic(line: &str, at: usize, parens: &OnceCell<Vec<usize>>) -> Option<usize> {
    if !line[at..].starts_with("$((") {
        return None;
    }
    let close = parens.get_or_init(|| closes(line.as_bytes()))[at + 2];
    (close != usize::MAX && line.as_bytes().get(close + 1) == Some(&b')')).then(|| close + 1)
}

/// Where the `)` closing each `(` in `b` is; `usize::MAX` for one never closed.
fn closes(b: &[u8]) -> Vec<usize> {
    let mut closes = vec![usize::MAX; b.len()];
    let mut open = Vec::new();
    for (i, c) in b.iter().enumerate() {
        match c {
            b'(' => open.push(i),
            b')' => {
                if let Some(at) = open.pop() {
                    closes[at] = i;
                }
            }
            _ => {}
        }
    }
    closes
}

/// Where the `'` closing a `$'…'` string whose text starts at `from` is.
fn ansi_c(b: &[u8], mut from: usize) -> Option<usize> {
    while from < b.len() {
        match b[from] {
            b'\\' => from += 2,
            b'\'' => return Some(from),
            _ => from += 1,
        }
    }
    None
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
fn past_heredocs(line: &str, mut at: usize, pending: &mut Vec<(&str, bool)>) -> usize {
    for (delimiter, dash) in pending.drain(..) {
        loop {
            if at >= line.len() {
                return line.len();
            }
            let end = line[at..].find('\n').map_or(line.len(), |n| at + n + 1);
            let text = line[at..end].trim_end_matches(['\n', '\r']);
            // Only `<<-` lets the delimiter be indented, and only by tabs.
            let found = match dash {
                true => text.trim_start_matches('\t'),
                false => text,
            } == delimiter;
            at = end;
            if found {
                break;
            }
        }
    }
    at
}

/// A shell word as the command would see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Word {
    Literal(String),
    /// One whose value only the shell knows: a variable, a command
    /// substitution, a backtick.
    Opaque,
}

impl Word {
    /// The word's text, unless only the shell knows it.
    pub(crate) fn literal(&self) -> Option<&str> {
        match self {
            Word::Literal(text) => Some(text),
            Word::Opaque => None,
        }
    }
}

/// The words of one simple command, up to the end of its shell segment, less
/// its redirections and their targets. Not a shell: enough quoting to read a body back, and the one
/// heredoc form agents write bodies with — `--body "$(cat <<'EOF'` … `EOF` …
/// `)"`. `None` for a quote never closed, whose words can't be told apart.
pub(crate) fn words(command: &str) -> Option<Vec<Word>> {
    let chars: Vec<char> = command.chars().collect();
    let mut out = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut opaque = false;
    // The next word is a redirection's target.
    let mut target = false;
    let mut i = 0;
    let finish = |out: &mut Vec<Word>,
                  word: &mut String,
                  started: &mut bool,
                  opaque: &mut bool,
                  target: &mut bool| {
        if *started && !std::mem::take(target) {
            out.push(match *opaque {
                true => Word::Opaque,
                false => Word::Literal(std::mem::take(word)),
            });
        }
        word.clear();
        *started = false;
        *opaque = false;
    };
    while i < chars.len() {
        let c = chars[i];
        match c {
            '<' | '>' | '&' if c != '&' || chars.get(i + 1) == Some(&'>') => {
                // `2>&1`: the digits were a file descriptor, not a word.
                if !opaque && word.chars().all(|c| c.is_ascii_digit()) {
                    started = false;
                }
                finish(&mut out, &mut word, &mut started, &mut opaque, &mut target);
                i = redirection(&chars, i);
                target = true;
                continue;
            }
            '\n' | ';' | '|' | '&' => break,
            ' ' | '\t' | '\r' => {
                finish(&mut out, &mut word, &mut started, &mut opaque, &mut target)
            }
            // A line continued: no character, and no word.
            '\\' if chars.get(i + 1) == Some(&'\n') => i += 1,
            '\\' => {
                started = true;
                i += 1;
                if let Some(&next) = chars.get(i) {
                    word.push(next);
                }
            }
            '\'' => {
                started = true;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    word.push(chars[i]);
                    i += 1;
                }
                if i == chars.len() {
                    return None;
                }
            }
            '"' => {
                started = true;
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    match chars[i] {
                        '\\' if matches!(chars.get(i + 1), Some('"' | '\\' | '$' | '`')) => {
                            word.push(chars[i + 1]);
                            i += 1;
                        }
                        '\\' if chars.get(i + 1) == Some(&'\n') => i += 1,
                        '$' if chars.get(i + 1) == Some(&'(') => match cat_heredoc(&chars, i) {
                            Some((body, end)) => {
                                word.push_str(&body);
                                i = end;
                            }
                            None => {
                                opaque = true;
                                i = closing(&chars, i + 1);
                            }
                        },
                        '$' if chars
                            .get(i + 1)
                            .is_some_and(|n| n.is_alphanumeric() || "_{".contains(*n)) =>
                        {
                            opaque = true;
                        }
                        '`' => opaque = true,
                        other => word.push(other),
                    }
                    i += 1;
                }
                if i >= chars.len() {
                    return None;
                }
            }
            '$' if chars.get(i + 1) == Some(&'(') => {
                started = true;
                match cat_heredoc(&chars, i) {
                    Some((body, end)) => {
                        word.push_str(&body);
                        i = end;
                    }
                    None => {
                        opaque = true;
                        i = closing(&chars, i + 1);
                    }
                }
            }
            '$' if chars.get(i + 1) == Some(&'\'') => {
                started = true;
                i += 2;
                while i < chars.len() && chars[i] != '\'' {
                    match (chars[i], chars.get(i + 1)) {
                        ('\\', Some('n')) => word.push('\n'),
                        ('\\', Some('t')) => word.push('\t'),
                        ('\\', Some(&next)) => word.push(next),
                        (other, _) => {
                            word.push(other);
                            i += 1;
                            continue;
                        }
                    }
                    i += 2;
                }
                if i >= chars.len() {
                    return None;
                }
            }
            '$' | '`' => {
                started = true;
                opaque = true;
            }
            other => {
                started = true;
                word.push(other);
            }
        }
        i += 1;
    }
    finish(&mut out, &mut word, &mut started, &mut opaque, &mut target);
    Some(out)
}

/// Where a redirection operator starting at `at` ends: `>`, `>>`, `<`, `<<`,
/// `<<<`, `<>`, `>|`, `&>`, `&>>`, `>&` and `<&`. Its target is the next word.
fn redirection(chars: &[char], mut at: usize) -> usize {
    if chars[at] == '&' {
        at += 1;
    }
    at += chars[at..]
        .iter()
        .take_while(|c| matches!(c, '<' | '>'))
        .count();
    if chars.get(at) == Some(&'|') && chars[at - 1] == '>' || chars.get(at) == Some(&'&') {
        at += 1;
    }
    at
}

/// `$(cat <<'EOF'` at `at`: the heredoc's body, and where its `)` is. `None`
/// for any other substitution.
fn cat_heredoc(chars: &[char], at: usize) -> Option<(String, usize)> {
    // Ruled out before copying the rest of the line, which at every `$(`
    // would make a line of them quadratic.
    let blank = |mut i: usize| {
        while chars.get(i).is_some_and(|c| c.is_whitespace()) {
            i += 1;
        }
        i
    };
    let cat = blank(at + 2);
    let arrows = blank(cat + 3);
    if !chars[cat..].starts_with(&['c', 'a', 't']) || !chars[arrows..].starts_with(&['<', '<']) {
        return None;
    }
    // Its delimiter is a word alone on the rest of its line.
    let mut word = arrows + 2;
    while chars.get(word) == Some(&'-') {
        word += 1;
    }
    let word = blank(word);
    let after = word
        + chars[word..]
            .iter()
            .take_while(|c| !c.is_whitespace())
            .count();
    let mut tail = chars[after..]
        .iter()
        .filter(|c| !c.is_whitespace() || **c == '\n');
    if after == word || tail.next() != Some(&'\n') {
        return None;
    }
    let rest: String = chars[at..].iter().collect();
    let inner = rest.strip_prefix("$(")?.trim_start();
    let inner = inner.strip_prefix("cat")?.trim_start();
    let inner = inner
        .strip_prefix("<<")?
        .trim_start_matches('-')
        .trim_start();
    let (first, body) = inner.split_once('\n')?;
    let delimiter = first.trim().trim_matches(|c| c == '\'' || c == '"');
    if delimiter.is_empty() || delimiter.contains(char::is_whitespace) {
        return None;
    }
    let mut text = Vec::new();
    let mut consumed = rest.len() - body.len();
    for line in body.split_inclusive('\n') {
        consumed += line.len();
        if line.trim() == delimiter {
            let after: String = rest[consumed..].chars().collect();
            let close = after.find(')')?;
            let end = at + rest[..consumed].chars().count() + after[..close].chars().count();
            return Some((text.join("").trim_end().to_string(), end));
        }
        text.push(line);
    }
    None
}

/// Where the `)` that closes the `(` at `open` is, or the end.
fn closing(chars: &[char], open: usize) -> usize {
    let mut depth = 0;
    for (i, c) in chars.iter().enumerate().skip(open) {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
    }
    chars.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command_starts(line: &str) -> Vec<usize> {
        found(line)
            .into_iter()
            .map(|(range, _)| range.start)
            .collect()
    }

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
            ("a && \\\n b", vec!["a", "b"]),
            ("a $'b\\'c' && d", vec!["a", "d"]),
            ("a $((1<<2))\nb", vec!["a", "b"]),
            ("a \"$((1<<2))\"\nb", vec!["a", "b"]),
            ("f() { a; }; f", vec!["f()", "{", "a", "}", "f"]),
        ] {
            assert_eq!(words_run(line), expected, "{line}");
        }
    }

    #[test]
    fn a_command_ends_where_the_shell_ends_it() {
        for (line, expected) in [
            ("(cd r && git push)", vec!["cd r", "git push"]),
            ("out=$(git push)", vec!["out=$(git push)", "git push"]),
            ("x=`git push`", vec!["x=`git push`", "git push"]),
            (
                "bash -lc 'cd r && git push'",
                vec!["bash -lc 'cd r && git push'", "cd r", "git push"],
            ),
            ("git push # it's", vec!["git push"]),
            ("git \\\n push", vec!["git \\\n push"]),
            ("a 2>&1 | b", vec!["a 2>&1", "b"]),
            ("cat <<EOF\nx\nEOF\nc", vec!["cat <<EOF", "c"]),
            ("a \"$(b", vec!["a \"$(b", "b"]),
            (
                r#"bash -c "a \"b; c\" && d""#,
                vec![r#"bash -c "a \"b; c\" && d""#, r#"a "b; c""#, "d"],
            ),
            (
                r#"bash -c "sh -c 'a \"b\"'""#,
                vec![
                    r#"bash -c "sh -c 'a \"b\"'""#,
                    r#"sh -c 'a "b"'"#,
                    r#"a "b""#,
                ],
            ),
        ] {
            let commands = commands(line);
            let found: Vec<&str> = commands.iter().map(|text| text.trim()).collect();
            assert_eq!(found, expected, "{line}");
        }
    }

    #[test]
    fn words_are_read_as_the_command_sees_them() {
        let lit = |text: &str| Word::Literal(text.into());
        for (segment, expected) in [
            (
                r#"a "b \"c\"" 'd e'"#,
                Some(vec![lit("a"), lit("b \"c\""), lit("d e")]),
            ),
            (
                "a $X \"$(b)\" `c`",
                Some(vec![lit("a"), Word::Opaque, Word::Opaque, Word::Opaque]),
            ),
            ("a 2>&1 b", Some(vec![lit("a"), lit("b")])),
            ("a >out b", Some(vec![lit("a"), lit("b")])),
            (
                "a &>> \"$f\" b <<<'c d' e >|f 3<&- g",
                Some(vec![lit("a"), lit("b"), lit("e"), lit("g")]),
            ),
            ("a2>x b", Some(vec![lit("a2"), lit("b")])),
            ("a \\\n  b", Some(vec![lit("a"), lit("b")])),
            ("a $'b\\'c\\n'", Some(vec![lit("a"), lit("b'c\n")])),
            ("a $'b", None),
            ("a 'b", None),
            ("a \"b", None),
        ] {
            assert_eq!(words(segment), expected, "{segment}");
        }
    }

    #[test]
    fn a_wrapper_runs_the_command_after_it() {
        for (line, expected) in [
            ("nohup time git push", "git"),
            ("command -p git push", "git"),
            ("timeout 2m git push", "git"),
            ("timeout --foreground 60 git push", "git"),
            ("/usr/bin/env -i A=1 B=2 git push", "git"),
            ("sudo exec git push", "git"),
            // Not a wrapper that runs its words as they are.
            ("xargs git push", "xargs"),
            // An option's value is read as the duration: no match, never a
            // wrong one.
            ("timeout -s KILL 60 git push", "60"),
        ] {
            let words = words(line).unwrap();
            let first = unwrapped(&words).first().and_then(Word::literal);
            assert_eq!(first, Some(expected), "{line}");
        }
    }

    #[test]
    fn nesting_ten_thousand_deep_is_scanned_without_recursion() {
        let line = format!("{}a{}", "$(".repeat(10_000), ")".repeat(10_000));
        assert_eq!(command_starts(&line).last(), Some(&20_000));
        let shells = "bash -c '".repeat(10_000);
        assert!(command_starts(&shells).len() <= MAX_DEPTH + 2);
    }

    #[test]
    fn a_line_of_substitutions_is_read_in_linear_time() {
        // Generous even for a debug build; quadratic took seconds in release.
        for unit in ["$(a) ", "\"$(a)\" ", "$(cat x) "] {
            let line = unit.repeat(40_000 / unit.len());
            let start = std::time::Instant::now();
            words(&line);
            let took = start.elapsed();
            assert!(took.as_millis() < 500, "{unit:?}: {took:?}");
        }
        let line = "$((".repeat(13_000);
        let start = std::time::Instant::now();
        commands(&line);
        let took = start.elapsed();
        assert!(took.as_millis() < 500, "$((: {took:?}");
    }
}
