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

/// Most text one undecided construct may hold back while streaming. A candidate that is still
/// undecided after this many bytes is treated as plain text, so live output is never held
/// back unboundedly and each byte is rescanned only within this window (linear time).
const MAX_HOLD_BYTES: usize = 4096;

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
            in_web_url: false,
            skip: Tail::None,
            pending_tail: Tail::None,
            skip_after_angled: false,
            depth: [0; 3],
            held_spaces: String::new(),
            token_head: String::new(),
            at_token_start: true,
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
    /// The next character continues an http:// or https:// URL token.
    in_web_url: bool,
    /// Drop the tail of an over-long file:// construct that grew past the hold bound and was
    /// already replaced.
    skip: Tail,
    /// Tail to drop after the construct currently being emitted.
    pending_tail: Tail,
    /// In Tail::Angled, the closing ">" was dropped; now drop spaces and one ")".
    skip_after_angled: bool,
    /// Bracket balance of the over-long destination consumed so far (for Tail::Link).
    depth: [i32; 3],
    /// Spaces seen after the closing ">" of an angled link, held until the next char.
    held_spaces: String,
    /// Lowercased start of the current token (up to 8 bytes), to spot http:// and https://.
    token_head: String,
    at_token_start: bool,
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
        self.pending_tail = Tail::None;
        while i < buf.len() {
            let rest = &buf[i..];
            let c = rest.chars().next().unwrap_or('\0');

            match self.skip {
                Tail::None => {}
                Tail::AngledAfter => {
                    self.skip = Tail::Angled;
                    self.skip_after_angled = true;
                    continue;
                }
                Tail::Bare => {
                    // Same rule as bare_url_len: stop at a bare terminator or an unmatched
                    // closing bracket, keeping that character.
                    let slot = match c {
                        '(' | ')' => Some(0),
                        '[' | ']' => Some(1),
                        '{' | '}' => Some(2),
                        _ => None,
                    };
                    let closes = matches!(c, ')' | ']' | '}');
                    let unmatched = closes && slot.is_some_and(|k| self.depth[k] <= 0);
                    if is_bare_terminator(c) || unmatched {
                        self.skip = Tail::None;
                        // Re-process this character normally.
                        continue;
                    }
                    if let Some(k) = slot {
                        if closes {
                            self.depth[k] -= 1;
                        } else {
                            self.depth[k] += 1;
                        }
                    }
                    i += c.len_utf8();
                    self.prev = Some(c);
                    self.at_line_start = c == '\n';
                    continue;
                }
                Tail::Link => {
                    // Same rule as bare_url_len: stop at a bare terminator or an unmatched
                    // closing bracket, keeping that character.
                    let slot = match c {
                        '(' | ')' => Some(0),
                        '[' | ']' => Some(1),
                        '{' | '}' => Some(2),
                        _ => None,
                    };
                    let closes = matches!(c, ')' | ']' | '}');
                    let unmatched = closes && slot.is_some_and(|k| self.depth[k] <= 0);
                    if is_bare_terminator(c) || unmatched {
                        self.skip = Tail::None;
                        // Re-process this character normally.
                        continue;
                    }
                    if let Some(k) = slot {
                        if closes {
                            self.depth[k] -= 1;
                        } else {
                            self.depth[k] += 1;
                        }
                    }
                    i += c.len_utf8();
                    self.prev = Some(c);
                    self.at_line_start = c == '\n';
                    continue;
                }
                Tail::Auto => {
                    if c == '>' {
                        i += 1;
                        self.prev = Some(c);
                        self.skip = Tail::None;
                        continue;
                    }
                    if is_bare_terminator(c) {
                        self.skip = Tail::None;
                        continue;
                    }
                    i += c.len_utf8();
                    self.prev = Some(c);
                    self.at_line_start = c == '\n';
                    continue;
                }
                Tail::Angled => {
                    if self.skip_after_angled {
                        if c == ' ' || c == '\t' {
                            self.held_spaces.push(c);
                            i += 1;
                            self.prev = Some(c);
                            continue;
                        }
                        self.skip = Tail::None;
                        self.skip_after_angled = false;
                        if c == ')' {
                            // Drop the Markdown link's closing ")" and the spaces before it.
                            self.held_spaces.clear();
                            i += 1;
                            self.prev = Some(c);
                            self.at_line_start = false;
                            continue;
                        }
                        // A title or other text follows: keep the spaces.
                        out.push_str(&self.held_spaces);
                        self.held_spaces.clear();
                        continue;
                    }
                    if c == '>' {
                        i += 1;
                        self.prev = Some(c);
                        self.skip_after_angled = true;
                        continue;
                    }
                    if is_bare_terminator(c) {
                        self.skip = Tail::None;
                        continue;
                    }
                    i += c.len_utf8();
                    self.prev = Some(c);
                    self.at_line_start = c == '\n';
                    continue;
                }
            }

            // Reference definitions: "[id]: file:///..." at the start of a line.
            if self.at_line_start && (c == ' ' || c == '[') {
                match try_ref_def(rest, eof) {
                    RefDef::Hold if rest.len() <= MAX_HOLD_BYTES => break,
                    RefDef::Drop(n) => {
                        i += n;
                        self.at_line_start = true;
                        self.prev = Some('\n');
                        self.in_web_url = false;
                        continue;
                    }
                    _ => {}
                }
            }

            let bare_ok = (c == 'f' || c == 'F') && scheme_boundary(self.prev) && !self.in_web_url;
            let step = if c == '!' && (rest[1..].starts_with('[') || (rest.len() == 1 && !eof)) {
                if rest.len() == 1 {
                    Step::Hold
                } else {
                    match try_link(&rest[1..], eof) {
                        LinkMatch::Hold => Step::Hold,
                        LinkMatch::File { text, len, tail } => {
                            arm_tail(tail, len + 1 == rest.len(), eof, &mut self.pending_tail);
                            Step::Emit(text, len + 1)
                        }
                        LinkMatch::No => Step::Emit("!".into(), 1),
                    }
                }
            } else if c == '[' {
                match try_link(rest, eof) {
                    LinkMatch::Hold => Step::Hold,
                    LinkMatch::File { text, len, tail } => {
                        arm_tail(tail, len == rest.len(), eof, &mut self.pending_tail);
                        Step::Emit(text, len)
                    }
                    LinkMatch::No => Step::Emit("[".into(), 1),
                }
            } else if c == '<' {
                match try_autolink(rest, eof) {
                    LinkMatch::Hold => Step::Hold,
                    LinkMatch::File { text, len, tail } => {
                        arm_tail(tail, len == rest.len(), eof, &mut self.pending_tail);
                        Step::Emit(text, len)
                    }
                    LinkMatch::No => Step::Emit("<".into(), 1),
                }
            } else if bare_ok {
                match try_bare(rest, eof) {
                    LinkMatch::Hold => Step::Hold,
                    LinkMatch::File { text, len, tail } => {
                        arm_tail(tail, len == rest.len(), eof, &mut self.pending_tail);
                        Step::Emit(text, len)
                    }
                    LinkMatch::No => Step::Emit(c.to_string(), c.len_utf8()),
                }
            } else {
                Step::Emit(c.to_string(), c.len_utf8())
            };

            let step = match step {
                Step::Hold if rest.len() > MAX_HOLD_BYTES => {
                    if bare_ok && is_file_url(rest) {
                        // A bare file:// URL longer than the bound: replace what is clearly
                        // part of it and drop the rest of the URL up to its terminator.
                        self.pending_tail = Tail::Bare;
                        Step::Emit(display_name_from_file_url(hold_prefix(rest)), 0)
                    } else if c == '<' && is_file_url(&rest[1..]) {
                        self.pending_tail = Tail::Auto;
                        Step::Emit(display_name_from_file_url(hold_prefix(&rest[1..])), 1)
                    } else if let Some((text, n, tail_open, tail)) = held_unclosed_link(rest, c) {
                        // Past the bound, an unfinished "[label](file://..." is treated as an
                        // unclosed link, exactly as it is once its destination passes the bound.
                        let _ = (tail_open, eof);
                        self.pending_tail = tail;
                        Step::Emit(text, n)
                    } else {
                        // Give up on this candidate: emit it as plain text and keep scanning,
                        // so any file:// inside is still rewritten by the bare-URL rule.
                        Step::Emit(c.to_string(), c.len_utf8())
                    }
                }
                other => other,
            };

            if self.pending_tail != Tail::None {
                self.skip = self.pending_tail;
                self.pending_tail = Tail::None;
                self.skip_after_angled = self.skip == Tail::AngledAfter;
                if self.skip == Tail::AngledAfter {
                    self.skip = Tail::Angled;
                }
                self.held_spaces.clear();
                if let Step::Emit(_, n) = &step {
                    self.depth = bracket_depth(&buf[i..i + n]);
                }
            }

            match step {
                Step::Hold => break,
                Step::Emit(text, n) => {
                    out.push_str(&text);
                    self.track(&buf[i..i + n]);
                    i += n;
                }
            }
        }
        if eof && self.skip == Tail::Angled && self.skip_after_angled {
            out.push_str(&self.held_spaces);
            self.held_spaces.clear();
            self.skip = Tail::None;
            self.skip_after_angled = false;
        }
        self.buf = buf[i..].to_string();
        out
    }

    /// Update line-start, previous-character, and web-URL state for consumed original text.
    fn track(&mut self, consumed: &str) {
        for ch in consumed.chars() {
            if ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\'' | '(' | ')' | '\x60') {
                self.in_web_url = false;
                self.token_head.clear();
                self.at_token_start = true;
            } else {
                if self.at_token_start && self.token_head.len() < 8 {
                    self.token_head.push(ch.to_ascii_lowercase());
                    if self.token_head == "http://" || self.token_head == "https://" {
                        self.in_web_url = true;
                    }
                }
                if self.token_head.len() >= 8
                    || !("https://".starts_with(self.token_head.as_str())
                        || "http://".starts_with(self.token_head.as_str()))
                {
                    self.at_token_start = false;
                }
            }
            self.prev = Some(ch);
            self.at_line_start = ch == '\n';
        }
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

