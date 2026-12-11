use super::JobConfig;
use anyhow::Context;
use async_sqlite::rusqlite::types::FromSqlError;
use async_sqlite::rusqlite::{Result, Row};
use chrono::{DateTime, Duration, Local, NaiveDateTime, TimeZone, Utc};

#[cfg_attr(test, derive(Debug, Eq, PartialEq))]
pub enum JobStatus {
    /// The job is currently running with this process id
    Running { pid: u32 },

    /// The job is waiting for its next run at this timestamp
    Waiting {
        next_run: DateTime<Utc>,
        /// The next run retries a failed run
        retry: bool,
    },

    /// The job is not running and will not run again
    Completed,
}

#[derive(Clone, Copy)]
#[cfg_attr(test, derive(Debug, Eq, PartialEq))]
pub struct NextRun {
    pub scheduled_at: DateTime<Utc>,
    pub retry: bool,
}

/// What log pruning needs to know about a run
pub struct RunAge {
    pub id: u32,
    pub completed: bool,
    pub started_at: NaiveDateTime,
}

impl RunAge {
    /// Create a `RunAge` model from a database row with `id`, `completed`, and `started_at` columns
    pub fn from_row(row: &Row) -> Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            completed: row.get("completed")?,
            started_at: row.get("started_at")?,
        })
    }
}

#[cfg_attr(test, derive(Debug, Eq, PartialEq))]
pub struct Job {
    pub name: String,
    pub config: JobConfig,
    pub status: JobStatus,
}

pub struct RawJob {
    name: String,
    config: String,
    status: JobStatus,
}

impl RawJob {
    /// Convert an SQLite row into a Job model
    pub fn from_row(row: &Row) -> Result<Self> {
        let pid: Option<u32> = row.get("pid")?;
        let next_run: Option<NaiveDateTime> = row.get("next_run")?;
        let retry = row.get("next_run_retry")?;
        let status = pid.map_or_else(
            || {
                next_run.map_or(JobStatus::Completed, |next_run| JobStatus::Waiting {
                    next_run: Utc.from_utc_datetime(&next_run),
                    retry,
                })
            },
            |pid| JobStatus::Running { pid },
        );

        Result::Ok(Self {
            name: row.get("name")?,
            config: row.get("config")?,
            status,
        })
    }
}

impl TryFrom<RawJob> for Job {
    type Error = anyhow::Error;

    /// Convert a `RawJob` model into a `Job` model
    /// This conversion will fail if the JSON job config cannot be parsed
    fn try_from(raw: RawJob) -> anyhow::Result<Self> {
        Ok(Self {
            name: raw.name,
            config: serde_json::from_str(&raw.config).context("Failed to parse job config")?,
            status: raw.status,
        })
    }
}

#[derive(Clone, Copy)]
#[cfg_attr(test, derive(Debug, Eq, PartialEq))]
pub enum RunStatus {
    Running {
        pid: u32,
    },
    Completed {
        status_code: i32,
        ended_at: NaiveDateTime,
    },
    TimedOut {
        ended_at: NaiveDateTime,
    },
    Killed,
}

#[derive(Clone)]
#[cfg_attr(test, derive(Debug, Eq, PartialEq))]
pub struct Run {
    pub id: u32,
    pub scheduled_at: NaiveDateTime,
    pub started_at: NaiveDateTime,
    pub attempt: usize,
    pub max_attempts: Option<usize>,
    pub status: RunStatus,
}

impl Run {
    /// Create a Run model from a database row
    /// Fails if the run is still starting
    pub fn from_row(row: &Row) -> Result<Self> {
        let status = match row.get_ref("state")?.as_str()? {
            "running" => RunStatus::Running {
                pid: row.get("pid")?,
            },
            "completed" => match (
                row.get("timed_out")?,
                row.get("status_code")?,
                row.get("ended_at")?,
            ) {
                (true, _, Some(ended_at)) => RunStatus::TimedOut { ended_at },
                (false, Some(status_code), Some(ended_at)) => RunStatus::Completed {
                    status_code,
                    ended_at,
                },
                _ => RunStatus::Killed,
            },
            state => {
                return Err(FromSqlError::Other(
                    format!("Run is in an unexpected state: {state}").into(),
                )
                .into());
            }
        };
        Ok(Self {
            id: row.get("id")?,
            scheduled_at: row.get("scheduled_at")?,
            started_at: row.get("started_at")?,
            attempt: Self::cast_isize(row.get("attempt")?),
            max_attempts: row
                .get::<_, Option<_>>("max_attempts")?
                .map(Self::cast_isize),
            status,
        })
    }

