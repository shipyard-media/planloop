//! Issue #93: strip local file:// links from assistant chat replies.
//!
//! Subscription coding CLIs (for example agy) sometimes answer with Markdown links to
//! local Mac paths such as [expenses.csv](file:///Users/me/project/expenses.csv). Those
//! links are broken on a phone client, so chat replies rewrite them to clean display text:
//! the link label when it is readable, otherwise the file name from the URL.
//!
//! [FileLinkStreamFilter] does the rewrite incrementally on live deltas. It holds back only
//! the suffix that could still turn out to be part of a file:// construct, and
//! [rewrite_file_links] is defined as feeding the whole text through the same filter, so the
//! streamed text and the final reply are always rewritten identically.

const SCHEME: &str = "file://";

/// Rewrite every local file:// link in text to clean display text.
pub fn rewrite_file_links(text: &str) -> String {
    let mut f = FileLinkStreamFilter::default();
    let mut out = f.push(text);
    out.push_str(&f.finish());
    out
}

/// Incremental version of [rewrite_file_links] for streamed assistant deltas.
impl Default for FileLinkStreamFilter {
    fn default() -> Self {
        Self {
            buf: String::new(),
            at_line_start: true,
            prev: None,
        }
    }
}

pub struct FileLinkStreamFilter {
    /// Text received but not yet decided on.
    buf: String,
    /// The next character in buf starts a line (in the original text).
    at_line_start: bool,
    /// The character before the next character in buf (in the original text).
    prev: Option<char>,
}

enum Step {
    /// Not enough input yet to decide; hold from this offset.
    Hold,
    /// Consumed this many bytes and produced this output.
    Emit(String, usize),
}

impl FileLinkStreamFilter {
    pub fn push(&mut self, chunk: &str) -> String {
        self.buf.push_str(chunk);
        self.drain(false)
    }

    pub fn finish(&mut self) -> String {
        self.drain(true)
    }

    fn drain(&mut self, eof: bool) -> String {
        let mut out = String::new();
        let mut i = 0usize;
        let buf = std::mem::take(&mut self.buf);
        while i < buf.len() {
            let rest = &buf[i..];
            let c = rest.chars().next().unwrap_or('\0');

            // Reference definitions: "[id]: file:///..." at the start of a line.
            if self.at_line_start && (c == ' ' || c == '[') {
                match try_ref_def(rest, eof) {
                    RefDef::Hold => break,
                    RefDef::Drop(n) => {
                        i += n;
                        self.at_line_start = true;
                        self.prev = Some('\n');
                        continue;
                    }
                    _ => {}
                }
            }

            let step = if c == '!' && (rest[1..].starts_with('[') || (rest.len() == 1 && !eof)) {
                if rest.len() == 1 {
                    Step::Hold
                } else {
                    match try_link(&rest[1..], eof) {
                        LinkMatch::Hold => Step::Hold,
                        LinkMatch::File { text, len } => Step::Emit(text, len + 1),
                        LinkMatch::No => Step::Emit("!".into(), 1),
                    }
                }
            } else if c == '[' {
                match try_link(rest, eof) {
                    LinkMatch::Hold => Step::Hold,
                    LinkMatch::File { text, len } => Step::Emit(text, len),
                    LinkMatch::No => Step::Emit("[".into(), 1),
                }
            } else if c == '<' {
                match try_autolink(rest, eof) {
                    LinkMatch::Hold => Step::Hold,
                    LinkMatch::File { text, len } => Step::Emit(text, len),
                    LinkMatch::No => Step::Emit("<".into(), 1),
                }
            } else if (c == 'f' || c == 'F') && scheme_boundary(self.prev) {
                match try_bare(rest, eof) {
                    LinkMatch::Hold => Step::Hold,
                    LinkMatch::File { text, len } => Step::Emit(text, len),
                    LinkMatch::No => Step::Emit(c.to_string(), c.len_utf8()),
                }
            } else {
                Step::Emit(c.to_string(), c.len_utf8())
            };

            match step {
                Step::Hold => break,
                Step::Emit(text, n) => {
                    out.push_str(&text);
                    if let Some(last) = buf[i..i + n].chars().next_back() {
                        self.prev = Some(last);
                        self.at_line_start = last == '\n';
                    }
                    i += n;
                }
            }
        }
        self.buf = buf[i..].to_string();
        out
    }
}