/// Tail of an over-long construct whose end has not arrived yet; drop it once it does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tail {
    None,
    /// "[label](file://..." destination: drop up to the next ")", ">" or bare terminator,
    /// keeping that character.
    Link,
    /// "<file://..." autolink or "[label](<file://...": drop through the closing ">", then
    /// spaces and one ")" for Markdown links.
    Angled,
    /// "<file://..." autolink: drop through the closing ">", then stop.
    Auto,
    /// Bare file:// URL: drop up to the next bare terminator, keeping it.
    Bare,
    /// As Angled, but the closing ">" was already consumed: drop spaces and one ")".
    AngledAfter,
}

enum LinkMatch {
    Hold,
    No,
    File {
        text: String,
        len: usize,
        tail: Tail,
    },
}

enum RefDef {
    Hold,
    No,
    Drop(usize),
}

/// Try a Markdown reference definition at the start of a line. A definition whose destination
/// is a file:// URL is dropped entirely (its uses fall back to plain labels).
fn try_ref_def(s: &str, eof: bool) -> RefDef {
    // Bound the newline search so long lines are not rescanned in full on every chunk.
    let line_end = s.as_bytes()[..s.len().min(MAX_HOLD_BYTES + 1)]
        .iter()
        .position(|&b| b == b'\n');
    if line_end.is_none() && s.len() > MAX_HOLD_BYTES {
        return RefDef::No;
    }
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
        if j > MAX_HOLD_BYTES {
            return LabelEnd::Invalid;
        }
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
            if m > ds + MAX_HOLD_BYTES {
                return overlong_link(s, ds, m, true);
            }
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
            if m > ds + MAX_HOLD_BYTES {
                return overlong_link(s, ds, m, false);
            }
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
                b'\n' | b'\r' => break,
                b' ' | b'\t' => {
                    // Spaces may be part of an unbracketed file:// destination
                    // ([r](file:///Users/a/my report.md)), unless a title or ")" follows.
                    let mut k = m;
                    while k < b.len() && matches!(b[k], b' ' | b'\t') {
                        k += 1;
                    }
                    if k >= b.len() {
                        if !eof {
                            return LinkMatch::Hold;
                        }
                        break;
                    }
                    if matches!(b[k], b')' | b'"' | b'\'' | b'(' | b'\n' | b'\r') {
                        break;
                    }
                    m = k;
                    continue;
                }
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
        tail: Tail::None,
    }
}

