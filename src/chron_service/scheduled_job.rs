use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Local, TimeZone, Utc};
use cron::Schedule;
use std::time::Duration;

#[cfg_attr(test, derive(Debug, Eq, PartialEq))]
pub struct ElapsedRuns {
    /// The oldest (i.e. furthest in the past) elapsed run
    pub oldest: DateTime<Utc>,

    /// The newest (i.e. closest to the present) elapsed run
    pub newest: DateTime<Utc>,
}

/// Tracks when a job should run over time based on its schedule
/// The schedule is interpreted in the time zone `Z`, which is local time outside of tests, but all
/// `ScheduledJob` methods take and return Utc times
pub struct ScheduledJob<Z: TimeZone = Local> {
    schedule: Schedule,
    timezone: Z,
    last_tick: DateTime<Utc>,
}

impl ScheduledJob {
    /// Create a new scheduled job
    pub const fn new(schedule: Schedule, resume_at: DateTime<Utc>) -> Self {
        Self {
            schedule,
            timezone: Local,
            last_tick: resume_at,
        }
    }
}

impl<Z: TimeZone> ScheduledJob<Z> {
    /// Create a new scheduled job whose schedule is interpreted in a time zone
    #[cfg(test)]
    pub const fn in_timezone(schedule: Schedule, resume_at: DateTime<Utc>, timezone: Z) -> Self {
        Self {
            schedule,
            timezone,
            last_tick: resume_at,
        }
    }

    /// Return the date of the next time that this scheduled job will run
    pub fn next_run(&self) -> Option<DateTime<Utc>> {
        self.runs_after(self.last_tick).next()
    }

    /// Tick and return the elapsed runs since the last tick, if any
    /// A tick earlier than the last one does nothing, so that runs never repeat when the clock goes back.
    pub fn tick(&mut self, now: DateTime<Utc>) -> Option<ElapsedRuns> {
        if now < self.last_tick {
            return None;
        }
        let last_tick = std::mem::replace(&mut self.last_tick, now);

        // Get all the runs from the last tick until now
        let mut iter = self.runs_after(last_tick).take_while(|run| run <= &now);

        let oldest = iter.next();
        oldest.map(|oldest| ElapsedRuns {
            oldest,
            newest: iter.last().unwrap_or(oldest),
        })
    }

    /// Calculate the estimated duration between the last run and the next run
    pub fn get_current_period(&self, now: &DateTime<Utc>) -> Result<Duration> {
        let last = self
            .schedule
            .after(&now.with_timezone(&self.timezone))
            .rev()
            .find(|run| self.is_first_occurrence(run))
            .ok_or_else(|| anyhow!("Failed to get previous run"))?
            .with_timezone(&Utc);
        let next = self
            .runs_after(last)
            .next()
            .ok_or_else(|| anyhow!("Failed to get next run"))?;
        next.signed_duration_since(last)
            .to_std()
            .context("Failed to convert duration")
    }

