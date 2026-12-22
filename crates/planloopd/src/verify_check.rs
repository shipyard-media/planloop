//! Read-only check classifier for planner `## Verify` commands (#115).
//!
//! With `workflows.coding.verify.planner_commands: auto` (the default), a command the planner
//! proposes runs without an approval prompt only when this module can show that it reads or
//! checks files and nothing else: `test -s index.html`, `grep -q total index.html`,
//! `node --test tests/split-check.test.js`, or a `node -e` script that only reads with `fs`.
//! Every other command (installs, writes, network, anything this parser does not understand)
//! still asks. The commands run inside the exeat sandbox either way; this only decides
//! whether a person is asked first.
//!
//! The rules are deliberately narrow:
//! - The command is split into simple commands joined by `&&` only. Any other shell feature
//!   outside single quotes (`;`, `|`, `||`, `&`, redirection `<` `>`, `$`, backticks, `(`, `)`,
//!   `{`, `}`, `[`, `]`, `\`, `~`, `!`, `#`, newlines) makes the command ask. Inside double
//!   quotes `$`, backticks and `\` also make it ask. Unbalanced quotes ask.
//! - Each simple command starts with an allowlisted program, named bare (no path, no
//!   `VAR=value` prefix), with arguments the program cannot use to write, run other programs
//!   or follow forever.
//! - Path arguments stay inside the project: no absolute paths, no `..`.

/// Whether `cmd` only reads or checks files (see the module docs). `false` means "ask".
pub fn is_read_only_check(cmd: &str) -> bool {
    let Some(segments) = split_simple_commands(cmd) else {
        return false;
    };
    !segments.is_empty()
        && segments
            .iter()
            .all(|words| !words.is_empty() && simple_command_is_read_only(words))
}

/// One shell word: its text after quote removal, and whether any part of it was quoted (a
/// quoted `*` is not a glob, a quoted `-e` script is data).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Word {
    text: String,
    quoted: bool,
}

/// Split into simple commands joined by `&&`, each a list of words. `None` for anything this
/// small parser does not accept.
fn split_simple_commands(cmd: &str) -> Option<Vec<Vec<Word>>> {
    let mut segments: Vec<Vec<Word>> = Vec::new();
    let mut words: Vec<Word> = Vec::new();
    let mut cur = String::new();
    let mut cur_quoted = false;
    let mut in_word = false;
    let mut chars = cmd.trim().chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                cur_quoted = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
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
                        Some(ch) => cur.push(ch),
                    }
                }
            }
            ' ' | '\t' => {
                if in_word {
                    words.push(Word {
                        text: std::mem::take(&mut cur),
                        quoted: cur_quoted,
                    });
                    cur_quoted = false;
                    in_word = false;
                }
            }
            '&' => {
                if chars.next() != Some('&') {
                    return None;
                }
                if in_word {
                    words.push(Word {
                        text: std::mem::take(&mut cur),
                        quoted: cur_quoted,
                    });
                    cur_quoted = false;
                    in_word = false;
                }
                if words.is_empty() {
                    return None;
                }
                segments.push(std::mem::take(&mut words));
            }
            ';' | '|' | '<' | '>' | '$' | '`' | '(' | ')' | '{' | '}' | '[' | ']' | '\\' | '~'
            | '!' | '#' | '\n' | '\r' => return None,
            c if c.is_control() => return None,
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        words.push(Word {
            text: cur,
            quoted: cur_quoted,
        });
    }
    // A glob at the start of an unquoted word can expand to a file name that reads as an
    // option (`-f`), so it asks. `tests/*.test.js` is fine.
    if segments
        .iter()
        .chain(std::iter::once(&words))
        .flatten()
        .any(|w| !w.quoted && w.text.starts_with(['*', '?']))
    {
        return None;
    }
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

fn simple_command_is_read_only(words: &[Word]) -> bool {
    let program = &words[0];
    // `FOO=bar cmd`, `./script`, `/bin/rm`: ask.
    if program.quoted || program.text.contains('/') || program.text.contains('=') {
        return false;
    }
    let args = &words[1..];
    match program.text.as_str() {
        "true" => args.is_empty(),
        // `test` only evaluates its expression. Operands must be project paths or plain
        // strings; options are test operators such as `-s`, `-f`, `-n`.
        "test" => args
            .iter()
            .all(|a| a.text.starts_with('-') || a.quoted || is_project_path(&a.text)),
        // Readers with no option that writes a file or runs a program. `tail -f` follows
        // forever, so it asks.
        "cat" | "head" | "wc" | "ls" | "stat" | "cmp" => plain_reader_args(args, &[]),
        // GNU diff writes a file with `--output=FILE` (and unique abbreviations such as
        // `--out`), so any option starting with `--o` or a short cluster holding `o` asks.
        "diff" => plain_reader_args(args, &["--output", "-o"]),
        "tail" => plain_reader_args(args, &["-f", "-F", "--follow", "--retry"]),
        "grep" | "egrep" | "fgrep" => grep_args_ok(args),
        "node" => node_args_ok(args),
        _ => false,
    }
}

