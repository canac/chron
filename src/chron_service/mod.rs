mod attempt;
mod clock;
mod exec;
mod job_state;
mod job_task;
mod runner;
mod scheduled_job;

use self::clock::Clock;
use self::exec::ShellRunner;
#[cfg(unix)]
pub use self::exec::kill_all_groups;
use self::job_task::{Command, JobTask};
use self::scheduled_job::ScheduledJob;
use crate::chronfile::{Chronfile, Config, JobDefinition};
use crate::database::{HostDatabase, JobConfig, TerminateResult, TriggerResult};
use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use cron::Schedule;
use log::debug;
use std::collections::{HashMap, hash_map::Entry};
use std::mem::take;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

pub struct Job {
    pub name: String,
    pub definition: JobDefinition,
    pub config: Arc<Config>,
    pub log_dir: PathBuf,
}

impl Job {
    /// The shell that runs the job's command: the job's own, else the chronfile config's
    pub fn shell(&self) -> &str {
        self.definition
            .shell
            .as_deref()
            .unwrap_or(&self.config.shell)
    }
}

pub struct Task {
    pub job: Arc<Job>,
    inbox: mpsc::Sender<Command>,
    handle: JoinHandle<()>,
}

pub struct ChronService {
    log_dir: PathBuf,
    db: Arc<HostDatabase>,
    jobs: HashMap<String, Task>,
}

impl ChronService {
    /// Create a new `ChronService` instance
    pub fn new(data_dir: &Path, db: Arc<HostDatabase>) -> Self {
        Self {
            log_dir: data_dir.join("logs"),
            db,
            jobs: HashMap::new(),
        }
    }

    /// Lookup a job by name
    pub fn get_job(&self, name: &str) -> Option<&Arc<Job>> {
        self.jobs.get(name).map(|task| &task.job)
    }

    /// Start or restart chron service using the jobs defined in the provided chronfile
    pub async fn start(&mut self, chronfile: Chronfile) -> Result<()> {
        let mut existing_jobs = take(&mut self.jobs);
        let mut new_jobs = HashMap::new();

        for (name, definition) in chronfile.jobs {
            if let Entry::Occupied(entry) = existing_jobs.entry(name.clone()) {
                // Reuse the job if the definition and configuration match
                let job = &entry.get().job;
                if job.definition == definition && job.config.as_ref() == &chronfile.config {
                    debug!("{name}: reusing existing job");
                    self.jobs.insert(name, entry.remove());
                    continue;
                }
            }

            new_jobs.insert(name, definition);
        }

        // Terminate removed and changed jobs that weren't reused
        self.terminate_jobs(existing_jobs).await?;

        // Determine any newly added jobs and lock them in the database
        if !new_jobs.is_empty() {
            let created_jobs = new_jobs.keys().cloned().collect::<Vec<_>>();
            debug!("Creating jobs: {}...", created_jobs.join(", "));
            self.db.create_jobs(created_jobs).await?;
        }

        let config = Arc::new(chronfile.config);
        for (name, definition) in new_jobs {
            self.register_job(&name, definition, Arc::clone(&config))
                .await?;
        }

        Ok(())
    }

    /// Stop the chron service and all running jobs, consuming it
    pub async fn stop(mut self) -> Result<()> {
        self.stop_in_place().await
    }

    /// Stop the chron service and all running jobs, without consuming it
    pub async fn stop_in_place(&mut self) -> Result<()> {
        let jobs = take(&mut self.jobs);
        self.terminate_jobs(jobs).await
    }

    /// Terminate a job's running process
    pub async fn terminate(&self, name: &str) -> TerminateResult {
        let Some(task) = self.jobs.get(name) else {
            return TerminateResult::NotFound;
        };
        let (tx, rx) = oneshot::channel();
        if task.inbox.send(Command::Terminate(tx)).await.is_err() {
            return TerminateResult::NotRunning;
        }
        rx.await.unwrap_or(TerminateResult::NotRunning)
    }