fn scheme_boundary(prev: Option<char>) -> bool {
    // Only a preceding scheme character means this "file://" is part of a longer word.
    !matches!(prev, Some(p) if p.is_ascii_alphanumeric())
}

fn starts_with_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// s is a (case-insensitive) prefix of file:// but not the whole scheme.
fn is_partial_scheme(s: &str) -> bool {
    s.len() < SCHEME.len() && SCHEME.as_bytes()[..s.len()].eq_ignore_ascii_case(s.as_bytes())
}

fn is_file_url(s: &str) -> bool {
    starts_with_ci(s, SCHEME)
}

enum LinkMatch {
    Hold,
    No,
    File { text: String, len: usize },
}

enum RefDef {
    Hold,
    No,
    Drop(usize),
}

/// Try a Markdown reference definition at the start of a line. A definition whose destination
/// is a file:// URL is dropped entirely (its uses fall back to plain labels).
fn try_ref_def(s: &str, eof: bool) -> RefDef {
    let line_end = s.find('\n');
    if line_end.is_none() && !eof && could_be_ref_def_line(s) {
        return RefDef::Hold;
    }
    let (line, n) = match line_end {
        Some(e) => (&s[..e], e + 1),
        None => (s, s.len()),
    };
    if is_file_ref_def(line) {
        RefDef::Drop(n)
    } else {
        RefDef::No
    }
}

fn split_ref_def(line: &str) -> Option<&str> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let inner = line[indent..].strip_prefix('[')?;
    let close = inner.find("]:")?;
    if close == 0 || inner[..close].contains('[') {
        return None;
    }
    Some(inner[close + 2..].trim_start_matches([' ', '\t']))
}

fn is_file_ref_def(line: &str) -> bool {
    let Some(dest) = split_ref_def(line.trim_end_matches('\r')) else {
        return false;
    };
    let angled = dest.starts_with('<');
    let dest = dest.strip_prefix('<').unwrap_or(dest);
    if !is_file_url(dest) {
        return false;
    }
    // Only drop real definitions: the URL, then optionally a quoted or parenthesized title.
    let end = if angled {
        match dest.find('>') {
            Some(e) => e + 1,
            None => return false,
        }
    } else {
        dest.find([' ', '\t']).unwrap_or(dest.len())
    };
    let title = dest[end..].trim();
    title.is_empty()
        || (title.len() >= 2
            && ((title.starts_with('"') && title.ends_with('"'))
                || (title.starts_with('\'') && title.ends_with('\''))
                || (title.starts_with('(') && title.ends_with(')'))))
}

/// Could the partial line still be a reference definition? Hold any line that starts with
/// optional indentation and "[" until its newline, so the decision never depends on chunking.
fn could_be_ref_def_line(s: &str) -> bool {
    let indent = s.len() - s.trim_start_matches(' ').len();
    indent <= 3 && (indent == s.len() || s[indent..].starts_with('['))
}

enum LabelEnd {
    Found(usize),
    /// The label cannot close (a blank line ends it).
    Invalid,
    /// Ran out of input.
    Open,
}

/// Find the end of a link label starting after "[": the matching "]". Link labels do not
/// span blank lines, so an unmatched "[" stops holding once a blank line follows.
fn label_end(s: &str) -> LabelEnd {
    let b = s.as_bytes();
    let mut depth = 0usize;
    let mut j = 1usize;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 1,
            b'[' => depth += 1,
            b']' if depth > 0 => depth -= 1,
            b']' => return LabelEnd::Found(j),
            b'\n' => {
                let mut k = j + 1;
                while k < b.len() && matches!(b[k], b' ' | b'\t' | b'\r') {
                    k += 1;
                }
                if k < b.len() && b[k] == b'\n' {
                    return LabelEnd::Invalid;
                }
            }
            _ => {}
        }
        j += 1;
    }
    LabelEnd::Open
}

