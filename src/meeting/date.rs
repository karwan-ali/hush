//! Calendar dates and local timestamps without a date library.
//!
//! Recordings are stamped in local time as "YYYY-MM-DDTHH:MM:SS", the format
//! the Python Meeting Summarizer wrote, so its library keeps working.

use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DateTime {
    pub date: Date,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y } as i64;
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = m as i64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> Date {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = (yoe + era * 400) as i32 + (m <= 2) as i32;
    Date { year: y, month: m, day: d }
}

impl Date {
    pub fn new(year: i32, month: u32, day: u32) -> Option<Date> {
        let d = Date { year, month, day };
        (month >= 1 && month <= 12 && day >= 1 && day <= d.days_in_month()).then_some(d)
    }

    pub fn days_in_month(self) -> u32 {
        match self.month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            _ => {
                let leap = (self.year % 4 == 0 && self.year % 100 != 0) || self.year % 400 == 0;
                if leap {
                    29
                } else {
                    28
                }
            }
        }
    }

    pub fn add_days(self, n: i64) -> Date {
        civil_from_days(days_from_civil(self.year, self.month, self.day) + n)
    }

    pub fn first_of_month(self) -> Date {
        Date { day: 1, ..self }
    }

    /// "YYYY-MM-DD", or None for anything else.
    pub fn parse(text: &str) -> Option<Date> {
        let text = text.trim();
        let mut it = text.splitn(3, '-');
        let (y, m, d) = (it.next()?, it.next()?, it.next()?);
        if y.len() != 4 || m.is_empty() || m.len() > 2 || d.is_empty() || d.len() > 2 {
            return None;
        }
        Date::new(y.parse().ok()?, m.parse().ok()?, d.parse().ok()?)
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

impl DateTime {
    pub fn now() -> DateTime {
        #[cfg(windows)]
        {
            let mut t = unsafe { std::mem::zeroed() };
            unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t) };
            DateTime {
                date: Date { year: t.wYear as i32, month: t.wMonth as u32, day: t.wDay as u32 },
                hour: t.wHour as u32,
                minute: t.wMinute as u32,
                second: t.wSecond as u32,
            }
        }
        #[cfg(not(windows))]
        {
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            DateTime {
                date: civil_from_days(secs.div_euclid(86400)),
                hour: (secs.rem_euclid(86400) / 3600) as u32,
                minute: (secs.rem_euclid(3600) / 60) as u32,
                second: secs.rem_euclid(60) as u32,
            }
        }
    }

    /// "YYYY-MM-DDTHH:MM:SS".
    pub fn iso(&self) -> String {
        format!("{}T{:02}:{:02}:{:02}", self.date, self.hour, self.minute, self.second)
    }

    /// A folder name: "YYYY-MM-DD_HHMMSS".
    pub fn folder_name(&self) -> String {
        format!("{}_{:02}{:02}{:02}", self.date, self.hour, self.minute, self.second)
    }

    pub fn parse(text: &str) -> Option<DateTime> {
        let (d, t) = text.trim().split_once('T')?;
        let date = Date::parse(d)?;
        let mut it = t.split(':');
        let hour = it.next()?.parse().ok()?;
        let minute = it.next()?.parse().ok()?;
        let second = it.next().map(|s| s.parse().ok()).unwrap_or(Some(0))?;
        (hour < 24 && minute < 60 && second < 61).then_some(DateTime { date, hour, minute, second })
    }

    /// "YYYY-MM-DD HH:MM" for lists.
    pub fn display(&self) -> String {
        format!("{} {:02}:{:02}", self.date, self.hour, self.minute)
    }
}

/// "1:02:03" or "2:03" for a length in seconds.
pub fn format_duration(seconds: f64) -> String {
    let s = seconds.max(0.0).round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arithmetic() {
        let d = Date::new(2026, 2, 28).unwrap();
        assert_eq!(d.add_days(1), Date::new(2026, 3, 1).unwrap());
        assert_eq!(Date::new(2024, 2, 28).unwrap().add_days(1), Date::new(2024, 2, 29).unwrap());
        assert_eq!(Date::new(2026, 1, 1).unwrap().add_days(-1), Date::new(2025, 12, 31).unwrap());
        assert_eq!(Date::new(2026, 9, 30).unwrap().add_days(-6).to_string(), "2026-09-24");
        assert!(Date::new(2026, 2, 29).is_none());
        for n in -800..800 {
            let a = Date::new(2026, 5, 17).unwrap().add_days(n);
            assert_eq!(a.add_days(-n), Date::new(2026, 5, 17).unwrap());
        }
    }

    #[test]
    fn parsing_and_formatting() {
        assert_eq!(Date::parse(" 2026-09-03 "), Date::new(2026, 9, 3));
        assert_eq!(Date::parse("2026-9-3"), Date::new(2026, 9, 3));
        assert_eq!(Date::parse("2026-13-01"), None);
        assert_eq!(Date::parse("igår"), None);
        let t = DateTime::parse("2026-09-30T14:05:12").unwrap();
        assert_eq!(t.iso(), "2026-09-30T14:05:12");
        assert_eq!(t.folder_name(), "2026-09-30_140512");
        assert_eq!(t.display(), "2026-09-30 14:05");
        assert_eq!(format_duration(62.4), "1:02");
        assert_eq!(format_duration(3723.0), "1:02:03");
        let now = DateTime::now();
        assert_eq!(DateTime::parse(&now.iso()), Some(now));
    }
}
