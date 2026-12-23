//! Classifiers for planner `## Verify` commands (#115).
//!
//! With `workflows.coding.verify.planner_commands: auto` (the default) and the `exeat.exec`
//! tool policy set to allow, a command the planner proposes may run without an approval
//! prompt. Which commands qualify depends on where the run works:
//!
//! - **Shared, legacy and attached project workspaces**: only commands that
//!   [`is_read_only_check`] can show read or check files and nothing else: `test -s
//!   index.html`, `grep -q total index.html`, `node --check split-check.js`. Every other
//!   command (installs, writes, network, running project code such as `node --test`,
//!   `node -e` or `node -p`, anything this parser does not understand) still asks.
//! - **Isolated per-conversation workspaces** (`PLANLOOP_HOME/workspaces/<conv>`, mounted
//!   in the sandbox at `/work`): additionally commands that [`is_sandbox_local_check`]
//!   accepts. These may run project code (`node --test tests/x.test.js`, `node -e '...'`,
//!   `cargo test`, `pytest`, `npm test`) because the owner trusts the exeat container and
//!   its egress policy as the boundary for a workspace that holds nothing but this
//!   conversation's files. Installs, network programs, paths outside the workspace and
//!   shell features that hide what runs still ask.
//!
//! The commands run inside the exeat sandbox either way; this only decides whether a person
//! is asked first.
//!
//! The read-only rules are deliberately narrow:
//! - The command is split into simple commands joined by `&&` only. Any other shell feature
//!   outside quotes (`;`, `|`, `||`, `&`, redirection `<` `>`, `$`, backticks, `(`, `)`,
//!   `{`, `}`, `[`, `]`, `\`, `~`, `!`, `#`, newlines, and the glob characters `*` `?`) makes
//!   the command ask. Inside double quotes `$`, backticks and `\` also make it ask. Unbalanced
//!   quotes ask.
//! - Each simple command starts with an allowlisted program, named bare (no path, no quotes,
//!   no `VAR=value` prefix). Its options must each be on an exact per-program allowlist of
//!   flags that cannot write, read a file named by the option, run other programs or follow
//!   forever. GNU long-option abbreviations are not accepted. Quoting never turns an option
//!   into an operand; `--` ends the options.
//! - Path operands stay inside the project: no absolute paths, no `..`.
//!
//! The sandbox-local rules are described on [`is_sandbox_local_check`].
//!
//! Every command that runs without a person approving it, by either classifier, is run with a
//! fixed system `PATH` (see `coding::wrap_system_verify_command`), so a project file such as
//! `node_modules/.bin/grep` or `.kip-tools/bin/node` cannot stand in for the real program.

/// Whether `cmd` only reads or checks files (see the module docs). `false` means "ask".
pub fn is_read_only_check(cmd: &str) -> bool {
    let cmd = without_leading_bang(cmd);
    let Some(segments) = split_simple_commands(cmd) else {
        return false;
    };
    !segments.is_empty()
        && segments
            .iter()
            .all(|words| !words.is_empty() && simple_command_is_read_only(words))
}

/// A check that something is absent (`! grep -q 1e63e9 index.html`) reads as much as the same
/// check without the `!` (planloop#149). One `!` as its own word at the very start is dropped;
/// a `!` anywhere else is still shell syntax this parser refuses.
fn without_leading_bang(cmd: &str) -> &str {
    let t = cmd.trim_start();
    match t.strip_prefix('!') {
        Some(rest) if rest.starts_with([' ', '\t']) && !rest.trim_start().starts_with('!') => {
            rest.trim_start()
        }
        _ => cmd,
    }
}

/// One shell word: its text after quote removal, and whether any part of it was quoted.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Word {
    text: String,
    quoted: bool,
}

/// Split into simple commands joined by `&&`, each a list of words. `None` for anything this
/// small parser does not accept, including any unquoted glob character: quoting is tracked
/// per character, so `a''*` (where only the empty string is quoted) still asks.
fn split_simple_commands(cmd: &str) -> Option<Vec<Vec<Word>>> {
    let mut segments: Vec<Vec<Word>> = Vec::new();
    let mut words: Vec<Word> = Vec::new();
    let mut cur = String::new();
    let mut cur_quoted = false;
    let mut in_word = false;
    let mut chars = cmd.trim().chars();
    let finish_word =
        |words: &mut Vec<Word>, cur: &mut String, cur_quoted: &mut bool, in_word: &mut bool| {
            if *in_word {
                words.push(Word {
                    text: std::mem::take(cur),
                    quoted: *cur_quoted,
                });
                *cur_quoted = false;
                *in_word = false;
            }
        };
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                cur_quoted = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(ch) if ch.is_control() && ch != '\t' => return None,
                        Some(ch) => cur.push(ch),
                        None => return None,
                    }
                }
            }
            '"' => {
                in_word = true;
                cur_quoted = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('$' | '`' | '\\') | None => return None,
                        Some(ch) if ch.is_control() && ch != '\t' => return None,
                        Some(ch) => cur.push(ch),
                    }
                }
            }
            ' ' | '\t' => finish_word(&mut words, &mut cur, &mut cur_quoted, &mut in_word),
            '&' => {
                if chars.next() != Some('&') {
                    return None;
                }
                finish_word(&mut words, &mut cur, &mut cur_quoted, &mut in_word);
                if words.is_empty() {
                    return None;
                }
                segments.push(std::mem::take(&mut words));
            }
            // Unquoted shell syntax, expansions and globs (`*`, `?`, `[`).
            ';' | '|' | '<' | '>' | '$' | '`' | '(' | ')' | '{' | '}' | '[' | ']' | '\\' | '~'
            | '!' | '#' | '*' | '?' | '\n' | '\r' => return None,
            c if c.is_control() => return None,
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    finish_word(&mut words, &mut cur, &mut cur_quoted, &mut in_word);
    if words.is_empty() {
        // Empty command, or a trailing `&&`.
        return None;
    }
    segments.push(words);
    Some(segments)
}

/// A path-like operand that stays inside the project: not absolute, no `..` segment, and not
/// an option.
fn is_project_path(arg: &str) -> bool {
    !arg.is_empty()
        && !arg.starts_with('-')
        && !arg.starts_with('/')
        && !arg.split('/').any(|seg| seg == "..")
        && !arg.contains('=')
}

/// A word that the program will parse as an option: after quote removal it starts with `-`
/// and is not exactly `-`. Quotes do not matter to the program.
fn is_option(arg: &str) -> bool {
    arg.starts_with('-') && arg != "-"
}

/// What an option that takes a value accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Val {
    /// A plain decimal number, optionally with a leading `+` or `-`.
    Num,
    /// Any text (a format string).
    Text,
    /// Any text, and it is grep's pattern (so the first operand is a file, not the pattern).
    Pattern,
}

impl Val {
    fn accepts(self, v: &str) -> bool {
        match self {
            Val::Num => {
                let digits = v.strip_prefix(['+', '-']).unwrap_or(v);
                !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
            }
            Val::Text | Val::Pattern => true,
        }
    }
}

/// Exact option allowlist for one program.
struct OptSpec {
    /// Short flags without a value; may be bundled (`-nqc`).
    short: &'static [char],
    /// Short flags with a value (`-n5`, `-n 5`, `-qn5`).
    short_val: &'static [(char, Val)],
    /// Long flags without a value, matched exactly.
    long: &'static [&'static str],
    /// Long flags with a value (`--lines=5`, `--lines 5`), matched exactly.
    long_val: &'static [(&'static str, Val)],
}

/// Options checked against `spec`, and the operands left over.
struct Parsed<'a> {
    operands: Vec<&'a str>,
    /// An option (`-e`, `--regexp`) supplied grep's pattern.
    pattern_option: bool,
}

