// SPDX-License-Identifier: GPL-3.0-or-later
//! PreToolUse hook: stop sudo / sudoedit / pkexec / doas / run0 / su called directly in a Bash command; point to
//! rootwhy. The command is split like the shell does it: quotes, backslashes and comments, command substitutions (also
//! inside double quotes), redirections, heredocs. Strings that a shell will run (`bash -c`, `eval`, a heredoc fed to
//! `sh`…) are checked too, and launchers such as `xargs sudo` count. When the command cannot be parsed and mentions
//! one of the names, it is blocked. A guardrail for the agent — the real protection is the password, which only the
//! user types.

use std::collections::{BTreeSet, VecDeque};
use std::io::Read;

const BLOCKED: [&str; 6] = ["sudo", "sudoedit", "pkexec", "doas", "run0", "su"];
/// Words in front of a command that take no options of their own.
const PREFIXES: [&str; 12] = ["nohup", "builtin", "coproc", "!", "{", "if", "then", "else", "elif", "while", "until", "do"];
const LAUNCHERS: [&str; 18] = [
    "xargs",
    "timeout",
    "stdbuf",
    "ionice",
    "setsid",
    "chrt",
    "taskset",
    "flock",
    "watch",
    "unbuffer",
    "systemd-run",
    "systemd-inhibit",
    "dbus-run-session",
    "strace",
    "ltrace",
    "script",
    "find",
    "parallel",
];
/// Launchers that hand an argument to `sh -c`.
const STRING_LAUNCHERS: [&str; 4] = ["watch", "script", "flock", "parallel"];
/// Programs that only read or print their arguments: after `xargs grep` or `timeout 5 rg` a name is just a word.
const READERS: [&str; 12] = ["grep", "egrep", "fgrep", "zgrep", "rg", "echo", "printf", "ls", "cat", "man", "which", "wc"];
const SHELLS: [&str; 8] = ["bash", "sh", "zsh", "dash", "ksh", "mksh", "ash", "fish"];
/// `bash -c "bash -c …"` is followed this deep; anything deeper that mentions a blocked name is blocked.
const MAX_DEPTH: usize = 3;
/// Stands for the output of a command substitution inside a word.
const SUBSTITUTED: char = '\u{e000}';
/// Stands for the command in front of the elements of an array assignment (no program has a space as its name).
const ARRAY: &str = " ";

/// An assignment such as FOO=1, FOO+=1 or FOO[0]=1 in front of a command.
fn is_assignment(w: &str) -> bool {
    let Some((name, _)) = w.split_once('=') else { return false };
    let name = name.strip_suffix('+').unwrap_or(name);
    let name = if name.ends_with(']') { name.split('[').next().unwrap_or("") } else { name };
    !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_')
}

fn basename(w: &str) -> &str {
    w.rsplit('/').next().unwrap_or("")
}

/// The text cannot be split into words (unbalanced quote or parenthesis, trailing backslash, unfinished heredoc).
#[derive(Debug, PartialEq, Eq)]
struct ParseError;

/// One simple command: its words without redirections, and the here-strings it reads.
#[derive(Debug, Default)]
struct Segment {
    words: Vec<String>,
    here_strings: Vec<String>,
}

#[derive(Debug, Default)]
struct Parsed {
    segments: Vec<Segment>,
    /// texts the shell runs as commands: backtick substitutions, heredocs fed to a shell
    scripts: Vec<String>,
    /// heredoc bodies in which the shell expands substitutions
    expanded: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Frame {
    Top,
    /// a heredoc body: like double quotes, but `"` means nothing
    Body,
    Substitution,
    DoubleQuote,
    /// `${…}` outside double quotes
    Brace,
}

#[derive(Default, PartialEq, Eq)]
enum Next {
    #[default]
    Argument,
    RedirectTarget,
    HereString,
}

struct Heredoc {
    delimiter: String,
    strip_tabs: bool,
    quoted: bool,
    to_shell: bool,
}

/// State of one command list (the whole text, or the inside of one substitution).
#[derive(Default)]
struct List {
    word: String,
    started: bool,
    segment: Segment,
    next: Next,
    parens: usize,
    /// inside `((…))` since this many parentheses: `<<` is a shift there
    arithmetic: Option<usize>,
    cases: usize,
    line_start: usize,
    heredocs: VecDeque<Heredoc>,
}

impl List {
    fn push(&mut self, c: char) {
        self.word.push(c);
        self.started = true;
    }

