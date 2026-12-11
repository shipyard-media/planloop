/// Parse an RFC 3339 timestamp with offset into nanoseconds since the Unix epoch.
/// Only what the contract's `timestamp` pattern allows; no external crate needed.
pub fn parse_rfc3339_nanos(s: &str) -> Option<i128> {
    let b = s.as_bytes();
    if b.len() < 20 {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (h, mi, sec) = (n(11..13)?, n(14..16)?, n(17..19)?);
    let mut i = 19;
    let mut frac: i128 = 0;
    if b[i] == b'.' {
        let start = i + 1;
        i = start;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let digits = &s[start..i];
        let padded = format!("{:0<9}", &digits[..digits.len().min(9)]);
        frac = padded.parse().ok()?;
    }
    let offset_secs: i64 = match s.get(i..)? {
        "Z" => 0,
        o if o.len() == 6 => {
            let sign = if o.starts_with('-') { -1 } else { 1 };
            sign * (o[1..3].parse::<i64>().ok()? * 3600 + o[4..6].parse::<i64>().ok()? * 60)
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