/// Validate every option in `args` against `spec`. `None` if any option is unknown, is a GNU
/// abbreviation, or has a bad value.
fn parse_options<'a>(args: &'a [Word], spec: &OptSpec) -> Option<Parsed<'a>> {
    let mut operands = Vec::new();
    let mut pattern_option = false;
    let mut end_of_options = false;
    let mut i = 0;
    while i < args.len() {
        let t = args[i].text.as_str();
        i += 1;
        if end_of_options || !is_option(t) {
            operands.push(t);
            continue;
        }
        if t == "--" {
            end_of_options = true;
            continue;
        }
        if let Some(long) = t.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (long, None),
            };
            if spec.long.contains(&name) {
                if inline.is_some() {
                    return None;
                }
                continue;
            }
            let &(_, kind) = spec.long_val.iter().find(|(n, _)| *n == name)?;
            let value = match inline {
                Some(v) => v,
                None => {
                    let v = args.get(i)?.text.as_str();
                    i += 1;
                    v
                }
            };
            if !kind.accepts(value) {
                return None;
            }
            pattern_option |= kind == Val::Pattern;
            continue;
        }
        // Short option bundle such as `-nq` or `-qn5`.
        let body = &t[1..];
        for (j, c) in body.char_indices() {
            if spec.short.contains(&c) {
                continue;
            }
            let &(_, kind) = spec.short_val.iter().find(|(f, _)| *f == c)?;
            let rest = &body[j + c.len_utf8()..];
            let value = if rest.is_empty() {
                let v = args.get(i)?.text.as_str();
                i += 1;
                v
            } else {
                rest
            };
            if !kind.accepts(value) {
                return None;
            }
            pattern_option |= kind == Val::Pattern;
            break;
        }
    }
    Some(Parsed {
        operands,
        pattern_option,
    })
}

const CAT: OptSpec = OptSpec {
    short: &['A', 'b', 'e', 'E', 'n', 's', 't', 'T', 'u', 'v'],
    short_val: &[],
    long: &[
        "number",
        "number-nonblank",
        "show-all",
        "show-ends",
        "show-nonprinting",
        "show-tabs",
        "squeeze-blank",
    ],
    long_val: &[],
};

/// `head`; `tail` uses the same list, which has no follow option (`-f`, `-F`, `--follow`,
/// `--retry`, `-s`/`--sleep-interval`, `--pid`).
const HEAD_TAIL: OptSpec = OptSpec {
    short: &['q', 'v'],
    short_val: &[('n', Val::Num), ('c', Val::Num)],
    long: &["quiet", "silent", "verbose"],
    long_val: &[("lines", Val::Num), ("bytes", Val::Num)],
};

/// Not `--files0-from`, which reads file names from a file.
const WC: OptSpec = OptSpec {
    short: &['c', 'm', 'l', 'L', 'w'],
    short_val: &[],
    long: &["bytes", "chars", "lines", "max-line-length", "words"],
    long_val: &[],
};

const LS: OptSpec = OptSpec {
    short: &[
        'a', 'A', 'l', '1', 'h', 'd', 'R', 'r', 't', 'S', 'F', 'p', 'i', 'n', 'g', 'o', 'C', 'x',
        'm', 'Q', 's', 'k',
    ],
    short_val: &[],
    long: &[
        "all",
        "almost-all",
        "human-readable",
        "recursive",
        "reverse",
        "directory",
        "classify",
        "inode",
        "size",
    ],
    long_val: &[],
};

const STAT: OptSpec = OptSpec {
    short: &['L', 't', 'f'],
    short_val: &[('c', Val::Text)],
    long: &["dereference", "terse", "file-system"],
    long_val: &[("format", Val::Text), ("printf", Val::Text)],
};

const CMP: OptSpec = OptSpec {
    short: &['l', 's', 'b'],
    short_val: &[('n', Val::Num), ('i', Val::Num)],
    long: &["verbose", "silent", "quiet", "print-bytes"],
    long_val: &[("bytes", Val::Num), ("ignore-initial", Val::Num)],
};

/// Not `-o`/`--output` (writes), `--from-file`/`--to-file`, `-x`/`-X`/`--exclude-from`,
/// `-l`/`--paginate` (runs `pr`), or any option with a value.
const DIFF: OptSpec = OptSpec {
    short: &[
        'u', 'c', 'q', 's', 'r', 'N', 'a', 'b', 'w', 'B', 'i', 'E', 'Z', 't', 'p', 'y',
    ],
    short_val: &[],
    long: &[
        "unified",
        "context",
        "brief",
        "report-identical-files",
        "recursive",
        "new-file",
        "text",
        "ignore-case",
        "ignore-all-space",
        "ignore-space-change",
        "ignore-blank-lines",
        "ignore-tab-expansion",
        "ignore-trailing-space",
        "expand-tabs",
        "show-c-function",
        "side-by-side",
    ],
    long_val: &[],
};

/// Not `-f`/`--file` or `--exclude-from` (read a file named by the option), and nothing that
/// takes a file or directory value.
const GREP: OptSpec = OptSpec {
    short: &[
        'E', 'F', 'G', 'P', 'i', 'v', 'w', 'x', 'c', 'l', 'L', 'n', 'H', 'h', 'o', 'q', 's', 'a',
        'I', 'r', 'R', 'z',
    ],
    short_val: &[
        ('e', Val::Pattern),
        ('A', Val::Num),
        ('B', Val::Num),
        ('C', Val::Num),
        ('m', Val::Num),
    ],
    long: &[
        "extended-regexp",
        "fixed-strings",
        "basic-regexp",
        "perl-regexp",
        "ignore-case",
        "invert-match",
        "word-regexp",
        "line-regexp",
        "count",
        "files-with-matches",
        "files-without-match",
        "line-number",
        "with-filename",
        "no-filename",
        "only-matching",
        "quiet",
        "silent",
        "no-messages",
        "text",
        "recursive",
        "dereference-recursive",
        "null-data",
        "line-buffered",
    ],
    long_val: &[
        ("regexp", Val::Pattern),
        ("after-context", Val::Num),
        ("before-context", Val::Num),
        ("context", Val::Num),
        ("max-count", Val::Num),
    ],
};

fn simple_command_is_read_only(words: &[Word]) -> bool {
    let program = &words[0];
    // `FOO=bar cmd`, `./script`, `/bin/rm`, `'rm'`: ask.
    if program.quoted || program.text.contains('/') || program.text.contains('=') {
        return false;
    }
    let args = &words[1..];
    let paths_only = |spec: &OptSpec, need_operand: bool| {
        parse_options(args, spec).is_some_and(|p| {
            (!need_operand || !p.operands.is_empty())
                && p.operands.iter().all(|o| is_project_path(o))
        })
    };
    match program.text.as_str() {
        "true" => args.is_empty(),
        // `test` only evaluates its expression; see [`test_args_ok`].
        "test" => test_args_ok(args),
        "cat" => paths_only(&CAT, true),
        "head" | "tail" => paths_only(&HEAD_TAIL, true),
        "wc" => paths_only(&WC, true),
        "ls" => paths_only(&LS, false),
        "stat" => paths_only(&STAT, true),
        "cmp" => paths_only(&CMP, true),
        "diff" => paths_only(&DIFF, true),
        "grep" | "egrep" | "fgrep" => grep_args_ok(args),
        "node" => node_args_ok(args),
        _ => false,
    }
}

/// `test` operators that look at a file: their operand must be a project path, quoted or not.
const TEST_FILE_UNARY: &[&str] = &[
    "-e", "-f", "-d", "-s", "-r", "-w", "-x", "-L", "-h", "-b", "-c", "-g", "-k", "-p", "-u", "-G",
    "-N", "-O", "-S",
];
/// `test` operators that compare two files: both operands must be project paths.
const TEST_FILE_BINARY: &[&str] = &["-nt", "-ot", "-ef"];
/// `test` operators on one string.
const TEST_STR_UNARY: &[&str] = &["-z", "-n"];
/// `test` operators that compare two strings.
const TEST_STR_BINARY: &[&str] = &["=", "==", "!="];
/// `test` operators that compare two integers (operands: plain digits only).
const TEST_NUM_BINARY: &[&str] = &["-eq", "-ne", "-lt", "-le", "-gt", "-ge"];

/// A word `test` could read as an operator or grouping in some position: anything starting
/// with `-`, `!`, `(`, `)` and the string comparison operators. Operands must never be one of
/// these, so however the shell splits the expression (it decides by argument count for up to
/// four arguments), every file operator is still applied to the operand next to it.
fn test_operator_like(w: &str) -> bool {
    w.starts_with('-') || matches!(w, "!" | "(" | ")" | "=" | "==" | "!=" | "<" | ">")
}