fn label_or_none(s: &str, eof: bool) -> Result<usize, LinkMatch> {
    match label_end(s) {
        LabelEnd::Found(j) => Ok(j),
        LabelEnd::Invalid => Err(LinkMatch::No),
        LabelEnd::Open => Err(if eof { LinkMatch::No } else { LinkMatch::Hold }),
    }
}

/// Try an inline Markdown link or image body starting at "[".
fn try_link(s: &str, eof: bool) -> LinkMatch {
    let b = s.as_bytes();
    let le = match label_or_none(s, eof) {
        Ok(j) => j,
        Err(m) => return m,
    };
    let label = &s[1..le];
    let mut k = le + 1;
    if k >= b.len() {
        return if eof { LinkMatch::No } else { LinkMatch::Hold };
    }
    if b[k] != b'(' {
        return LinkMatch::No;
    }
    k += 1;
    while k < b.len() && (b[k] == b' ' || b[k] == b'\t') {
        k += 1;
    }
    if k >= b.len() {
        return if eof { LinkMatch::No } else { LinkMatch::Hold };
    }
    let angled = b[k] == b'<';
    let ds = if angled { k + 1 } else { k };
    let head = &s[ds.min(s.len())..];
    if head.len() < SCHEME.len() && !eof {
        let stopped = head
            .chars()
            .any(|ch| ch.is_whitespace() || ch == ')' || ch == '>');
        if !stopped && (head.is_empty() || is_partial_scheme(head)) {
            return LinkMatch::Hold;
        }
    }
    if !is_file_url(head) {
        // Not a file link: emit "[" and keep scanning, so a file:// inside the label or
        // destination is still rewritten.
        return LinkMatch::No;
    }
    let mut m = ds;
    let dest_end;
    if angled {
        loop {
            if m >= b.len() {
                return if eof {
                    unclosed_link(s)
                } else {
                    LinkMatch::Hold
                };
            }
            if b[m] == b'>' {
                dest_end = m;
                m += 1;
                break;
            }
            if b[m] == b'\n' {
                return unclosed_link(s);
            }
            m += 1;
        }
    } else {
        let mut depth = 0usize;
        loop {
            if m >= b.len() {
                return if eof {
                    unclosed_link(s)
                } else {
                    LinkMatch::Hold
                };
            }
            match b[m] {
                b'\\' if m + 1 >= b.len() && !eof => return LinkMatch::Hold,
                b'\\' if b.get(m + 1).is_some_and(u8::is_ascii_punctuation) => m += 1,
                b'(' => depth += 1,
                b')' if depth > 0 => depth -= 1,
                b')' => break,
                c if c.is_ascii_whitespace() => break,
                _ => {}
            }
            m += 1;
        }
        dest_end = m.min(b.len());
    }
    // Optional title, then ")". Anything else means this was not a complete link.
    let bad = |eof: bool| {
        if eof {
            unclosed_link(s)
        } else {
            LinkMatch::Hold
        }
    };
    let skip_spaces = |m: &mut usize| {
        while *m < b.len() && matches!(b[*m], b' ' | b'\t') {
            *m += 1;
        }
    };
    let had_space = m < b.len() && matches!(b[m], b' ' | b'\t');
    skip_spaces(&mut m);
    if m >= b.len() {
        return bad(eof);
    }
    if b[m] != b')' {
        if !had_space {
            return unclosed_link(s);
        }
        let close = match b[m] {
            b'"' => b'"',
            b'\'' => b'\'',
            b'(' => b')',
            _ => return unclosed_link(s),
        };
        m += 1;
        loop {
            if m >= b.len() {
                return bad(eof);
            }
            if b[m] == b'\n' {
                return unclosed_link(s);
            }
            if b[m] == b'\\' {
                if m + 1 >= b.len() && !eof {
                    return LinkMatch::Hold;
                }
                m += 2;
                continue;
            }
            if b[m] == close {
                m += 1;
                break;
            }
            m += 1;
        }
        skip_spaces(&mut m);
        if m >= b.len() {
            return bad(eof);
        }
        if b[m] != b')' {
            return unclosed_link(s);
        }
    }
    let dest = &s[ds..dest_end];
    LinkMatch::File {
        text: display_for_label(label, dest),
        len: m + 1,
    }
}

