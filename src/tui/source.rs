use crate::database::{ClientDatabase, Job, KillResult, Run, RunStatus, TriggerResult};
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const RECONNECT_INTERVAL: Duration = Duration::from_secs(2);
pub const HISTORY_LEN: usize = 10;
const RUNS_LIMIT: usize = 50;

pub struct JobRow {
    pub job: Job,
    /// The job's most recent runs, newest first
    pub history: Vec<Run>,
}

impl JobRow {
    /// Return true if the job's most recent finished run exited with a non-zero code
    pub fn last_failed(&self) -> bool {
        self.history
            .iter()
            .find(|run| !matches!(run.status, RunStatus::Running { .. }))
            .is_some_and(Run::failed)
    }
}

/// What a refresh did after connecting, if it could
pub enum Outcome {
    /// Not connected, and any last data is kept
    Offline,
    /// The jobs were read during a chronfile reload, and the last data is kept
    Reloading,
    /// Reading the jobs failed, and the last data is kept
    Error(anyhow::Error),
    /// The jobs were reloaded
    Loaded,
}

/// The dashboard's connection to chron and the data last read through it
pub struct Source {
    data_dir: PathBuf,
    db: Option<ClientDatabase>,
    last_connect: Option<Instant>,
    jobs: Vec<JobRow>,
    runs: Vec<Run>,
    chronfile_error: Option<String>,
    chronfile_path: Option<PathBuf>,
}

impl Source {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            db: None,
            last_connect: None,
            jobs: Vec::new(),
            runs: Vec::new(),
            chronfile_error: None,
            chronfile_path: None,
        }
    }

    pub fn is_connected(&self) -> bool {
        self.db.is_some()
    }

    pub fn jobs(&self) -> &[JobRow] {
        &self.jobs
    }

    /// Return the selected job's runs from the last load, newest first
    pub fn runs(&self) -> &[Run] {
        &self.runs
    }

    pub fn clear_runs(&mut self) {
        self.runs.clear();
    }

    /// Return the error from the host's most recent failed chronfile reload
    pub fn chronfile_error(&self) -> Option<&str> {
        self.chronfile_error.as_deref()
    }

    pub fn chronfile_path(&self) -> Option<&Path> {
        self.chronfile_path.as_deref()
    }

    /// Connect if needed, retrying at most every `RECONNECT_INTERVAL`, then reload the jobs and the
    /// runs of the job named `selected`
    pub async fn refresh(&mut self, selected: Option<&str>) -> Outcome {
        let mut db = if let Some(db) = self.db.take() {
            db
        } else {
            if self
                .last_connect
                .is_some_and(|at| at.elapsed() < RECONNECT_INTERVAL)
            {
                return Outcome::Offline;
            }
            let opened = ClientDatabase::open(self.data_dir.clone()).await;
            // Timing from the end leaves the UI responsive between attempts that time out
            self.last_connect = Some(Instant::now());
            let Ok(db) = opened else {
                return Outcome::Offline;
            };
            db
        };

        let outcome = self
            .load(&mut db, selected)
            .await
            .unwrap_or_else(Outcome::Error);
        if !matches!(outcome, Outcome::Offline) {
            self.db = Some(db);
        }
        outcome
    }

    /// Read everything through `db`, returning `Outcome::Offline` if the host has gone away
    async fn load(&mut self, db: &mut ClientDatabase, selected: Option<&str>) -> Result<Outcome> {
        let Ok(before) = db.get_status().await else {
            return Ok(Outcome::Offline);
        };
        let mut jobs = Vec::new();
        let mut runs = Vec::new();
        for job in db.get_active_jobs().await? {
            let history = if selected == Some(job.name.as_str()) {
                runs = db.get_last_runs(job.name.clone(), RUNS_LIMIT).await?;
                runs.iter().take(HISTORY_LEN).cloned().collect()
            } else {
                db.get_last_runs(job.name.clone(), HISTORY_LEN).await?
            };
            jobs.push(JobRow { job, history });
        }

        // The host closes its socket before marking jobs inactive, so checking last keeps old data
        let Ok(status) = db.get_status().await else {
            return Ok(Outcome::Offline);
        };
        // A reload briefly removes changed jobs, so a read that overlaps one may be missing jobs
        if before.reloading || before.reloads != status.reloads {
            return Ok(Outcome::Reloading);
        }
        self.chronfile_error = status.chronfile_error;
        self.chronfile_path = Some(status.chronfile_path);
        self.jobs = jobs;
        self.runs = runs;
        Ok(Outcome::Loaded)
    }

    /// Ask the host to start a run of the job named `name`, or return None if not connected
    pub async fn trigger(&mut self, name: &str) -> Option<Result<TriggerResult>> {
        Some(self.db.as_mut()?.trigger_job(name).await)
    }

    /// Ask the host to kill the active run of the job named `name`, or return None if not connected
    pub async fn kill(&mut self, name: &str) -> Option<Result<KillResult>> {
        Some(self.db.as_mut()?.kill_job(name).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::{JobConfig, JobStatus};
    use chrono::NaiveDateTime;

    fn run(id: u32, status_code: i32) -> Run {
        Run {
            id,
            scheduled_at: NaiveDateTime::default(),
            started_at: NaiveDateTime::default(),
            attempt: 0,
            max_attempts: Some(0),
            status: RunStatus::Completed {
                status_code,
                ended_at: NaiveDateTime::default(),
            },
        }
    }

    fn with_status(id: u32, status: RunStatus) -> Run {
        Run {
            status,
            ..run(id, 0)
        }
    }

    fn row(name: &str, history: Vec<Run>) -> JobRow {
        JobRow {
            job: Job {
                name: name.to_owned(),
                config: JobConfig::default(),
                status: JobStatus::Completed,
            },
            history,
        }
    }

    #[test]
    fn test_last_failed_without_history() {
        assert!(!row("job", vec![]).last_failed());
    }

    #[test]
    fn test_last_failed_uses_newest_finished_run() {
        assert!(row("job", vec![run(2, 1), run(1, 0)]).last_failed());
        assert!(!row("job", vec![run(2, 0), run(1, 1)]).last_failed());
    }

    #[test]
    fn test_last_failed_skips_running_run() {
        let running = with_status(3, RunStatus::Running { pid: 1 });
        assert!(row("job", vec![running, run(2, 1)]).last_failed());
    }

    #[test]
    fn test_last_failed_ignores_killed_run() {
        let killed = with_status(2, RunStatus::Killed);
        assert!(!row("job", vec![killed, run(1, 1)]).last_failed());
    }
}