/// A `test` operand that may be any string (compared, never opened), as long as it cannot be
/// read as an operator.
fn test_string_ok(w: &str) -> bool {
    !test_operator_like(w)
}

/// A `test` operand that names a file: a project path, whatever the quoting.
fn test_path_ok(w: &str) -> bool {
    !test_operator_like(w) && is_project_path(w)
}

/// `test EXPR` where EXPR is `PRIMARY ((-a|-o) PRIMARY)*`, each primary optionally preceded
/// by `!` and one of: `FILEOP path`, `path FILEBINOP path`, `-z|-n string`,
/// `string (=|==|!=) string`, `int (-eq|...) int`, or a bare string (non-empty check). File
/// operands must be project paths regardless of quoting (`test -e '/etc/passwd'` asks);
/// anything else this cannot classify asks.
fn test_args_ok(args: &[Word]) -> bool {
    let w: Vec<&str> = args.iter().map(|a| a.text.as_str()).collect();
    let num = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let mut i = 0;
    loop {
        let after_connective = i > 0;
        while w.get(i) == Some(&"!") {
            i += 1;
        }
        let Some(&first) = w.get(i) else {
            return false;
        };
        // Bash also has a unary `-a FILE`: should any shell read the connective before this
        // operand that way, the operand must still be a project path.
        if after_connective && !test_operator_like(first) && !test_path_ok(first) {
            return false;
        }
        let next = w.get(i + 1).copied();
        let after = w.get(i + 2).copied();
        if TEST_FILE_UNARY.contains(&first) {
            if !next.is_some_and(test_path_ok) {
                return false;
            }
            i += 2;
        } else if TEST_STR_UNARY.contains(&first) {
            if !next.is_some_and(test_string_ok) {
                return false;
            }
            i += 2;
        } else if test_operator_like(first) {
            return false;
        } else if let Some(op) = next.filter(|n| !matches!(*n, "-a" | "-o")) {
            let Some(rhs) = after else {
                return false;
            };
            let ok = if TEST_FILE_BINARY.contains(&op) {
                test_path_ok(first) && test_path_ok(rhs)
            } else if TEST_STR_BINARY.contains(&op) {
                test_string_ok(first) && test_string_ok(rhs)
            } else if TEST_NUM_BINARY.contains(&op) {
                num(first) && num(rhs)
            } else {
                false
            };
            if !ok {
                return false;
            }
            i += 3;
        } else {
            // A bare string: true when non-empty.
            i += 1;
        }
        match w.get(i) {
            None => return true,
            Some(&"-a" | &"-o") => i += 1,
            Some(_) => return false,
        }
    }
}

/// grep reads files and prints. Unless `-e`/`--regexp` gave the pattern, the first operand is
/// the pattern (any text); every other operand is a project path.
fn grep_args_ok(args: &[Word]) -> bool {
    let Some(p) = parse_options(args, &GREP) else {
        return false;
    };
    let files = if p.pattern_option {
        &p.operands[..]
    } else {
        match p.operands.split_first() {
            Some((_pattern, files)) => files,
            None => return false,
        }
    };
    files.iter().all(|f| is_project_path(f))
}

