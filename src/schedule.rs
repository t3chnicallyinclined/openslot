//! Weekly hours, blocked times and the list of slots that are open to book.
//!
//! All wall-clock times here (`BOOK_HOURS`, `BOOK_BLOCK`) are in the host's time zone (`TIMEZONE`).
//! Slots are exchanged as RFC 3339 UTC instants, so the page can show them in any zone.

use std::collections::{BTreeMap, HashMap};

use chrono::{
    DateTime, Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Timelike, Utc, Weekday,
};
use chrono_tz::Tz;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub days: Vec<Weekday>,
    pub start: NaiveTime,
    pub end: NaiveTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Day(NaiveDate),
    Range(NaiveDate, NaiveTime, NaiveTime),
}

#[derive(Debug, Clone)]
pub struct Schedule {
    pub windows: Vec<Window>,
    pub blocks: Vec<Block>,
    pub days_ahead: i64,
    pub notice: Duration,
    pub tz: Tz,
    pub slot_minutes: i64,
    /// Kept free after each booked call.
    pub buffer_minutes: i64,
    /// 0 = no limit.
    pub max_per_day: usize,
}

fn weekday(s: &str) -> Option<Weekday> {
    s.trim().to_ascii_lowercase().get(..3)?.parse().ok()
}

fn time(s: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(s.trim(), "%H:%M").ok()
}

fn minutes(t: NaiveTime) -> i64 {
    i64::from(t.hour()) * 60 + i64::from(t.minute())
}

/// `mon-fri 10:00-17:00; sat 11:00-14:00`
pub fn parse_hours(spec: &str) -> Result<Vec<Window>, String> {
    let mut out = Vec::new();
    for group in spec.split(';').map(str::trim).filter(|g| !g.is_empty()) {
        let (days, hours) = group.split_once(' ').ok_or_else(|| {
            format!("{group:?} needs days and hours, like \"mon-fri 09:00-17:00\"")
        })?;
        let bad_day =
            || format!("{group:?} has a day that is not mon, tue, wed, thu, fri, sat or sun");
        let days: Vec<Weekday> = match days.split_once('-') {
            Some((a, b)) => {
                let (a, b) = (
                    weekday(a).ok_or_else(bad_day)?,
                    weekday(b).ok_or_else(bad_day)?,
                );
                let mut d = a;
                let mut v = vec![d];
                while d != b {
                    d = d.succ();
                    v.push(d);
                }
                v
            }
            None => days
                .split(',')
                .map(|d| weekday(d).ok_or_else(bad_day))
                .collect::<Result<_, _>>()?,
        };
        let (s, e) = hours
            .trim()
            .split_once('-')
            .ok_or_else(|| format!("{group:?} needs hours like 09:00-17:00"))?;
        let bad_time = || format!("{group:?} has a time that is not HH:MM (24-hour)");
        let (start, end) = (time(s).ok_or_else(bad_time)?, time(e).ok_or_else(bad_time)?);
        if end <= start {
            return Err(format!("{group:?} ends before it starts"));
        }
        out.push(Window { days, start, end });
    }
    if out.is_empty() {
        return Err("no opening hours given".to_owned());
    }
    Ok(out)
}

/// `2026-12-24, 2026-11-30T13:00-15:00`
pub fn parse_blocks(spec: &str) -> Result<Vec<Block>, String> {
    spec.split(',')
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(|b| {
            let bad = || format!("{b:?} should look like 2026-12-24 or 2026-11-30T13:00-15:00");
            match b.split_once('T') {
                None => NaiveDate::parse_from_str(b, "%Y-%m-%d")
                    .map(Block::Day)
                    .map_err(|_| bad()),
                Some((d, r)) => {
                    let date = NaiveDate::parse_from_str(d, "%Y-%m-%d").map_err(|_| bad())?;
                    let (s, e) = r.split_once('-').ok_or_else(bad)?;
                    Ok(Block::Range(
                        date,
                        time(s).ok_or_else(bad)?,
                        time(e).ok_or_else(bad)?,
                    ))
                }
            }
        })
        .collect()
}

#[derive(Serialize)]
pub struct Slot {
    pub start: String,
    pub label: String,
}

