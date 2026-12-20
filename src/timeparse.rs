//! Clip start time from path/file name. Timestamps are "wall clock as if UTC":
//! the camera writes local time into the name, we keep the digits as they are
//! and never convert time zones.

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Inverse of `days_from_civil`: (year, month, day).
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = (if z >= 0 { z } else { z - 146096 }) / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// `ГГГГ-ММ-ДД` for a day number (days since 1970-01-01).
pub fn day_iso(day: i64) -> String {
    let (y, m, d) = civil_from_days(day);
    format!("{y:04}-{m:02}-{d:02}")
}

fn digits(b: &[u8]) -> Option<i64> {
    if b.is_empty() || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(b.iter().fold(0i64, |a, c| a * 10 + (c - b'0') as i64))
}

fn valid(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> bool {
    (1990..=2100).contains(&y)
        && (1..=12).contains(&mo)
        && (1..=31).contains(&d)
        && (0..24).contains(&h)
        && (0..60).contains(&mi)
        && (0..60).contains(&s)
}

fn stamp(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> i64 {
    days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + s
}

/// Yi folder name `2022Y08M14D21H` -> (year, month, day, hour).
fn yi_dir(name: &str) -> Option<(i64, i64, i64, i64)> {
    let b = name.as_bytes();
    if b.len() != 14 || b[4] != b'Y' || b[7] != b'M' || b[10] != b'D' || b[13] != b'H' {
        return None;
    }
    Some((digits(&b[0..4])?, digits(&b[5..7])?, digits(&b[8..10])?, digits(&b[11..13])?))
}

/// Yi file name `16M37S03.mp4` (also with a prefix: `E218M25S35.mp4`) -> (minute, second).
/// The trailing number is the clip length and is not used.
fn yi_file(name: &str) -> Option<(i64, i64)> {
    let b = name.as_bytes();
    (0..b.len().saturating_sub(5)).find_map(|i| {
        if b[i + 2] == b'M' && b[i + 5] == b'S' {
            Some((digits(&b[i..i + 2])?, digits(&b[i + 3..i + 5])?))
        } else {
            None
        }
    })
}

/// Generic `...YYYYMMDD[_-T]HHMMSS...` anywhere in the file name (Foscam, Reolink, ...).
fn generic(name: &str) -> Option<i64> {
    let b = name.as_bytes();
    let mut i = 0;
    while i + 14 <= b.len() {
        if (i == 0 || !b[i - 1].is_ascii_digit()) && b[i..i + 8].iter().all(u8::is_ascii_digit) {
            let mut j = i + 8;
            if j < b.len() && matches!(b[j], b'_' | b'-' | b'T') {
                j += 1;
            }
            if j + 6 <= b.len() {
                if let (Some(date), Some(time)) = (digits(&b[i..i + 8]), digits(&b[j..j + 6])) {
                    let (y, mo, d) = (date / 10000, date / 100 % 100, date % 100);
                    let (h, mi, s) = (time / 10000, time / 100 % 100, time % 100);
                    if valid(y, mo, d, h, mi, s) {
                        return Some(stamp(y, mo, d, h, mi, s));
                    }
                }
            }
        }
        i += 1;
    }
    None
}

/// `dirs` = path components of the clip's folder (relative to the camera), `file` = file name.
/// Returns the start timestamp, or None if the name carries no time.
pub fn from_name(dirs: &[&str], file: &str) -> Option<i64> {
    if let Some((y, mo, d, h)) = dirs.iter().rev().find_map(|c| yi_dir(c)) {
        if let Some((mi, s)) = yi_file(file) {
            if valid(y, mo, d, h, mi, s) {
                return Some(stamp(y, mo, d, h, mi, s));
            }
        }
    }
    generic(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_days() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11017);
        assert_eq!(days_from_civil(2026, 12, 16), 20803);
    }

    #[test]
    fn yi_names() {
        let t = from_name(&["_archive", "2022", "2022Y08M14D21H"], "16M37S03.mp4").unwrap();
        assert_eq!(t, stamp(2022, 8, 14, 21, 16, 37));
        let t = from_name(&["_archive_ds", "2023Y09M09D21H"], "E218M25S35.mp4").unwrap();
        assert_eq!(t, stamp(2023, 9, 9, 21, 18, 25));
    }

    #[test]
    fn foscam_names() {
        let t = from_name(&["record", "2024", "01", "01"], "alarm_20240101_201833.mp4").unwrap();
        assert_eq!(t, stamp(2024, 1, 1, 20, 18, 33));
        assert_eq!(generic("Reolink_00_20230101123456.mp4"), Some(stamp(2023, 1, 1, 12, 34, 56)));
        assert_eq!(generic("random.mp4"), None);
        assert_eq!(generic("20231301_000000.mp4"), None);
    }
}
