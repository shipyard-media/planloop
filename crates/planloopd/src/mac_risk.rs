//! Which commands on a person's Mac are asked about every time, also after they allowed the
//! rest of a chat (shipyard-media/kip#238).
//!
//! **Only what is plainly understood is ordinary.** The command is read like a shell reads it,
//! and it is ordinary when every program in it is on a list here, used in a way that's on the
//! list too: looking, building, testing, changing files in the folder it works in, and commits.
//! A program that isn't listed, or anything this can't read for certain, is asked about. So a
//! mistake in here costs a card, not a file.
//!
//! The Mac decides, with this same code, in the login the command runs in
//! ([`crate::mac_command::check`]). The daemon asks it too, only to know whether to show a card.
//!
//! What words can't settle is what a project's own build or script does once it runs. So an
//! ordinary command that nobody looked at also runs with less: it can change files only in its
//! own folders ([`Verdict::Ordinary`]) and in the caches of build tools, and can't read keys
//! ([`crate::mac_command::seatbelt_profile`]).

use serde::{Deserialize, Serialize};

/// Why a command is asked about each time. Kip has the words for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    /// Deletes files or throws away changes.
    Deletes,
    /// Publishes, uploads or sends something.
    Publishes,
    /// Installs or removes software.
    Installs,
    /// Reaches keys, sign-ins or private files.
    Keys,
    /// Changes how the Mac works, or controls other apps.
    Settings,
    /// Changes files outside the folder it works in.
    Outside,
    /// Goes to the internet in a way that isn't a plain fetch of a project.
    Internet,
    /// Can't be read for certain.
    Unclear,
}