    /// Return the run's start time
    pub fn started_at(&self) -> DateTime<Local> {
        Local.from_utc_datetime(&self.started_at)
    }

    /// Return how long after its scheduled time the run started, or None for a retry
    pub fn late(&self) -> Option<Duration> {
        // A retry keeps the first attempt's scheduled time, so its lateness would include the delay
        (self.attempt == 0).then(|| self.started_at.signed_duration_since(self.scheduled_at))
    }

    /// Return true if the run completed with a non-zero exit code or timed out
    pub fn failed(&self) -> bool {
        match self.status {
            RunStatus::Completed { status_code, .. } => status_code != 0,
            RunStatus::TimedOut { .. } => true,
            RunStatus::Running { .. } | RunStatus::Killed => false,
        }
    }

    /// Return the run's attempt number, starting at 1
    pub fn attempt_number(&self) -> usize {
        self.attempt + 1
    }

    /// Return how many attempts the run gets in total, or None if it retries without limit
    pub fn total_attempts(&self) -> Option<usize> {
        self.max_attempts.map(|max_attempts| max_attempts + 1)
    }

    /// Return the run's current elapsed execution time
    pub fn execution_time(&self) -> Option<Duration> {
        let ended_at = match self.status {
            RunStatus::Running { .. } => Local::now(),
            RunStatus::Completed { ended_at, .. } | RunStatus::TimedOut { ended_at } => {
                Local.from_utc_datetime(&ended_at)
            }
            RunStatus::Killed => return None,
        };
        Some(ended_at.signed_duration_since(self.started_at()))
    }

    /// Convert an isize to a usize, clamping to 0 on overflow
    fn cast_isize(value: isize) -> usize {
        usize::try_from(value).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(attempt: usize, max_attempts: Option<usize>, status: RunStatus) -> Run {
        let scheduled_at = NaiveDateTime::default();
        Run {
            id: 1,
            scheduled_at,
            started_at: scheduled_at + Duration::seconds(5),
            attempt,
            max_attempts,
            status,
        }
    }

    fn completed(status_code: i32) -> RunStatus {
        RunStatus::Completed {
            status_code,
            ended_at: NaiveDateTime::default() + Duration::seconds(65),
        }
    }

    #[test]
    fn test_late_first_attempt() {
        assert_eq!(
            run(0, Some(3), completed(0)).late(),
            Some(Duration::seconds(5))
        );
    }

    #[test]
    fn test_late_retry() {
        assert_eq!(run(1, Some(3), completed(0)).late(), None);
    }

    #[test]
    fn test_attempt_number() {
        assert_eq!(run(0, None, completed(0)).attempt_number(), 1);
        assert_eq!(run(2, Some(3), completed(0)).attempt_number(), 3);
    }

    #[test]
    fn test_total_attempts() {
        assert_eq!(run(0, Some(0), completed(0)).total_attempts(), Some(1));
        assert_eq!(run(0, Some(3), completed(0)).total_attempts(), Some(4));
        assert_eq!(run(0, None, completed(0)).total_attempts(), None);
    }

    #[test]
    fn test_execution_time() {
        assert_eq!(
            run(0, None, completed(0)).execution_time(),
            Some(Duration::seconds(60))
        );
        assert_eq!(run(0, None, RunStatus::Killed).execution_time(), None);
    }

    #[test]
    fn test_failed() {
        assert!(run(0, None, completed(1)).failed());
        assert!(!run(0, None, completed(0)).failed());
        let timed_out = RunStatus::TimedOut {
            ended_at: NaiveDateTime::default(),
        };
        assert!(run(0, None, timed_out).failed());
        assert!(!run(0, None, RunStatus::Killed).failed());
        assert!(!run(0, None, RunStatus::Running { pid: 1 }).failed());
    }
}
