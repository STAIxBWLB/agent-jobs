//! Normalize once per query so preview, timer rendering and receipt identity
//! use the same month, weekday and time-of-day sets.
use crate::Schedule;
use anyhow::{Result, bail, ensure};
use chrono::{Datelike, Days, Local, NaiveDate, TimeZone};
use chrono_tz::Tz;
use std::collections::BTreeSet;

impl crate::Workspace {
    pub fn next_runs(&self, id: &str, after: u64, count: usize) -> Result<Vec<u64>> {
        let state = self.snapshot()?;
        let Some(job) = state.jobs.get(id) else {
            bail!("unknown job")
        };
        job.schedule.next_runs(after, count)
    }
}

pub struct Calendar {
    pub minutes: Vec<u8>,
    pub hours: Vec<u8>,
    pub months: Vec<u8>,
    pub days: Vec<u8>,
    pub weekdays: Vec<u8>,
    pub either_day: bool,
    pub zone: Option<Tz>,
}

fn field(input: &str, min: u8, max: u8) -> Result<Vec<u8>> {
    let number = |s: &str| -> Result<u8> {
        ensure!(s.bytes().all(|b| b.is_ascii_digit()), "expected digits");
        Ok(s.parse()?)
    };
    let mut values = BTreeSet::new();
    for part in input.split(',') {
        let (span, step) = match part.split_once('/') {
            Some((range, step)) => (range, number(step)?),
            None => (part, 1),
        };
        let (lo, hi) = if span == "*" {
            (min, max)
        } else if let Some((a, b)) = span.split_once('-') {
            (number(a)?, number(b)?)
        } else {
            let v = number(span)?;
            ensure!(!part.contains('/'), "steps require a range or wildcard");
            (v, v)
        };
        ensure!(
            step > 0 && lo >= min && lo <= hi && hi <= max,
            "invalid cron field"
        );
        values.extend((lo..=hi).step_by(step.into()));
    }
    Ok(values.into_iter().collect())
}

impl Schedule {
    pub fn calendar(&self) -> Result<Calendar> {
        let zone = self
            .time_zone
            .as_deref()
            .map(str::parse::<Tz>)
            .transpose()?;
        let cal = match (self.cron.as_deref(), self.hour, self.minute) {
            (None, Some(h), Some(m)) => {
                let weekdays: BTreeSet<_> = self.days_of_week.iter().copied().collect();
                ensure!(
                    h < 24
                        && m < 60
                        && weekdays.len() == self.days_of_week.len()
                        && weekdays.iter().all(|&d| d < 7),
                    "invalid calendar"
                );
                Calendar {
                    minutes: vec![m],
                    hours: vec![h],
                    days: (1..=31).collect(),
                    months: (1..=12).collect(),
                    either_day: false,
                    zone,
                    weekdays: if weekdays.is_empty() {
                        (0..7).collect()
                    } else {
                        weekdays.into_iter().collect()
                    },
                }
            }
            (Some(cron), None, None) if self.days_of_week.is_empty() => {
                let parts: Vec<_> = cron.split_ascii_whitespace().collect();
                let [minute, hour, day, month, weekday] = parts.as_slice() else {
                    bail!("expected five cron fields")
                };
                let mut weekdays = field(weekday, 0, 7)?;
                if weekdays.last() == Some(&7) {
                    weekdays.pop();
                    if !weekdays.contains(&0) {
                        weekdays.insert(0, 0);
                    }
                }
                Calendar {
                    minutes: field(minute, 0, 59)?,
                    hours: field(hour, 0, 23)?,
                    days: field(day, 1, 31)?,
                    months: field(month, 1, 12)?,
                    weekdays,
                    // Cronie uses AND for a leading '*' in either day field, even '*/2'.
                    either_day: !day.starts_with('*') && !weekday.starts_with('*'),
                    zone,
                }
            }
            _ => bail!("choose cron or a calendar"),
        };
        // A leap year includes every valid month/day combination.
        ensure!(
            cal.either_day
                || cal.months.iter().any(|&month| {
                    NaiveDate::from_ymd_opt(2000, month.into(), cal.days[0].into()).is_some()
                }),
            "schedule has no valid date"
        );
        Ok(cal)
    }

    pub fn next_runs(&self, after: u64, count: usize) -> Result<Vec<u64>> {
        ensure!((1..=100).contains(&count), "count must be 1 to 100");
        let runs = self.calendar()?.search(after, count, true);
        ensure!(runs.len() == count, "date out of range");
        Ok(runs)
    }

    pub(crate) fn fire(&self, epoch: u64) -> Option<u64> {
        self.calendar().ok()?.search(epoch, 1, false).pop()
    }
}

impl Calendar {
    fn matches(&self, day: NaiveDate) -> bool {
        let dom = self.days.contains(&(day.day() as u8));
        let dow = self
            .weekdays
            .contains(&(day.weekday().num_days_from_sunday() as u8));
        self.months.contains(&(day.month() as u8))
            && if self.either_day {
                dom || dow
            } else {
                dom && dow
            }
    }