    /// Trigger a one-off job run if it's not already running, or start a pending retry now
    pub async fn trigger(&self, name: &str) -> Result<TriggerResult> {
        let Some(task) = self.jobs.get(name) else {
            return Ok(TriggerResult::NotFound);
        };
        let (tx, rx) = oneshot::channel();
        task.inbox
            .send(Command::Trigger(tx))
            .await
            .map_err(|_| anyhow!("{name}: job is no longer running"))?;
        rx.await.context("Run was canceled before it started")
    }

    /// Terminate a collection of jobs and wait for all of their tasks complete
    async fn terminate_jobs(&self, jobs: HashMap<String, Task>) -> Result<()> {
        if jobs.is_empty() {
            return Ok(());
        }

        // Wait for each of the tasks to complete
        for (name, Task { inbox, handle, .. }) in jobs {
            debug!("{name}: waiting for job to terminate...");
            // Closing the inbox tells the task to kill its active run and exit
            drop(inbox);
            if let Err(err) = handle.await
                && err.is_panic()
            {
                debug!("{name}: failed with error: {err:?}");
            }

            self.db.uninitialize_job(name).await?;
        }
        debug!("Finished waiting for all jobs to terminate");

        Ok(())
    }

    /// Register a new job
    async fn register_job(
        &mut self,
        name: &str,
        definition: JobDefinition,
        config: Arc<Config>,
    ) -> Result<()> {
        if self.jobs.contains_key(name) {
            bail!("A job with the name {name} already exists")
        }

        let scheduled_job = if let Some(schedule_str) = &definition.schedule {
            debug!("{name}: registering new scheduled job");
            let schedule = Schedule::from_str(schedule_str).with_context(|| {
                format!("Failed to parse schedule expression {schedule_str} in job {name}")
            })?;
            // Resume the job scheduler from the saved resume time, which is the scheduled time of the last
            // successful (i.e. not retried) run
            let resume_time = self.db.get_resume_time(name.to_owned()).await?;
            Some(ScheduledJob::new(schedule, resume_time))
        } else {
            debug!("{name}: registering new startup job");
            None
        };
        let next_run = scheduled_job
            .as_ref()
            .map_or_else(|| Some(Utc::now()), ScheduledJob::next_run);

        let job = Arc::new(Job {
            name: name.to_owned(),
            definition,
            config,
            log_dir: self.calculate_log_dir(name),
        });
        self.db
            .initialize_job(
                name.to_owned(),
                JobConfig::from_job(&job),
                next_run.as_ref(),
            )
            .await?;

        let (inbox, handle) = JobTask::spawn(
            Arc::clone(&job),
            Arc::clone(&self.db),
            scheduled_job,
            Clock::System,
            Arc::new(ShellRunner),
        );
        self.jobs
            .insert(name.to_owned(), Task { job, inbox, handle });

        Ok(())
    }

    /// Calculate the log file directory for a job
    fn calculate_log_dir(&self, name: &str) -> PathBuf {
        self.log_dir.join(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chronfile::RetryConfig;

    fn job(shell: Option<&str>) -> Job {
        Job {
            name: "job".to_owned(),
            definition: JobDefinition {
                schedule: None,
                command: "echo".to_owned(),
                working_dir: None,
                shell: shell.map(str::to_owned),
                retry: RetryConfig::default(),
                env: HashMap::new(),
            },
            config: Arc::new(Config {
                shell: "/bin/sh".to_owned(),
                on_error: None,
            }),
            log_dir: PathBuf::new(),
        }
    }

    #[test]
    fn test_shell_defaults_to_config() {
        assert_eq!(job(None).shell(), "/bin/sh");
    }

    #[test]
    fn test_shell_job_override() {
        assert_eq!(job(Some("/bin/bash")).shell(), "/bin/bash");
    }
}
