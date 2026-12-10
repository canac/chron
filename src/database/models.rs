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
    Waiting { next_run: DateTime<Utc> },

    /// The job is not running and will not run again
    Completed,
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
        let status = pid.map_or_else(
            || {
                next_run.map_or(JobStatus::Completed, |next_run| JobStatus::Waiting {
                    next_run: Utc.from_utc_datetime(&next_run),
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
    Terminated,
}

#[cfg_attr(test, derive(Debug, Eq, PartialEq))]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "only tests read the retry fields")
)]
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
            "completed" => match (row.get("status_code")?, row.get("ended_at")?) {
                (Some(status_code), Some(ended_at)) => RunStatus::Completed {
                    status_code,
                    ended_at,
                },
                _ => RunStatus::Terminated,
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

    /// Return the run's current elapsed execution time
    pub fn execution_time(&self) -> Option<Duration> {
        let ended_at = match self.status {
            RunStatus::Running { .. } => Local::now(),
            RunStatus::Completed { ended_at, .. } => Local.from_utc_datetime(&ended_at),
            RunStatus::Terminated => return None,
        };
        Some(ended_at.signed_duration_since(self.started_at()))
    }

    /// Convert an isize to a usize, clamping to 0 on overflow
    fn cast_isize(value: isize) -> usize {
        usize::try_from(value).unwrap_or(0)
    }
}