/// A file link whose destination ran past the hold bound. Emit the bounded replacement and
/// consume only the bounded prefix; the tail is dropped char by char by the skip state in
/// drain, so the result never depends on how much text is buffered.
fn overlong_link(s: &str, ds: usize, m: usize, angled: bool) -> LinkMatch {
    let Ok(le) = label_or_none(s, true) else {
        return LinkMatch::No;
    };
    let label = &s[1..le];
    let _ = m;
    // The bounded prefix is measured from the start of the construct, as in the held path.
    let end = hold_prefix(s).len();
    // Run the same char-by-char tail rules over the bounded prefix: if the tail already
    // ends inside it, consume only up to there and do not arm a skip.
    let (len, tail) = bounded_tail(s, ds, end, if angled { Tail::Angled } else { Tail::Link });
    LinkMatch::File {
        text: display_for_label(label, hold_prefix(&s[ds.min(end)..end])),
        len,
        tail,
    }
}

/// Apply the tail-skipping rules of `kind` to s[from..end] char by char, exactly as the skip
/// state in drain would. Returns the offset where the tail ends (a kept terminator, or the
/// char after a dropped one) and Tail::None, or `end` and the tail state to continue with
/// (kind, or Tail::AngledAfter) when the tail runs past `end`.
fn bounded_tail(s: &str, from: usize, end: usize, kind: Tail) -> (usize, Tail) {
    let seg = &s[from..end];
    let mut depth = [0i32; 3];
    let mut after = false;
    let mut spaces_start = 0usize;
    for (off, c) in seg.char_indices() {
        let idx = from + off;
        match kind {
            Tail::Link => {
                let slot = match c {
                    '(' | ')' => Some(0),
                    '[' | ']' => Some(1),
                    '{' | '}' => Some(2),
                    _ => None,
                };
                let closes = matches!(c, ')' | ']' | '}');
                let unmatched = closes && slot.is_some_and(|k| depth[k] <= 0);
                if is_bare_terminator(c) || unmatched {
                    return (idx, Tail::None);
                }
                if let Some(k) = slot {
                    if closes {
                        depth[k] -= 1;
                    } else {
                        depth[k] += 1;
                    }
                }
            }
            Tail::Auto => {
                if c == '>' {
                    return (idx + 1, Tail::None);
                }
                if is_bare_terminator(c) {
                    return (idx, Tail::None);
                }
            }
            Tail::Angled => {
                if after {
                    if c == ' ' || c == '\t' {
                        continue;
                    }
                    if c == ')' {
                        return (idx + 1, Tail::None);
                    }
                    return (spaces_start, Tail::None);
                }
                if c == '>' {
                    after = true;
                    spaces_start = idx + 1;
                    continue;
                }
                if is_bare_terminator(c) {
                    return (idx, Tail::None);
                }
            }
            _ => {}
        }
    }
    if kind == Tail::Angled && after {
        return (end, Tail::AngledAfter);
    }
    (end, kind)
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
    // If the destination runs to the end of the buffered text, its tail may still arrive.
    let tail = if consumed >= s.len() {
        if angled {
            Tail::Angled
        } else {
            Tail::Link
        }
    } else {
        Tail::None
    };
    LinkMatch::File {
        text: display_for_label(label, hold_prefix(display_src)),
        len: consumed,
        tail,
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
    let window = hold_prefix(inner);
    let found = window
        .find(['>', '\n', ' ', '\t', '<'])
        .or(if inner.len() > window.len() {
            Some(window.len())
        } else {
            None
        });
    match found {
        Some(e) if inner.as_bytes()[e] == b'>' => LinkMatch::File {
            text: display_name_from_file_url(&inner[..e]),
            len: e + 2,
            tail: Tail::None,
        },
        Some(e)
            if inner.len() > window.len() && e == window.len() && inner.as_bytes()[e] != b'<' =>
        {
            // Over-long autolink with no terminator inside the bound: name it from the
            // prefix and drop the rest through its closing ">".
            LinkMatch::File {
                text: display_name_from_file_url(window),
                len: 1 + window.len(),
                tail: if eof && window.len() == inner.len() {
                    Tail::None
                } else {
                    Tail::Auto
                },
            }
        }
        Some(_) => LinkMatch::No,
        None if !eof => LinkMatch::Hold,
        None => {
            // Unclosed at EOF: rewrite the bare URL part.
            let n = bare_url_len(inner);
            LinkMatch::File {
                text: display_name_from_file_url(hold_prefix(&inner[..n])),
                len: 1 + n,
                tail: Tail::None,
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
    let window = hold_prefix(s);
    let terminated = window[SCHEME.len()..]
        .char_indices()
        .any(|(i, c)| is_bare_terminator(c) || unmatched_closer(&window[..SCHEME.len() + i], c));
    if window.len() < s.len() && !terminated {
        // Over-long bare URL with no terminator inside the bound: name it from the prefix
        // and drop the rest char by char in the skip state, whatever follows in the buffer.
        return LinkMatch::File {
            text: display_name_from_file_url(window),
            len: window.len(),
            tail: Tail::Bare,
        };
    }
    if !eof && !terminated {
        return LinkMatch::Hold;
    }
    let n = bare_url_len(s);
    if n > MAX_HOLD_BYTES {
        // Same as the streaming bound path: a bare file:// URL longer than the bound is
        // named from its prefix and the rest of it is dropped.
        return LinkMatch::File {
            text: display_name_from_file_url(hold_prefix(s)),
            len: n,
            tail: Tail::None,
        };
    }
    LinkMatch::File {
        text: display_name_from_file_url(&s[..n]),
        len: n,
        tail: Tail::None,
    }
}

/// Bracket balance of a consumed prefix, counted from its "file://" scheme.
fn bracket_depth(consumed: &str) -> [i32; 3] {
    let lower = consumed.to_ascii_lowercase();
    let from = lower.find(SCHEME).map(|p| p + SCHEME.len()).unwrap_or(0);
    let mut d = [0i32; 3];
    for c in consumed[from..].chars() {
        match c {
            '(' => d[0] += 1,
            ')' => d[0] -= 1,
            '[' => d[1] += 1,
            ']' => d[1] -= 1,
            '{' => d[2] += 1,
            '}' => d[2] -= 1,
            _ => {}
        }
    }
    d
}

fn arm_tail(tail: Tail, at_end: bool, eof: bool, pending: &mut Tail) {
    // The tail may already be partly buffered after the consumed prefix, so arm regardless
    // of whether the construct ends at the end of the buffer.
    let _ = (at_end, eof);
    if tail != Tail::None {
        *pending = tail;
    }
}

/// The first MAX_HOLD_BYTES of s, cut on a character boundary.
fn hold_prefix(s: &str) -> &str {
    let mut e = s.len().min(MAX_HOLD_BYTES);
    while !s.is_char_boundary(e) {
        e -= 1;
    }
    &s[..e]
}

/// When a "[" or "![" candidate is still undecided past the hold bound, decide it as an
/// unclosed file link if it already looks like one. Only the bounded prefix is inspected;
/// the tail is dropped char by char by the skip state in drain (or ends inside the prefix).
fn held_unclosed_link(rest: &str, c: char) -> Option<(String, usize, bool, Tail)> {
    let (body, off) = if c == '!' {
        (rest.get(1..)?, 1)
    } else if c == '[' {
        (rest, 0)
    } else {
        return None;
    };
    if !body.starts_with('[') {
        return None;
    }
    let le = label_or_none(body, true).ok()?;
    let label = &body[1..le];
    let after = body[le + 1..].strip_prefix('(')?;
    let p = after.trim_start_matches([' ', '\t']);
    let angled = p.starts_with('<');
    let q = p.strip_prefix('<').unwrap_or(p);
    if !is_file_url(q) {
        return None;
    }
    let ds = body.len() - q.len();
    let end = hold_prefix(body).len();
    let kind = if angled { Tail::Angled } else { Tail::Link };
    let (len, tail) = if ds >= end {
        (end, kind)
    } else {
        bounded_tail(body, ds, end, kind)
    };
    Some((
        display_for_label(label, hold_prefix(&body[ds.min(end)..end])),
        len + off,
        len == body.len(),
        tail,
    ))
}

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
        "https://example.com/file:///Users/a/x [docs](https://e.com/?to=file:///a/x) file:///a/y",
        "[r](file:///Users/a/my report.md) [s](file:///a/b c.md \"t\")",
        "[abc [abc [abc \n[x\n\n[y](file:///a/z)",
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
                !full
                    .replace("https://example.com/file:///", "")
                    .replace("https://e.com/?to=file:///", "")
                    .to_ascii_lowercase()
                    .contains("file://"),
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
        // A label longer than the hold bound is not treated as a link; the bare URL rule
        // still removes the file:// destination.
        assert!(out.starts_with(&format!("[{}](", "L".repeat(9000))));
        assert!(out.contains("x.csv) and "));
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

    #[test]
    fn web_urls_containing_file_scheme_are_untouched() {
        for s in [
            "https://example.com/file:///Users/a/x",
            "[docs](https://example.com/redirect?to=file:///Users/a/x)",
            "see http://example.com/?u=file:///Users/a/x.",
            "HTTPS://example.com/file:///Users/a/x",
            "<https://example.com/file:///Users/a/x>",
        ] {
            assert_eq!(rw(s), s, "{s}");
        }
        assert_eq!(
            rw("https://e.com/a then file:///Users/a/x.csv"),
            "https://e.com/a then x.csv"
        );
        assert_eq!(
            rw("(https://e.com/file:///a) file:///a/b.csv"),
            "(https://e.com/file:///a) b.csv"
        );
    }

    #[test]
    fn unbracketed_destinations_with_spaces() {
        assert_eq!(rw("[r](file:///Users/a/my report.md)"), "r");
        assert_eq!(rw("[](file:///Users/a/my report.md)"), "my report.md");
        assert_eq!(rw(r#"[r](file:///Users/a/my report.md "title")"#), "r");
        assert_eq!(rw("[r](file:///Users/a/r.md )"), "r");
    }

    fn stream_chunks(text: &str, size: usize) -> (String, usize) {
        let mut f = FileLinkStreamFilter::default();
        let mut out = String::new();
        let mut start = 0;
        while start < text.len() {
            let mut end = (start + size).min(text.len());
            while !text.is_char_boundary(end) {
                end += 1;
            }
            out.push_str(&f.push(&text[start..end]));
            start = end;
        }
        let emitted_before_finish = out.len();
        out.push_str(&f.finish());
        (out, emitted_before_finish)
    }

    #[test]
    fn bracket_heavy_streaming_is_linear_and_incremental() {
        let inputs = [
            "[abc ".repeat(80_000),
            "[abc\n".repeat(80_000),
            "[abc] ".repeat(80_000),
            "![x ".repeat(60_000),
            "[a]: ".repeat(60_000),
            "<file://".repeat(40_000),
            format!("file:///{}", "a".repeat(300_000)),
            "[x](file:///Users/a ".repeat(30_000),
        ];
        for text in &inputs {
            let t0 = std::time::Instant::now();
            let (got, before_finish) = stream_chunks(text, 64);
            let elapsed = t0.elapsed();
            assert_eq!(got, rw(text));
            assert!(!got.to_ascii_lowercase().contains("file://"), "leak");
            assert!(
                elapsed < std::time::Duration::from_secs(60),
                "streaming {} bytes took {elapsed:?}",
                text.len()
            );
            assert!(
                before_finish * 10 >= got.len() * 9,
                "most output should stream before finish: {before_finish} of {}",
                got.len()
            );
        }
    }
    #[test]
    fn multibyte_chars_across_hold_bound_do_not_panic() {
        let emoji = "😀".repeat(2000);
        let accent = "é".repeat(3000);
        let inputs = [
            format!("<file:///x{emoji}"),
            format!("<file:///x{emoji}>"),
            format!("[label](file:///x{emoji}"),
            format!("[label](file:///x{emoji})"),
            format!("![](file:///x{emoji})"),
            format!("see file:///x{emoji} end"),
            format!("[ref]: file:///x{emoji}\n"),
            format!("[ref]: file:///x{emoji}"),
            // Shift by one or two bytes so the bound lands at every offset inside a char.
            format!("<file:///xy{emoji}"),
            format!("<file:///xyz{emoji}"),
            format!("[label](file:///xy{emoji}"),
            format!("file:///xy{emoji}"),
            format!("[ref]: file:///xy{emoji}"),
            format!("<file:///x{accent}"),
        ];
        for (n, text) in inputs.iter().enumerate() {
            let full = rw(text);
            for size in [1usize, 7, 64, 4093, 4096, 4097] {
                let (got, _) = stream_chunks(text, size);
                assert_eq!(&got, &full, "input {n} chunk size {size}");
            }
            assert!(!full.to_ascii_lowercase().contains("file://"), "leak");
        }
    }
    #[test]
    fn overlong_link_tails_are_chunk_independent() {
        let closed = [
            format!("[report](file:///Users/a/{})\n", "dir/".repeat(1500)),
            format!("[a](<file:///{}>)", "p".repeat(6000)),
            format!("<file:///{}>", "p".repeat(6000)),
        ];
        let unclosed = [
            format!("[report](file:///Users/a/{}", "dir/".repeat(1500)),
            format!("[a](<file:///{}>", "p".repeat(6000)),
            format!("<file:///{}>", "p".repeat(6000)),
        ];
        for (group, inputs) in [("closed", &closed[..]), ("unclosed", &unclosed[..])] {
            for (n, text) in inputs.iter().enumerate() {
                let full = rw(text);
                for size in [1usize, 16, 64, 512, 3000, 4096, 4097] {
                    let (got, _) = stream_chunks(text, size);
                    assert_eq!(&got, &full, "{group} input {n} chunk size {size}");
                }
                assert!(!full.to_ascii_lowercase().contains("file://"), "leak");
                if n == 0 {
                    assert!(
                        !full.contains("/dir/"),
                        "{group}: path tail leaked: {full:?}"
                    );
                    assert!(full.starts_with("report"), "{group}: {full:?}");
                } else if group == "closed" && n == 1 {
                    assert_eq!(full, "a");
                } else {
                    // The path is all "p", so the bounded display name is "p"s too; only the
                    // part past the hold bound (and the closing brackets) must be gone.
                    assert!(
                        full.len() <= MAX_HOLD_BYTES,
                        "{group} input {n}: tail leaked, len {}",
                        full.len()
                    );
                    assert!(
                        !full.contains('>') && !full.contains('<'),
                        "{group} input {n}: {full:?}"
                    );
                }
            }
        }
    }
    #[test]
    fn overlong_constructs_match_full_rewrite_at_every_chunk_size() {
        let p = "p".repeat(6000);
        let u = "\u{1F600}".repeat(1500);
        let d = "dir/".repeat(1500);
        let cases: Vec<String> = vec![
            // Bosun's three fuzz repros.
            format!("[a](<file:///{p}> \"t\")"),
            format!("[a](file:///{d}(1)/x)\n"),
            format!("[a](file:///{p}] post"),
            // Plain links.
            format!("[a](file:///{p})"),
            format!("[a](file:///{p}) after"),
            format!("[a](file:///{p} \"title\") after"),
            format!("[a](file:///{p} 'title') after"),
            format!("[a](file:///{p} (title)) after"),
            format!("[a](file:///{p}  \"t\")"),
            format!("[a](file:///{p} tail"),
            format!("[a](file:///{p}\nnext"),
            format!("[a](file:///{p} x\nnext"),
            format!("[a](file:///{d}(1)"),
            format!("[a](file:///{d}(1)(2))"),
            format!("[a](file:///{d}((1))/x)"),
            format!("[a](file:///{d})(1)/x)"),
            format!("[a](file:///{p}]"),
            format!("[a](file:///{p}}} post"),
            format!("[a](file:///{p}{{x}} post"),
            format!("[a](file:///{p}> post"),
            format!("[a](file:///{p}<x"),
            format!("[a](file:///{p}. post"),
            format!("[a](file:///{p}\\) post)"),
            format!("[a](file:///{p} my report.md)"),
            format!("[a](file:///{u})"),
            format!("[a](file:///{u} tail"),
            format!("[a](file:///{u}(1)/x)"),
            format!("[\u{1F600} label](file:///{p})"),
            format!("[](file:///{p})"),
            format!("[a](  file:///{p} )"),
            format!("[a](FILE:///{p})"),
            // Angled links.
            format!("[a](<file:///{p}>)"),
            format!("[a](<file:///{p}>"),
            format!("[a](<file:///{p}> )"),
            format!("[a](<file:///{p}>  \"t\") x"),
            format!("[a](<file:///{p}> 't')"),
            format!("[a](<file:///{p}> (t))"),
            format!("[a](<file:///{p}>\nnext"),
            format!("[a](<file:///{p}\nnext"),
            format!("[a](<file:///{p}"),
            format!("[a](<file:///{p}>]"),
            format!("[a](<file:///{d}(1)>"),
            format!("[a](<file:///{u}> \"t\")"),
            format!("[a](<file:///{p}>x"),
            // Images.
            format!("![a](file:///{p})"),
            format!("![a](file:///{p} tail"),
            format!("![a](<file:///{p}> \"t\")"),
            format!("![a](file:///{d}(1)/x)"),
            format!("![](file:///{p})"),
            // Autolinks.
            format!("<file:///{p}>"),
            format!("<file:///{p}> after"),
            format!("<file:///{p} > after"),
            format!("<file:///{p}"),
            format!("<file:///{p}\nnext"),
            format!("<file:///{p} next"),
            format!("<file:///{p}<x"),
            format!("<file:///{p})"),
            format!("<file:///{u}>"),
            format!("<file:///{p}> "),
            // Bare URLs.
            format!("file:///{p}"),
            format!("see file:///{p} end"),
            format!("see file:///{p}."),
            format!("(file:///{p})"),
            format!("file:///{d}(1)/x)"),
            format!("file:///{p}]"),
            format!("file:///{p}\nnext"),
            format!("file:///{u}."),
            format!("file:///{p}>"),
            // Reference definitions.
            format!("[a]: file:///{p}\n"),
            format!("[a]: file:///{p}"),
            format!("[a]: <file:///{p}> \"t\"\n"),
            format!("[a]: file:///{p} \"t\"\nnext"),
            format!("   [a]: file:///{p}\n"),
            format!("[a]: file:///{u}\n"),
            // Sequences.
            format!("[a](file:///{p}) [b](file:///{p}) <file:///{p}> file:///{p} end"),
            format!("text [a](file:///{p} [b](file:///Users/b/c.txt) rest"),
            "[x](file:///Users/a ".repeat(400),
        ];
        let sizes = [1usize, 3, 16, 64, 512, 3000, 4095, 4096, 4097, 8192];
        let mut failures = Vec::new();
        for (n, t) in cases.iter().enumerate() {
            let full = rw(t);
            if full.to_ascii_lowercase().contains("file://") {
                failures.push(format!("case {n}: full rewrite leaks file://: {full:?}"));
            }
            for size in sizes {
                let (got, _) = stream_chunks(t, size);
                if got.to_ascii_lowercase().contains("file://") {
                    failures.push(format!("case {n} chunk {size}: stream leaks file://"));
                }
                // Bosun's repro 2: the balanced "(1)/x)" tail must not leak.
                if n == 1 && (got.contains("/x)") || got.contains("(1)")) {
                    failures.push(format!("case {n} chunk {size}: path tail leaked: {got:?}"));
                }
                if got != full {
                    failures.push(format!(
                        "case {n} chunk {size}: input {:?}\n  full   {:?}\n  stream {:?}",
                        &t[..t.len().min(40)],
                        format!(
                            "len {} tail {:?}",
                            full.len(),
                            &full[full.len().saturating_sub(20)..]
                        ),
                        format!(
                            "len {} tail {:?}",
                            got.len(),
                            &got[got.len().saturating_sub(20)..]
                        )
                    ));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "{} mismatches:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
}
