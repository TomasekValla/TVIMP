//! Listening history: every listen as one line of JSON in `history.jsonl` in the config folder. An open, plain format
//! any tool can read (nothing ties the history to TVIMP), exportable as CSV; the Wrapped page is made from it.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Listen {
    /// When it started, seconds since 1970 (UTC).
    pub t: i64,
    /// The local time zone then, minutes east of UTC.
    #[serde(default)]
    pub tz: i32,
    pub path: String,
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub genre: String,
    /// Seconds actually listened, and the track's length.
    pub secs: f64,
    #[serde(default)]
    pub len: f64,
    /// Listened far enough to count as a play (half the track or four minutes).
    #[serde(default)]
    pub done: bool,
}

pub fn file() -> PathBuf {
    crate::paths::config_dir().join("history.jsonl")
}

/// Adds a listen at the end of the file.
pub fn append(l: &Listen) {
    let Ok(line) = serde_json::to_string(l) else { return };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(file()) {
        let _ = writeln!(f, "{line}");
    }
}

/// Every listen that started at `since` or later (a damaged line is skipped).
pub fn since(since: i64) -> Vec<Listen> {
    let Ok(f) = std::fs::File::open(file()) else { return Vec::new() };
    std::io::BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_str::<Listen>(l.trim_start_matches('\u{feff}')).ok())
        .filter(|l| l.t >= since)
        .collect()
}

/// The whole history as CSV (one row per listen, local time). Returns how many rows.
pub fn export_csv(to: &Path) -> std::io::Result<usize> {
    let all = since(i64::MIN);
    let mut out = String::from("time,title,artist,album,genre,seconds listened,track length,counted as play,path\n");
    let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    for l in &all {
        let (y, mo, d, h, mi) = civil(l.t + l.tz as i64 * 60);
        out += &format!(
            "{y:04}-{mo:02}-{d:02} {h:02}:{mi:02},{},{},{},{},{:.0},{:.0},{},{}\n",
            q(&l.title),
            q(&l.artist),
            q(&l.album),
            q(&l.genre),
            l.secs,
            l.len,
            if l.done { "yes" } else { "no" },
            q(&l.path)
        );
    }
    std::fs::write(to, out)?;
    Ok(all.len())
}

/// The local time zone now, minutes east of UTC.
pub fn tz_minutes() -> i32 {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
        let mut tzi = TIME_ZONE_INFORMATION::default();
        let id = GetTimeZoneInformation(&mut tzi);
        // 2 = daylight saving time in force
        let bias = tzi.Bias + if id == 2 { tzi.DaylightBias } else { tzi.StandardBias };
        return -bias;
    }
    #[cfg(target_os = "linux")]
    return crate::sys::tz_minutes();
    #[allow(unreachable_code)]
    0
}

/// Days since 1970-01-01 to (year, month, day) (Howard Hinnant's algorithm).
fn days_to_date(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// (year, month, day) to days since 1970-01-01.
fn date_to_days(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Local seconds since 1970 to (year, month, day, hour, minute).
pub fn civil(local: i64) -> (i64, u32, u32, u32, u32) {
    let (y, m, d) = days_to_date(local.div_euclid(86_400));
    let s = local.rem_euclid(86_400);
    (y, m, d, (s / 3600) as u32, ((s % 3600) / 60) as u32)
}

/// Day of the week of local seconds: 0 Monday .. 6 Sunday.
pub fn weekday(local: i64) -> usize {
    // 1970-01-01 was a Thursday
    ((local.div_euclid(86_400) + 3).rem_euclid(7)) as usize
}

/// The start of this month / this year, as UTC seconds (for `since`).
pub fn period_start(now: i64, year: bool) -> i64 {
    let tz = tz_minutes() as i64 * 60;
    let (y, m, _, _, _) = civil(now + tz);
    let days = if year { date_to_days(y, 1, 1) } else { date_to_days(y, m, 1) };
    days * 86_400 - tz
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_round_trip() {
        for (y, m, d) in [(1970, 1, 1), (2000, 2, 29), (2026, 11, 29), (2024, 12, 31)] {
            assert_eq!(days_to_date(date_to_days(y, m, d)), (y, m, d));
        }
        // 2026-11-29 is a Sunday
        assert_eq!(weekday(date_to_days(2026, 11, 29) * 86_400 + 3600), 6);
        assert_eq!(civil(date_to_days(2026, 3, 5) * 86_400 + 13 * 3600 + 7 * 60), (2026, 3, 5, 13, 7));
    }
}