    fn end_word(&mut self) {
        if !std::mem::take(&mut self.started) {
            return;
        }
        let w = std::mem::take(&mut self.word);
        match std::mem::take(&mut self.next) {
            Next::RedirectTarget => {}
            Next::HereString => self.segment.here_strings.push(w),
            Next::Argument => {
                if self.segment.words.last().is_none_or(|l| PREFIXES.contains(&l.as_str())) {
                    match w.as_str() {
                        "case" => self.cases += 1,
                        "esac" => self.cases = self.cases.saturating_sub(1),
                        _ => {}
                    }
                }
                self.segment.words.push(w);
            }
        }
    }

    fn end_segment(&mut self, out: &mut Parsed) {
        self.end_word();
        self.next = Next::Argument;
        let segment = std::mem::take(&mut self.segment);
        if !segment.words.is_empty() {
            out.segments.push(segment);
        }
    }

    /// `2>` or `{fd}>`: the word in front of a redirection is its descriptor, not an argument.
    fn begin_redirect(&mut self, next: Next) {
        let w = &self.word;
        let named = w.len() > 2
            && w.starts_with('{')
            && w.ends_with('}')
            && w[1..w.len() - 1].chars().all(|c| c.is_alphanumeric() || c == '_');
        if self.started && self.next == Next::Argument && (named || (!w.is_empty() && w.chars().all(|c| c.is_ascii_digit()))) {
            self.word.clear();
            self.started = false;
        }
        self.end_word();
        self.next = next;
    }