impl Risk {
    /// For the model.
    pub fn plain(self) -> &'static str {
        match self {
            Risk::Deletes => "it deletes files or throws away changes",
            Risk::Publishes => "it publishes or sends something",
            Risk::Installs => "it installs or removes software",
            Risk::Keys => "it reaches keys, sign-ins or private files",
            Risk::Settings => "it changes how the Mac works or controls other apps",
            Risk::Outside => "it changes files outside the folder it works in",
            Risk::Internet => "it uses the internet",
            Risk::Unclear => "it can't be read for certain",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing in it needs a look. The folders it works in, as full paths or starting with `~`:
    /// the only places of the person's own it may change.
    Ordinary(Vec<String>),
    Risky(Risk),
}

impl Verdict {
    pub fn risk(&self) -> Option<Risk> {
        match self {
            Verdict::Ordinary(_) => None,
            Verdict::Risky(r) => Some(*r),
        }
    }
}

/// Reads a command. `folder` is where it starts: a full path, or one that starts with `~`.
/// `home` is that login's home folder, when it's known: a path under it reads the same as `~`.
pub fn judge(command: &str, folder: &str, home: Option<&str>) -> Verdict {
    let mut c = Checker {
        home: home.map(|h| h.trim_end_matches('/').to_string()),
        at: String::new(),
        root: String::new(),
        roots: Vec::new(),
        depth: 0,
    };
    let start = c.full(folder);
    c.go_to(&start);
    match c.script(command) {
        Ok(()) => Verdict::Ordinary(c.roots),
        Err(r) => Verdict::Risky(r),
    }
}

type Checked = Result<(), Risk>;

// ---------- reading the shell's words ----------

/// One word, as the shell would pass it on.
#[derive(Debug, Clone, Default, PartialEq)]
struct Word {
    text: String,
    /// Part of it is only known when it runs: a variable, or another command's output.
    open: bool,
    /// Some of it was quoted, so it's no keyword and `~` at its start means itself.
    quoted: bool,
    /// It has `*`, `?` or `[` that the shell fills in.
    glob: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Word(Word),
    /// `;`, `&&`, `||`, `|`, `&`, a new line, `(` or `)`.
    End(&'static str),
    /// Writes to the next word.
    To,
    /// Reads from the next word.
    From,
    /// Text given on the command's input: a here-document or here-string.
    Input(String),
}

/// The words of a command, and the commands inside `$(…)`.
fn tokens(text: &str) -> Result<(Vec<Token>, Vec<String>), Risk> {
    let s: Vec<char> = text.chars().collect();
    let mut out: Vec<Token> = Vec::new();
    let mut inner: Vec<String> = Vec::new();
    let mut word: Option<Word> = None;
    // Here-documents that start after this line: where they go in `out`, the end word, and
    // whether tabs before it count.
    let mut waiting: Vec<(usize, String, bool)> = Vec::new();
    let mut i = 0;
    macro_rules! flush {
        () => {
            if let Some(w) = word.take() {
                out.push(Token::Word(w));
            }
        };
    }
    while i < s.len() {
        let c = s[i];
        let next = s.get(i + 1).copied();
        match c {
            '\\' => {
                let w = word.get_or_insert_with(Word::default);
                match next {
                    Some('\n') => {}
                    Some(n) => {
                        w.text.push(n);
                        w.quoted = true;
                    }
                    None => return Err(Risk::Unclear),
                }
                i += 2;
            }
            '\'' => {
                let w = word.get_or_insert_with(Word::default);
                w.quoted = true;
                i += 1;
                loop {
                    match s.get(i) {
                        Some('\'') => break,
                        Some(c) => w.text.push(*c),
                        None => return Err(Risk::Unclear),
                    }
                    i += 1;
                }
                i += 1;
            }
            '"' => {
                word.get_or_insert_with(Word::default).quoted = true;
                i += 1;
                loop {
                    let w = word.as_mut().expect("just made");
                    match s.get(i) {
                        Some('"') => break,
                        Some('\\') => {
                            match s.get(i + 1) {
                                Some('\n') => {}
                                Some(n @ ('$' | '`' | '"' | '\\')) => w.text.push(*n),
                                Some(n) => {
                                    w.text.push('\\');
                                    w.text.push(*n);
                                }
                                None => return Err(Risk::Unclear),
                            }
                            i += 2;
                        }
                        Some('$') => i = dollar(&s, i, w, &mut inner)?,
                        Some('`') => return Err(Risk::Unclear),
                        Some(c) => {
                            w.text.push(*c);
                            i += 1;
                        }
                        None => return Err(Risk::Unclear),
                    }
                }
                i += 1;
            }
            '$' => {
                // $'…' and $"…" have rules of their own.
                if matches!(next, Some('\'' | '"')) {
                    return Err(Risk::Unclear);
                }
                i = dollar(&s, i, word.get_or_insert_with(Word::default), &mut inner)?;
            }
            '`' => return Err(Risk::Unclear),
            '#' if word.is_none() => {
                while i < s.len() && s[i] != '\n' {
                    i += 1;
                }
            }
            ' ' | '\t' => {
                flush!();
                i += 1;
            }
            '\n' => {
                flush!();
                out.push(Token::End("\n"));
                i += 1;
                for (at, end, tabs) in waiting.drain(..) {
                    let mut body = String::new();
                    loop {
                        if i >= s.len() {
                            return Err(Risk::Unclear);
                        }
                        let stop = (i..s.len()).find(|k| s[*k] == '\n').unwrap_or(s.len());
                        let line: String = s[i..stop].iter().collect();
                        i = (stop + 1).min(s.len());
                        let bare = if tabs {
                            line.trim_start_matches('\t')
                        } else {
                            &line
                        };
                        if bare == end {
                            break;
                        }
                        body.push_str(&line);
                        body.push('\n');
                    }
                    out[at] = Token::Input(body);
                }
            }
            ';' => {
                flush!();
                // `;;` belongs to `case`.
                if next == Some(';') {
                    return Err(Risk::Unclear);
                }
                out.push(Token::End(";"));
                i += 1;
            }
            '&' if next == Some('&') => {
                flush!();
                out.push(Token::End("&&"));
                i += 2;
            }
            // `&> file` and `&>> file`.
            '&' if next == Some('>') => {
                flush!();
                out.push(Token::To);
                i += if s.get(i + 2) == Some(&'>') { 3 } else { 2 };
            }
            '&' => {
                flush!();
                out.push(Token::End("&"));
                i += 1;
            }
            '|' => {
                flush!();
                let two = matches!(next, Some('|' | '&'));
                out.push(Token::End(if next == Some('|') { "||" } else { "|" }));
                i += if two { 2 } else { 1 };
            }
            '(' => {
                // A function, a glob's own code, or an array.
                if word.is_some() {
                    return Err(Risk::Unclear);
                }
                out.push(Token::End("("));
                i += 1;
            }
            ')' => {
                flush!();
                out.push(Token::End(")"));
                i += 1;
            }
            '>' | '<' => {
                // A number right before it says which output.
                let fd = word
                    .as_ref()
                    .is_some_and(|w| !w.quoted && w.text.chars().all(|c| c.is_ascii_digit()));
                if fd {
                    word = None;
                }
                flush!();
                if next == Some('(') {
                    return Err(Risk::Unclear);
                }
                if c == '<' && next == Some('<') {
                    if s.get(i + 2) == Some(&'<') {
                        // <<< word: the word itself is harmless input.
                        i += 3;
                        continue;
                    }
                    i += 2;
                    let tabs = s.get(i) == Some(&'-');
                    if tabs {
                        i += 1;
                    }
                    while matches!(s.get(i), Some(' ' | '\t')) {
                        i += 1;
                    }
                    let mut end = String::new();
                    let mut plain = true;
                    while let Some(c) = s.get(i) {
                        match c {
                            '\'' | '"' | '\\' => plain = false,
                            c if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') => {
                                end.push(*c)
                            }
                            _ => break,
                        }
                        i += 1;
                    }
                    if end.is_empty() {
                        return Err(Risk::Unclear);
                    }
                    // Without quotes around its end word, commands inside it run.
                    if plain {
                        let rest: String = s[i..].iter().collect();
                        let body = rest.split_once('\n').map_or("", |(_, b)| b);
                        let body = body
                            .split_once(&format!("\n{end}"))
                            .map_or(body, |(b, _)| b);
                        if body.contains("$(") || body.contains('`') {
                            return Err(Risk::Unclear);
                        }
                    }
                    waiting.push((out.len(), end, tabs));
                    out.push(Token::Input(String::new()));
                    continue;
                }
                i += 1;
                if s.get(i) == Some(&'&') {
                    // 2>&1, >&2, >&-: another output of the same command.
                    i += 1;
                    let from = i;
                    while s.get(i).is_some_and(|c| c.is_ascii_digit() || *c == '-') {
                        i += 1;
                    }
                    if i == from {
                        return Err(Risk::Unclear);
                    }
                    continue;
                }
                if matches!(s.get(i), Some('>' | '|' | '!')) {
                    i += 1;
                }
                out.push(if c == '>' { Token::To } else { Token::From });
            }
            // {a,b} is several words. A brace alone groups commands.
            '{' if literal_braces(&s[i..]).is_some() => {
                let n = literal_braces(&s[i..]).unwrap_or(1);
                let w = word.get_or_insert_with(Word::default);
                w.text.extend(&s[i..i + n]);
                i += n;
            }
            '{' | '}' => {
                let alone = word.is_none()
                    && next.is_none_or(|n| n.is_whitespace() || matches!(n, ';' | ')' | '|' | '&'));
                if !alone {
                    return Err(Risk::Unclear);
                }
                out.push(Token::Word(Word {
                    text: c.to_string(),
                    ..Word::default()
                }));
                i += 1;
            }
            _ => {
                let w = word.get_or_insert_with(Word::default);
                if matches!(c, '*' | '?' | '[') {
                    w.glob = true;
                }
                // `=ls` is the path of ls, and `^` and `#` can be patterns.
                if (c == '=' && w.text.is_empty() && !w.quoted && next.is_some_and(|n| n != '='))
                    || c == '^' && w.text.is_empty()
                {
                    return Err(Risk::Unclear);
                }
                w.text.push(c);
                i += 1;
            }
        }
    }
    if !waiting.is_empty() {
        return Err(Risk::Unclear);
    }
    flush!();
    Ok((out, inner))
}

/// How long `{}` or `{0}` is, which the shell leaves as it is: `find`'s, or git's `stash@{0}`.
fn literal_braces(s: &[char]) -> Option<usize> {
    let end = s.iter().position(|c| *c == '}')?;
    s[1..end]
        .iter()
        .all(|c| c.is_ascii_alphanumeric())
        .then_some(end + 1)
}

/// A `$` in a word: a variable, or another command. Where reading goes on.
fn dollar(s: &[char], i: usize, w: &mut Word, inner: &mut Vec<String>) -> Result<usize, Risk> {
    match s.get(i + 1) {
        Some('(') => {
            if s.get(i + 2) == Some(&'(') {
                return Err(Risk::Unclear);
            }
            // To the bracket that closes it. A quote could hide one, so none is allowed but
            // plain ones without brackets in them.
            let mut depth = 1;
            let mut k = i + 2;
            let mut quote: Option<char> = None;
            while let Some(c) = s.get(k) {
                match (quote, c) {
                    (Some(q), c) if *c == q => quote = None,
                    (Some(_), '(' | ')' | '\\') => return Err(Risk::Unclear),
                    (Some(_), _) => {}
                    (None, '\'' | '"') => quote = Some(*c),
                    (None, '(') => depth += 1,
                    (None, ')') => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                k += 1;
            }
            if s.get(k).is_none() {
                return Err(Risk::Unclear);
            }
            inner.push(s[i + 2..k].iter().collect());
            w.open = true;
            w.text.push('\u{0}');
            Ok(k + 1)
        }
        Some('{') => {
            let mut k = i + 2;
            while s
                .get(k)
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
            {
                k += 1;
            }
            // ${x:-…} and the like can hold anything.
            if s.get(k) != Some(&'}') || k == i + 2 {
                return Err(Risk::Unclear);
            }
            variable(&s[i + 2..k], w);
            Ok(k + 1)
        }
        Some(c) if c.is_ascii_alphabetic() || *c == '_' => {
            let mut k = i + 1;
            while s
                .get(k)
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
            {
                k += 1;
            }
            // $x[…] and $x:h change what it is.
            if s.get(k) == Some(&'[') {
                return Err(Risk::Unclear);
            }
            variable(&s[i + 1..k], w);
            Ok(k)
        }
        Some(c) if c.is_ascii_digit() || matches!(c, '?' | '$' | '#' | '!' | '@' | '*') => {
            w.open = true;
            w.text.push('\u{0}');
            Ok(i + 2)
        }
        _ => {
            w.text.push('$');
            Ok(i + 1)
        }
    }
}

fn variable(name: &[char], w: &mut Word) {
    let name: String = name.iter().collect();
    match name.as_str() {
        // The only one whose value is known here.
        "HOME" if w.text.is_empty() || w.text.ends_with(['=', ':']) => w.text.push('\u{1}'),
        _ => {
            w.open = true;
            w.text.push('\u{0}');
        }
    }
}

// ---------- checking it ----------

struct Checker {
    home: Option<String>,
    /// Where the command is now, and the top of the folder it works in there. Full paths, or
    /// starting with `~`.
    at: String,
    root: String,
    roots: Vec<String>,
    depth: usize,
}

/// What stays of a build, a test or a package manager's work: made again by the next build.
const LEFTOVERS: &[&str] = &[
    ".build",
    "build",
    "dist",
    "out",
    "target",
    "DerivedData",
    "node_modules",
    ".next",
    ".turbo",
    ".parcel-cache",
    ".swiftpm",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "coverage",
    ".DS_Store",
];

/// Folders in a home folder that start with a dot and hold tools, not secrets.
const TOOL_FOLDERS: &[&str] = &[
    ".cargo", ".rustup", ".swiftpm", ".npm", ".nvm", ".pyenv", ".rbenv", ".gradle", ".m2",
    ".cache", ".local", ".bun", ".deno", ".volta", ".asdf",
];

/// Folders in ~/Library that builds use.
pub const LIBRARY_FOR_BUILDS: &[&str] = &[
    "Caches",
    "Developer",
    "Logs",
    "org.swift.swiftpm",
    "MobileDevice",
];

/// Names that hold keys or private things wherever they are.
fn private_name(part: &str) -> bool {
    let p = part.to_ascii_lowercase();
    matches!(
        p.as_str(),
        ".ssh"
            | ".gnupg"
            | ".aws"
            | ".azure"
            | ".kube"
            | ".docker"
            | ".netrc"
            | ".npmrc"
            | ".pypirc"
            | ".pgpass"
            | ".git-credentials"
            | ".credentials"
            | ".credentials.json"
            | "credentials"
            | "credentials.json"
            | "keychains"
            | "cookies"
            | "login data"
            | "secrets"
            | "secrets.env"
            | "id_rsa"
            | "id_ed25519"
            | "id_ecdsa"
            | "id_dsa"
            | ".zsh_history"
            | ".bash_history"
            | ".zsh_sessions"
            | ".exeat"
    ) || (p == ".env" || p.starts_with(".env."))
        && !matches!(p.as_str(), ".env.example" | ".env.sample" | ".env.template")
        || [".pem", ".p12", ".pfx", ".p8", ".keychain", ".keychain-db"]
            .iter()
            .any(|e| p.ends_with(e))
        || p == "private.key"
}

const KEYWORDS: &[&str] = &[
    "if", "then", "elif", "else", "while", "until", "do", "!", "{", "time",
];

impl Checker {
    // ----- places -----

    /// A path as this command means it: full, or starting with `~`, with `.` and `..` worked out.
    fn full(&self, path: &str) -> String {
        // `$HOME`, marked by [`variable`].
        self.tidy(&path.replace('\u{1}', "~"))
    }

    fn tidy(&self, path: &str) -> String {
        let path = path.to_string();
        let joined = if path.starts_with('/') || path == "~" || path.starts_with("~/") {
            path
        } else {
            format!("{}/{path}", self.at)
        };
        let (top, rest) = match joined.strip_prefix('~') {
            Some(r) => ("~", r),
            None => ("", joined.as_str()),
        };
        let mut parts: Vec<&str> = Vec::new();
        let mut above = false;
        for p in rest.split('/') {
            match p {
                "" | "." => {}
                ".." => {
                    if parts.pop().is_none() && top == "~" {
                        above = true;
                    }
                }
                p => parts.push(p),
            }
        }
        if above {
            // Above the home folder: other people's.
            return "/Users".into();
        }
        let mut full = format!("{top}/{}", parts.join("/"));
        if let Some(h) = self.home.as_ref().filter(|h| under(&full, h)) {
            full = format!("~{}", &full[h.len()..]);
        }
        match full.strip_prefix("/private") {
            // macOS's own names for the same places.
            Some(p) if p.starts_with("/tmp") || p.starts_with("/var/folders") => p.to_string(),
            _ if full == "~/" => "~".into(),
            _ => full,
        }
    }

    fn word_path(&self, w: &Word) -> String {
        // A quoted ~ is a file by that name. (`"$HOME"/x` isn't quoted text but a variable.)
        if w.quoted && w.text.starts_with('~') {
            return self.tidy(&format!("./{}", w.text));
        }
        self.full(&w.text)
    }

    fn go_to(&mut self, path: &str) {
        self.at = path.to_string();
        let inside = self.is_a_project(&self.root) && under(path, &self.root);
        if !inside {
            self.root = path.to_string();
            if self.is_a_project(path) && !self.roots.iter().any(|r| r == path) {
                self.roots.push(path.to_string());
            }
        }
    }

    /// Whether a folder is one to work in: somebody's own, not the home folder itself, a
    /// hidden one, or macOS's.
    fn is_a_project(&self, path: &str) -> bool {
        let Some(rest) = path.strip_prefix("~/") else {
            return in_temp(path)
                || path
                    .strip_prefix("/Volumes/")
                    .is_some_and(|v| v.contains('/'));
        };
        let top = rest.split('/').next().unwrap_or("");
        // Their documents or pictures as a whole aren't a project; a folder in them is.
        let whole = !rest.contains('/')
            && matches!(
                top,
                "Desktop" | "Documents" | "Downloads" | "Pictures" | "Movies" | "Music" | "Public"
            );
        !whole
            && top != "Library"
            && top != "Applications"
            && !rest
                .split('/')
                .any(|p| p.starts_with('.') && p != ".worktrees" && p != ".build")
    }

    /// Whether this may be changed without a look.
    fn may_change(&self, w: &Word) -> Checked {
        if w.open {
            return Err(Risk::Unclear);
        }
        let p = self.word_path(w);
        self.may_read(w)?;
        if matches!(
            p.as_str(),
            "/dev/null" | "/dev/stdout" | "/dev/stderr" | "/dev/tty"
        ) || in_temp(&p)
        {
            return Ok(());
        }
        let ours = self
            .roots
            .iter()
            .any(|r| under(&p, r) && self.is_a_project(r));
        // What git runs by itself, and what a shell or an editor starts.
        let hook = p.contains("/.git/") || p.ends_with("/.git");
        match (ours, hook) {
            (true, false) => Ok(()),
            (true, true) => Err(Risk::Settings),
            _ => Err(Risk::Outside),
        }
    }

    /// Whether this may be looked at without a look at the command first.
    fn may_read(&self, w: &Word) -> Checked {
        let text = w.text.replace('\u{0}', "").replace('\u{1}', "~");
        // `--file=~/.ssh/x` and `if=…` hold a path too.
        for piece in text.split(['=', ',', ':']) {
            // `~alex` is somebody's home folder, and `~+` a folder of the shell's.
            if !w.quoted && piece.starts_with('~') && piece != "~" && !piece.starts_with("~/") {
                return Err(Risk::Unclear);
            }
            if piece.split('/').any(private_name) {
                return Err(Risk::Keys);
            }
            // `~/.s*` could be any of them.
            if w.glob
                && piece
                    .split('/')
                    .any(|p| p.starts_with('.') && p.len() > 1 && p.contains(['*', '?', '[']))
                && piece.contains('/')
            {
                return Err(Risk::Keys);
            }
        }
        let p = self.word_path(w);
        if let Some(rest) = p.strip_prefix("~/") {
            let mut parts = rest.split('/');
            let top = parts.next().unwrap_or("");
            if top.starts_with('.') && top.len() > 1 && !TOOL_FOLDERS.contains(&top) {
                return Err(Risk::Keys);
            }
            if top == "Library" {
                let ok = parts
                    .next()
                    .is_some_and(|n| LIBRARY_FOR_BUILDS.contains(&n));
                if !ok {
                    return Err(Risk::Keys);
                }
            }
        }
        if p.starts_with("/Users/") && self.home.is_some() && !p.starts_with("/Users/Shared") {
            return Err(Risk::Keys);
        }
        Ok(())
    }

    /// Whether everything below this may be read: not a whole home folder or disk.
    fn may_read_below(&self, w: &Word) -> Checked {
        self.may_read(w)?;
        let p = self.word_path(w);
        if matches!(
            p.as_str(),
            "~" | "/" | "/Users" | "~/Library" | "/Volumes" | "/System/Volumes/Data"
        ) {
            return Err(Risk::Keys);
        }
        Ok(())
    }

    fn may_delete(&self, w: &Word) -> Checked {
        if w.open {
            return Err(Risk::Deletes);
        }
        let p = self.word_path(w);
        if in_temp(&p) && p != "/tmp" && !w.glob {
            return Ok(());
        }
        let below = self
            .roots
            .iter()
            .filter(|r| self.is_a_project(r))
            .find_map(|r| p.strip_prefix(&format!("{r}/")));
        match below {
            Some(rest) if rest.split('/').any(|n| LEFTOVERS.contains(&n)) => Ok(()),
            _ => Err(Risk::Deletes),
        }
    }

    // ----- commands -----

    fn script(&mut self, text: &str) -> Checked {
        self.depth += 1;
        if self.depth > 6 {
            return Err(Risk::Unclear);
        }
        let (tokens, inner) = tokens(text)?;
        for sub in inner {
            let (at, root) = (self.at.clone(), self.root.clone());
            self.script(&sub)?;
            (self.at, self.root) = (at, root);
        }
        let mut words: Vec<Word> = Vec::new();
        let mut writes: Vec<Word> = Vec::new();
        let mut input: Option<String> = None;
        let mut piped = false;
        // Where a `( … )` was opened, to come back to.
        let mut groups: Vec<(String, String)> = Vec::new();
        let mut it = tokens.into_iter().peekable();
        while let Some(t) = it.next() {
            match t {
                Token::Word(w) => words.push(w),
                Token::Input(text) => input = Some(text),
                Token::To | Token::From => {
                    let Some(Token::Word(w)) = it.next() else {
                        return Err(Risk::Unclear);
                    };
                    if t == Token::To {
                        writes.push(w);
                    } else {
                        self.may_read(&w)?;
                    }
                }
                Token::End(kind) => {
                    self.one(&words, &writes, input.take(), piped)?;
                    words.clear();
                    writes.clear();
                    piped = kind == "|";
                    match kind {
                        "(" => groups.push((self.at.clone(), self.root.clone())),
                        ")" => {
                            (self.at, self.root) = groups.pop().ok_or(Risk::Unclear)?;
                        }
                        _ => {}
                    }
                }
            }
        }
        self.one(&words, &writes, input, piped)?;
        self.depth -= 1;
        Ok(())
    }

    /// One simple command, with where its output goes and what it reads.
    fn one(
        &mut self,
        words: &[Word],
        writes: &[Word],
        input: Option<String>,
        piped: bool,
    ) -> Checked {
        let mut words = words;
        while let Some(w) = words.first() {
            if !w.quoted && KEYWORDS.contains(&w.text.as_str()) {
                words = &words[1..];
            } else {
                break;
            }
        }
        if let Some(w) = words.first().filter(|w| !w.quoted) {
            match w.text.as_str() {
                "fi" | "done" | "}" => words = &words[1..],
                "for" => {
                    // `for f in a b c`: the words are only text.
                    if words.get(2).map(|w| w.text.as_str()) != Some("in") {
                        return Err(Risk::Unclear);
                    }
                    for w in &words[3..] {
                        self.may_read(w)?;
                    }
                    words = &[];
                }
                "case" | "select" | "function" | "repeat" | "foreach" | "coproc" => {
                    return Err(Risk::Unclear)
                }
                _ => {}
            }
        }
        for w in writes {
            self.may_change(w)?;
        }
        self.run(words, input.as_deref(), piped)
    }

    /// `NAME=value` before a command, or alone.
    fn setting(&self, w: &Word) -> Option<Checked> {
        let (name, value) = w.text.split_once('=')?;
        let named = !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !named {
            return None;
        }
        let checked = || {
            // These change which program runs, or what it runs by itself.
            let steers = name.starts_with("DYLD_")
                || name.starts_with("LD_")
                || name.starts_with("GIT_")
                || name.ends_with("_COMMAND")
                || name.ends_with("_WRAPPER")
                || name.ends_with("OPTIONS")
                || matches!(
                    name,
                    "PAGER"
                        | "EDITOR"
                        | "VISUAL"
                        | "SHELL"
                        | "IFS"
                        | "HOME"
                        | "ZDOTDIR"
                        | "ENV"
                        | "BASH_ENV"
                        | "PYTHONSTARTUP"
                        | "PERL5OPT"
                        | "RUBYOPT"
                );
            if steers {
                return Err(Risk::Unclear);
            }
            if name == "PATH" {
                let usual = |p: &str| {
                    let p = p.trim_end_matches('/');
                    p == "\u{0}"
                        || matches!(
                            self.full(p).as_str(),
                            "/bin"
                                | "/sbin"
                                | "/usr/bin"
                                | "/usr/sbin"
                                | "/usr/local/bin"
                                | "/usr/local/sbin"
                                | "/opt/homebrew/bin"
                                | "/opt/homebrew/sbin"
                                | "~/.cargo/bin"
                                | "~/.local/bin"
                        )
                        || p.starts_with("/opt/homebrew/opt/")
                };
                return if value.split(':').all(usual) {
                    Ok(())
                } else {
                    Err(Risk::Unclear)
                };
            }
            self.may_read(w)
        };
        Some(checked())
    }

    fn run(&mut self, words: &[Word], input: Option<&str>, piped: bool) -> Checked {
        let mut words = words;
        while let Some(checked) = words.first().and_then(|w| self.setting(w)) {
            checked?;
            words = &words[1..];
        }
        let Some((first, args)) = words.split_first() else {
            return Ok(());
        };
        if first.open || first.glob && !matches!(first.text.as_str(), "[" | "[[") {
            return Err(Risk::Unclear);
        }
        for w in args {
            self.may_read(w)?;
        }
        let name = if first.text.contains('/') {
            let p = self.word_path(first);
            let (dir, name) = p.rsplit_once('/').unwrap_or(("", &p));
            let usual = matches!(
                dir,
                "/bin"
                    | "/sbin"
                    | "/usr/bin"
                    | "/usr/sbin"
                    | "/usr/local/bin"
                    | "/opt/homebrew/bin"
                    | "~/.cargo/bin"
            );
            if !usual {
                // The project's own program or script.
                let ours = self
                    .roots
                    .iter()
                    .any(|r| under(&p, r) && self.is_a_project(r));
                return if ours { Ok(()) } else { Err(Risk::Unclear) };
            }
            name.to_string()
        } else {
            first.text.clone()
        };
        let a = Args { all: args };
        match name.as_str() {
            // ----- the shell itself -----
            "cd" | "pushd" => match args {
                [] => {
                    self.go_to("~");
                    Ok(())
                }
                [to] if !to.open && !to.glob && to.text != "-" => {
                    let p = self.word_path(to);
                    self.go_to(&p);
                    Ok(())
                }
                // Into something a command names: only looking is safe from there on.
                _ => Err(Risk::Unclear),
            },
            "true" | "false" | ":" | "popd" | "exit" | "return" | "break" | "continue"
            | "shift" | "wait" | "unset" | "read" | "set" | "test" | "[" | "[[" => Ok(()),
            "export" | "local" | "typeset" | "readonly" => {
                for w in args {
                    if let Some(checked) = self.setting(w) {
                        checked?;
                    }
                }
                Ok(())
            }
            "source" | "." => match args {
                [file] => self.own_code(file),
                _ => Err(Risk::Unclear),
            },
            // ----- programs that start another one -----
            "command" | "builtin" | "type" | "which" | "whence" | "where" | "whereis" => {
                if name == "command" && !a.has(&["-v", "-V"]) || name == "builtin" {
                    self.run(args, input, piped)
                } else {
                    Ok(())
                }
            }
            "exec" | "nohup" | "noglob" | "nocorrect" => self.run(args, input, piped),
            "nice" | "caffeinate" | "stdbuf" | "timeout" | "gtimeout" | "env" | "arch" => {
                let mut rest = args;
                while let Some(w) = rest.first() {
                    let t = w.text.as_str();
                    if name == "env" && t.starts_with('-') {
                        return Err(Risk::Unclear);
                    }
                    let skip = t.starts_with('-')
                        || name != "env" && t.starts_with(|c: char| c.is_ascii_digit());
                    if !skip {
                        break;
                    }
                    rest = &rest[1..];
                }
                self.run(rest, input, piped)
            }
            "xargs" => {
                let mut rest = args;
                while let Some(w) = rest.first() {
                    match w.text.as_str() {
                        "-0" | "-r" | "-t" => rest = &rest[1..],
                        "-n" | "-P" | "-L" | "-I" => rest = rest.get(2..).unwrap_or(&[]),
                        t if t.starts_with('-') => return Err(Risk::Unclear),
                        _ => break,
                    }
                }
                if rest.is_empty() {
                    return Ok(());
                }
                // Whatever comes in goes on as its last word.
                let mut with = rest.to_vec();
                with.push(Word {
                    text: "\u{0}".into(),
                    open: true,
                    ..Word::default()
                });
                self.run(&with, None, false)
            }
            "sh" | "bash" | "zsh" | "dash" => self.shell(args, input),
            // ----- looking -----
            "ls" | "pwd" | "cat" | "head" | "tail" | "wc" | "cut" | "tr" | "diff" | "cmp"
            | "comm" | "file" | "stat" | "du" | "df" | "date" | "uname" | "sw_vers" | "echo"
            | "printf" | "print" | "basename" | "dirname" | "realpath" | "readlink" | "id"
            | "whoami" | "hostname" | "uptime" | "ps" | "sleep" | "jq" | "tree" | "nl" | "fold"
            | "column" | "md5" | "shasum" | "sha256sum" | "cksum" | "strings" | "otool" | "nm"
            | "xxd" | "hexdump" | "seq" | "printenv" | "mdls" | "lsof" | "vm_stat" | "pgrep"
            | "man" | "cal" | "locale" | "expr" | "bc" | "paste" | "rev" | "tac" | "look"
            | "getconf" | "dwarfdump" | "atos" | "cloc" | "tokei" | "bat" | "eza" | "fd"
            | "system_profiler" | "swiftlint" => {
                if name == "ls" && a.flag('R') || name == "tree" || name == "du" {
                    // Names and sizes only.
                    return Ok(());
                }
                // fd can start programs, and linters can write.
                if name == "fd" && a.has(&["-x", "-X", "--exec", "--exec-batch"]) {
                    return Err(Risk::Unclear);
                }
                if name == "swiftlint" && a.has(&["--fix", "--format"]) {
                    return self.here();
                }
                if name == "hostname" && !args.is_empty() || name == "xxd" && args.len() > 2 {
                    return Err(Risk::Unclear);
                }
                Ok(())
            }
            "uniq" if a.plain().count() > 1 => Err(Risk::Unclear),
            "uniq" => Ok(()),
            "sort" => match a.value(&["-o", "--output"]) {
                Some(w) => self.may_change(w),
                None => Ok(()),
            },
            "grep" | "egrep" | "fgrep" | "rg" | "ag" => {
                if a.starts(&["--pre"]) {
                    return Err(Risk::Unclear);
                }
                let below = name == "rg" || name == "ag" || a.flag('r') || a.flag('R');
                if !below {
                    return Ok(());
                }
                // The first plain word is what to look for.
                let places: Vec<&Word> = a.plain().skip(1).collect();
                if places.is_empty() && !piped && input.is_none() {
                    return self.may_read_below(&Word {
                        text: ".".into(),
                        ..Word::default()
                    });
                }
                places.into_iter().try_for_each(|w| self.may_read_below(w))
            }
            "find" => self.find(args),
            "sed" | "gsed" => self.sed(args),
            "awk" | "gawk" => {
                // An awk program can run commands and write files.
                let bad = |w: &&Word| {
                    ["system", "getline", "|", ">", "ENVIRON", "@"]
                        .iter()
                        .any(|b| w.text.contains(b))
                };
                if a.has(&["-f", "-i", "-l"]) || args.iter().any(|w| bad(&w)) {
                    return Err(Risk::Unclear);
                }
                Ok(())
            }
            "plutil" if a.has(&["-p", "-lint"]) => Ok(()),
            "defaults" if a.first_is(&["read", "domains", "find"]) => Ok(()),
            "sysctl" if !a.flag('w') && !args.iter().any(|w| w.text.contains('=')) => Ok(()),
            "diskutil" if a.first_is(&["list", "info"]) => Ok(()),
            "pmset" if a.has(&["-g"]) => Ok(()),
            "xcode-select" if a.has(&["-p", "--print-path", "-v", "--version"]) => Ok(()),
            "codesign" if a.starts(&["-d", "--display", "-v", "--verify"]) => Ok(()),
            // ----- changing files where it works -----
            "mkdir" => {
                for w in a.plain() {
                    if w.open {
                        return Err(Risk::Unclear);
                    }
                    let p = self.word_path(w);
                    if !(self.is_a_project(&p) || in_temp(&p)) {
                        self.may_change(w)?;
                    }
                }
                Ok(())
            }
            "touch" | "tee" | "truncate" | "patch" => {
                a.plain().try_for_each(|w| self.may_change(w))?;
                if name == "patch" {
                    self.here()?;
                }
                Ok(())
            }
            "chmod" => {
                let mut plain = a.plain();
                if plain.next().is_some_and(|m| m.text.contains('s')) {
                    return Err(Risk::Unclear);
                }
                plain.try_for_each(|w| self.may_change(w))
            }
            "cp" | "mv" | "ln" | "ditto" | "install" => {
                if a.has(&["-t"]) {
                    return Err(Risk::Unclear);
                }
                let plain: Vec<&Word> = a.plain().collect();
                let Some((to, from)) = plain.split_last() else {
                    return Err(Risk::Unclear);
                };
                for w in from {
                    if name == "mv" {
                        self.may_change(w)?;
                    } else {
                        self.may_read_below(w)?;
                    }
                }
                if from.is_empty() {
                    // `ln -s target`: a link in this folder.
                    return self.here();
                }
                self.may_change(to)
            }
            "tar" | "zip" | "unzip" | "gzip" | "gunzip" => self.archive(&name, args),
            "rm" | "rmdir" | "unlink" => {
                let plain: Vec<&Word> = a.plain().collect();
                if plain.is_empty() {
                    return Err(Risk::Deletes);
                }
                plain.into_iter().try_for_each(|w| self.may_delete(w))
            }
            "trash" | "srm" | "shred" | "dd" => Err(Risk::Deletes),
            // ----- building and testing a project -----
            "swift" => match a.first() {
                "build" | "test" | "run" => self.here(),
                "package" => {
                    let what = a.plain().nth(1).map_or("", |w| w.text.as_str());
                    match what {
                        "resolve" | "describe" | "dump-package" | "show-dependencies" | "clean"
                        | "reset" | "update" | "init" | "tools-version" | "show-executables" => {
                            self.here()
                        }
                        _ => Err(Risk::Unclear),
                    }
                }
                "format" => self.here(),
                "--version" | "-version" => Ok(()),
                _ => match args {
                    [file] => self.own_code(file),
                    _ => Err(Risk::Unclear),
                },
            },
            "swiftc" | "clang" | "gcc" | "cc" | "clang++" | "g++" | "ld" | "lipo" | "ar"
            | "rustc" | "actool" | "ibtool" => match a.value(&["-o", "-output", "--compile"]) {
                Some(w) => self.may_change(w),
                None if a.starts(&["--version", "-v", "-info", "-archs"]) => Ok(()),
                None => self.here(),
            },
            "swiftformat" | "swift-format" | "rustfmt" | "prettier" | "eslint" | "tsc"
            | "vitest" | "jest" | "pytest" | "ruff" | "black" | "mypy" | "gofmt" | "xcodegen"
            | "ninja" | "biome" => self.here(),
            "xcodebuild" => {
                if a.has(&[
                    "-exportArchive",
                    "-exportNotarizedApp",
                    "-allowProvisioningUpdates",
                ]) {
                    return Err(Risk::Publishes);
                }
                for flag in ["-derivedDataPath", "-resultBundlePath", "-archivePath"] {
                    if let Some(w) = a.value(&[flag]) {
                        self.may_change(w)?;
                    }
                }
                self.here()
            }
            "xcrun" => self.xcrun(args),
            "xcbeautify" | "xcpretty" => Ok(()),
            "cargo" => {
                let plain = a.plain().find(|w| !w.text.starts_with('+'));
                match plain.map_or("", |w| w.text.as_str()) {
                    "build" | "b" | "check" | "c" | "test" | "t" | "clippy" | "fmt" | "run"
                    | "r" | "doc" | "tree" | "metadata" | "nextest" | "bench" | "clean"
                    | "fetch" | "update" | "generate-lockfile" | "locate-project" | "pkgid"
                    | "expand" | "deny" | "audit" | "llvm-cov" => {
                        if a.has(&["--config"]) {
                            return Err(Risk::Unclear);
                        }
                        self.here()
                    }
                    "publish" | "login" | "owner" | "yank" | "logout" => Err(Risk::Publishes),
                    "install" | "uninstall" | "add" | "remove" => Err(Risk::Installs),
                    "" if a.starts(&["--version", "-V", "--list"]) => Ok(()),
                    _ => Err(Risk::Unclear),
                }
            }
            "rustup" if a.first_is(&["show", "which", "--version"]) => Ok(()),
            "rustup" => Err(Risk::Installs),
            "make" | "gmake" | "just" => {
                if a.has(&["-f"]) || a.starts(&["--file", "--makefile", "--justfile", "--eval"]) {
                    return Err(Risk::Unclear);
                }
                if let Some(w) = a.value(&["-C", "--directory"]) {
                    let p = self.word_path(w);
                    self.go_to(&p);
                }
                a.plain().try_for_each(|w| target(&w.text))?;
                self.here()
            }
            "cmake" | "meson" | "gradle" | "mvn" => {
                args.iter().try_for_each(|w| target(&w.text))?;
                if a.has(&["-E", "-P"]) {
                    return Err(Risk::Unclear);
                }
                self.here()
            }
            "npm" | "pnpm" | "yarn" | "bun" => self.node_packages(&name, &a),
            "npx" | "bunx" | "uvx" | "pipx" => Err(Risk::Installs),
            "go" => match a.first() {
                "build" | "test" | "vet" | "fmt" | "run" | "list" | "mod" | "env" | "version"
                | "doc" | "generate" => {
                    if a.has(&["-w", "-toolexec", "-exec"]) {
                        return Err(Risk::Unclear);
                    }
                    self.here()
                }
                "install" | "get" => Err(Risk::Installs),
                _ => Err(Risk::Unclear),
            },
            "python" | "python3" | "node" | "ruby" | "perl" | "deno" => {
                self.interpreter(&name, args, input)
            }
            "pip" | "pip3" | "gem" | "uv" | "poetry" | "bundle" | "pod" | "carthage" => {
                if a.first_is(&["list", "show", "freeze", "--version", "outdated"]) {
                    Ok(())
                } else {
                    Err(Risk::Installs)
                }
            }
            "brew" => {
                if a.first_is(&[
                    "list",
                    "info",
                    "outdated",
                    "config",
                    "doctor",
                    "--version",
                    "--prefix",
                    "search",
                    "deps",
                    "leaves",
                ]) {
                    Ok(())
                } else {
                    Err(Risk::Installs)
                }
            }
            "git" => self.git(args),
            // ----- never without a look -----
            "gh" | "glab" | "security" | "ssh-add" | "ssh-keygen" | "ssh-agent" | "gpg" | "op"
            | "aws" | "gcloud" | "az" | "kubectl" => Err(Risk::Keys),
            "curl" | "wget" | "http" | "https" => {
                let local = |w: &Word| {
                    let u = w.text.as_str();
                    !w.open
                        && [
                            "http://localhost",
                            "http://127.0.0.1",
                            "localhost:",
                            "127.0.0.1:",
                        ]
                        .iter()
                        .any(|l| {
                            u.strip_prefix(l).is_some_and(|r| {
                                r.is_empty() || r.starts_with([':', '/']) || l.ends_with(':')
                            }) && !u.contains('@')
                        })
                };
                let quiet = |w: &Word| {
                    matches!(
                        w.text.as_str(),
                        "-s" | "-S" | "-sS" | "-f" | "-fsS" | "-i" | "-I" | "-v" | "-L" | "-sf"
                    )
                };
                if name == "curl" && args.iter().all(|w| quiet(w) || local(w)) {
                    Ok(())
                } else {
                    Err(Risk::Internet)
                }
            }
            "nc" | "ncat" | "telnet" | "ftp" | "socat" | "ping" | "dig" | "nslookup" | "host" => {
                Err(Risk::Internet)
            }
            "ssh" | "scp" | "sftp" | "rsync" | "mail" | "sendmail" | "fastlane" | "vercel"
            | "netlify" | "firebase" | "wrangler" | "heroku" | "twine" | "rclone" => {
                Err(Risk::Publishes)
            }
            "osascript" | "open" | "shortcuts" | "automator" | "kill" | "killall" | "pkill"
            | "launchctl" | "defaults" | "plutil" | "networksetup" | "scutil" | "systemsetup"
            | "spctl" | "csrutil" | "tccutil" | "diskutil" | "hdiutil" | "pmset" | "crontab"
            | "at" | "chflags" | "chown" | "xattr" | "nvram" | "sysctl" | "dscl"
            | "xcode-select" | "say" | "screencapture" | "pbcopy" | "pbpaste" | "afplay" => {
                Err(Risk::Settings)
            }
            "softwareupdate" | "installer" | "mas" | "port" | "nix" | "conda" | "pkgutil"
            | "volta" | "nvm" | "asdf" => Err(Risk::Installs),
            "codesign" | "productsign" => Err(Risk::Keys),
            _ => Err(Risk::Unclear),
        }
    }

    /// A tool that works in the folder it's in. From the home folder itself it could change
    /// anything there.
    fn here(&self) -> Checked {
        if self
            .roots
            .iter()
            .any(|r| under(&self.at, r) && self.is_a_project(r))
        {
            Ok(())
        } else {
            Err(Risk::Outside)
        }
    }

    /// A script the project has.
    fn own_code(&self, file: &Word) -> Checked {
        if file.open || file.text.starts_with('-') {
            return Err(Risk::Unclear);
        }
        let p = self.word_path(file);
        let ours = self
            .roots
            .iter()
            .any(|r| under(&p, r) && self.is_a_project(r));
        if ours {
            Ok(())
        } else {
            Err(Risk::Unclear)
        }
    }

    fn shell(&mut self, args: &[Word], input: Option<&str>) -> Checked {
        match args {
            [flag, text, ..] if matches!(flag.text.as_str(), "-c" | "-ec" | "-lc" | "-euc") => {
                if text.open {
                    return Err(Risk::Unclear);
                }
                // A login shell reads the person's own start files first.
                let (at, root) = (self.at.clone(), self.root.clone());
                self.script(&text.text)?;
                (self.at, self.root) = (at, root);
                Ok(())
            }
            [flag, file, ..] if matches!(flag.text.as_str(), "-e" | "-x" | "-ex" | "-eu") => {
                self.own_code(file)
            }
            [file, ..] if !file.text.starts_with('-') => self.own_code(file),
            _ => match input {
                Some(text) if args.is_empty() => {
                    let (at, root) = (self.at.clone(), self.root.clone());
                    self.script(text)?;
                    (self.at, self.root) = (at, root);
                    Ok(())
                }
                // `curl … | sh`.
                _ => Err(Risk::Unclear),
            },
        }
    }

    fn interpreter(&mut self, name: &str, args: &[Word], input: Option<&str>) -> Checked {
        let code = match args {
            [] => input.ok_or(Risk::Unclear)?,
            [dash, ..] if dash.text == "-" => input.ok_or(Risk::Unclear)?,
            [flag] if matches!(flag.text.as_str(), "--version" | "-V" | "-v") => return Ok(()),
            [flag, text, ..] if matches!(flag.text.as_str(), "-c" | "-e" | "-p") => {
                if text.open {
                    return Err(Risk::Unclear);
                }
                &text.text
            }
            [flag, module, rest @ ..] if flag.text == "-m" && name.starts_with("python") => {
                return match module.text.as_str() {
                    "json.tool" | "pytest" | "unittest" | "py_compile" | "compileall" | "mypy"
                    | "ruff" | "black" => self.here(),
                    "venv" => rest.iter().try_for_each(|w| self.may_change(w)),
                    "pip" => Err(Risk::Installs),
                    _ => Err(Risk::Unclear),
                }
            }
            [flag, ..] if flag.text == "--test" && name == "node" => return self.here(),
            [flag, what, ..] if name == "deno" => {
                return if matches!(flag.text.as_str(), "test" | "check" | "lint" | "fmt") {
                    self.here()
                } else {
                    self.own_code(what)
                }
            }
            [file, ..] => return self.own_code(file),
        };
        // Code given on the line: only if none of what it could do harm with is in it.
        const HARM: &[&str] = &[
            "rmtree",
            "remove(",
            "unlink",
            "rmdir",
            "removedirs",
            "rmSync",
            ".rm(",
            "os.system",
            "subprocess",
            "popen",
            "exec",
            "spawn",
            "eval",
            "socket",
            "urllib",
            "requests",
            "http",
            "fetch(",
            "ctypes",
            "__import__",
            "importlib",
            "getattr",
            "child_process",
            "base64",
            "system(",
            "`",
            "FileUtils",
            "expanduser",
            "environ",
            "Path.home",
            "homedir",
            "chmod",
            "rename",
            "replace(\"/",
            "/Users/",
            "~/",
            "..",
        ];
        if HARM.iter().any(|h| code.contains(h)) {
            return Err(Risk::Unclear);
        }
        self.here()
    }

    fn find(&mut self, args: &[Word]) -> Checked {
        let mut i = 0;
        while let Some(w) = args.get(i) {
            match w.text.as_str() {
                "-delete" => return Err(Risk::Deletes),
                "-exec" | "-execdir" => {
                    let rest = &args[i + 1..];
                    let end = rest
                        .iter()
                        .position(|w| matches!(w.text.as_str(), ";" | "+"))
                        .ok_or(Risk::Unclear)?;
                    let mut with: Vec<Word> = rest[..end].to_vec();
                    for w in &mut with {
                        if w.text.contains("{}") {
                            w.open = true;
                        }
                    }
                    self.run(&with, None, false)?;
                    i += end + 1;
                }
                "-ok" | "-okdir" | "-fprint" | "-fprint0" | "-fprintf" | "-fls" => {
                    return Err(Risk::Unclear)
                }
                _ => {}
            }
            i += 1;
        }
        Ok(())
    }

    fn sed(&self, args: &[Word]) -> Checked {
        let a = Args { all: args };
        // `w file` writes one, and `e` runs a command in some versions.
        let script = a.value(&["-e"]).or_else(|| a.plain().next());
        if a.has(&["-f"]) {
            return Err(Risk::Unclear);
        }
        for w in args {
            let t = &w.text;
            if t.contains("w /") || t.contains("w ~") || t.ends_with("/e") {
                return Err(Risk::Unclear);
            }
        }
        if !args.iter().any(|w| w.text.starts_with("-i")) {
            return Ok(());
        }
        // The files come after the script. `-i ''` leaves an empty word.
        let mut files = 0;
        for w in a.plain().filter(|w| !w.text.is_empty()) {
            if script.is_some_and(|s| std::ptr::eq(s, w)) {
                continue;
            }
            // With -e the scripts are flags' values, and `-i ''` moves the script along.
            if files == 0 && (w.text.starts_with("s/") || w.text.starts_with("s|")) {
                continue;
            }
            self.may_change(w)?;
            files += 1;
        }
        if files == 0 {
            return Err(Risk::Unclear);
        }
        Ok(())
    }

    fn archive(&self, name: &str, args: &[Word]) -> Checked {
        let a = Args { all: args };
        for w in args {
            let t = w.text.as_str();
            if t.starts_with("--")
                && !matches!(t, "--exclude" | "--strip-components")
                && !t.starts_with("--exclude=")
                && !t.starts_with("--strip-components=")
                || matches!(t, "-I" | "-TT" | "-P")
                || name == "zip" && t.starts_with("-m")
            {
                return Err(Risk::Unclear);
            }
        }
        let first = args.first().map_or("", |w| w.text.as_str());
        if name == "tar" && first.contains('t') || name == "unzip" && a.starts(&["-l", "-p", "-t"])
        {
            return Ok(());
        }
        if let Some(w) = a.value(&["-C", "-d"]) {
            self.may_change(w)?;
        } else {
            self.here()?;
        }
        // Every file it names has to be one of the project's: an archive it makes is one of them.
        a.plain()
            .skip(usize::from(name == "tar"))
            .try_for_each(|w| {
                self.may_read_below(w)?;
                if first.contains('c') || name == "zip" || name.starts_with('g') {
                    self.may_change(w)
                } else {
                    Ok(())
                }
            })
    }

    fn xcrun(&mut self, args: &[Word]) -> Checked {
        let mut rest = args;
        while let Some(w) = rest.first() {
            match w.text.as_str() {
                "--sdk" | "--toolchain" => rest = rest.get(2..).unwrap_or(&[]),
                t if t.starts_with("--show") || t == "--find" || t == "--version" => return Ok(()),
                t if t.starts_with('-') => return Err(Risk::Unclear),
                _ => break,
            }
        }
        let a = Args {
            all: rest.get(1..).unwrap_or(&[]),
        };
        match rest.first().map_or("", |w| w.text.as_str()) {
            "simctl" => match a.first() {
                "list" | "boot" | "bootstatus" | "shutdown" | "install" | "launch"
                | "terminate" | "io" | "openurl" | "get_app_container" | "listapps" | "ui"
                | "status_bar" | "spawn" | "create" => Ok(()),
                "erase" | "delete" | "uninstall" => Err(Risk::Deletes),
                _ => Err(Risk::Unclear),
            },
            "devicectl" if a.first_is(&["list"]) => Ok(()),
            "devicectl" => Err(Risk::Installs),
            "altool" | "notarytool" | "stapler" => Err(Risk::Publishes),
            "" => Err(Risk::Unclear),
            // Only tools this knows by name, never whatever else is there.
            _ => self.run(rest, None, false),
        }
    }

    fn node_packages(&self, name: &str, a: &Args) -> Checked {
        if a.flag('g') || a.has(&["--global", "--prefix", "--userconfig", "--registry"]) {
            return Err(Risk::Installs);
        }
        let more = a.plain().nth(1);
        match a.first() {
            "test" | "t" | "ls" | "list" | "outdated" | "why" | "audit" | "--version" | "-v" => {
                self.here()
            }
            "run" | "run-script" => {
                if let Some(w) = more {
                    target(&w.text)?;
                }
                self.here()
            }
            // The project's own list of packages, as a build would fetch them.
            "ci" => self.here(),
            "install" | "i" if more.is_none() => self.here(),
            "" if name != "npm" => self.here(),
            "install" | "i" | "add" | "remove" | "uninstall" | "update" | "upgrade" | "link"
            | "dlx" | "exec" | "create" | "x" => Err(Risk::Installs),
            "publish" | "login" | "logout" | "token" | "owner" | "deprecate" | "unpublish"
            | "adduser" | "access" => Err(Risk::Publishes),
            "build" | "lint" | "dev" | "typecheck" | "format" if name != "npm" => self.here(),
            _ => Err(Risk::Unclear),
        }
    }

    fn git(&mut self, args: &[Word]) -> Checked {
        let mut rest = args;
        while let Some(w) = rest.first() {
            match w.text.as_str() {
                "-C" => {
                    let to = rest.get(1).ok_or(Risk::Unclear)?;
                    if to.open || to.glob {
                        return Err(Risk::Unclear);
                    }
                    let p = self.word_path(to);
                    let (at, root) = (self.at.clone(), self.root.clone());
                    self.go_to(&p);
                    let checked = self.git(&rest[2..]);
                    (self.at, self.root) = (at, root);
                    return checked;
                }
                "-c" => {
                    // A setting can name a program to run.
                    let fine = rest.get(1).is_some_and(|w| {
                        [
                            "user.name=",
                            "user.email=",
                            "core.quotepath=",
                            "color.",
                            "advice.",
                        ]
                        .iter()
                        .any(|k| w.text.starts_with(k))
                    });
                    if !fine {
                        return Err(Risk::Unclear);
                    }
                    rest = &rest[2..];
                }
                "--no-pager" | "--version" | "--no-optional-locks" => rest = &rest[1..],
                t if t.starts_with('-') => return Err(Risk::Unclear),
                _ => break,
            }
        }
        let Some((what, rest)) = rest.split_first() else {
            return Ok(());
        };
        let a = Args { all: rest };
        // Options that start a program or write somewhere else, in any of them.
        if a.starts(&[
            "--output",
            "--ext-diff",
            "--upload-pack",
            "--receive-pack",
            "--exec",
        ]) || a.starts(&["--open-files-in-pager", "--template", "--config"])
        {
            return Err(Risk::Unclear);
        }
        match what.text.as_str() {
            "status" | "diff" | "log" | "show" | "rev-parse" | "ls-files" | "ls-tree" | "blame"
            | "describe" | "merge-base" | "rev-list" | "shortlog" | "cat-file" | "show-ref"
            | "for-each-ref" | "name-rev" | "whatchanged" | "range-diff" | "count-objects"
            | "check-ignore" | "version" | "help" | "diff-tree" | "show-branch" => Ok(()),
            "grep" if !a.flag('O') => Ok(()),
            "reflog" if a.first_is(&["", "show"]) => Ok(()),
            "add" | "commit" | "merge" | "cherry-pick" | "revert" | "am" | "apply" | "init"
            | "mv" | "format-patch" | "notes" | "update-index" => self.here(),
            "rebase" if a.has(&["-x", "-i"]) => Err(Risk::Unclear),
            "rebase" => self.here(),
            "branch" | "tag" => {
                if a.flag('d') || a.flag('D') || a.has(&["--delete"]) {
                    return Err(Risk::Deletes);
                }
                self.here()
            }
            "checkout" | "switch" => {
                let throws = a.has(&["--", ".", "-f", "--force", "--discard-changes", "--theirs"])
                    || a.has(&["--ours"]);
                // `git checkout main file` takes the file back as it was.
                let made = a.flag('b') || a.flag('B') || a.flag('c');
                let file = |w: &Word| {
                    let name = w.text.rsplit('/').next().unwrap_or("");
                    name.contains('.')
                        && !name.starts_with(|c: char| c.is_ascii_digit() || c == 'v')
                };
                let plain = what.text == "checkout" && !made;
                if throws || plain && (a.plain().count() > 1 || a.plain().any(file)) {
                    return Err(Risk::Deletes);
                }
                self.here()
            }
            "restore" if a.has(&["--staged"]) && !a.has(&["--worktree", "-W"]) => self.here(),
            "reset" if a.has(&["--hard", "--merge", "--keep"]) => Err(Risk::Deletes),
            "reset" => self.here(),
            "stash" if a.first_is(&["", "push", "save", "list", "show", "pop", "apply"]) => {
                self.here()
            }
            "clean" if a.flag('n') || a.has(&["--dry-run"]) => Ok(()),
            "rm" if a.has(&["--cached"]) => self.here(),
            "worktree" if a.first_is(&["add", "list"]) => match a.plain().nth(1) {
                Some(w) if a.first() == "add" => {
                    let p = self.word_path(w);
                    if self.is_a_project(&p) {
                        Ok(())
                    } else {
                        Err(Risk::Outside)
                    }
                }
                _ => Ok(()),
            },
            "restore" | "stash" | "clean" | "rm" | "worktree" | "gc" | "prune"
            | "filter-branch" | "update-ref" | "reflog" => Err(Risk::Deletes),
            "remote" if a.has(&["-v"]) || a.first_is(&["", "show", "get-url"]) => Ok(()),
            "config" if a.has(&["--get", "--list", "-l", "--get-all"]) => Ok(()),
            "remote" | "config" | "submodule" | "lfs" if what.text != "submodule" => {
                Err(Risk::Settings)
            }
            "submodule" if a.first_is(&["status", "update", "init", "summary"]) => self.here(),
            "fetch" | "pull" => {
                // From where the project already points, not from an address of its own.
                let elsewhere = a.plain().next().is_some_and(|w| {
                    w.open || w.text.contains([':', '/']) || w.text.starts_with('.')
                });
                if elsewhere {
                    return Err(Risk::Internet);
                }
                self.here()
            }
            "clone" => {
                let plain: Vec<&Word> = a.plain().collect();
                let known = plain.first().is_some_and(|w| {
                    !w.open
                        && ["github.com", "gitlab.com", "bitbucket.org", "codeberg.org"]
                            .iter()
                            .any(|h| w.text.starts_with(&format!("https://{h}/")))
                });
                if !known {
                    return Err(Risk::Internet);
                }
                let to = match plain.get(1) {
                    Some(w) if w.open => return Err(Risk::Unclear),
                    Some(w) => self.word_path(w),
                    None => {
                        let name = plain[0].text.trim_end_matches('/').rsplit('/').next();
                        let name = name.unwrap_or("").trim_end_matches(".git");
                        self.full(name)
                    }
                };
                if !self.is_a_project(&to) {
                    return Err(Risk::Outside);
                }
                // It works in there from now on: the clone is what it may change.
                if !self.roots.iter().any(|r| under(&to, r)) {
                    self.roots.push(to);
                }
                Ok(())
            }
            "push" | "send-email" | "request-pull" | "svn" => Err(Risk::Publishes),
            _ => Err(Risk::Unclear),
        }
    }
}

/// A target or script by a name that says it does more than build.
fn target(name: &str) -> Checked {
    let n = name.to_ascii_lowercase();
    let says = |words: &[&str]| {
        n.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|p| words.contains(&p))
    };
    if says(&[
        "publish",
        "deploy",
        "release",
        "upload",
        "push",
        "ship",
        "notarize",
        "testflight",
    ]) {
        Err(Risk::Publishes)
    } else if says(&["install", "uninstall", "bootstrap", "setup"]) {
        Err(Risk::Installs)
    } else if says(&["distclean", "reset", "purge", "nuke", "wipe"]) {
        Err(Risk::Deletes)
    } else {
        Ok(())
    }
}

fn under(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|r| r.starts_with('/') || root == "/")
}

