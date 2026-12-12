/// Parse an RFC 3339 timestamp with offset into nanoseconds since the Unix epoch.
/// Only what the contract's `timestamp` pattern allows; no external crate needed.
pub fn parse_rfc3339_nanos(s: &str) -> Option<i128> {
    let b = s.as_bytes();
    if b.len() < 20 {
        return None;
    }
    // Every field is sliced with `get`, so a multibyte character in the input is a None, never a
    // panic; and only plain ASCII digits make a number.
    let n = |r: std::ops::Range<usize>| {
        let t = s.get(r)?;
        t.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| t.parse::<i64>().ok())?
    };
    let (y, mo, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (h, mi, sec) = (n(11..13)?, n(14..16)?, n(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let mut i = 19;
    let mut frac: i128 = 0;
    if b[i] == b'.' {
        let start = i + 1;
        i = start;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let digits = s.get(start..i)?;
        let padded = format!("{:0<9}", digits.get(..digits.len().min(9))?);
        frac = padded.parse().ok()?;
    }
    let offset_secs: i64 = match s.get(i..)? {
        "Z" => 0,
        o if o.len() == 6 && o.is_ascii() && o.as_bytes()[3] == b':' => {
            let sign = match o.as_bytes()[0] {
                b'-' => -1,
                b'+' => 1,
                _ => return None,
            };
            let digits = |r: std::ops::Range<usize>| {
                let t = o.get(r)?;
                t.bytes()
                    .all(|c| c.is_ascii_digit())
                    .then(|| t.parse::<i64>().ok())?
            };
            let (oh, om) = (digits(1..3)?, digits(4..6)?);
            if oh > 23 || om > 59 {
                return None;
            }
            sign * (oh * 3600 + om * 60)
        }
        _ => return None,
    };
    // days from civil (Howard Hinnant)
    let yy = if mo <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * ((mo + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let secs = days * 86400 + h * 3600 + mi * 60 + sec - offset_secs;
    Some(secs as i128 * 1_000_000_000 + frac)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_compare_correctly() {
        let a = parse_rfc3339_nanos("2026-12-11T09:44:00.000-08:00").unwrap();
        let b = parse_rfc3339_nanos("2026-12-11T17:44:00.000Z").unwrap();
        assert_eq!(a, b);
        assert!(parse_rfc3339_nanos("2026-12-11T17:44:00.001Z").unwrap() > b);
        assert_eq!(parse_rfc3339_nanos("1970-01-01T00:00:00Z"), Some(0));
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn non_ascii_or_malformed_offsets_are_none_not_a_panic() {
        for bad in [
            "2026-12-12T10:00:00+0é:0",
            "2026-12-12T10:00:00+é0:00",
            "2026-12-12T10:00:00é",
            "2026-12-12T10:00:00.é5Z",
            "2026-12-12T10:00:00.123é",
            "2026-12-12T10:00:00*08:00",
            "2026-12-12T10:00:00+08-00",
            "2026-12-12T10:00:00+24:00",
            "2026-12-12T10:00:00+08:60",
            "2026-13-12T10:00:00Z",
            "2026-12-32T10:00:00Z",
            "2026-12-12T24:00:00Z",
            "２０２６-12-12T10:00:00Z",
            "+026-12-12T10:00:00Z",
        ] {
            assert_eq!(parse_rfc3339_nanos(bad), None, "{bad}");
        }
        assert!(parse_rfc3339_nanos("2026-12-12T10:00:00+05:30").is_some());
        assert!(parse_rfc3339_nanos("2026-12-12T10:00:00.123456789012Z").is_some());
    }

    /// Deterministic fuzz: mutate a valid timestamp with Unicode; no input may panic.
    #[test]
    fn unicode_mutations_of_a_timestamp_never_panic() {
        let base: Vec<char> = "2026-12-12T10:00:00.123+08:00".chars().collect();
        let pieces = [
            'é', 'İ', '日', '🙂', '\u{0}', '+', '-', ':', '.', 'Z', '9', ' ',
        ];
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..5000 {
            let mut cs = base.clone();
            for _ in 0..(1 + next() % 3) {
                let at = (next() % (cs.len() as u64 + 1)) as usize;
                let p = pieces[(next() % pieces.len() as u64) as usize];
                match next() % 3 {
                    0 if at < cs.len() => cs[at] = p,
                    1 => cs.insert(at, p),
                    _ if at < cs.len() => {
                        cs.remove(at);
                    }
                    _ => {}
                }
            }
            let s: String = cs.into_iter().collect();
            let _ = parse_rfc3339_nanos(&s);
        }
    }
}
