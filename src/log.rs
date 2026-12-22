//! Minimal timestamped logging to stderr (no third-party crates).

use std::sync::OnceLock;
use std::time::Instant;

static START: OnceLock<Instant> = OnceLock::new();

pub fn init() {
    let _ = START.get_or_init(Instant::now);
}

fn elapsed_secs() -> u64 {
    START.get_or_init(Instant::now).elapsed().as_secs()
}

/// UTC timestamp in `YYYY-MM-DDTHH:MM:SSZ` form, computed from the system clock.
pub fn iso_now() -> String {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = d.as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (y, m, day) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y,
        m,
        day,
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60
    )
}

/// Convert a count of days since 1970-01-01 to a civil (year, month, day).
/// Algorithm from Howard Hinnant's `civil_from_days`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// RFC 7231 IMF-fixdate (`Tue, 22 Dec 2026 07:59:21 GMT`) from epoch seconds —
/// the format required in HTTP `Date` headers.
pub fn http_date_from_epoch(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (y, m, day) = civil_from_days(days);
    // 1970-01-01 was a Thursday (index 4).
    let wd = (days + 4).rem_euclid(7) as usize;
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[wd],
        day,
        MONTHS[(m - 1) as usize],
        y,
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60
    )
}

/// Current time as an HTTP `Date` header value.
pub fn http_date() -> String {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    http_date_from_epoch(d.as_secs() as i64)
}

pub fn info(msg: &str) {
    eprintln!("[{}] INFO  (+{}s) {}", iso_now(), elapsed_secs(), msg);
}

pub fn warn(msg: &str) {
    eprintln!("[{}] WARN  (+{}s) {}", iso_now(), elapsed_secs(), msg);
}

pub fn error(msg: &str) {
    eprintln!("[{}] ERROR (+{}s) {}", iso_now(), elapsed_secs(), msg);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_date_matches_known_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        // 2026-12-22 is 20_809 days after the epoch.
        assert_eq!(civil_from_days(20_809), (2026, 12, 22));
    }

    #[test]
    fn http_date_uses_imf_fixdate() {
        // 2026-12-22 00:00:00 UTC = 20_809 days after the epoch (a Tuesday).
        assert_eq!(
            http_date_from_epoch(20_809 * 86_400),
            "Tue, 22 Dec 2026 00:00:00 GMT"
        );
        // Epoch itself was a Thursday.
        assert_eq!(http_date_from_epoch(0), "Thu, 01 Jan 1970 00:00:00 GMT");
    }

    #[test]
    fn iso_now_has_expected_shape() {
        let s = iso_now();
        assert_eq!(s.len(), 20);
        assert!(s.starts_with("20"));
        assert!(s.ends_with('Z'));
        assert_eq!(s.as_bytes()[4], b'-');
        assert_eq!(s.as_bytes()[10], b'T');
    }
}