#[derive(Serialize)]
pub struct Day {
    pub date: String,
    pub label: String,
    pub slots: Vec<Slot>,
}

impl Schedule {
    fn blocked(&self, date: NaiveDate, start: i64) -> bool {
        let end = start + self.slot_minutes;
        self.blocks.iter().any(|b| match *b {
            Block::Day(d) => d == date,
            Block::Range(d, s, e) => d == date && start < minutes(e) && end > minutes(s),
        })
    }

    /// Every slot the hours offer from `now`, before taken slots are removed, in order.
    pub fn slots(&self, now: DateTime<Utc>) -> Vec<DateTime<Tz>> {
        let earliest = now + self.notice;
        let today = now.with_timezone(&self.tz).date_naive();
        let mut out = Vec::new();
        for offset in 0..=self.days_ahead {
            let date = today + Duration::days(offset);
            for w in self
                .windows
                .iter()
                .filter(|w| w.days.contains(&date.weekday()))
            {
                let (end, mut m) = (minutes(w.end), minutes(w.start));
                while m + self.slot_minutes <= end {
                    if !self.blocked(date, m) {
                        let t = NaiveTime::from_hms_opt((m / 60) as u32, (m % 60) as u32, 0);
                        // `single()` skips the hour that doesn't exist (spring forward) or happens twice.
                        if let Some(at) =
                            t.and_then(|t| self.tz.from_local_datetime(&date.and_time(t)).single())
                            && at.with_timezone(&Utc) >= earliest
                        {
                            out.push(at);
                        }
                    }
                    m += self.slot_minutes;
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// The slots a visitor may pick: the hours, minus calls already booked (and the buffer after each),
    /// minus the owner's busy times, minus days that have reached `max_per_day`.
    /// `taken` holds booked call starts, `busy` holds `(start, end)` pairs, all as Unix seconds.
    pub fn offered(
        &self,
        now: DateTime<Utc>,
        taken: &[i64],
        busy: &[(i64, i64)],
    ) -> Vec<DateTime<Tz>> {
        let slot = self.slot_minutes * 60;
        let buffer = self.buffer_minutes * 60;
        let mut per_day: HashMap<NaiveDate, usize> = HashMap::new();
        if self.max_per_day > 0 {
            for t in taken {
                if let Some(at) = DateTime::from_timestamp(*t, 0) {
                    *per_day
                        .entry(at.with_timezone(&self.tz).date_naive())
                        .or_default() += 1;
                }
            }
        }
        self.slots(now)
            .into_iter()
            .filter(|at| {
                let s = at.timestamp();
                !taken.iter().any(|&t| s < t + slot + buffer && s + slot > t)
                    && !busy.iter().any(|&(bs, be)| s < be && s + slot > bs)
                    && (self.max_per_day == 0
                        || per_day.get(&at.date_naive()).copied().unwrap_or(0) < self.max_per_day)
            })
            .collect()
    }

    /// Open slots grouped by day (in the host's zone), for the API.
    pub fn open_days(&self, now: DateTime<Utc>, taken: &[i64], busy: &[(i64, i64)]) -> Vec<Day> {
        let mut days: BTreeMap<NaiveDate, Vec<Slot>> = BTreeMap::new();
        for at in self.offered(now, taken, busy) {
            days.entry(at.date_naive()).or_default().push(Slot {
                start: at
                    .with_timezone(&Utc)
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                label: at.format("%-I:%M %p").to_string(),
            });
        }
        days.into_iter()
            .map(|(d, slots)| Day {
                date: d.to_string(),
                label: d.format("%a, %b %-d").to_string(),
                slots,
            })
            .collect()
    }

    /// The open slot that starts exactly at `start`, if any.
    pub fn find(
        &self,
        now: DateTime<Utc>,
        start: DateTime<Utc>,
        taken: &[i64],
        busy: &[(i64, i64)],
    ) -> Option<DateTime<Tz>> {
        self.offered(now, taken, busy)
            .into_iter()
            .find(|at| at.with_timezone(&Utc) == start)
    }
}

#[cfg(test)]
pub fn test_schedule(tz: Tz) -> Schedule {
    Schedule {
        windows: parse_hours("mon-fri 10:00-17:00").unwrap(),
        blocks: parse_blocks("2026-11-30T13:00-15:00, 2026-12-24").unwrap(),
        days_ahead: 21,
        notice: Duration::hours(12),
        tz,
        slot_minutes: 30,
        buffer_minutes: 0,
        max_per_day: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::{America::New_York, Asia::Kolkata, Pacific::Auckland};

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn sched() -> Schedule {
        test_schedule(New_York)
    }

    #[test]
    fn hours_parse() {
        let w = parse_hours("mon-thu 10:00-17:00; fri,sat 11:00-13:00").unwrap();
        assert_eq!(
            w[0].days,
            vec![Weekday::Mon, Weekday::Tue, Weekday::Wed, Weekday::Thu]
        );
        assert_eq!(w[1].days, vec![Weekday::Fri, Weekday::Sat]);
        assert!(parse_hours("mon 17:00-10:00").is_err());
        assert!(parse_hours("funday 10:00-11:00").is_err());
        assert!(parse_hours("  ;  ").is_err());
        assert!(parse_hours("mon").is_err());
    }

    #[test]
    fn slots_respect_hours_notice_weekends_and_blocks() {
        // Friday 2026-11-27 12:00 ET: 12 h notice pushes past Friday; Sat/Sun are closed.
        let now = utc("2026-11-27T17:00:00Z");
        let s = sched().slots(now);
        assert_eq!(s[0].to_rfc3339(), "2026-11-30T10:00:00-05:00");
        let mon: Vec<_> = s
            .iter()
            .filter(|t| t.date_naive().to_string() == "2026-11-30")
            .map(|t| t.format("%H:%M").to_string())
            .collect();
        assert_eq!(mon.len(), 14 - 4); // 10:00-17:00 is 14 slots, 13:00-15:00 blocks 4
        assert!(!mon.contains(&"13:00".to_owned()) && !mon.contains(&"14:30".to_owned()));
        assert!(mon.contains(&"15:00".to_owned()) && mon.contains(&"16:30".to_owned()));
        assert!(s.iter().all(|t| t.date_naive().to_string() != "2026-12-24"));
        assert!(
            s.iter()
                .all(|t| !matches!(t.weekday(), Weekday::Sat | Weekday::Sun))
        );
    }

    #[test]
    fn find_only_exact_offered_slots() {
        let now = utc("2026-11-27T17:00:00Z");
        let f = |s: &str| sched().find(now, utc(s), &[], &[]);
        assert!(f("2026-11-30T15:00:00Z").is_some()); // 10:00 ET
        assert!(f("2026-11-30T15:10:00Z").is_none());
        assert!(f("2026-11-30T18:00:00Z").is_none()); // 13:00 ET blocked
        assert!(f("2026-11-28T15:00:00Z").is_none()); // Saturday
    }

    #[test]
    fn non_utc_zones_with_odd_offsets() {
        let mut s = test_schedule(Kolkata); // UTC+5:30
        s.blocks.clear();
        s.notice = Duration::zero();
        // Friday 2026-11-20 05:30 IST is 00:00 UTC; the 10:00 IST slot is 04:30 UTC
        let f = s.slots(utc("2026-11-20T00:00:00Z"))[0];
        assert_eq!(
            f.with_timezone(&Utc).to_rfc3339(),
            "2026-11-20T04:30:00+00:00"
        );
        assert_eq!(f.format("%H:%M").to_string(), "10:00");
        // Auckland is ahead of UTC: the host's Monday 10:00 is Sunday in UTC
        let mut a = test_schedule(Auckland);
        a.blocks.clear();
        let s = a.slots(utc("2026-11-22T00:00:00Z")); // Sunday UTC, Sunday evening in Auckland
        assert_eq!(s[0].to_rfc3339(), "2026-11-23T10:00:00+13:00");
        assert_eq!(
            s[0].with_timezone(&Utc).to_rfc3339(),
            "2026-11-22T21:00:00+00:00"
        );
    }

    #[test]
    fn the_host_zone_decides_the_day() {
        // 2026-11-27 23:30 UTC is still Friday 18:30 in New York but already Saturday in Auckland.
        let now = utc("2026-11-27T23:30:00Z");
        let ny = sched().slots(now);
        assert_eq!(ny[0].date_naive().to_string(), "2026-11-30");
        let mut a = test_schedule(Auckland);
        a.blocks.clear();
        // Saturday 12:30 in Auckland: next open day is Monday the 30th local
        assert_eq!(a.slots(now)[0].date_naive().to_string(), "2026-11-30");
    }

    #[test]
    fn spring_forward_skips_the_missing_hour() {
        // Sunday 2026-03-08: 02:00-03:00 does not exist in New York.
        let mut s = sched();
        s.windows = parse_hours("sun 00:00-05:00").unwrap();
        s.blocks.clear();
        s.notice = Duration::zero();
        let day: Vec<_> = s
            .slots(utc("2026-03-07T12:00:00Z"))
            .into_iter()
            .filter(|t| t.date_naive().to_string() == "2026-03-08")
            .collect();
        let labels: Vec<_> = day.iter().map(|t| t.format("%H:%M").to_string()).collect();
        assert_eq!(
            labels,
            [
                "00:00", "00:30", "01:00", "01:30", "03:00", "03:30", "04:00", "04:30"
            ]
        );
        // each slot is an instant 30 minutes after the last, except across the jump
        assert_eq!(
            day[3].with_timezone(&Utc).to_rfc3339(),
            "2026-03-08T06:30:00+00:00"
        );
        assert_eq!(
            day[4].with_timezone(&Utc).to_rfc3339(),
            "2026-03-08T07:00:00+00:00"
        );
    }

    #[test]
    fn fall_back_skips_the_repeated_hour_and_keeps_utc_instants_distinct() {
        // Sunday 2026-11-01: 01:00-02:00 happens twice in New York.
        let mut s = sched();
        s.windows = parse_hours("sun 00:00-04:00").unwrap();
        s.blocks.clear();
        s.notice = Duration::zero();
        let day: Vec<_> = s
            .slots(utc("2026-10-31T12:00:00Z"))
            .into_iter()
            .filter(|t| t.date_naive().to_string() == "2026-11-01")
            .collect();
        let labels: Vec<_> = day.iter().map(|t| t.format("%H:%M").to_string()).collect();
        assert_eq!(
            labels,
            ["00:00", "00:30", "02:00", "02:30", "03:00", "03:30"]
        );
        let mut instants: Vec<_> = day.iter().map(|t| t.timestamp()).collect();
        instants.dedup();
        assert_eq!(instants.len(), day.len());
    }

    #[test]
    fn slot_length_other_than_30() {
        let mut s = sched();
        s.slot_minutes = 45;
        s.windows = parse_hours("mon 09:00-12:00").unwrap();
        s.blocks.clear();
        let now = utc("2026-11-27T17:00:00Z");
        let mon: Vec<_> = s
            .slots(now)
            .into_iter()
            .filter(|t| t.date_naive().to_string() == "2026-11-30")
            .map(|t| t.format("%H:%M").to_string())
            .collect();
        assert_eq!(mon, ["09:00", "09:45", "10:30", "11:15"]);
        // a 60 minute slot in a 90 minute window leaves one slot, and 240 fits a long window
        s.slot_minutes = 60;
        s.windows = parse_hours("mon 09:00-10:30").unwrap();
        assert_eq!(
            s.slots(now)
                .iter()
                .filter(|t| t.date_naive().to_string() == "2026-11-30")
                .count(),
            1
        );
        s.slot_minutes = 240;
        s.windows = parse_hours("mon 08:00-17:00").unwrap();
        assert_eq!(
            s.slots(now)
                .iter()
                .filter(|t| t.date_naive().to_string() == "2026-11-30")
                .count(),
            2
        );
        // a block overlapping part of a longer slot removes the whole slot
        s.blocks = parse_blocks("2026-11-30T11:00-11:30").unwrap();
        let left: Vec<_> = s
            .slots(now)
            .into_iter()
            .filter(|t| t.date_naive().to_string() == "2026-11-30")
            .map(|t| t.format("%H:%M").to_string())
            .collect();
        assert_eq!(left, ["12:00"]);
    }

    #[test]
    fn buffer_hides_slots_inside_the_gap_after_a_booking() {
        let mut s = sched();
        s.blocks.clear();
        s.buffer_minutes = 15;
        let now = utc("2026-11-27T17:00:00Z");
        let booked = utc("2026-11-30T15:00:00Z").timestamp(); // Mon 10:00 ET
        let mon = |s: &Schedule| -> Vec<String> {
            s.offered(now, &[booked], &[])
                .into_iter()
                .filter(|t| t.date_naive().to_string() == "2026-11-30")
                .map(|t| t.format("%H:%M").to_string())
                .collect()
        };
        // 10:00 taken, 10:30 starts inside the 15 minute buffer, 11:00 is free again
        assert_eq!(&mon(&s)[..2], ["11:00", "11:30"]);
        s.buffer_minutes = 0;
        assert_eq!(&mon(&s)[..2], ["10:30", "11:00"]);
        // the call before it is not affected by a buffer that only runs after a call
        s.buffer_minutes = 15;
        let earlier = utc("2026-11-30T16:00:00Z").timestamp(); // Mon 11:00
        let day: Vec<_> = s
            .offered(now, &[earlier], &[])
            .into_iter()
            .filter(|t| t.date_naive().to_string() == "2026-11-30")
            .map(|t| t.format("%H:%M").to_string())
            .collect();
        assert!(
            day.contains(&"10:30".to_owned())
                && !day.contains(&"11:00".to_owned())
                && !day.contains(&"11:30".to_owned())
        );
    }

    #[test]
    fn max_per_day_closes_a_full_day_only() {
        let mut s = sched();
        s.blocks.clear();
        s.max_per_day = 2;
        let now = utc("2026-11-27T17:00:00Z");
        let taken = [
            utc("2026-11-30T15:00:00Z").timestamp(),
            utc("2026-11-30T20:00:00Z").timestamp(),
        ];
        let days = s.open_days(now, &taken, &[]);
        assert!(days.iter().all(|d| d.date != "2026-11-30"));
        assert!(days.iter().any(|d| d.date == "2026-12-01"));
        // one booking is under the limit: the day stays open
        assert!(
            s.open_days(now, &taken[..1], &[])
                .iter()
                .any(|d| d.date == "2026-11-30")
        );
        // the day is counted in the host's zone: 02:00 UTC Dec 1 is still Nov 30 evening in New York,
        // which is outside the hours, but counts toward Nov 30
        let late = [
            utc("2026-11-30T15:00:00Z").timestamp(),
            utc("2026-12-01T02:00:00Z").timestamp(),
        ];
        assert!(
            s.open_days(now, &late, &[])
                .iter()
                .all(|d| d.date != "2026-11-30")
        );
    }

    #[test]
    fn busy_times_are_subtracted() {
        let mut s = sched();
        s.blocks.clear();
        let now = utc("2026-11-27T17:00:00Z");
        // busy 10:15-11:15 ET on Monday: removes the slots starting 10:00, 10:30, 11:00 (all overlap)
        let busy = [(
            utc("2026-11-30T15:15:00Z").timestamp(),
            utc("2026-11-30T16:15:00Z").timestamp(),
        )];
        let mon: Vec<_> = s
            .offered(now, &[], &busy)
            .into_iter()
            .filter(|t| t.date_naive().to_string() == "2026-11-30")
            .map(|t| t.format("%H:%M").to_string())
            .collect();
        assert_eq!(&mon[..2], ["11:30", "12:00"]);
        // touching edges do not count: busy ending exactly at 11:00 leaves the 11:00 slot
        let busy = [(
            utc("2026-11-30T15:00:00Z").timestamp(),
            utc("2026-11-30T16:00:00Z").timestamp(),
        )];
        let mon: Vec<_> = s
            .offered(now, &[], &busy)
            .into_iter()
            .filter(|t| t.date_naive().to_string() == "2026-11-30")
            .map(|t| t.format("%H:%M").to_string())
            .collect();
        assert_eq!(mon[0], "11:00");
        assert!(
            s.find(now, utc("2026-11-30T15:30:00Z"), &[], &busy)
                .is_none()
        );
    }
}