/// Options are allowed unless listed in `deny` (by name or `--name=value` prefix); operands
/// must be project paths.
fn plain_reader_args(args: &[Word], deny: &[&str]) -> bool {
    args.iter().all(|a| {
        if a.text.starts_with('-') && !a.quoted {
            let name = a.text.split('=').next().unwrap_or("");
            // A short option cluster such as `-nf` holds `-f`.
            let cluster_hits = !a.text.starts_with("--")
                && deny
                    .iter()
                    .filter(|d| d.len() == 2 && !d.starts_with("--"))
                    .any(|d| a.text[1..].contains(&d[1..]));
            let abbrev_hits = name.starts_with("--o") && deny.contains(&"--output");
            !deny.contains(&name) && !cluster_hits && !abbrev_hits
        } else {
            is_project_path(&a.text)
        }
    })
}

/// grep reads files and prints; no option writes or runs anything. The first operand is the
/// pattern (any text); the rest are project paths. `-e PATTERN` / `-f FILE` take a value.
fn grep_args_ok(args: &[Word]) -> bool {
    let mut pattern_seen = false;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a.text.starts_with('-') && !a.quoted && a.text != "-" {
            if a.text == "-e" || a.text == "--regexp" {
                pattern_seen = true;
                i += 2;
                continue;
            }
            if a.text == "-f" || a.text == "--file" {
                if args.get(i + 1).is_none_or(|p| !is_project_path(&p.text)) {
                    return false;
                }
                pattern_seen = true;
                i += 2;
                continue;
            }
            if a.text.starts_with("--file=") && !is_project_path(&a.text["--file=".len()..]) {
                return false;
            }
            if a.text.starts_with("--regexp=") || a.text.starts_with("--file=") {
                pattern_seen = true;
            }
            i += 1;
            continue;
        }
        if !pattern_seen {
            pattern_seen = true;
        } else if !is_project_path(&a.text) {
            return false;
        }
        i += 1;
    }
    pattern_seen
}

/// `node --test <files>`, `node --check <file>`, or `node -e|--eval|-p|--print '<script>'`
/// whose script only reads (see [`node_script_is_read_only`]).
fn node_args_ok(args: &[Word]) -> bool {
    let Some(first) = args.first() else {
        return false;
    };
    if first.quoted {
        return false;
    }
    match first.text.as_str() {
        "--test" | "--check" | "-c" => {
            args.len() >= 2 && args[1..].iter().all(|a| is_project_path(&a.text))
        }
        "-e" | "--eval" | "-p" | "--print" => {
            args.len() == 2 && node_script_is_read_only(&args[1].text)
        }
        _ => false,
    }
}

/// Modules a read-only `node -e` script may `require`.
const NODE_READ_MODULES: &[&str] = &[
    "fs",
    "node:fs",
    "path",
    "node:path",
    "assert",
    "node:assert",
    "assert/strict",
    "node:assert/strict",
];

/// Identifier prefixes (lowercase) that name a writing, process-spawning or network API.
const NODE_DENIED_PREFIXES: &[&str] = &[
    "write",
    "append",
    "unlink",
    "rm",
    "rename",
    "mkdir",
    "mkdtemp",
    "copy",
    "cp",
    "symlink",
    "link",
    "lchmod",
    "chmod",
    "fchmod",
    "lchown",
    "chown",
    "fchown",
    "truncate",
    "ftruncate",
    "utimes",
    "futimes",
    "lutimes",
    "open",
    "createwrite",
    "spawn",
    "exec",
    "fork",
    "fetch",
    "eval",
    "import",
    "child",
    "worker",
    "http",
    "net",
    "dgram",
    "tls",
    "dns",
    "websocket",
    "xmlhttprequest",
    "getbuiltinmodule",
    "binding",
    "_linkedbinding",
    "dlopen",
    "kill",
    "chdir",
    "setuid",
    "setgid",
    "mainmodule",
    "constructor",
    "prototype",
    "__proto__",
    "__define",
    "__lookup",
    "globalthis",
    "global",
    "reflect",
    "proxy",
    "object",
    "function",
    "module",
    "exports",
    "symbol",
    "bind",
    "call",
    "apply",
    "cluster",
    "vm",
    "inspector",
    "env",
    "wasm",
    "webassembly",
    "utf8stream",
    "eventsource",
    "localstorage",
    "sessionstorage",
    "report",
];