/// Only `node --check <files>` / `node -c <files>`: it parses the files without running them.
/// `node -e`/`-p` (built-in modules are globals there), `node --test` (runs project code) and
/// every other form ask.
fn node_args_ok(args: &[Word]) -> bool {
    match args.split_first() {
        Some((first, files)) if first.text == "--check" || first.text == "-c" => {
            !files.is_empty() && files.iter().all(|a| is_project_path(&a.text))
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------------
// Sandbox-local checks (isolated per-conversation workspaces only).
// ---------------------------------------------------------------------------------------------

/// Whether `cmd` stays inside the sandbox: it may run project code (tests, inline scripts,
/// builds) but, as far as this parser can tell, installs nothing, names no network program,
/// mentions no path outside the workspace and uses no shell feature that hides what runs.
/// `false` means "ask". Only used for isolated per-conversation workspaces (see the module
/// docs); shared and attached projects use [`is_read_only_check`] alone.
///
/// Every simple command (joined by `&&`, `||`, `;` or `|`) must be one of:
/// - a read-only check accepted by [`is_read_only_check`]'s per-program rules, or `echo`,
///   `printf`, `true`, `false`, `cd <project dir>`;
/// - a test runner or build command: `node <args>`, `pytest`/`py.test`,
///   `python`/`python3` running a script, `-c` code or `-m` one of pytest, unittest, doctest,
///   py_compile, compileall; `npm`/`yarn` `test` or `run <script>`; `cargo` `test`,
///   `build`, `check`, `clippy`, `fmt`, `run`, `bench`, `doc` (not the one-letter aliases,
///   which a project's cargo config could try to redefine); `go` `test`, `vet`, `build`,
///   `run`, `fmt`; `make [target]`; `git` `status`, `diff`, `log`, `show`, `ls-files`,
///   `rev-parse`, `blame`.
///
/// Script, target and subcommand names that look like installs or publishing (`install`,
/// `publish`, `deploy`, `release`, `upload`, `push`, `fetch`, `download`, `update`,
/// `upgrade`, `add`) ask, as does `cargo +toolchain` (rustup may download it), `go run x@v`
/// and `go test -exec`. Programs are named bare, never by path, quoted, or behind a
/// `VAR=value` prefix or a wrapper (`env`, `command`, `xargs`, `timeout`, `nice`, `nohup`,
/// `sudo`, `sh -c`, `eval`, `exec`, ...): those are simply not on the list.
///
/// The whole raw text, including quoted inline code such as `node -e '...'`, must not contain
/// `~`, a `..` path segment, `://`, an absolute path other than `/work`, `/work/...` or
/// `/dev/null`, character escapes that could spell a path (`\x2f`, `\u002f`, `\057`),
/// helpers that build or leave paths (`fromCharCode`, `chr(`, `atob`, `homedir`,
/// `expanduser`, `chdir`, `process.env`, `environ`, `getenv`, ...), process spawning
/// (`child_process`, `subprocess`) or a network or install program name (`curl`, `wget`,
/// `ssh`, `nc`, `pip`, `npx`, `sudo`, ...).
///
/// This is a best-effort reading of the command text, not a sandbox: project code that a
/// check runs can still do anything the exeat container and its egress policy allow, which
/// is the boundary the owner chose to trust for isolated workspaces.
pub fn is_sandbox_local_check(cmd: &str) -> bool {
    let cmd = without_leading_bang(cmd);
    if raw_text_escapes_sandbox(cmd) {
        return false;
    }
    let Some(commands) = split_sandbox_commands(cmd) else {
        return false;
    };
    // Quote removal can join text that looked harmless in the raw command (`.''./x` is
    // `../x`, `cu''rl` is `curl`), so check every word again after it.
    !commands.is_empty()
        && commands.iter().all(|c| {
            c.words
                .iter()
                .all(|w| !raw_text_escapes_sandbox(&w.word.text))
                && simple_command_is_sandbox_local(c)
        })
}

/// One shell word for the sandbox-local parser.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SWord {
    word: Word,
    /// It holds an unquoted `*` or `?` (already checked to stay inside the project).
    glob: bool,
}

#[derive(Debug, Default)]
struct SimpleCmd {
    words: Vec<SWord>,
}

/// Programs and modules that reach the network, install software, raise privileges or spawn
/// other programs. Matched as whole words anywhere in the raw text, quoted or not.
const DENIED_WORDS: &[&str] = &[
    "curl",
    "wget",
    "ssh",
    "scp",
    "sftp",
    "rsync",
    "nc",
    "ncat",
    "netcat",
    "socat",
    "telnet",
    "ftp",
    "tftp",
    "ping",
    "dig",
    "nslookup",
    "host",
    "s_client",
    "sudo",
    "su",
    "doas",
    "pip",
    "pip3",
    "pipx",
    "uv",
    "uvx",
    "poetry",
    "npx",
    "bunx",
    "pnpx",
    "brew",
    "apt",
    "apt-get",
    "dnf",
    "yum",
    "apk",
    "gem",
    "composer",
    "rustup",
    "child_process",
    "subprocess",
];

/// Substrings (case-insensitive) that build paths from character codes or encodings, or
/// that step outside the working directory without spelling a path.
const DENIED_SUBSTRINGS: &[&str] = &[
    "fromcharcode",
    "fromcodepoint",
    "chr(",
    "atob",
    "b64decode",
    "unhexlify",
    "fromhex",
    "homedir",
    "expanduser",
    "chdir",
    // `$HOME` and friends from inline code.
    "process.env",
    "environ",
    "getenv",
    "://",
];

/// Subcommand, script and target names that install or publish.
fn looks_like_install(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    [
        "install", "publish", "deploy", "release", "upload", "push", "fetch", "download", "update",
        "upgrade",
    ]
    .iter()
    .any(|w| n.contains(w))
        || n == "add"
        || n.starts_with("add:")
        || n.starts_with("add-")
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '*' | '?')
}

/// Raw-text checks that apply inside and outside quotes (see [`is_sandbox_local_check`]).
fn raw_text_escapes_sandbox(cmd: &str) -> bool {
    if cmd.contains('~') {
        return true;
    }
    let lower = cmd.to_ascii_lowercase();
    if DENIED_SUBSTRINGS.iter().any(|s| lower.contains(s)) {
        return true;
    }
    // Escapes that can spell `/` or `.` inside quoted inline code: `\x2f`, `\u002f`,
    // `\U0000002f`, `\N{SOLIDUS}`, octal `\057`.
    let chars: Vec<char> = cmd.chars().collect();
    for w in chars.windows(2) {
        if w[0] == '\\' && (matches!(w[1], 'x' | 'X' | 'u' | 'U' | 'N') || w[1].is_ascii_digit()) {
            return true;
        }
    }
    // Whole-word denied programs and modules, split both with and without `-` as a word
    // character (`apt-get` is one name; `-Owget` and `--x-curl` hide one).
    let denied = |sep: fn(char) -> bool| lower.split(sep).any(|w| DENIED_WORDS.contains(&w));
    if denied(|c| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        || denied(|c| !(c.is_ascii_alphanumeric() || c == '_'))
    {
        return true;
    }
    for (i, &c) in chars.iter().enumerate() {
        let prev = i.checked_sub(1).map(|j| chars[j]);
        // A `..` path segment: exactly two dots not glued to a name.
        if c == '.' && prev != Some('.') {
            let run = chars[i..].iter().take_while(|&&d| d == '.').count();
            let next = chars.get(i + run).copied();
            let glued_before =
                prev.is_some_and(|p| p.is_ascii_alphanumeric() || p == '_' || p == '-');
            let glued_after =
                next.is_some_and(|n| n.is_ascii_alphanumeric() || n == '_' || n == '-');
            if run == 2 && !glued_before && !glued_after {
                return true;
            }
        }
        // An absolute path: a `/` that does not continue a relative name. A name that starts
        // with `-` is an option with its value glued on (`-r/etc/x.js`, `-c/etc/x.ini`), so a
        // `/` after it starts a path too.
        let run_start = chars[..i]
            .iter()
            .rposition(|&p| !is_name_char(p))
            .map_or(0, |j| j + 1);
        let after_option = chars.get(run_start) == Some(&'-');
        if c == '/' && (after_option || !prev.is_some_and(is_name_char)) {
            // Quotes do not end the path (`/work/.''./x` is `/work/../x` to the shell); they
            // are dropped from it.
            let token: String = chars[i..]
                .iter()
                .take_while(|&&t| {
                    !t.is_ascii_whitespace()
                        && !matches!(
                            t,
                            '`' | ';'
                                | ','
                                | '('
                                | ')'
                                | '['
                                | ']'
                                | '{'
                                | '}'
                                | '<'
                                | '>'
                                | '|'
                                | '&'
                        )
                })
                .filter(|&&t| !matches!(t, '\'' | '"'))
                .collect();
            let inside = (token == "/work" || token.starts_with("/work/") || token == "/dev/null")
                && !token.split('/').any(|seg| seg == "..");
            if !inside {
                return true;
            }
        }
    }
    false
}

/// A word with unquoted glob characters can only expand to paths inside the project: no
/// segment holding a glob may start with `.` (so it can never match `..`), and the word
/// must either start with a literal directory (`tests/*.js`) or end in a literal suffix with a
/// `.` (`*.test.js`), so it cannot expand to a bare subcommand name.
fn glob_word_ok(chars: &[(char, bool)]) -> bool {
    let text: String = chars.iter().map(|(c, _)| *c).collect();
    let mut start = 0;
    for seg in text.split('/') {
        let n = seg.chars().count();
        let seg_chars = &chars[start..start + n];
        if seg_chars.iter().any(|(_, g)| *g) && seg.starts_with('.') {
            return false;
        }
        start += n + 1;
    }
    let first_seg_len = text.split('/').next().map_or(0, |s| s.chars().count());
    let literal_dir =
        text.contains('/') && first_seg_len > 0 && !chars[..first_seg_len].iter().any(|(_, g)| *g);
    let last_glob = chars.iter().rposition(|(_, g)| *g).unwrap_or(0);
    let suffix: String = chars[last_glob + 1..].iter().map(|(c, _)| *c).collect();
    let literal_ext = suffix.contains('.') && !suffix.contains('/');
    !text.starts_with('-') && (literal_dir || literal_ext)
}

/// Split into simple commands joined by `&&`, `||`, `;` or `|`. Redirections are accepted
/// only as `[n]>`, `[n]>>`, `[n]<` to a project path or `/dev/null`, and `[n]>&m`; they are
/// checked and dropped. `None` for anything else this parser does not accept.
fn split_sandbox_commands(cmd: &str) -> Option<Vec<SimpleCmd>> {
    let mut out: Vec<SimpleCmd> = Vec::new();
    let mut cur_cmd = SimpleCmd::default();
    let mut cur: Vec<(char, bool)> = Vec::new();
    let mut quoted = false;
    let mut in_word = false;
    // Set while the next word is a redirection target.
    let mut pending_redirect = false;
    let mut chars = cmd.trim().chars().peekable();

    fn finish(
        cur_cmd: &mut SimpleCmd,
        cur: &mut Vec<(char, bool)>,
        quoted: &mut bool,
        in_word: &mut bool,
        pending_redirect: &mut bool,
    ) -> Option<()> {
        if !*in_word {
            return Some(());
        }
        let text: String = cur.iter().map(|(c, _)| *c).collect();
        let glob = cur.iter().any(|(_, g)| *g);
        if glob && !glob_word_ok(cur) {
            return None;
        }
        if *pending_redirect {
            // The target after quote removal (`/work/.''./x` is `/work/../x`) must itself stay
            // inside the workspace; it is never checked as a word later.
            let inside = text == "/dev/null"
                || is_project_path(&text)
                || text.strip_prefix("/work/").is_some_and(is_project_path);
            if glob || !inside || raw_text_escapes_sandbox(&text) {
                return None;
            }
            *pending_redirect = false;
        } else {
            cur_cmd.words.push(SWord {
                word: Word {
                    text,
                    quoted: *quoted,
                },
                glob,
            });
        }
        cur.clear();
        *quoted = false;
        *in_word = false;
        Some(())
    }

    let end_command = |out: &mut Vec<SimpleCmd>, cur_cmd: &mut SimpleCmd| -> Option<()> {
        if cur_cmd.words.is_empty() {
            return None;
        }
        out.push(std::mem::take(cur_cmd));
        Some(())
    };

    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                quoted = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(ch) if ch.is_control() && ch != '\t' => return None,
                        Some(ch) => cur.push((ch, false)),
                        None => return None,
                    }
                }
            }
            '"' => {
                in_word = true;
                quoted = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('$' | '`' | '\\') | None => return None,
                        Some(ch) if ch.is_control() && ch != '\t' => return None,
                        Some(ch) => cur.push((ch, false)),
                    }
                }
            }
            ' ' | '\t' => finish(
                &mut cur_cmd,
                &mut cur,
                &mut quoted,
                &mut in_word,
                &mut pending_redirect,
            )?,
            '&' | '|' | ';' => {
                finish(
                    &mut cur_cmd,
                    &mut cur,
                    &mut quoted,
                    &mut in_word,
                    &mut pending_redirect,
                )?;
                if pending_redirect {
                    return None;
                }
                match c {
                    // `&&`; a lone `&` (background) or `&>` asks.
                    '&' => {
                        if chars.next() != Some('&') {
                            return None;
                        }
                    }
                    // `||` or `|`; `|&` asks.
                    '|' => {
                        if chars.peek() == Some(&'|') {
                            chars.next();
                        } else if chars.peek() == Some(&'&') {
                            return None;
                        }
                    }
                    _ => {}
                }
                end_command(&mut out, &mut cur_cmd)?;
            }
            '<' | '>' => {
                if pending_redirect {
                    return None;
                }
                // An all-digit word directly before the operator is the file descriptor.
                if in_word {
                    if quoted || !cur.iter().all(|(d, _)| d.is_ascii_digit()) {
                        return None;
                    }
                    cur.clear();
                    in_word = false;
                }
                if c == '>' && chars.peek() == Some(&'>') {
                    chars.next();
                } else if c == '>' && chars.peek() == Some(&'&') {
                    // `>&2`: duplicate a descriptor; the target must be digits.
                    chars.next();
                    let mut fd = String::new();
                    while let Some(&d) = chars.peek() {
                        if d.is_ascii_digit() {
                            fd.push(d);
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    if fd.is_empty() || !matches!(chars.peek(), None | Some(' ' | '\t')) {
                        return None;
                    }
                    continue;
                }
                // `<<`, `<>`, `<&`, `>|`, `<(`, `>(` ask.
                if matches!(chars.peek(), Some('<' | '>' | '&' | '|' | '(')) {
                    return None;
                }
                pending_redirect = true;
            }
            '*' | '?' => {
                in_word = true;
                cur.push((c, true));
            }
            // Unquoted expansions and shell syntax.
            '$' | '`' | '(' | ')' | '{' | '}' | '[' | ']' | '\\' | '~' | '!' | '#' | '\n'
            | '\r' => return None,
            c if c.is_control() || !c.is_ascii() => return None,
            c => {
                in_word = true;
                cur.push((c, false));
            }
        }
    }
    finish(
        &mut cur_cmd,
        &mut cur,
        &mut quoted,
        &mut in_word,
        &mut pending_redirect,
    )?;
    if pending_redirect {
        return None;
    }
    end_command(&mut out, &mut cur_cmd)?;
    Some(out)
}

