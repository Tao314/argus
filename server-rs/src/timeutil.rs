//! UTC time helpers. Storage format matches SQLAlchemy's SQLite
//! DATETIME ("YYYY-MM-DD HH:MM:SS[.ffffff]", naive UTC) so the Rust
//! server opens a Python-created argus.db and vice versa.

use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// (unix_seconds, microseconds)
pub fn now_parts() -> (i64, u32) {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_micros()),
        Err(_) => (0, 0),
    }
}

// Civil-from-days (Howard Hinnant's algorithm), proleptic Gregorian.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn split(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    (y, m, d, (rem / 3600) as u32, ((rem % 3600) / 60) as u32, (rem % 60) as u32)
}

/// DB storage string, SQLAlchemy style: fractional part only when nonzero.
pub fn fmt_db(secs: i64, micros: u32) -> String {
    let (y, mo, d, h, mi, s) = split(secs);
    if micros > 0 {
        format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}.{micros:06}")
    } else {
        format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
    }
}

pub fn now_db() -> String {
    let (s, us) = now_parts();
    fmt_db(s, us)
}

pub fn db_after(secs_delta: i64) -> String {
    let (s, us) = now_parts();
    fmt_db(s + secs_delta, us)
}

/// Python `datetime.isoformat()` for an aware UTC value: "+00:00" suffix,
/// fractional part only when nonzero.
pub fn fmt_iso_utc(secs: i64, micros: u32) -> String {
    let (y, mo, d, h, mi, s) = split(secs);
    if micros > 0 {
        format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{micros:06}+00:00")
    } else {
        format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}+00:00")
    }
}

/// Pydantic serialization of a naive datetime (UserOut.created_at):
/// no offset suffix.
pub fn fmt_iso_naive(secs: i64, micros: u32) -> String {
    let (y, mo, d, h, mi, s) = split(secs);
    if micros > 0 {
        format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{micros:06}")
    } else {
        format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}")
    }
}

/// Parse a stored DB timestamp (naive UTC, possibly with a tz suffix from
/// older writers) into (unix_seconds, micros).
pub fn parse_db(s: &str) -> Option<(i64, u32)> {
    parse_iso(s)
}

/// Parse ISO-8601 as pydantic would accept for MetricSample.ts:
/// "YYYY-MM-DD[T| ]HH:MM[:SS[.frac]][Z|±HH:MM[:SS]]". A naive value is
/// taken as UTC (the Agent always sends UTC; SQLAlchemy stored it naive).
pub fn parse_iso(s: &str) -> Option<(i64, u32)> {
    let s = s.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 16 {
        return None;
    }
    let num = |a: usize, b: usize| -> Option<i64> { s.get(a..b)?.parse().ok() };
    let year = num(0, 4)?;
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let month = num(5, 7)? as u32;
    let day = num(8, 10)? as u32;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if bytes[10] != b'T' && bytes[10] != b' ' && bytes[10] != b't' {
        return None;
    }
    let hour = num(11, 13)?;
    if bytes[13] != b':' {
        return None;
    }
    let minute = num(14, 16)?;
    let mut idx = 16;
    let mut second = 0i64;
    if idx < bytes.len() && bytes[idx] == b':' {
        second = num(idx + 1, idx + 3)?;
        idx += 3;
    }
    let mut micros: u32 = 0;
    if idx < bytes.len() && (bytes[idx] == b'.' || bytes[idx] == b',') {
        let start = idx + 1;
        let mut end = start;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if end == start {
            return None;
        }
        let frac = &s[start..end.min(start + 6)];
        let mut v: u32 = frac.parse().ok()?;
        for _ in frac.len()..6 {
            v *= 10;
        }
        micros = v;
        idx = end;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let mut offset: i64 = 0;
    if idx < bytes.len() {
        match bytes[idx] {
            b'Z' | b'z' => idx += 1,
            b'+' | b'-' => {
                let sign = if bytes[idx] == b'-' { -1 } else { 1 };
                let rest = &s[idx + 1..];
                let rest = rest.replace(':', "");
                if rest.len() < 2 || !rest.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let oh: i64 = rest[..2].parse().ok()?;
                let om: i64 = if rest.len() >= 4 { rest[2..4].parse().ok()? } else { 0 };
                let os: i64 = if rest.len() >= 6 { rest[4..6].parse().ok()? } else { 0 };
                offset = sign * (oh * 3600 + om * 60 + os);
                idx = bytes.len();
            }
            _ => return None,
        }
    }
    if idx != bytes.len() {
        return None;
    }
    let days = days_from_civil(year, month, day);
    // Reject overflowed dates like 2026-02-31 the way datetime would.
    if civil_from_days(days) != (year, month, day) {
        return None;
    }
    Some((days * 86_400 + hour * 3600 + minute * 60 + second - offset, micros))
}

/// Stored DB string -> API "_iso_utc" string (None stays None upstream).
pub fn db_to_iso_utc(s: &str) -> Option<String> {
    parse_db(s).map(|(sec, us)| fmt_iso_utc(sec, us))
}

pub fn db_to_iso_naive(s: &str) -> Option<String> {
    parse_db(s).map(|(sec, us)| fmt_iso_naive(sec, us))
}

/// UTC day start (for the email-code daily cap; Python uses UTC midnight).
pub fn day_start_db() -> String {
    let (s, _) = now_parts();
    fmt_db(s - s.rem_euclid(86_400), 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_offsets() {
        // 2026-12-24T12:00:00+08:00 == 2026-12-24T04:00:00Z
        let (a, _) = parse_iso("2026-12-24T12:00:00+08:00").unwrap();
        let (b, _) = parse_iso("2026-12-24T04:00:00Z").unwrap();
        assert_eq!(a, b);
        assert_eq!(fmt_db(b, 0), "2026-12-24 04:00:00");
        assert_eq!(fmt_iso_utc(b, 123_456), "2026-12-24T04:00:00.123456+00:00");
        let (c, us) = parse_iso("2026-12-24 04:00:00.5").unwrap();
        assert_eq!((c, us), (b, 500_000));
        assert!(parse_iso("2026-02-31T00:00:00Z").is_none());
        assert!(parse_iso("not a date").is_none());
        // Known epoch anchor.
        assert_eq!(parse_iso("1970-01-01T00:00:00Z").unwrap().0, 0);
        assert_eq!(parse_iso("2000-02-29T12:00:00Z").unwrap().0, 951_825_600);
    }
}