/// A `node -e` script that can only read: no computed property access (`[`), so every
/// property it touches is named in the source; no identifier (in code or strings) that
/// starts like a writing, spawning or network API; and `require` only with a literal
/// read-only module name. This is a lint, not a sandbox: the command still runs inside
/// exeat. Anything it cannot see through asks.
fn node_script_is_read_only(script: &str) -> bool {
    if script.trim().is_empty() || script.contains('[') || script.contains(']') {
        return false;
    }
    // `require('fs')` only, with a literal module name.
    let mut rest = script;
    while let Some(pos) = rest.find("require") {
        let after = rest[pos + "require".len()..].trim_start();
        let Some(after) = after.strip_prefix('(') else {
            return false;
        };
        let after = after.trim_start();
        let Some(q) = after.chars().next().filter(|c| matches!(c, '\'' | '"')) else {
            return false;
        };
        let body = &after[1..];
        let Some(end) = body.find(q) else {
            return false;
        };
        if !NODE_READ_MODULES.contains(&&body[..end]) {
            return false;
        }
        if !body[end + 1..].trim_start().starts_with(')') {
            return false;
        }
        rest = &body[end + 1..];
    }
    let mut ident = String::new();
    for c in script.chars().chain(std::iter::once(' ')) {
        if c.is_ascii_alphanumeric() || c == '_' || c == '$' {
            ident.push(c.to_ascii_lowercase());
            continue;
        }
        if !ident.is_empty() {
            if ident != "require" && NODE_DENIED_PREFIXES.iter().any(|p| ident.starts_with(p)) {
                return false;
            }
            ident.clear();
        }
        // Non-ASCII identifiers or escapes (`write`) could hide a name.
        if !c.is_ascii() || c == '\\' {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_checks_from_issue_115_run_without_asking() {
        for cmd in [
            "node --test tests/split-check.test.js",
            "node -e \"const s=require('fs').readFileSync('split-check.html','utf8'); if(!s.includes('<script>')) process.exit(1)\"",
            "node -e 'const fs = require(\"node:fs\"); const t = fs.readFileSync(\"index.html\", \"utf8\"); if (!/<style>/.test(t)) { console.error(\"no style\"); process.exit(1); }'",
            "test -s split-check.html",
            "test -f index.html && grep -q '<script>' index.html",
            "grep -q 'Split' split-check.html",
            "grep -c total index.html",
            "node --check split-check.js",
            "cat index.html",
            "wc -l index.html",
            "head -n 5 index.html",
            "ls tests",
            "node --test tests/*.test.js",
            "true",
        ] {
            assert!(is_read_only_check(cmd), "should not ask: {cmd}");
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
            "node -e \"require('fs').writeFileSync('x','y')\"",
            "node -e \"require('fs').appendFileSync('x','y')\"",
            "node -e \"require('fs').rmSync('x')\"",
            "node -e \"require('fs').createWriteStream('x')\"",
            "node -e \"const {writeFileSync: w} = require('fs'); w('x','y')\"",
            "node -e \"require('fs').openSync('x','w')\"",
            "node -e \"require('child_process').execSync('rm -rf /')\"",
            "node -e \"require('http').get('http://example.com')\"",
            "node -e \"fetch('https://example.com')\"",
            "node -e \"import('fs').then(f => f.writeFileSync('x','y'))\"",
            "node -e \"const m='fs'; require(m)\"",
            "node -e \"require('f'+'s')\"",
            "node -e \"const fs=require('fs'); fs['write'+'FileSync']('x','y')\"",
            "node -e \"Object.values(require('fs')).forEach(f => f('x'))\"",
            "node -e \"process.getBuiltinModule('fs').readFileSync('x')\"",
            "node -e \"eval('1')\"",
            "node -e \"new Function('return 1')()\"",
            "node -e \"this.constructor\"",
            "node -e \"globalThis.process\"",
            "node -e \"process.env.HOME\"",
            "node -e \"process.kill(1)\"",
            "node -e \"new (require('fs').Utf8Stream)({dest: 'x'})\"",
            "node -e \"process.report.writeReport()\"",
            "node -e \"require('fs').\\u0077riteFileSync('x','y')\"",
            "node --require ./evil.js --test t.js",
            "node --import ./evil.mjs -e 1",
            "node --test",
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
            "cat ~/.ssh/id_rsa",
            "cat /etc/passwd",
            "cat ../outside.txt",
            "grep -q x /etc/passwd",
            "grep -f /etc/passwd x",
            "tail -f log.txt",
            "tail -nf log.txt",
            "[ -s index.html ]",
            "cat *",
            "tail *.log",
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
    }
}