fn simple_command_is_sandbox_local(cmd: &SimpleCmd) -> bool {
    let words = &cmd.words;
    let Some(program) = words.first() else {
        return false;
    };
    // `FOO=bar cmd`, `./script`, `/usr/bin/curl`, `'node'`, `nod?`: ask.
    let p = &program.word;
    if p.quoted || program.glob || p.text.contains('/') || p.text.contains('=') {
        return false;
    }
    let args = &words[1..];
    let no_glob = args.iter().all(|a| !a.glob);
    let texts: Vec<&str> = args.iter().map(|a| a.word.text.as_str()).collect();
    match p.text.as_str() {
        "echo" | "printf" | "true" | "false" => no_glob,
        "cd" => no_glob && texts.len() == 1 && is_project_path(texts[0]),
        "node" => node_sandbox_args_ok(&texts),
        "pytest" | "py.test" => true,
        "python" | "python3" => no_glob && python_sandbox_args_ok(&texts),
        "npm" => no_glob && package_script_ok(&texts, &["test", "t", "tst", "run", "run-script"]),
        // Not pnpm: a project `.npmrc` can set `verify-deps-before-run=install`, so even
        // `pnpm test` may install.
        "yarn" => no_glob && package_script_ok(&texts, &["test", "run"]),
        // Not `--config`: it can set any cargo setting (`target.<triple>.runner`, aliases,
        // registries) from the command line.
        "cargo" => {
            no_glob
                && texts.first().is_some_and(|s| {
                    matches!(
                        *s,
                        "test" | "build" | "check" | "clippy" | "fmt" | "run" | "bench" | "doc"
                    )
                })
                && texts.iter().all(|t| !is_long_flag(t, "config"))
        }
        "go" => {
            no_glob
                && texts
                    .first()
                    .is_some_and(|s| matches!(*s, "test" | "vet" | "build" | "run" | "fmt"))
                && texts.iter().all(|t| {
                    !t.contains('@')
                        && !t.trim_start_matches('-').starts_with("exec")
                        && !t.trim_start_matches('-').starts_with("toolexec")
                })
        }
        "make" => {
            no_glob
                && texts.iter().all(|t| {
                    !looks_like_install(t)
                        && (matches!(*t, "-k" | "-s" | "-n" | "--keep-going" | "--silent")
                            || (t.starts_with("-j") && t[2..].bytes().all(|b| b.is_ascii_digit()))
                            || (!t.starts_with('-') && !t.contains('=')))
                })
        }
        // Not `git grep`: `-O<pager>` runs a program named in the option.
        "git" => {
            no_glob
                && texts.first().is_some_and(|s| {
                    matches!(
                        *s,
                        "status" | "diff" | "log" | "show" | "ls-files" | "rev-parse" | "blame"
                    )
                })
                && texts
                    .iter()
                    .all(|t| !t.starts_with("--ext-diff") && !t.starts_with("--open"))
        }
        _ => {
            // Read-only programs keep their strict per-program option rules.
            no_glob && {
                let plain: Vec<Word> = words.iter().map(|w| w.word.clone()).collect();
                simple_command_is_read_only(&plain)
            }
        }
    }
}

/// `node` runs project code here, so any script, `--test`, `-e` or `-p` is fine. It needs at
/// least one argument (bare `node` is a REPL waiting on stdin). Debugger or inspector options
/// (they open a listening port), `--run` (runs a `package.json` script by name, which may
/// be an install) and `-i`/`--interactive` (a REPL, also inside a bundle such as `-ie`) ask.
fn node_sandbox_args_ok(args: &[&str]) -> bool {
    !args.is_empty()
        && args.iter().all(|a| {
            let flag = a.trim_start_matches('-');
            let short_bundle = a.strip_prefix('-').filter(|b| !b.starts_with('-'));
            !(a.starts_with('-')
                && (flag.starts_with("inspect")
                    || flag.starts_with("debug")
                    || flag.starts_with("run")
                    || flag.starts_with("interactive")
                    || short_bundle.is_some_and(|b| b.contains('i'))))
        })
}

/// `python [flags] (script | -c code | -m module) [args]`; `-m` only for test and compile
/// modules, never `pip`, `venv` or `ensurepip`.
fn python_sandbox_args_ok(args: &[&str]) -> bool {
    const MODULES: &[&str] = &["pytest", "unittest", "doctest", "py_compile", "compileall"];
    let mut i = 0;
    while i < args.len() {
        let a = args[i];
        i += 1;
        if !a.starts_with('-') || a == "-" {
            // The script; the rest are its arguments.
            return a != "-";
        }
        if a.starts_with("--") {
            return false;
        }
        let body = &a[1..];
        for (j, c) in body.char_indices() {
            let rest = &body[j + c.len_utf8()..];
            match c {
                'b' | 'B' | 'd' | 'E' | 'I' | 'O' | 'P' | 'q' | 's' | 'S' | 'u' | 'v' | 'R'
                | 'x' => continue,
                'W' | 'X' => {
                    if rest.is_empty() {
                        i += 1;
                    }
                    break;
                }
                'c' => return !rest.is_empty() || i < args.len(),
                'm' => {
                    let module = if rest.is_empty() {
                        args.get(i).copied()
                    } else {
                        Some(rest)
                    };
                    return module.is_some_and(|m| MODULES.contains(&m));
                }
                _ => return false,
            }
        }
    }
    // Bare `python` (or flags only) is a REPL.
    false
}

/// `npm test [args]` or `npm run <script> [args]`: the subcommand comes first (no global
/// options before it), the script name is not install-like, and no argument is either.
fn package_script_ok(args: &[&str], subcommands: &[&str]) -> bool {
    let Some((sub, rest)) = args.split_first() else {
        return false;
    };
    if !subcommands.contains(sub) {
        return false;
    }
    if matches!(*sub, "run" | "run-script") {
        match rest.first() {
            Some(script) if !script.starts_with('-') && !script.is_empty() => {}
            _ => return false,
        }
    }
    // `--script-shell` picks the program that runs the script.
    rest.iter()
        .all(|a| !looks_like_install(a) && !is_long_flag(a, "script-shell"))
}