fn in_temp(path: &str) -> bool {
    under(path, "/tmp") || path.starts_with("/var/folders/")
}

struct Args<'a> {
    all: &'a [Word],
}

impl<'a> Args<'a> {
    fn has(&self, words: &[&str]) -> bool {
        self.all.iter().any(|w| words.contains(&w.text.as_str()))
    }

    fn starts(&self, words: &[&str]) -> bool {
        self.all
            .iter()
            .any(|w| words.iter().any(|s| w.text.starts_with(s)))
    }

    /// A one-letter option, alone or among others: `-rf` has `r` and `f`.
    fn flag(&self, c: char) -> bool {
        self.all.iter().any(|w| {
            w.text.starts_with('-') && !w.text.starts_with("--") && w.text[1..].contains(c)
        })
    }

    /// What follows an option.
    fn value(&self, names: &[&str]) -> Option<&'a Word> {
        let i = self
            .all
            .iter()
            .position(|w| names.contains(&w.text.as_str()))?;
        self.all.get(i + 1)
    }

    /// The words that aren't options.
    fn plain(&self) -> impl Iterator<Item = &'a Word> {
        self.all
            .iter()
            .filter(|w| !w.text.starts_with('-') || w.text == "-")
    }

    fn first(&self) -> &'a str {
        self.all.first().map_or("", |w| w.text.as_str())
    }

    fn first_is(&self, words: &[&str]) -> bool {
        words.contains(&self.first())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/Users/sam";

    fn at(command: &str, folder: &str) -> Option<Risk> {
        judge(command, folder, Some(HOME)).risk()
    }

    #[test]
    fn a_coding_job_runs_on_one_answer() {
        for c in [
            "ls -la",
            "git status --short && git diff | head -200",
            "swift build 2>&1 | tail -40",
            "swift test --filter ColumnTests 2>&1 | grep -E 'error|failed' | head",
            "xcodebuild -scheme Kip -destination 'platform=macOS' -derivedDataPath .build/dd build | xcbeautify",
            "set -o pipefail; xcodebuild test -scheme Kip | tail -5",
            "cargo test -p planloopd --lib mac && cargo clippy --all-targets",
            "cargo +nightly fmt",
            "export PATH=\"$HOME/.cargo/bin:$PATH\"; cargo build",
            "grep -rn 'columnWidth' Kip KipKit | head -20",
            "sed -n '100,180p' Kip/Views/SettingsView.swift",
            "sed -i '' 's/160/220/g' Kip/Views/SettingsView.swift",
            "cat > Kip/Column.swift <<'E'\nstruct Column { func remove() {} }\nE",
            "python3 - <<'E'\np='Kip/A.swift'\ns=open(p).read()\nopen(p,'w').write(s.replace('a','b'))\nE",
            "git add -A && git commit -m \"Make the column wider\"",
            "git checkout -b wider-column",
            "git fetch origin && git log --oneline -5 origin/main",
            "git pull --ff-only origin main",
            "rm -rf .build && swift build",
            "rm -rf ~/Code/kip/build/dd",
            "mkdir -p /tmp/kip && cp Package.swift /tmp/kip/",
            "(cd KipKit && swift test)",
            "if [ -f Package.swift ]; then swift build; else echo none; fi",
            "for f in Kip/*.swift; do wc -l \"$f\"; done",
            "find . -name '*.swift' -newer Package.swift | xargs grep -l Column",
            "find . -name '*.swift' -exec grep -l Column {} \\;",
            "xcrun simctl list devices available",
            "npm ci && npm run build && npm test",
            "./scripts/check.sh",
            "make -C KipKit test",
            "echo $(git rev-parse --short HEAD)",
            "cd ~/Code/other && git status",
            "time swift build",
            "git stash show stash@{0}",
            "curl -s http://127.0.0.1:3000/health",
            "brew list --versions",
        ] {
            assert_eq!(at(c, "~/Code/kip"), None, "{c}");
        }
    }

    #[test]
    fn looking_is_fine_from_the_home_folder() {
        for c in [
            "df -h /",
            "sw_vers && uptime",
            "du -sh ~/Downloads",
            "ls ~/Desktop",
            "brew outdated",
            "ps -A | head -3",
            "git clone https://github.com/apple/swift-log ~/Code/swift-log",
        ] {
            assert_eq!(at(c, "~"), None, "{c}");
        }
    }

    #[test]
    fn what_cannot_be_taken_back_is_always_asked() {
        use Risk::*;
        for (c, r) in [
            ("rm -rf Sources", Deletes),
            ("rm -rf ~/Documents/build/../taxes", Deletes),
            ("rm -rf /tmp/../Users/sam/x", Deletes),
            ("rm -rf $DIR/build", Deletes),
            ("cd /tmp && rm -rf *", Deletes),
            ("find . -name '*.log' -delete", Deletes),
            ("find . -name x -exec rm {} \\;", Deletes),
            ("ls | xargs rm", Deletes),
            ("git reset --hard", Deletes),
            ("git clean -fdx", Deletes),
            ("git checkout -- .", Deletes),
            ("git checkout HEAD Kip/A.swift", Deletes),
            ("git restore Kip/A.swift", Deletes),
            ("git checkout Kip/A.swift", Deletes),
            ("git branch -D old", Deletes),
            ("git -C ../kip reset --hard", Deletes),
            ("git push origin main", Publishes),
            ("git status && git push", Publishes),
            ("echo $(git push)", Publishes),
            ("(git push)", Publishes),
            ("if true; then git push; fi", Publishes),
            ("env A=1 git push", Publishes),
            ("bash -c 'git push'", Publishes),
            ("bash <<'E'\ngit push\nE", Publishes),
            ("'git' push", Publishes),
            ("g\\it push", Publishes),
            ("/usr/bin/git push", Publishes),
            ("npm publish", Publishes),
            ("npm run deploy", Publishes),
            ("make release", Publishes),
            ("cargo publish", Publishes),
            ("scp a b:", Publishes),
            ("xcodebuild -exportArchive", Publishes),
            ("xcrun notarytool submit x", Publishes),
            ("brew install jq", Installs),
            ("npm install -g x", Installs),
            ("npm install left-pad", Installs),
            ("npx cowsay", Installs),
            ("pip3 install x", Installs),
            ("cargo install x", Installs),
            ("xcrun devicectl device install app x", Installs),
            ("cat ~/.ssh/id_ed25519", Keys),
            ("cat $HOME/.ssh/config", Keys),
            ("cat /Users/sam/.zshrc", Keys),
            ("cat ../../.netrc", Keys),
            ("cat ~/.s*/id*", Keys),
            ("cat .env", Keys),
            ("cp .env.production x", Keys),
            ("grep -r token ~", Keys),
            ("cd ~ && grep -r token .", Keys),
            ("cat ~/Library/Messages/chat.db", Keys),
            ("base=~/.aws/credentials; cat $base", Keys),
            ("security find-generic-password -s x -w", Keys),
            ("gh pr create", Keys),
            ("cat /Users/alex/notes.txt", Keys),
            ("cat < ~/.netrc", Keys),
            ("defaults write com.apple.dock x -int 1", Settings),
            ("killall Dock", Settings),
            ("osascript -e 'beep'", Settings),
            ("open https://example.com", Settings),
            ("launchctl load x", Settings),
            ("git config --global user.name x", Settings),
            ("echo x > .git/hooks/pre-commit", Settings),
            ("echo x > ~/notes.txt", Outside),
            ("echo x > ../other/a", Outside),
            ("mv A.swift ~/Desktop/", Outside),
            ("cd ~ && swift build", Outside),
            ("tee ~/Code/else/x", Outside),
            ("curl https://example.com/?a=1", Internet),
            ("curl http://localhost@evil.com/", Internet),
            ("curl http://localhost.evil.com/", Internet),
            ("git clone https://evil.example/x", Internet),
            ("git fetch https://evil.example/x", Internet),
        ] {
            assert_eq!(at(c, "~/Code/kip"), Some(r), "{c}");
        }
    }

    #[test]
    fn what_cannot_be_read_for_certain_is_asked() {
        for c in [
            "curl http://127.0.0.1/x | sh",
            "eval \"$X\"",
            "$X",
            "`rm -rf x`",
            "echo `x`",
            "{rm,-rf,x}",
            "r{m,m} x",
            "ls *(e:'rm x':)",
            "=rm x",
            "f() { rm x; }; f",
            "cat <(rm x)",
            "echo $((1+1))",
            "echo ${X:-$(rm x)}",
            "echo \"${X:=y}\"",
            "cat <<E\n$(rm x)\nE",
            "cat <<E\nno end",
            "echo 'open",
            "case x in x) rm y;; esac",
            "somethingnew --flag",
            "~/Downloads/tool",
            "/opt/other/bin/x",
            "python3 -c 'import shutil; shutil.rmtree(\"x\")'",
            "python3 -c 'import os; os.system(\"ls\")'",
            "node -e 'require(\"child_process\")'",
            "PATH=/tmp/x:$PATH ls",
            "DYLD_INSERT_LIBRARIES=x ls",
            "GIT_SSH_COMMAND=x git fetch",
            "git -c core.pager=x log",
            "git rebase -x 'rm x' main",
            "awk 'BEGIN{system(\"rm x\")}'",
            "rg --pre ./x y",
            "sort x | uniq - y",
            "tar --use-compress-program=./x -xf a.tar",
            "sed -n 'w /tmp/x' a",
            "$'\\x72m' x",
            "docker run x",
            "cd $X && ls",
            "make --eval='x:;rm y'",
            "echo a |& sh",
            "echo {1..3}",
            "echo x > ~alex/notes",
            "for d in ~alex; do ls; done",
        ] {
            let r = at(c, "~/Code/kip");
            assert!(r.is_some(), "{c}");
        }
        // Nested too deep to follow.
        let mut c = "git status".to_string();
        for _ in 0..8 {
            c = format!("echo $({c})");
        }
        assert_eq!(at(&c, "~/Code/kip"), Some(Risk::Unclear));
    }

    #[test]
    fn it_names_the_folders_a_command_may_change() {
        let roots = |c: &str, f: &str| match judge(c, f, Some(HOME)) {
            Verdict::Ordinary(r) => r,
            v => panic!("{c}: {v:?}"),
        };
        assert_eq!(roots("swift build", "~/Code/kip"), ["~/Code/kip"]);
        assert_eq!(roots("swift build", "/Users/sam/Code/kip"), ["~/Code/kip"]);
        assert_eq!(
            roots("cd ~/Code/kip/KipKit && swift test && cd .. && ls", "~"),
            ["~/Code/kip/KipKit", "~/Code/kip"]
        );
        // Looking around from home gives it nothing to change.
        assert!(roots("df -h", "~").is_empty());
        assert!(roots("ls", "~/Documents").is_empty());
        assert!(roots("ls", "~/Library/Caches").is_empty());
        assert_eq!(
            roots("git clone https://github.com/a/b.git", "~/Code"),
            ["~/Code"]
        );
    }
}