/// An unclosed "[label](file://..." at EOF: keep the label text, drop the destination.
fn unclosed_link(s: &str) -> LinkMatch {
    let Ok(le) = label_or_none(s, true) else {
        return LinkMatch::No;
    };
    let label = &s[1..le];
    let Some(after) = s[le + 1..].strip_prefix('(') else {
        return LinkMatch::No;
    };
    let p = after.trim_start_matches([' ', '\t']);
    let p = p.strip_prefix('<').unwrap_or(p);
    if !is_file_url(p) {
        return LinkMatch::No;
    }
    let line = p.find('\n').map(|n| &p[..n]).unwrap_or(p);
    let angled = after.trim_start_matches([' ', '\t']).starts_with('<');
    let (url, display_src) = if angled {
        match line.find('>') {
            Some(e) => (&line[..e + 1], &line[..e]),
            None => (line, line),
        }
    } else {
        let u = &line[..bare_url_len(line)];
        (u, u)
    };
    // Consume through the end of the URL only; anything after it is scanned normally.
    let mut consumed = s.len() - p.len() + url.len();
    if angled && url.ends_with('>') {
        let rest = &s[consumed..];
        let trimmed = rest.trim_start_matches([' ', '\t']);
        if let Some(t) = trimmed.strip_prefix(')') {
            consumed = s.len() - t.len();
        }
    }
    LinkMatch::File {
        text: display_for_label(label, display_src),
        len: consumed,
    }
}

fn display_for_label(label: &str, dest: &str) -> String {
    let t = label.trim();
    let rewritten = rewrite_file_links(label);
    if rewritten.trim().is_empty() || is_file_url(t) {
        display_name_from_file_url(dest)
    } else {
        rewritten
    }
}

fn try_autolink(s: &str, eof: bool) -> LinkMatch {
    let inner = &s[1..];
    if inner.len() < SCHEME.len() && !eof && (inner.is_empty() || is_partial_scheme(inner)) {
        return LinkMatch::Hold;
    }
    if !is_file_url(inner) {
        return LinkMatch::No;
    }
    match inner.find(['>', '\n', ' ', '\t']) {
        Some(e) if inner.as_bytes()[e] == b'>' => LinkMatch::File {
            text: display_name_from_file_url(&inner[..e]),
            len: e + 2,
        },
        Some(_) => LinkMatch::No,
        None if !eof => LinkMatch::Hold,
        None => {
            // Unclosed at EOF: rewrite the bare URL part.
            let n = bare_url_len(inner);
            LinkMatch::File {
                text: display_name_from_file_url(&inner[..n]),
                len: 1 + n,
            }
        }
    }
}

fn is_bare_terminator(c: char) -> bool {
    c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | '\x60')
}

/// Does the bare URL scan end at this closing bracket? Only when it is unmatched.
fn unmatched_closer(url_so_far: &str, c: char) -> bool {
    let (open, close) = match c {
        ')' => ('(', ')'),
        ']' => ('[', ']'),
        '}' => ('{', '}'),
        _ => return false,
    };
    url_so_far.matches(close).count() >= url_so_far.matches(open).count()
}

/// Length of a bare URL starting at s, excluding trailing sentence punctuation and
/// unmatched closing brackets.
fn bare_url_len(s: &str) -> usize {
    let mut end = s.len();
    for (i, c) in s.char_indices() {
        if is_bare_terminator(c) || unmatched_closer(&s[..i], c) {
            end = i;
            break;
        }
    }
    let mut url = &s[..end];
    while let Some(last) = url.chars().next_back() {
        let strip = match last {
            '.' | ',' | ';' | ':' | '!' | '?' => true,
            ')' => url.matches(')').count() > url.matches('(').count(),
            ']' => url.matches(']').count() > url.matches('[').count(),
            '}' => url.matches('}').count() > url.matches('{').count(),
            _ => false,
        };
        if !strip {
            break;
        }
        url = &url[..url.len() - last.len_utf8()];
    }
    url.len()
}