/// `--name` or `--name=value`.
fn is_long_flag(arg: &str, name: &str) -> bool {
    arg.strip_prefix("--")
        .and_then(|r| r.strip_prefix(name))
        .is_some_and(|r| r.is_empty() || r.starts_with('='))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_leading_bang_before_a_read_only_check_never_asks() {
        // planloop#149: the check from a page change, and the same without `!`.
        assert!(is_read_only_check("grep -n 1e63e9 index.html"));
        assert!(is_read_only_check("! grep -n 1e63e9 index.html"));
        assert!(is_read_only_check(
            "! grep -q 1e63e9 index.html && test -s index.html"
        ));
        assert!(is_sandbox_local_check("! grep -n 1e63e9 index.html"));
        // Only one `!`, as its own word, at the start.
        assert!(!is_read_only_check("!grep -n x index.html"));
        assert!(!is_read_only_check("! ! grep -n x index.html"));
        assert!(!is_read_only_check(
            "grep -n x index.html && ! test -s index.html"
        ));
        assert!(!is_read_only_check("! rm -rf build"));
        assert!(!is_read_only_check("!"));
    }

    #[test]
    fn read_only_checks_from_issue_115_run_without_asking() {
        for cmd in [
            "test -s split-check.html",
            "test -f index.html && grep -q '<script>' index.html",
            "grep -q 'Split' split-check.html",
            "grep -c total index.html",
            "node --check split-check.js",
            "node -c split-check.js app.js",
            "cat index.html",
            "wc -l index.html",
            "head -n 5 index.html",
            "ls tests",
            "ls",
            "true",
            // Bundled and attached safe flags.
            "grep -nq x f",
            "grep -qn -- -x f",
            "grep -e -x -e y f g",
            "grep -qe pattern f",
            "grep --regexp=x f",
            "grep --regexp x f",
            "grep -A2 -B 3 --context=1 -m1 x f",
            "grep -q 'a*b?' f",
            "head -n5 f",
            "head -n -5 f",
            "head --lines=5 f",
            "head --lines 5 f",
            "tail -n +5 f",
            "tail -qn5 f",
            "tail -c 100 f",
            "diff -u a b",
            "diff -uN --brief a b",
            "cmp -s a b",
            "cmp -n 10 a b",
            "cmp --bytes=10 a b",
            "stat -c '%s' f",
            "stat --format='%s %n' f",
            "wc -lw f",
            "ls -la tests",
            "cat -n -- f",
        ] {
            assert!(is_read_only_check(cmd), "should not ask: {cmd}");
        }
    }

    #[test]
    fn running_project_code_with_node_asks() {
        for cmd in [
            "node -e 'new fs.FileWriteStream(\"out.txt\").end(\"data\")'",
            "node -e 'repl.start({input: stream.Readable.from(String.fromCharCode(49,43,49,10)), output: process.stdout})'",
            "node -e \"const s=require('fs').readFileSync('split-check.html','utf8'); if(!s.includes('<script>')) process.exit(1)\"",
            "node -e 'process._kill(1, 9)'",
            "node -e 'process.loadEnvFile(\"x\")'",
            "node -e 'v8.setFlagsFromString(\"--allow-natives-syntax\")'",
            "node -e 'os.userInfo()'",
            "node -p 'fs.readFileSync(\"/etc/passwd\", \"utf8\")'",
            "node --print 'os.userInfo()'",
            "node --eval 'fs.watch(\".\")'",
            "node --test tests/split-check.test.js",
            "node --test .",
            "node --test",
            "node --check",
            "node --check /etc/passwd",
            "node --check ../x.js",
            "node --check --require ./evil.js x.js",
            "node --check x.js --eval 1",
            "node '--check' x.js -e 1",
            "node x.js",
        ] {
            assert!(!is_read_only_check(cmd), "must ask: {cmd:?}");
        }
    }

    #[test]
    fn security_review_bypasses_ask() {
        for cmd in [
            // Partial quoting must not hide a glob.
            "diff ''* a b",
            "tail ''*",
            "cat a''*",
            "cat a\"\"?",
            "cat ''[a]",
            "grep -q x ''*",
            "test -s ''*",
            "node --check ''*",
            // grep file options, attached, bundled, abbreviated or quoted.
            "grep -f/etc/passwd index.html",
            "grep -qf /etc/passwd index.html",
            "grep -f x.txt index.html",
            "grep -- -a /etc/passwd",
            "grep --fi=/etc/passwd index.html",
            "grep --file=x index.html",
            "grep --exclude-from=/etc/passwd x index.html",
            "grep --exclude=x y index.html",
            "grep '-f/etc/passwd' index.html",
            "grep \"-f\" /etc/passwd index.html",
            "grep -e",
            "grep -q",
            "grep",
            "grep --regexp",
            "grep -A x y f",
            "grep --context=x y f",
            "grep --count=1 x f",
            "grep -d skip x f",
            "grep --devices=read x f",
            // Readers with file-valued or writing options.
            "wc --files0-from=/etc/passwd",
            "wc --files0=/etc/passwd",
            "diff --from-file=/etc/passwd a.txt",
            "diff --to-file=/etc/passwd a.txt",
            "diff --out=x a b",
            "diff --output=x a b",
            "diff -o x a b",
            "diff -uo x a b",
            "diff -l a b",
            "diff -X /etc/passwd a b",
            "diff --unified=3 a b",
            "tail -f log.txt",
            "tail -F log.txt",
            "tail -nf log.txt",
            "tail --follow log.txt",
            "tail --fo log.txt",
            "tail --retry log.txt",
            "tail -n 5 -s 1 log.txt",
            "head -n x f",
            "head -n5x f",
            "head -n",
            "head --lin=5 f",
            "head -5 f",
            "cat --show f",
            "cat -- /etc/passwd",
            "cat -",
            "cat",
            "ls --hide=x",
            "ls -I x",
            "stat --format",
            "cmp -i x a b",
        ] {
            assert!(!is_read_only_check(cmd), "must ask: {cmd:?}");
        }
    }

    #[test]
    fn installs_writes_network_and_shell_tricks_still_ask() {
        for cmd in [
            // Installs, package scripts, network.
            "npm test",
            "npm install",
            "npx jest",
            "pip install x",
            "curl https://example.com",
            "wget https://example.com",
            "node server.js",
            "node tests/run.js",
            // Writes.
            "touch out.txt",
            "rm -rf build",
            "mkdir out",
            "cp a b",
            "sed -i s/a/b/ index.html",
            "sort -o out.txt in.txt",
            "tee out.txt",
            "find . -delete",
            "diff --output=out.txt a.txt b.txt",
            "diff --out=out.txt a.txt b.txt",
            "diff -o out.txt a.txt b.txt",
            "node --require ./evil.js --test t.js",
            "node --import ./evil.mjs -e 1",
            "node -e",
            // Shell features.
            "test -s index.html; rm -rf /",
            "test -s index.html || rm -rf /",
            "grep -q x index.html | sh",
            "cat index.html > copy.html",
            "cat < index.html",
            "echo $(rm -rf /)",
            "echo `rm -rf /`",
            "cat \"$HOME/.ssh/id_rsa\"",
            "test -s index.html &",
            "test -s index.html &&",
            "&& test -s index.html",
            "(test -s index.html)",
            "{ test -s index.html; }",
            "test -s 'unterminated",
            "test -s index.html\nrm -rf /",
            "FOO=bar test -s index.html",
            "./check.sh",
            "/bin/cat index.html",
            "'rm' -rf x",
            "''cat index.html",
            "cat ~/.ssh/id_rsa",
            "cat /etc/passwd",
            "cat ../outside.txt",
            "cat a/../../outside.txt",
            "cat ''",
            "grep -q x /etc/passwd",
            "grep -f /etc/passwd x",
            "[ -s index.html ]",
            "cat *",
            "tail *.log",
            "node --test tests/*.test.js",
            "",
            "   ",
        ] {
            assert!(!is_read_only_check(cmd), "must ask: {cmd:?}");
        }
    }

    #[test]
    fn splitter_keeps_quoted_text_and_and_chains() {
        let segs = split_simple_commands("grep -q 'a;b|c' f.html && test -s f.html").unwrap();
        assert_eq!(segs.len(), 2);
        assert_eq!(
            segs[0][2],
            Word {
                text: "a;b|c".into(),
                quoted: true
            }
        );
        assert!(split_simple_commands("a & b").is_none());
        assert!(split_simple_commands("a && && b").is_none());
        // Quoted glob characters are data; unquoted ones ask wherever they appear in a word.
        assert!(split_simple_commands("grep -q '*' f").is_some());
        assert!(split_simple_commands("grep -q a'*'b f").is_some());
        assert!(split_simple_commands("grep -q a'*'* f").is_none());
        assert!(split_simple_commands("cat f?").is_none());
    }

    #[test]
    fn sandbox_local_checks_run_project_code_without_asking() {
        for cmd in [
            "node --test tests/split-check.test.js",
            "node --test",
            "node --test tests/*.test.js",
            "node --test *.test.js",
            "node -e 'const s=require(\"fs\").readFileSync(\"split-check.html\",\"utf8\"); if(!s.includes(\"<script>\")) process.exit(1)'",
            "node -e \"require('assert').ok([...'ab'].length === 2)\"",
            "node -p '1+1'",
            "node tests/run.js",
            "node --test /work/tests/x.test.js",
            "cargo test",
            "cargo test --workspace -- --nocapture",
            "cargo build --release && cargo test",
            "cargo clippy --all-targets -- -D warnings",
            "pytest",
            "pytest -q tests/test_app.py",
            "python -m pytest",
            "python3 -m pytest -q",
            "python3 -Bm unittest discover",
            "python -c 'import app; assert app.total([1,2]) == 3'",
            "python3 tests/check.py",
            "npm test",
            "npm run test",
            "npm test -- --runInBand",
            "yarn run lint",
            "go test ./...",
            "go vet ./...",
            "make",
            "make test",
            "make -j4 check",
            "git status --short",
            "git diff --stat",
            "cd app && npm test",
            "npm test 2>&1",
            "npm test > test-output.txt 2>&1",
            "cargo test 2>/dev/null || cargo test",
            "node --test; echo done",
            "node --test || echo failed",
            "node --test | node tests/summarize.js",
            "test -s index.html && node --test",
            "echo ok",
        ] {
            assert!(is_sandbox_local_check(cmd), "should not ask: {cmd}");
        }
    }

    #[test]
    fn sandbox_local_installs_network_outside_paths_and_shell_tricks_ask() {
        for cmd in [
            // Installs.
            "npm install",
            "npm i",
            "npm ci",
            "npm add left-pad",
            "npm update",
            "npm run install",
            "npm run postinstall",
            "npm --prefix x test",
            "npx jest",
            "pnpm install",
            "pnpm test",
            "node --run install",
            "node --run=test",
            "pnpm add x",
            "pnpm dlx x",
            "yarn",
            "yarn install",
            "yarn add x",
            "yarn dlx x",
            "bun install",
            "bun test",
            "bunx x",
            "pip install x",
            "pip3 install x",
            "python -m pip install x",
            "python3 -m venv .venv",
            "python -m ensurepip",
            "uv pip install x",
            "uv add x",
            "uvx ruff",
            "poetry install",
            "cargo install x",
            "cargo add serde",
            "cargo +nightly test",
            "cargo t",
            "cargo fetch",
            "cargo update",
            "brew install x",
            "apt-get install -y x",
            "apt install x",
            "dnf install x",
            "yum install x",
            "apk add x",
            "gem install x",
            "go install x@latest",
            "go get x",
            "go run example.com/x@v1",
            "go test -exec curl ./...",
            "go mod download",
            "composer require x",
            "composer install",
            "make install",
            "make deploy",
            // Network.
            "curl http://x",
            "wget x",
            "ssh h",
            "scp a b",
            "sftp h",
            "rsync -a a h:b",
            "nc h 80",
            "ncat h 80",
            "telnet h",
            "ftp h",
            "ping h",
            "dig x",
            "openssl s_client -connect x:443",
            "git push",
            "git fetch",
            "git pull",
            "git clone x",
            "git remote -v",
            "git ls-remote x",
            "git -c core.pager=x log",
            "git grep -Owget x",
            "node --test --x-curl",
            "git diff --ext-diff",
            "npm test --registry=http://x",
            "node -e \"require('child_process').execSync('curl x')\"",
            "python -c 'import subprocess; subprocess.run([\"wget\", \"x\"])'",
            "node -e 'fetch(\"https://example.com\")'",
            // Outside the workspace.
            "cat ../outside",
            "cat /etc/passwd",
            "cat ~/x",
            "node --test ../x.test.js",
            "node -e \"require('fs').readFileSync('/etc/passwd')\"",
            "node -e \"require('fs').readFileSync('../x')\"",
            "node -e 'require(\"fs\").readFileSync(\"/\" + \"etc/passwd\")'",
            "node -e 'require(\"fs\").readdirSync(\"..\")'",
            "node -e 'process.chdir(\"/\")'",
            "node -e 'require(\"os\").homedir()'",
            "node -e 'String.fromCharCode(47)'",
            "node -e 'fs.readFileSync(\"\\x2fetc\\x2fpasswd\")'",
            "node -e 'fs.readFileSync(\"\\u002fetc\")'",
            "python -c 'open(\"\\057etc\\057passwd\")'",
            "python -c 'open(chr(47)+\"etc\")'",
            "python -c 'import os; os.path.expanduser(\"x\")'",
            "node --test /work/../etc/passwd",
            "node --test /workspace/x.test.js",
            "node --test /work2/x.test.js",
            "node --test /work:/etc",
            "node --test .''./x.test.js",
            "cat .''./x",
            "cd .. && npm test",
            "cd /tmp && npm test",
            "npm test > /tmp/out",
            "npm test > ../out",
            "node --test < /etc/passwd",
            "node -e 'x' --require=/etc/x.js",
            "node -r/etc/x.js --test",
            "pytest -c/etc/passwd",
            "git diff -O/etc/passwd",
            "node -e 'fs.readFileSync(process.env.HOME + \"/x\")'",
            "node -e 'fs.readdirSync(process.env.HOME)'",
            "python -c 'import os; os.environ[\"HOME\"]'",
            "python -c 'import os; os.getenv(\"HOME\")'",
            "node --test 2>&1 >/dev/tcp/h/80",
            "node --test >&-",
            "cargo test --target-dir /tmp/t",
            "node --test /work/x/..",
            "node -e 'x' \"/work\"/../etc",
            "pytest --rootdir=/",
            "pytest -c /etc/x.ini",
            "make -C ..",
            "node --test .*/x.js",
            "node --test ./.*/x",
            "node --test */../x",
            "node --test é/etc",
            // Shell features, wrappers, paths to programs.
            "echo $(curl x)",
            "echo `curl x`",
            "echo \"$(curl x)\"",
            "node -e '1' & curl x",
            "node --test &",
            "node --test\ncurl x",
            "node --test |& tee x",
            "node --test <(echo x)",
            "cat <<EOF",
            "node --test >&",
            "node --test 'unterminated",
            "node --test \"unterminated",
            "eval 'node --test'",
            "exec node --test",
            "env node --test",
            "env curl x",
            "command node --test",
            "xargs node",
            "nice node --test",
            "timeout 5 node --test",
            "nohup node --test",
            "sudo node --test",
            "su -c x",
            "sh -c 'node --test'",
            "bash -c 'node --test'",
            "bash test.sh",
            "./run-tests.sh",
            "/usr/bin/node --test",
            "/usr/bin/curl x",
            "'node' --test",
            "no''de --test",
            "nod? --test",
            "CARGO_HOME=/tmp cargo test",
            "CARGO_HOME=x cargo test",
            "NODE_OPTIONS=--require=x node --test",
            "chmod 777 /etc/passwd",
            "chown x /etc/passwd",
            "rm -rf build",
            "node --inspect=0.0.0.0:9229 x.js",
            "node",
            "python",
            "python -i x.py",
            "python3 *.py",
            "make *",
            "cargo *",
            "npm te?t",
            "node --test *",
            "node --test ?",
            "{ node --test; }",
            "(node --test)",
            "node --test # comment",
            "node --test && ",
            "&& node --test",
            "node --test ;; ls",
            "node --test\u{a0}x",
            "node --test ／etc",
            "",
            "   ",
        ] {
            assert!(!is_sandbox_local_check(cmd), "must ask: {cmd:?}");
        }
    }

    #[test]
    fn shared_workspace_rules_are_unchanged_for_project_code() {
        // The strict read-only classifier, used alone outside isolated workspaces, still asks
        // for every form of running project code that the sandbox-local one accepts.
        for cmd in [
            "node -e 'console.log(1)'",
            "node -p '1+1'",
            "node --test tests/split-check.test.js",
            "cargo test",
            "pytest",
            "python -m pytest",
            "npm test",
        ] {
            assert!(
                !is_read_only_check(cmd),
                "must ask in shared workspaces: {cmd:?}"
            );
            assert!(is_sandbox_local_check(cmd), "isolated runs it: {cmd:?}");
        }
    }

    #[test]
    fn every_read_only_check_is_also_sandbox_local_or_asks_safely() {
        // Read-only checks keep working in isolated workspaces through the same rules.
        for cmd in [
            "test -s split-check.html",
            "grep -q 'Split' split-check.html",
            "node --check split-check.js",
            "cat index.html",
            "wc -l index.html",
            "ls tests",
        ] {
            assert!(is_sandbox_local_check(cmd), "{cmd}");
        }
    }

    #[test]
    fn redirect_targets_are_checked_after_quote_removal() {
        for cmd in [
            // Review repros: `/work/.''./x` is `/work/../x` once the quotes go.
            "echo pwned > /work/.''./tmp/pwned",
            r#"node -e 'console.log(require("fs").readFileSync(0,"utf8"))' < /work/.''./etc/passwd"#,
            r#"echo x > /work/."".''/etc/x"#,
            "echo x > /work/.''.",
            "echo x >> /work/'..'/x",
            "echo x 2> /work/.''./x",
            "echo x > .''./x",
            "echo x > '..'/x",
            "echo x > a/'..'/../x",
            "echo x > /work/",
            "echo x > /work",
            "echo x > '/etc/x'",
            "echo x > /dev/'null'x",
            "echo x > /dev/tcp/1.2.3.4/80",
            "echo x > /work/-x",
            "cat < '/etc/passwd'",
            // Globs, `&>`, `<&`, `>&` with a file, here-strings.
            "echo x > /work/*.js",
            "echo x > *.js",
            "echo x &> out.txt",
            "cat <&3",
            "echo x >& out.txt",
            "echo x >&2x",
            "cat <<< x",
            "echo x > ",
            "echo x > && true",
            "echo x > > y",
        ] {
            assert!(!is_sandbox_local_check(cmd), "must ask: {cmd:?}");
        }
        for cmd in [
            "echo ok > out.txt",
            "echo ok > /work/out.txt",
            "echo ok > '/work/a b.txt'",
            "node -e 'console.log(1)' < /work/in.txt",
            "npm test 2> /dev/null",
            "npm test 2>&1",
            "echo x >> logs/out.txt",
        ] {
            assert!(is_sandbox_local_check(cmd), "runs: {cmd:?}");
        }
    }

    #[test]
    fn raw_absolute_paths_are_not_cut_short_by_quotes() {
        for cmd in [
            r#"node -e 'require("fs").readFileSync("/work/.''./etc/passwd")'"#,
            "node -e '1' /work/.\"\"./etc/x",
            "node t.js /work'/etc'",
        ] {
            assert!(!is_sandbox_local_check(cmd), "must ask: {cmd:?}");
        }
        assert!(is_sandbox_local_check(
            r#"node -e 'require("fs").readFileSync("/work/data.txt")'"#
        ));
    }

    #[test]
    fn python_flags_with_non_ascii_do_not_panic() {
        // Review repros: used to slice inside a multi-byte character.
        for cmd in [
            "python3 '-é'",
            "python '-b😀'",
            "python3 '-bé' x.py",
            "python -Wé x.py",
        ] {
            assert!(!is_sandbox_local_check(cmd), "{cmd:?}");
        }
        assert!(!python_sandbox_args_ok(&["-é"]));
        assert!(!python_sandbox_args_ok(&["-b😀"]));
        assert!(python_sandbox_args_ok(&["-c", "print('é')"]));
        assert!(python_sandbox_args_ok(&["-mpytest"]));
    }

    #[test]
    fn test_file_operands_must_be_project_paths_even_when_quoted() {
        for cmd in [
            // Review repros.
            "test -e '/etc/passwd'",
            "test -f '../other-project/.env'",
            "test -s ''/etc/passwd",
            "test -d \"/root\"",
            "test -r 'a/../../x'",
            "test -L '/etc/x'",
            "test -h '/etc/x'",
            "test -x '-x'",
            "test -e",
            "test '!' -e '/etc/passwd'",
            "test -f a -a -e '/etc/passwd'",
            "test -f a -o -e '/etc/passwd'",
            "test x -a '/etc/passwd'",
            "test -n x -o '/etc/passwd' = y",
            "test a -nt '/etc/passwd'",
            "test '/etc/passwd' -ot a",
            "test a -ef '../x'",
            // Unknown operators or shapes ask.
            "test -t 1",
            "test -v HOME",
            "test -o noclobber",
            "test -a /etc/passwd",
            "test -a x",
            "test x -a",
            "test x -a -a y",
            "test '(' -e '/etc/passwd' ')'",
            "test x = '-e'",
            "test -n -e '/etc/passwd'",
            "test -n '-e' '/etc/passwd'",
            "test -z '!'",
            "test a b",
            "test a = ",
            "test 1 -eq -1",
            "test 1 -eq x",
            "test",
            "test -e a b",
            "test '!'",
            "test '!' '!'",
        ] {
            assert!(!is_read_only_check(cmd), "must ask: {cmd:?}");
        }
        for cmd in [
            "test -e index.html",
            "test -s 'split check.html'",
            "test '!' -f build/out.js",
            "test -f a -a -d b",
            "test -f a -o '!' -d b",
            "test a -nt b",
            "test -n 'some text'",
            "test -z ''x",
            "test -n '/etc/passwd'",
            "test 'a b' = 'a b'",
            "test x '!=' '/etc/passwd'",
            "test 3 -ge 2",
            "test nonempty",
            "test '/etc/passwd'",
            "test -e index.html -a -n ok",
        ] {
            assert!(is_read_only_check(cmd), "runs: {cmd:?}");
        }
    }

    #[test]
    fn node_interactive_cargo_config_and_script_shell_ask() {
        for cmd in [
            "node -i",
            "node --interactive",
            "node -ie '1'",
            "node -pi '1'",
            "node -i -e '1'",
            "node --interactive -e '1'",
            "cargo test --config 'target.x.runner=\"sh\"'",
            "cargo build --config=build.rustc-wrapper=x",
            "cargo test -- --config",
            "npm test --script-shell=bash",
            "npm run build --script-shell bash",
            "yarn test --script-shell=sh",
            "yarn run lint --script-shell",
        ] {
            assert!(!is_sandbox_local_check(cmd), "must ask: {cmd:?}");
        }
        for cmd in [
            "node -e '1'",
            "node --test tests/x.test.js",
            "cargo test --release",
            "cargo build --configx-not-a-flag",
            "npm test -- --watch=false",
            "yarn run build",
        ] {
            assert!(is_sandbox_local_check(cmd), "runs: {cmd:?}");
        }
    }

    #[test]
    fn control_characters_inside_quotes_ask_in_both_splitters() {
        for cmd in [
            "grep -q 'a\nb' f",
            "grep -q \"a\nb\" f",
            "grep -q 'a\rb' f",
            "grep -q 'a\x1bb' f",
            "test -n \"\x07\"",
        ] {
            assert!(!is_read_only_check(cmd), "must ask: {cmd:?}");
            assert!(!is_sandbox_local_check(cmd), "must ask: {cmd:?}");
        }
        assert!(is_read_only_check("grep -q 'a\tb' f"));
    }
}