    fn search(&self, epoch: u64, count: usize, forward: bool) -> Vec<u64> {
        match self.zone {
            Some(tz) => self.in_zone(tz, epoch, count, forward),
            None => self.in_zone(Local, epoch, count, forward),
        }
    }

    fn in_zone<T: TimeZone>(&self, tz: T, epoch: u64, count: usize, forward: bool) -> Vec<u64> {
        let mut out = Vec::new();
        let Ok(seconds) = i64::try_from(epoch) else {
            return out;
        };
        let Some(now) = tz.timestamp_opt(seconds, 0).single() else {
            return out;
        };
        let mut day = now.date_naive();
        // Gregorian dates and weekdays repeat every 400 years. Include the
        // starting day and its counterpart a full cycle away for each run.
        const SEARCH_DAYS: u32 = 146_097 + 1;
        let mut remaining = SEARCH_DAYS;
        while remaining > 0 {
            if self.matches(day) {
                let mut times = self
                    .hours
                    .iter()
                    .flat_map(|h| self.minutes.iter().map(move |m| (*h, *m)));
                while let Some((h, m)) = if forward {
                    times.next()
                } else {
                    times.next_back()
                } {
                    let Some(local) = day.and_hms_opt(h.into(), m.into(), 0) else {
                        continue;
                    };
                    // Skip nonexistent local minutes and select only the first
                    // occurrence of a repeated minute, in both directions.
                    let Some(instant) = tz.from_local_datetime(&local).earliest() else {
                        continue;
                    };
                    let Ok(at) = u64::try_from(instant.timestamp()) else {
                        // A backward search has reached the Unix epoch.
                        if !forward {
                            return out;
                        }
                        continue;
                    };
                    if (at > epoch) == forward {
                        out.push(at);
                        if out.len() == count {
                            return out;
                        }
                        remaining = SEARCH_DAYS;
                    }
                }
            }
            let next = if forward {
                day.checked_add_days(Days::new(1))
            } else {
                day.checked_sub_days(Days::new(1))
            };
            let Some(next) = next else { break };
            day = next;
            remaining -= 1;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn runner_and_preview_agree_across_dst_gap_and_fold() {
        let schedule = |cron| {
            serde_json::from_value::<Schedule>(json!({"cron":cron,"timeZone":"America/New_York"}))
                .unwrap()
        };
        // Mar 8, 2026 has no 02:30. The next day is already EDT.
        let gap = schedule("30 2 * * *");
        assert_eq!(gap.next_runs(1772928000, 1).unwrap(), [1773037800]);
        assert_eq!(gap.fire(1773037800), Some(1773037800));
        assert_eq!(gap.fire(1773037799), Some(1772868600));
        // Nov 1 has two 01:30s. Both views use only 05:30 UTC.
        let fold = schedule("30 1 * * *");
        assert_eq!(
            fold.next_runs(1793491200, 2).unwrap(),
            [1793511000, 1793601000]
        );
        assert_eq!(fold.fire(1793514600), Some(1793511000));
        assert_eq!(fold.next_runs(1793511000, 1).unwrap(), [1793601000]);
    }

    #[test]
    fn sparse_leap_days_match_in_both_directions() {
        let schedule: Schedule = serde_json::from_value(json!({
            "cron": "0 0 29 2 */2", "timeZone": "UTC"
        }))
        .unwrap();
        assert_eq!(schedule.fire(0), None);
        // Even-numbered weekdays skip the leap days between 2032 and 2048.
        // The non-leap century year 2100 makes the second gap 28 years.
        for (previous, next) in [
            (1961625600, 2466547200), // 2032 to 2048
            (3728851200, 4612377600), // 2088 to 2116
        ] {
            assert_eq!(
                schedule.next_runs(previous - 1, 2).unwrap(),
                [previous, next]
            );
            assert_eq!(schedule.next_runs(previous, 1).unwrap(), [next]);
            assert_eq!(schedule.fire(next - 1), Some(previous));
            assert_eq!(schedule.fire(next), Some(next));
        }
    }

    #[test]
    fn day_of_month_or_weekday_and_leap_days() {
        let schedule = |cron| {
            serde_json::from_value::<Schedule>(json!({"cron":cron,"timeZone":"UTC"})).unwrap()
        };
        // Jan 1, 2026 is Thursday. Sunday 4th matches via weekday.
        let cal = schedule("0 0 1 * 7");
        assert_eq!(
            cal.next_runs(1767225599, 2).unwrap(),
            [1767225600, 1767484800]
        );
        let leap = schedule("0 0 29 2 *");
        let runs = leap.next_runs(1767225600, 2).unwrap();
        assert_eq!(leap.fire(runs[1] - 1), Some(runs[0]));
    }
}
