use std::fs;
use std::io::{self, Write};
use std::path::Path;

/// Local time, RFC 3339 with offset and milliseconds, as the contract's examples use.
pub fn now_ts() -> String {
    jiff::Zoned::now()
        .strftime("%Y-%m-%dT%H:%M:%S%.3f%:z")
        .to_string()
}

#[cfg(test)]
mod ts_tests {
    #[test]
    fn now_ts_is_rfc3339_with_millis_and_offset() {
        let ts = super::now_ts();
        let b = ts.as_bytes();
        assert_eq!(ts.len(), 29, "{ts}");
        assert_eq!(
            (b[4], b[7], b[10], b[13], b[16], b[19]),
            (b'-', b'-', b'T', b':', b':', b'.'),
            "{ts}"
        );
        assert!(matches!(b[23], b'+' | b'-') && b[26] == b':', "{ts}");
    }
}

/// `prefix` + a ULID (26 Crockford base32 chars), e.g. `conv_01JF8Q…`.
///
/// Ids made in the same millisecond still sort in the order they were made, so
/// "newest first" never swaps two conversations created back to back.
pub fn new_id(prefix: &str) -> String {
    static IDS: std::sync::Mutex<ulid::Generator> = std::sync::Mutex::new(ulid::Generator::new());
    let id = IDS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .generate()
        .unwrap_or_else(|_| ulid::Ulid::new());
    format!("{prefix}{id}")
}

/// FNV-1a 64-bit, hex. Change detection for `file.change` events, not security.
pub fn fnv_hex(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// Write `bytes` to `path` atomically: hidden temp file in the same directory, fsync, rename,
/// fsync the directory. Hashmark's live reload handles the rename cleanly.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("path has no parent"))?;
    fs::create_dir_all(dir)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = dir.join(format!(".{name}.{}.tmp", ulid::Ulid::new()));
    let result = (|| {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Lowercase ASCII words joined by `-`, at most 6 words and 48 chars. Empty becomes `chat`.
pub fn slugify(text: &str) -> String {
    let mut out = String::new();
    for word in text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(6)
    {
        let w = word.to_ascii_lowercase();
        if out.len() + w.len() + 1 > 48 {
            break;
        }
        if !out.is_empty() {
            out.push('-');
        }
        out.push_str(&w);
    }
    if out.is_empty() {
        "chat".into()
    } else {
        out
    }
}

/// First line, trimmed, at most `max` chars, with `…` when cut.
/// All whitespace collapsed to single spaces, cut to `max` chars with `…`.
pub fn squash(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        let mut s: String = flat.chars().take(max.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

pub fn one_line(text: &str, max: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if line.chars().count() <= max {
        line.to_string()
    } else {
        let mut s: String = line.chars().take(max).collect();
        s.push('…');
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_made_together_keep_their_order() {
        let ids: Vec<String> = (0..500).map(|_| new_id("conv_")).collect();
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(ids, sorted);
    }

    #[test]
    fn slugs() {
        assert_eq!(
            slugify("Fix the failing billing test!"),
            "fix-the-failing-billing-test"
        );
        assert_eq!(slugify("¿?"), "chat");
        assert_eq!(slugify("a b c d e f g h"), "a-b-c-d-e-f");
    }

    #[test]
    fn atomic_write_replaces() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x.md");
        atomic_write(&p, b"one").unwrap();
        atomic_write(&p, b"two").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "two");
        assert_eq!(
            fs::read_dir(d.path()).unwrap().count(),
            1,
            "no temp files left"
        );
    }
}