fn try_bare(s: &str, eof: bool) -> LinkMatch {
    if s.len() < SCHEME.len() {
        if !eof && is_partial_scheme(s) {
            return LinkMatch::Hold;
        }
        return LinkMatch::No;
    }
    if !is_file_url(s) {
        return LinkMatch::No;
    }
    let terminated = s[SCHEME.len()..]
        .char_indices()
        .any(|(i, c)| is_bare_terminator(c) || unmatched_closer(&s[..SCHEME.len() + i], c));
    if !eof && !terminated {
        return LinkMatch::Hold;
    }
    let n = bare_url_len(s);
    LinkMatch::File {
        text: display_name_from_file_url(&s[..n]),
        len: n,
    }
}

/// Readable name for a file:// URL: the last path segment, percent-decoded.
pub fn display_name_from_file_url(url: &str) -> String {
    let rest = if starts_with_ci(url, SCHEME) {
        &url[SCHEME.len()..]
    } else {
        url
    };
    // Drop the authority (empty, localhost, or a host name).
    let path = rest.find('/').map(|p| &rest[p..]).unwrap_or("");
    let path = path.split(['?', '#']).next().unwrap_or("");
    let decoded = percent_decode(path);
    decoded
        .split(['/', '\\'])
        .rfind(|seg| !seg.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| "local file".to_string())
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (
                (b[i + 1] as char).to_digit(16),
                (b[i + 2] as char).to_digit(16),
            ) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rw(s: &str) -> String {
        rewrite_file_links(s)
    }

    #[test]
    fn markdown_links_keep_their_labels() {
        assert_eq!(
            rw("See [expenses.csv](file:///Users/toddw/Code/gb58-e2e/project/.kip/uploads/expenses.csv) now."),
            "See expenses.csv now."
        );
        assert_eq!(
            rw("[e2e-test-favorite-surfboard.md](file:///Users/toddw/Musterbook/memory/e2e-test-favorite-surfboard.md)"),
            "e2e-test-favorite-surfboard.md"
        );
        assert_eq!(
            rw(&"[BTexpenses.csvBT](file:///Users/a/expenses.csv)".replace("BT", "\x60")),
            "\x60expenses.csv\x60"
        );
        assert_eq!(rw("[](file:///Users/a/b/report.pdf)"), "report.pdf");
        assert_eq!(
            rw("[file:///Users/a/x.csv](file:///Users/a/x.csv)"),
            "x.csv"
        );
        assert_eq!(rw("[a [b] c](file:///Users/a/x.csv)"), "a [b] c");
        assert_eq!(rw(r"[a\]b](file:///Users/a/x.csv)"), r"a\]b");
    }

    #[test]
    fn markdown_link_variants() {
        assert_eq!(rw(r#"[r](file:///Users/a/r.md "title")"#), "r");
        assert_eq!(rw("[r](<file:///Users/a/my report.md>)"), "r");
        assert_eq!(rw("[r](FILE://localhost/Users/a/r.md)"), "r");
        assert_eq!(rw("[r](file:///Users/a/my%20report.md)"), "r");
        assert_eq!(rw("[](file:///Users/a/my%20report.md)"), "my report.md");
        assert_eq!(rw("[r](file:///Users/a/r.md#L10-L20)"), "r");
        assert_eq!(rw("[r](file:///Users/a/f(1).md)"), "r");
    }

    #[test]
    fn images_become_alt_text() {
        assert_eq!(rw("![receipt](file:///Users/a/receipt.png)"), "receipt");
        assert_eq!(rw("![](file:///Users/a/receipt.png)"), "receipt.png");
        assert_eq!(
            rw("![pic](https://example.com/p.png)"),
            "![pic](https://example.com/p.png)"
        );
        assert_eq!(
            rw("[![pic](file:///Users/a/p.png)](https://example.com)"),
            "[pic](https://example.com)"
        );
        assert_eq!(rw("wow! [x](file:///a/x)"), "wow! x");
    }

    #[test]
    fn autolinks_and_bare_urls() {
        assert_eq!(
            rw("Open <file:///Users/toddw/a/notes.md>."),
            "Open notes.md."
        );
        assert_eq!(
            rw("Open <FILE://localhost/Users/a/notes.md>."),
            "Open notes.md."
        );
        assert_eq!(
            rw("Saved to file:///Users/toddw/a/out.csv."),
            "Saved to out.csv."
        );
        assert_eq!(rw("(file:///Users/toddw/a/out.csv)"), "(out.csv)");
        assert_eq!(rw("see file:///Users/a/out.csv, then"), "see out.csv, then");
        assert_eq!(rw("\x60file:///Users/a/out.csv\x60"), "\x60out.csv\x60");
        assert_eq!(rw("file:///Users/a/foo(1).md"), "foo(1).md");
        assert_eq!(rw("file:///Users/a/dir/"), "dir");
        assert_eq!(rw("file:///"), "local file");
        assert_eq!(rw("path: file:///Users/a/b%20c.txt"), "path: b c.txt");
    }

    #[test]
    fn non_file_links_are_untouched() {
        for s in [
            "See [docs](https://example.com/a) and <https://example.com>.",
            "mail <a@b.com>",
            "array[0] and [not a link]",
            "profile://x file: notes",
            "xfile:///Users/a",
            "[ref]: https://example.com/a\n",
            "a [b](c) d!",
            "héllo → wörld [x](https://e.com)",
        ] {
            assert_eq!(rw(s), s, "{s}");
        }
    }

    #[test]
    fn reference_definitions_to_file_urls_are_dropped() {
        assert_eq!(
            rw("See [expenses][1].\n\n[1]: file:///Users/toddw/a/expenses.csv\n"),
            "See [expenses][1].\n\n"
        );
        assert_eq!(rw("  [ref]: <file:///Users/a/x.md> \"t\"\nnext"), "next");
        assert_eq!(rw("[a.csv](file:///Users/a/a.csv)\n"), "a.csv\n");
        assert_eq!(rw("[1]: /Users/a/x\n"), "[1]: /Users/a/x\n");
    }

    #[test]
    fn unclosed_constructs_at_end_still_strip() {
        assert_eq!(rw("Here: [a](file:///Users/a/b.csv"), "Here: a");
        assert_eq!(rw("Here: <file:///Users/a/b.csv"), "Here: b.csv");
        assert_eq!(rw("[open label"), "[open label");
        assert_eq!(rw("ends with fi"), "ends with fi");
    }

    #[test]
    fn code_blocks_are_cleaned_too() {
        assert_eq!(
            rw("\x60\x60\x60\ncat file:///Users/a/x.txt\n\x60\x60\x60\n"),
            "\x60\x60\x60\ncat x.txt\n\x60\x60\x60\n"
        );
    }

    const CORPUS: &[&str] = &[
        "See [expenses.csv](file:///Users/toddw/Code/p/.kip/uploads/expenses.csv) and [docs](https://example.com).\n",
        "Open <file:///Users/toddw/a/notes.md>. Saved to file:///Users/a/out.csv, ok!\n[1]: file:///Users/a/x\n  [r]: <FILE://localhost/a/y> \"t\"\nend",
        "![receipt](file:///Users/a/receipt.png) ![](file:///a/b.png) [![pic](file:///a/p.png)](https://e.com)",
        "héllo → [répört](file:///Users/a/r%C3%A9.md) \x60file:///a/b\x60 (file:///a/c) [x](<file:///a/d e.md>)\nfin",
        "[a](file:///Users/a/b.csv",
        "trailing fi",
        "[ref]: fi",
        "file:///Users/a/dir(1)/report.pdf (file:///a/b(2).md) [r](<file:///a/my report.md>\nnext",
        "broken [a](file:///Users/a/b.csv and [docs](https://example.com) [open\n\nx",
        "[r](file:///Users/a/r.md \"draft (v2)\") [s](file:///a/s.md 'q')",
        "[unclosed label\nline two\n \nfile:///a/z",
        "  [unfinished",
        "plain text with [brackets] and ! and <tags>\n\n",
        "[r](file:///Users/a/r.md \"title\") [q]( https://x )",
    ];

    fn streamed(chunks: &[&str]) -> String {
        let mut f = FileLinkStreamFilter::default();
        let mut out = String::new();
        for c in chunks {
            out.push_str(&f.push(c));
        }
        out.push_str(&f.finish());
        out
    }

    #[test]
    fn streaming_matches_full_rewrite_at_every_split() {
        for text in CORPUS {
            let full = rw(text);
            assert!(
                !full.to_ascii_lowercase().contains("file://"),
                "{text} -> {full}"
            );
            let bounds: Vec<usize> = (0..=text.len())
                .filter(|i| text.is_char_boundary(*i))
                .collect();
            for &k in &bounds {
                let got = streamed(&[&text[..k], &text[k..]]);
                assert_eq!(got, full, "split {k} of {text:?}");
            }
            for size in 1..=7 {
                let mut chunks = Vec::new();
                let mut start = 0;
                while start < text.len() {
                    let mut end = (start + size).min(text.len());
                    while !text.is_char_boundary(end) {
                        end += 1;
                    }
                    chunks.push(&text[start..end]);
                    start = end;
                }
                assert_eq!(streamed(&chunks), full, "size {size} of {text:?}");
            }
            for (ai, &a) in bounds.iter().enumerate() {
                for &b in &bounds[ai..] {
                    let got = streamed(&[&text[..a], &text[a..b], &text[b..]]);
                    assert_eq!(got, full, "splits {a},{b} of {text:?}");
                }
            }
        }
    }

    #[test]
    fn review_edge_cases() {
        assert_eq!(rw("path:file:///Users/a/x.csv"), "path:x.csv");
        assert_eq!(rw("-file:///Users/a/x.csv"), "-x.csv");
        assert_eq!(
            rw("[file:///Users/a/x.csv](https://example.com)"),
            "[x.csv](https://example.com)"
        );
        assert_eq!(
            rw("broken [a](file:///Users/a/b.csv\nnext paragraph) here"),
            "broken a\nnext paragraph) here"
        );
        assert_eq!(
            rw("[Note]: file:///Users/a/x.csv was updated.\n"),
            "[Note]: x.csv was updated.\n"
        );
        assert_eq!(rw(r"[a\]b]: file:///Users/a/x.csv"), "");
        let long = format!(
            "[{}](file:///Users/a/x.csv) and file:///{}",
            "L".repeat(9000),
            "p/".repeat(5000)
        );
        let out = rw(&long);
        assert!(
            out.starts_with(&format!("{} and ", "L".repeat(9000))),
            "{}",
            &out[..40]
        );
        assert!(!out.contains("file://"));
    }

    #[test]
    fn second_review_edge_cases() {
        assert_eq!(rw("file:///Users/a/dir(1)/report.pdf"), "report.pdf");
        assert_eq!(rw("file:///Users/a/dir[1]/report.pdf"), "report.pdf");
        assert_eq!(rw("(file:///Users/a/foo(1).md)"), "(foo(1).md)");
        assert_eq!(
            rw("broken [a](file:///Users/a/b.csv and [docs](https://example.com)"),
            "broken a and [docs](https://example.com)"
        );
        assert_eq!(rw(r#"[r](file:///Users/a/r.md "draft (v2)")"#), "r");
        assert_eq!(rw("[r](<file:///Users/a/my report.md>\nnext"), "r\nnext");
        assert_eq!(rw("[r](<file:///Users/a/r.md>\nnext"), "r\nnext");
        assert_eq!(
            rw("[![icon](file:///a/icon.png) Report](file:///a/report.pdf)"),
            "icon Report"
        );
        assert_eq!(rw("[open\n\nfile:///Users/a/x.csv"), "[open\n\nx.csv");
    }
}