    /// Heredocs opened on this line go to a shell when any command of the line is one (`cat <<E | sh`).
    fn mark_heredocs(&mut self, out: &Parsed) {
        if !self.heredocs.is_empty() && out.segments[self.line_start..].iter().any(runs_shell) {
            self.heredocs.iter_mut().for_each(|h| h.to_shell = true);
        }
    }
}

fn runs_shell(s: &Segment) -> bool {
    let words = &s.words[skip_prefixes(&s.words).0..];
    let Some(name) = words.first().map(|w| basename(w)) else { return false };
    SHELLS.contains(&name) || (LAUNCHERS.contains(&name) && words.iter().any(|w| SHELLS.contains(&basename(w))))
}

/// The word after `<<`: (delimiter, any part quoted). None = no delimiter there.
fn heredoc_delimiter(c: &[char], pos: &mut usize) -> Result<Option<(String, bool)>, ParseError> {
    while matches!(c.get(*pos), Some(' ' | '\t')) {
        *pos += 1;
    }
    let (mut word, mut quoted) = (String::new(), false);
    while let Some(&ch) = c.get(*pos) {
        match ch {
            '\'' | '"' => {
                quoted = true;
                let len = c[*pos + 1..].iter().position(|x| *x == ch).ok_or(ParseError)?;
                word.extend(&c[*pos + 1..*pos + 1 + len]);
                *pos += len + 2;
                continue;
            }
            '\\' => {
                quoted = true;
                *pos += 1;
                word.push(*c.get(*pos).ok_or(ParseError)?);
            }
            _ if ch.is_whitespace() || ";&|()<>".contains(ch) => break,
            _ => word.push(ch),
        }
        *pos += 1;
    }
    Ok((quoted || !word.is_empty()).then_some((word, quoted)))
}

/// The bodies of the heredocs opened on the line that just ended.
fn read_heredocs(c: &[char], pos: &mut usize, heredocs: &mut VecDeque<Heredoc>, out: &mut Parsed) -> Result<(), ParseError> {
    while let Some(h) = heredocs.pop_front() {
        let mut body = String::new();
        loop {
            if *pos >= c.len() {
                return Err(ParseError);
            }
            let len = c[*pos..].iter().position(|x| *x == '\n').unwrap_or(c.len() - *pos);
            let line: String = c[*pos..*pos + len].iter().collect();
            *pos = (*pos + len + 1).min(c.len());
            let line = if h.strip_tabs { line.trim_start_matches('\t') } else { &line };
            if line == h.delimiter {
                break;
            }
            body.push_str(line);
            body.push('\n');
        }
        if !h.quoted {
            out.expanded.push(body.clone());
        }
        if h.to_shell {
            out.scripts.push(body);
        }
    }
    Ok(())
}

/// The inside of `$'…'`; `pos` is after the opening quote.
fn ansi_c_string(c: &[char], pos: &mut usize) -> Result<String, ParseError> {
    let mut out = String::new();
    loop {
        let ch = *c.get(*pos).ok_or(ParseError)?;
        *pos += 1;
        if ch == '\'' {
            return Ok(out);
        }
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let e = *c.get(*pos).ok_or(ParseError)?;
        *pos += 1;
        let (radix, max) = match e {
            'x' => (16, 2),
            'u' => (16, 4),
            'U' => (16, 8),
            '0'..='7' => {
                *pos -= 1;
                (8, 3)
            }
            'n' | 'r' | 't' | 'a' | 'b' | 'e' | 'E' | 'f' | 'v' => {
                out.push(if e == 'n' { '\n' } else { ' ' });
                continue;
            }
            _ => {
                out.push(e);
                continue;
            }
        };
        let mut value = 0;
        for _ in 0..max {
            let Some(d) = c.get(*pos).and_then(|x| x.to_digit(radix)) else { break };
            value = value * radix + d;
            *pos += 1;
        }
        out.push(char::from_u32(value).unwrap_or(' '));
    }
}

/// The inside of a backtick substitution with its backslashes removed; `pos` is after the opening backtick.
fn backtick_script(c: &[char], pos: &mut usize) -> Result<String, ParseError> {
    let mut out = String::new();
    loop {
        let ch = *c.get(*pos).ok_or(ParseError)?;
        *pos += 1;
        match ch {
            '`' => return Ok(out),
            '\\' => {
                let e = *c.get(*pos).ok_or(ParseError)?;
                *pos += 1;
                if !matches!(e, '`' | '\\' | '$') {
                    out.push('\\');
                }
                out.push(e);
            }
            _ => out.push(ch),
        }
    }
}

/// Split shell text into simple commands. One pass, no recursion: nested substitutions live on a heap stack.
fn parse(text: &str, outer: Frame) -> Result<Parsed, ParseError> {
    let c: Vec<char> = text.chars().collect();
    let mut out = Parsed::default();
    let mut frames = vec![outer];
    let mut lists = vec![List::default()];
    let mut pos = 0;
    while let Some(&ch) = c.get(pos) {
        let (Some(&frame), Some(list)) = (frames.last(), lists.last_mut()) else { return Err(ParseError) };
        let next = c.get(pos + 1).copied();
        pos += 1;
        let in_quotes = matches!(frame, Frame::DoubleQuote | Frame::Body);
        // the same in every context: substitutions
        if ch == '`' {
            out.scripts.push(backtick_script(&c, &mut pos)?);
            list.push(SUBSTITUTED);
            continue;
        }
        let commands = matches!(frame, Frame::Top | Frame::Substitution);
        if next == Some('(') && (ch == '$' || (commands && matches!(ch, '<' | '>') && list.arithmetic.is_none())) {
            pos += 1;
            let arithmetic = (ch == '$' && c.get(pos) == Some(&'(')).then_some(1);
            frames.push(Frame::Substitution);
            lists.push(List { arithmetic, line_start: out.segments.len(), ..Default::default() });
            continue;
        }
        if ch == '\\' {
            let e = next.ok_or(ParseError)?;
            pos += 1;
            if e != '\n' {
                if in_quotes && !matches!(e, '$' | '`' | '"' | '\\') {
                    list.push('\\');
                }
                list.push(e);
            }
            continue;
        }
        if in_quotes {
            if ch == '"' && frame == Frame::DoubleQuote {
                frames.pop();
            } else {
                list.push(ch);
            }
            continue;
        }
        match (ch, next) {
            ('\'', _) => {
                let len = c[pos..].iter().position(|x| *x == '\'').ok_or(ParseError)?;
                list.word.extend(&c[pos..pos + len]);
                list.started = true;
                pos += len + 1;
                continue;
            }
            ('$', Some('\'')) => {
                pos += 1;
                let s = ansi_c_string(&c, &mut pos)?;
                list.word.push_str(&s);
                list.started = true;
                continue;
            }
            ('"', _) | ('$', Some('"')) => {
                pos += usize::from(ch == '$');
                list.started = true;
                frames.push(Frame::DoubleQuote);
                continue;
            }
            ('$', Some('{')) => {
                pos += 1;
                list.push('$');
                list.push('{');
                frames.push(Frame::Brace);
                continue;
            }
            _ => {}
        }
        if frame == Frame::Brace {
            list.push(ch);
            if ch == '}' {
                frames.pop();
            }
            continue;
        }
        match ch {
            ' ' | '\t' | '\r' => list.end_word(),
            '\n' => {
                list.end_segment(&mut out);
                list.mark_heredocs(&out);
                read_heredocs(&c, &mut pos, &mut list.heredocs, &mut out)?;
                list.line_start = out.segments.len();
            }
            '#' if !list.started && list.arithmetic.is_none() => {
                while c.get(pos).is_some_and(|x| *x != '\n') {
                    pos += 1;
                }
            }
            '&' if next == Some('>') => {
                pos += 1 + usize::from(c.get(pos + 1) == Some(&'>'));
                list.end_word();
                list.next = Next::RedirectTarget;
            }
            ';' | '&' | '|' => list.end_segment(&mut out),
            '(' => {
                let array = list.started && list.word.ends_with('=') && is_assignment(&list.word);
                list.end_segment(&mut out);
                if array {
                    // `x=(a b)`: the elements are data, not a command
                    list.segment.words.push(ARRAY.to_string());
                }
                list.parens += 1;
                if next == Some('(') && list.arithmetic.is_none() {
                    list.arithmetic = Some(list.parens + 1);
                }
            }
            ')' => {
                list.end_segment(&mut out);
                if list.parens > 0 {
                    list.parens -= 1;
                    if list.arithmetic.is_some_and(|level| list.parens < level) {
                        list.arithmetic = None;
                    }
                } else if frame == Frame::Substitution && list.cases == 0 {
                    list.mark_heredocs(&out);
                    let waiting = std::mem::take(&mut list.heredocs);
                    frames.pop();
                    lists.pop();
                    let parent = lists.last_mut().ok_or(ParseError)?;
                    parent.heredocs.extend(waiting);
                    parent.push(SUBSTITUTED);
                }
            }
            '<' if next == Some('<') && c.get(pos + 1) == Some(&'<') => {
                pos += 2;
                list.begin_redirect(Next::HereString);
            }
            '<' if next == Some('<') && list.arithmetic.is_none() => {
                pos += 1;
                list.begin_redirect(Next::Argument);
                let strip_tabs = c.get(pos) == Some(&'-');
                pos += usize::from(strip_tabs);
                if let Some((delimiter, quoted)) = heredoc_delimiter(&c, &mut pos)? {
                    list.heredocs.push_back(Heredoc { delimiter, strip_tabs, quoted, to_shell: false });
                }
            }
            '<' | '>' => {
                if matches!((ch, next), (_, Some('&' | '>')) | ('<', Some('<')) | ('>', Some('|'))) {
                    pos += 1;
                }
                list.begin_redirect(Next::RedirectTarget);
            }
            _ => list.push(ch),
        }
    }
    let [last] = lists.as_mut_slice() else { return Err(ParseError) };
    if frames != [outer] {
        return Err(ParseError);
    }
    if outer == Frame::Top {
        last.end_segment(&mut out);
    }
    Ok(out)
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '.' || c == '-'
}

/// `(?<![\w.-])NAME(?![\w.-])` anywhere in the text.
fn mentions(cmd: &str, name: &str) -> bool {
    let mut from = 0;
    while let Some(off) = cmd[from..].find(name) {
        let start = from + off;
        let end = start + name.len();
        let before = cmd[..start].chars().next_back();
        let after = cmd[end..].chars().next();
        if !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char) {
            return true;
        }
        from = start + cmd[start..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// Every blocked name that appears anywhere in the text.
fn all_mentions(text: &str) -> BTreeSet<String> {
    BLOCKED.iter().filter(|w| mentions(text, w)).map(|w| w.to_string()).collect()
}

/// Where the real command starts after assignments, keywords and wrappers with options (`env -i`, `nice -n 5`…), and
/// the `env -S` string on the way. The index is `words.len()` when nothing is run (`command -v sudo`).
fn skip_prefixes(words: &[String]) -> (usize, Option<&str>) {
    let mut i = 0;
    while let Some(w) = words.get(i) {
        // `function NAME {` and `coproc NAME {`: the body follows
        let braced = words.get(i + 2).is_some_and(|b| PREFIXES.contains(&b.as_str()));
        if w == "function" || (w == "coproc" && braced) {
            i += 2;
            continue;
        }
        if i > 0 && w == "--" && basename(&words[i - 1]) == "nohup" {
            i += 1;
            continue;
        }
        if is_assignment(w) || PREFIXES.contains(&basename(w)) || (!w.is_empty() && w.chars().all(|c| c == SUBSTITUTED)) {
            i += 1;
            continue;
        }
        // options of the wrapper that take the next word as their value
        let with_value: &[&str] = match basename(w) {
            "env" => &["-u", "--unset", "-C", "--chdir"],
            "nice" => &["-n", "--adjustment"],
            "exec" => &["-a", "-ca", "-la", "-cla", "-lca"],
            "time" => &["-f", "--format", "-o", "--output"],
            "command" => &[],
            _ => break,
        };
        i += 1;
        while let Some(o) = words.get(i).filter(|o| o.starts_with('-')) {
            if basename(w) == "command" && !o.starts_with("--") && o.contains(['v', 'V']) {
                return (words.len(), None); // only asks where the command is
            }
            if basename(w) == "env" {
                if o == "-S" || o == "--split-string" {
                    return (words.len(), words.get(i + 1).map(String::as_str));
                }
                if let Some(s) = o.strip_prefix("-S").or_else(|| o.strip_prefix("--split-string=")) {
                    return (words.len(), Some(s));
                }
            }
            i += 1 + usize::from(with_value.contains(&o.as_str()));
        }
    }
    (i.min(words.len()), None)
}

/// The string of `sh -c STRING` (also `-lc`, `-c -- STRING`, `-o pipefail -c STRING`); `words[0]` is the shell.
fn shell_string(words: &[String]) -> Option<&str> {
    let takes_name = |o: &str| o.ends_with(['o', 'O']);
    let at = words.iter().position(|w| w.starts_with('-') && !w.starts_with("--") && w.contains('c'))?;
    let mut i = at + 1 + usize::from(takes_name(&words[at]));
    while let Some(w) = words.get(i) {
        if !w.starts_with(['-', '+']) {
            return Some(w);
        }
        i += 1 + usize::from(!w.starts_with("--") && takes_name(w));
    }
    None
}

/// The commands that `find` runs: the words after -exec, -execdir, -ok and -okdir, up to `;` or `{} +`.
fn check_find(words: &[String], depth: usize, found: &mut BTreeSet<String>) {
    let mut i = 1;
    while i < words.len() {
        i += 1;
        if !matches!(words[i - 1].as_str(), "-exec" | "-execdir" | "-ok" | "-okdir") {
            continue;
        }
        let start = i;
        while i < words.len() && words[i] != ";" && !(words[i] == "+" && words[i - 1] == "{}") {
            i += 1;
        }
        check_segment(&Segment { words: words[start..i].to_vec(), ..Default::default() }, depth + 1, found);
    }
}

fn check_segment(segment: &Segment, depth: usize, found: &mut BTreeSet<String>) {
    if depth > MAX_DEPTH {
        found.extend(all_mentions(&segment.words.join(" ")));
        return;
    }
    let (start, split_string) = skip_prefixes(&segment.words);
    if let Some(s) = split_string {
        found.extend(blocked_words(s, depth + 1));
    }
    let words = &segment.words[start..];
    let Some(name) = words.first().map(|w| basename(w)) else { return };
    let mut shell = SHELLS.contains(&name).then_some(words);
    if BLOCKED.contains(&name) {
        found.insert(name.to_string());
    } else if name == "find" {
        return check_find(words, depth, found);
    } else if LAUNCHERS.contains(&name) {
        // what the launcher starts ends the search when its own arguments are not commands (not for the launchers that
        // hand everything to `sh -c`: an operator may follow)
        let ends = |w: &String| basename(w) == "find" || READERS.contains(&basename(w));
        let end = words.iter().position(|w| ends(w) && !STRING_LAUNCHERS.contains(&name)).unwrap_or(words.len());
        if words.get(end).is_some_and(|w| basename(w) == "find") {
            check_find(&words[end..], depth, found);
        }
        let words = &words[..end];
        for w in &words[1..] {
            if BLOCKED.contains(&basename(w)) {
                found.insert(basename(w).to_string());
            } else if STRING_LAUNCHERS.contains(&name) && w.contains(char::is_whitespace) {
                found.extend(blocked_words(w, depth + 1));
            }
        }
        shell = words.iter().position(|w| SHELLS.contains(&basename(w))).map(|i| &words[i..]);
    } else if name == "eval" {
        let from = 1 + usize::from(words.get(1).is_some_and(|w| w == "--"));
        found.extend(blocked_words(&words[from..].join(" "), depth + 1));
    } else if name == "trap" {
        if let Some(w) = words[1..].iter().find(|w| !w.starts_with('-')) {
            found.extend(blocked_words(w, depth + 1));
        }
    }
    if let Some(words) = shell {
        match shell_string(words) {
            Some(s) => found.extend(blocked_words(s, depth + 1)),
            None => segment.here_strings.iter().for_each(|s| found.extend(blocked_words(s, depth + 1))),
        }
    }
}

fn check(text: &str, outer: Frame, depth: usize) -> BTreeSet<String> {
    // too deep or not parsable: fail closed when a name appears at all
    if depth > MAX_DEPTH {
        return all_mentions(text);
    }
    let Ok(parsed) = parse(text, outer) else { return all_mentions(text) };
    let mut found = BTreeSet::new();
    for s in &parsed.segments {
        check_segment(s, depth, &mut found);
    }
    for s in &parsed.scripts {
        found.extend(check(s, Frame::Top, depth + 1));
    }
    for s in &parsed.expanded {
        found.extend(check(s, Frame::Body, depth + 1));
    }
    found
}

/// The blocked programs that this shell text would call directly.
pub fn blocked_words(cmd: &str, depth: usize) -> BTreeSet<String> {
    check(cmd, Frame::Top, depth)
}

pub fn message(found: &[String]) -> String {
    format!(
        "Blocked: {} called directly. Use rootwhy instead — the user sees a dialog with your reason \
         and the command, and types the password there:\n\
         \x20 rootwhy -r \"What and why, 1–2 sentences in the user's language.\" -- command args…\n\
         Tell the user first that a password dialog is about to appear. Exit code 130 = cancelled: do not retry \
         without asking. (If this project defines its own wrapper around rootwhy, use that.)",
        found.join(", ")
    )
}

/// Decide for one JSON document: Some(message) = block (exit 2).
pub fn decide(input: &[u8]) -> Option<String> {
    let found: Vec<String> = match serde_json::from_slice::<serde_json::Value>(input) {
        Ok(data) => {
            let cmd = data.get("tool_input").and_then(|t| t.get("command")).and_then(|c| c.as_str()).unwrap_or("");
            blocked_words(cmd, 0)
        }
        // JSON the parser refuses (e.g. an escaped lone surrogate): fail closed when a name appears at all
        Err(_) => all_mentions(&String::from_utf8_lossy(input).replace("\\n", " ").replace("\\t", " ").replace("\\r", " ")),
    }
    .into_iter()
    .collect();
    if found.is_empty() {
        None
    } else {
        Some(message(&found))
    }
}

/// `rootwhy hook`: PreToolUse JSON on stdin; exit 2 with the message on stderr when sudo & co. is called directly.
pub fn run() -> i32 {
    let mut input = Vec::new();
    if std::io::stdin().read_to_end(&mut input).is_err() {
        return 0;
    }
    match decide(&input) {
        None => 0,
        Some(m) => {
            eprintln!("{m}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_cmd(command: &str) -> i32 {
        let data = serde_json::json!({"tool_name": "Bash", "tool_input": {"command": command}}).to_string();
        if decide(data.as_bytes()).is_some() {
            2
        } else {
            0
        }
    }

    #[test]
    fn blocks_command_words() {
        for cmd in [
            "sudo dnf install htop",
            "cd /tmp && sudo rm x",
            "ls | sudo tee /etc/x",
            "FOO=1 sudo true",
            "/usr/bin/sudo -k true",
            "pkexec true",
            "echo $(sudo cat /etc/shadow)",
            "nohup sudo true &",
            "doas true",
            "su -c id",
            "run0 true",
            "x=1\nsudo true",
            "'sudo' true",
            "s\\udo true",
            "\"/usr/bin/sudo\" true",
            "find . | xargs sudo rm",
            "timeout 5 sudo true",
            "bash -c \"sudo true\"",
            "sh -c 'cd / && sudo ls'",
            "eval \"sudo true\"",
            "`sudo true`",
            "{ sudo true; }",
            "if true; then sudo true; fi",
            "cat <<EOF\nx\nEOF\nsudo true",    // body ended, next line runs
            "cat <<EOF\n EOF\nEOF\nsudo true", // ' EOF' does not end it, 'EOF' does
            "echo 'unbalanced; sudo true",     // cannot parse -> fail closed
        ] {
            assert_eq!(run_cmd(cmd), 2, "{cmd}");
        }
    }

    #[test]
    fn allows_mentions() {
        for cmd in [
            "git commit -m \"never call sudo directly\"",
            "grep -rn sudo README.md",
            "rootwhy -r 'Why x.' -- dnf up",
            "cat <<EOF > notes.txt\nsudo is blocked\nEOF\necho ok",
            "man sudo",
            "echo 'a; sudo b'",
            "jako-root -o 'Opis zmiany.' true",
            "pseudo-cmd",
            "visudo -c",
            "cat <<'EOF'\nsudo true\nEOF",
            "cat <<-EOF\n\tsudo x\n\tEOF\necho ok",
            "xargs echo sudo-free",
            "bash -c 'echo hi'",
            "echo \"$(date)\" # sudo later",
        ] {
            assert_eq!(run_cmd(cmd), 0, "{cmd}");
        }
    }

    #[test]
    fn bad_input_passes() {
        assert!(decide(b"not json").is_none());
        assert!(decide(&[0xff, 0xfe]).is_none());
        assert!(decide(b"{}").is_none());
    }

    #[test]
    fn message_lists_sorted_names() {
        let m = decide(br#"{"tool_input":{"command":"sudo a; pkexec b"}}"#).unwrap();
        assert!(m.starts_with("Blocked: pkexec, sudo called directly. Use rootwhy instead"));
    }

    #[test]
    fn unreadable_json_fails_closed() {
        assert!(decide(br#"{"tool_input":{"command":"echo \ud800; sudo id"}}"#).is_some());
        assert!(decide(br#"{"tool_input":{"command":"echo \ud800\nsudo id"}}"#).is_some());
        assert!(decide(br#"{"tool_input":{"command":"echo \ud800"}}"#).is_none());
    }

    #[test]
    fn blocks_what_the_shell_would_run() {
        for cmd in [
            "echo \"$(sudo id)\"",
            "x=\"$(sudo id)\"",
            "echo \"`sudo id`\"",
            "bash -lc \"sudo id\"",
            "bash -ec \"sudo id\"",
            "bash -c -- \"sudo id\"",
            "sh -xc \"sudo id\"",
            ">out sudo id",
            "2>/dev/null sudo id",
            "</dev/null sudo id",
            "true && >/tmp/x sudo id",
            "env -i sudo id",
            "env -u X sudo id",
            "nice -n 5 sudo id",
            "command -p sudo id",
            "exec -a x sudo id",
            "time -p sudo id",
            "coproc sudo id",
            "bash <<EOF\nsudo id\nEOF",
            "cat <<EOF | sh\nsudo id\nEOF",
            "cat <<EOF\n$(sudo id)\nEOF",
            "bash <<< \"sudo id\"",
            "echo \"1 << 2\"\nsudo id",
            "echo $((1<<2))\nsudo id",
            "echo hi # it's\nsudo id # it's",
            "echo $'\\'' ; sudo id ; echo $'\\''",
            "$'sudo' id",
            "timeout 5 bash -c \"sudo id\"",
            "bash -c \"bash -c \\\"bash -c 'bash -c \\\\\\\"sudo id\\\\\\\"'\\\"\"",
            "xargs -I{} sh -c \"sudo {}\"",
            "find . -exec sudo rm {} \\;",
            "watch \"sudo id\"",
            "sudoedit /etc/x",
            "trap \"sudo id\" EXIT",
            "strace sudo id",
            "env -S \"sudo id\"",
            "eval -- \"sudo id\"",
            "$(true) sudo id",
            "echo $(case a in a) sudo id;; esac)",
            "diff <(sudo cat /a) b",
            "a=1 >x sudo id",
            "if ! sudo id; then :; fi",
            "su\\\ndo id",
            "! >x sudo id",
            "bash -c 'cat <<E\nx\nE\nsudo id'",
            "{ sudo id; } 2>/dev/null",
            "f() { sudo id; }",
            "echo `echo \\`sudo id\\``",
            "(sudo id)",
            "((sudo id) ; id)",
            "echo a |& sudo tee x",
            "echo a &>x; sudo id",
            "case x in x) sudo id;; esac",
            "for i in a; do sudo id; done",
            "cat <<A <<B\nx\nA\ny\nB\nsudo id",
            "echo ${x%)*}; sudo id",
            "echo \"${x:-\"$(sudo id)\"}\"",
            "bash -o pipefail -c \"sudo id\"",
            "bash -c 'sudo id' x",
            "ash -c \"sudo id\"",
            "exec 3>x sudo id",
            "{ >x sudo id; }",
            "echo \"a\\\"; sudo b\" ; sudo id",
            "time env A=1 nice sudo id",
            "x=$(sudo id)",
            "x=(1 2) ; sudo id",
            "cat <<\\EOF\nx\nEOF\nsudo id",
            "x=\"a\nb\" sudo id",
            "a+=1 sudo id",
            "xargs -0 bash -lc \"sudo id\"",
            "echo \"$(echo \"$(sudo id)\")\"",
            "cat <<A <<B\nx\nA\n$(sudo id)\nB",
            "sudo\tid",
            "bash -euo pipefail -c \"sudo id\"",
            "$'\\x73udo' id",
            "function f { sudo id; }",
            "function f() { sudo id; }",
            "function f\n{\nsudo id\n}",
            "coproc X { sudo id; }",
            "nohup -- sudo id",
            "x=(1 2) sudo id",
            "x=($(sudo id))",
            "find . -name x -exec sudo rm {} +",
            "find . -exec grep x {} + -exec sudo rm {} \\;",
            "find . -exec sh -c 'sudo rm {}' \\;",
            "find . -exec find . -exec env A=1 sudo id \\;",
            "timeout 5 find . -exec sudo id \\;",
            "xargs -n1 sudo grep x",
            "parallel sudo ::: id",
            "parallel echo {} '|' sudo tee x ::: a",
        ] {
            assert_eq!(run_cmd(cmd), 2, "{cmd}");
        }
    }

    #[test]
    fn allows_what_the_shell_would_not_run() {
        for cmd in [
            "git commit -m \"never call sudo directly\"",
            "grep -rn sudo README.md",
            "command -v sudo",
            "command -V sudo",
            "which sudo",
            "type sudo",
            "man sudo",
            "echo 'a; sudo b'",
            "echo '$(sudo b)'",
            "echo \"\\$(sudo b)\"",
            "cat <<'EOF'\n$(sudo true)\nEOF",
            "cat <<EOF > n\nsudo is\nEOF\necho ok",
            "cat > x.sh <<EOF\nsudo id\nEOF",
            "cat <<-EOF\n\tsudo x\n\tEOF\necho ok",
            "echo a # sudo b; sudo c",
            "echo ok # don't use sudo",
            "echo foo \\\n sudo bar",
            "git log --grep \"a << b\" && echo sudo",
            "rootwhy -r \"Why x (sudo).\" -- dnf up",
            "echo $((1<<2)) sudo",
            "ls >sudo",
            "ls 2> sudo",
            "apt list | grep sudo > out",
            "env | grep sudo",
            "nice -n 5 make sudo-less",
            "time grep sudo f",
            "env A=1 grep sudo f",
            "jq '.a | \"sudo\"' f",
            "echo \"x\" | tee sudo",
            "ps aux | grep -v sudo",
            "if command -v sudo; then echo y; fi",
            "bash script.sh",
            "bash -x script.sh sudo",
            "sed -e \"s/a/sudo/\" f",
            "python3 - <<EOF\nprint(\"sudo x\")\nEOF",
            "echo \"${x:-sudo}\"",
            "case $x in sudo) echo a;; esac",
            "for w in sudo su; do echo $w; done",
            "git commit -m \"$(cat <<'EOF'\nfix: sudo it's\nsudo id\nEOF\n)\"",
            "ls -- sudo",
            "echo \"a#b\" sudo",
            "visudo -c",
            "cat a.txt 2>&1 | grep su",
            "chmod +x sudo; ls su",
            "bash <<'EOF'\necho hi\nEOF",
            "find . -name sudo",
            "find / -name su -type f -exec ls -l {} +",
            "find . -name '*.sh' -exec grep -l sudo {} +",
            "find . -type f | xargs grep -l sudo",
            "timeout 5 grep -rn sudo .",
            "timeout 5 find / -name sudo",
            "names=(sudo su doas); echo ${names[0]}",
            "function f { echo sudo; }",
        ] {
            assert_eq!(run_cmd(cmd), 0, "{cmd}");
        }
    }

    #[test]
    fn hostile_input_is_fast_and_does_not_overflow() {
        let start = std::time::Instant::now();
        for (unit, n) in [
            ("! ", 100_000),
            ("$(", 100_000),
            ("\"$(", 100_000),
            ("(", 100_000),
            ("cat <<E ", 50_000),
            ("eval ", 50_000),
            ("find -exec ", 50_000),
            ("function f { ", 50_000),
            ("x=(", 50_000),
        ] {
            assert_eq!(run_cmd(&format!("{}\nsudo x", unit.repeat(n))), 2, "{unit}");
        }
        assert!(start.elapsed().as_secs() < 20);
    }

    #[test]
    fn words_like_the_shell() {
        let words = |t: &str| parse(t, Frame::Top).unwrap().segments.into_iter().map(|s| s.words).collect::<Vec<_>>();
        assert_eq!(words("a 'b c' \"d\\\"e\" f\\ g"), [["a", "b c", "d\"e", "f g"]]);
        assert_eq!(words("a;b&&c||d"), [["a"], ["b"], ["c"], ["d"]]);
        assert_eq!(words("a >out 2>&1 b &>>c"), [["a", "b"]]);
        assert_eq!(words("'' x"), [["", "x"]]);
        assert_eq!(words("\"a\\b\""), [["a\\b"]]);
        assert_eq!(words("$'a\\x62\\'' # c"), [["ab'"]]);
        for bad in ["a 'b", "a \"b", "a \\", "a $(b", "a `b", "cat <<E\nx"] {
            assert!(parse(bad, Frame::Top).is_err(), "{bad}");
        }
    }
}