    /// The runs after `after`, in order, with each wall time running only at its first occurrence
    fn runs_after(&self, after: DateTime<Utc>) -> impl Iterator<Item = DateTime<Utc>> + '_ {
        // In a repeated hour, the schedule yields both instants of each wall time, some before `after`
        self.schedule
            .after(&after.with_timezone(&self.timezone))
            .filter(|run| self.is_first_occurrence(run))
            .map(|run| run.with_timezone(&Utc))
            .filter(move |run| *run > after)
    }

    /// Whether `run` is the first instant with its wall time, so not the second pass of a repeated hour
    fn is_first_occurrence(&self, run: &DateTime<Z>) -> bool {
        self.timezone
            .from_local_datetime(&run.naive_local())
            .earliest()
            .is_some_and(|earliest| earliest == *run)
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use chrono::{NaiveDate, Timelike};
    use cron::Schedule;
    use std::str::FromStr;

    use super::*;

    fn now() -> DateTime<Utc> {
        NaiveDate::from_ymd_opt(2022, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
    }

    #[test]
    fn test_period() -> Result<()> {
        let now = now();
        let job = ScheduledJob::new(Schedule::from_str("*/5 * * * * *")?, now);
        assert_eq!(job.get_current_period(&now)?, Duration::from_secs(5));
        Ok(())
    }

    #[test]
    fn test_next_run_whole_seconds() {
        let start_time = now();
        let job = ScheduledJob::new(Schedule::from_str("* * * * * *").unwrap(), start_time);
        assert_eq!(job.next_run().unwrap(), now().with_second(1).unwrap());
    }

    #[test]
    fn test_next_run_fractional_seconds() {
        let start_time = now().with_nanosecond(1).unwrap();
        let job = ScheduledJob::new(Schedule::from_str("* * * * * *").unwrap(), start_time);
        assert_eq!(job.next_run().unwrap(), now().with_second(1).unwrap());
    }

    #[test]
    fn test_tick_no_run() {
        let start_time = now();
        let mut job = ScheduledJob::new(Schedule::from_str("* * * * * *").unwrap(), start_time);
        assert_eq!(job.tick(now()), None);
    }

    #[test]
    fn test_tick_fractional_second() {
        let start_time = now();
        let mut job = ScheduledJob::new(Schedule::from_str("* * * * * *").unwrap(), start_time);
        let scheduled_time = now().with_second(1).unwrap();
        assert_eq!(
            job.tick(scheduled_time.with_nanosecond(1).unwrap())
                .unwrap(),
            ElapsedRuns {
                oldest: scheduled_time,
                newest: scheduled_time,
            },
        );
    }

    #[test]
    fn test_tick_backward_keeps_last_tick() {
        let start_time = now();
        let mut job = ScheduledJob::new(Schedule::from_str("* * * * * *").unwrap(), start_time);

        assert_eq!(job.tick(now() - chrono::Duration::hours(1)), None);

        let next_second = now().with_second(1).unwrap();
        assert_eq!(job.next_run(), Some(next_second));
        assert_eq!(
            job.tick(next_second),
            Some(ElapsedRuns {
                oldest: next_second,
                newest: next_second,
            }),
        );
    }

    #[test]
    fn test_tick_skipped_runs() {
        let start_time = now();
        let mut job = ScheduledJob::new(Schedule::from_str("* * * * * *").unwrap(), start_time);
        assert_eq!(job.tick(now()), None);
        assert_eq!(
            job.tick(now().with_second(5).unwrap()).unwrap(),
            ElapsedRuns {
                oldest: now().with_second(1).unwrap(),
                newest: now().with_second(5).unwrap()
            },
        );
    }
}

#[cfg(test)]
mod dst_tests {
    use super::*;
    use chrono_tz::America::New_York;
    use chrono_tz::Europe::London;
    use chrono_tz::Tz;
    use std::str::FromStr;

    fn utc(month: u32, day: u32, hour: u32, minute: u32, second: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, month, day, hour, minute, second)
            .unwrap()
    }

    fn job(schedule: &str, resume_at: DateTime<Utc>, timezone: Tz) -> ScheduledJob<Tz> {
        ScheduledJob::in_timezone(Schedule::from_str(schedule).unwrap(), resume_at, timezone)
    }

    /// Tick at each next run until `until`, like `JobTask` does, and return the runs
    fn runs_until(job: &mut ScheduledJob<Tz>, until: DateTime<Utc>) -> Vec<DateTime<Utc>> {
        let mut runs = Vec::new();
        while let Some(next_run) = job.next_run().filter(|next_run| *next_run <= until) {
            let elapsed = job.tick(next_run).unwrap();
            assert_eq!(elapsed.oldest, elapsed.newest);
            runs.push(elapsed.newest);
        }
        runs
    }

    // New York springs forward from 02:00 EST to 03:00 EDT at 07:00 UTC on March 8
    #[test]
    fn test_spring_forward_hourly() {
        let mut job = job("0 0 * * * *", utc(3, 8, 5, 30, 0), New_York);

        let runs = runs_until(&mut job, utc(3, 8, 9, 30, 0));

        assert_eq!(
            runs,
            [
                utc(3, 8, 6, 0, 0),
                utc(3, 8, 7, 0, 0),
                utc(3, 8, 8, 0, 0),
                utc(3, 8, 9, 0, 0),
            ]
        );
    }

    #[test]
    fn test_spring_forward_keeps_short_periods() {
        let mut job = job("*/15 * * * * *", utc(3, 8, 6, 59, 30), New_York);

        let runs = runs_until(&mut job, utc(3, 8, 7, 0, 15));

        assert_eq!(
            runs,
            [
                utc(3, 8, 6, 59, 45),
                utc(3, 8, 7, 0, 0),
                utc(3, 8, 7, 0, 15)
            ]
        );
        assert_eq!(
            job.get_current_period(&utc(3, 8, 7, 0, 5)).unwrap(),
            Duration::from_secs(15)
        );
    }

    // London springs forward from 01:00 GMT to 02:00 BST on March 29, so 01:30 never happens that day
    #[test]
    fn test_spring_forward_skips_missing_time() {
        let job = job("0 30 1 * * *", utc(3, 28, 12, 0, 0), London);

        assert_eq!(job.next_run(), Some(utc(3, 30, 0, 30, 0)));
        assert_eq!(
            job.get_current_period(&utc(3, 29, 12, 0, 0)).unwrap(),
            Duration::from_hours(47)
        );
    }

    // London falls back from 02:00 BST to 01:00 GMT on October 25, so 01:30 happens twice that day
    #[test]
    fn test_fall_back_daily_runs_once() {
        let mut job = job("0 30 1 * * *", utc(10, 24, 12, 0, 0), London);

        let runs = runs_until(&mut job, utc(10, 26, 12, 0, 0));

        assert_eq!(runs, [utc(10, 25, 0, 30, 0), utc(10, 26, 1, 30, 0)]);
    }

    // New York falls back from 02:00 EDT to 01:00 EST at 06:00 UTC on November 1
    #[test]
    fn test_fall_back_runs_times_once() {
        let mut hourly = job("0 0 * * * *", utc(11, 1, 4, 30, 0), New_York);
        let mut quarter_minute = job("*/15 * * * * *", utc(11, 1, 5, 59, 30), New_York);

        assert_eq!(
            runs_until(&mut hourly, utc(11, 1, 7, 30, 0)),
            [utc(11, 1, 5, 0, 0), utc(11, 1, 7, 0, 0)]
        );
        assert_eq!(
            runs_until(&mut quarter_minute, utc(11, 1, 7, 0, 15)),
            [
                utc(11, 1, 5, 59, 45),
                utc(11, 1, 7, 0, 0),
                utc(11, 1, 7, 0, 15)
            ]
        );
    }

    #[test]
    fn test_repeated_hour_next_run() {
        // 01:10 GMT, after 01:30 BST already happened
        let resume_at = utc(10, 25, 1, 10, 0);
        let mut job = job("0 30 1 * * *", resume_at, London);

        assert!(job.next_run().unwrap() > resume_at);
        assert_eq!(job.tick(resume_at), None);
    }

    #[test]
    fn test_repeated_hour_missed_run() {
        let mut job = job("0 30 1 * * *", utc(10, 24, 12, 0, 0), London);

        let elapsed = job.tick(utc(10, 25, 1, 10, 0)).unwrap();

        assert_eq!(elapsed.oldest, utc(10, 25, 0, 30, 0));
        assert_eq!(elapsed.newest, utc(10, 25, 0, 30, 0));
        assert_eq!(job.next_run(), Some(utc(10, 26, 1, 30, 0)));
    }

    #[test]
    fn test_repeated_hour_newest_run() {
        // 01:50 EDT, ten minutes before the hour repeats
        let mut job = job("* * * * * *", utc(11, 1, 5, 50, 0), New_York);

        let elapsed = job.tick(utc(11, 1, 5, 51, 0)).unwrap();

        assert_eq!(elapsed.newest, utc(11, 1, 5, 51, 0));
    }

    #[test]
    fn test_repeated_hour_period() {
        let job = job("*/15 * * * * *", utc(11, 1, 5, 0, 0), New_York);

        // 01:30 EDT, before the hour repeats
        let period = job.get_current_period(&utc(11, 1, 5, 30, 0));

        assert_eq!(period.unwrap(), Duration::from_secs(15));
    }
}
