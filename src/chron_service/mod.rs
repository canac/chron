mod attempt;
mod clock;
mod exec;
mod job_state;
mod job_task;
mod retention;
mod runner;
mod scheduled_job;

use self::clock::Clock;
pub use self::exec::KILL_GRACE;
use self::exec::ShellRunner;
#[cfg(unix)]
pub use self::exec::kill_all_groups;
use self::job_task::{Command, JobTask};
use self::scheduled_job::ScheduledJob;
use crate::chronfile::env::Env;
use crate::chronfile::{Chronfile, Config, JobDefinition};
use crate::database::{HostDatabase, JobConfig, KillResult, TriggerResult};
use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use log::{debug, error};
use std::collections::{HashMap, hash_map::Entry};
use std::mem::take;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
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

/// Progress of the host's chronfile reloads, for clients to read without the service lock
#[derive(Clone, Default)]
pub struct ReloadState {
    /// How many reloads have started
    pub reloads: u64,
    pub reloading: bool,
    /// The error from the last reload, if it failed
    pub error: Option<String>,
}

pub struct ChronService {
    log_dir: PathBuf,
    db: Arc<HostDatabase>,
    jobs: HashMap<String, Task>,
    chronfile_path: PathBuf,
    reload_state: watch::Sender<ReloadState>,
    /// The log pruning task and the sender that gives it each new retention
    pruner: Option<(watch::Sender<Duration>, JoinHandle<()>)>,
}

impl ChronService {
    /// Create a new `ChronService` instance
    pub fn new(data_dir: &Path, db: Arc<HostDatabase>, chronfile_path: PathBuf) -> Self {
        Self {
            log_dir: data_dir.join("logs"),
            db,
            jobs: HashMap::new(),
            chronfile_path,
            reload_state: watch::Sender::new(ReloadState::default()),
            pruner: None,
        }
    }

    /// Return the path of the chronfile being run
    pub fn chronfile_path(&self) -> &Path {
        &self.chronfile_path
    }

    /// Watch the progress of chronfile reloads
    pub fn watch_reload_state(&self) -> watch::Receiver<ReloadState> {
        self.reload_state.subscribe()
    }

    /// Reload the chronfile and restart changed jobs, recording any error in the reload state
    pub async fn reload(&mut self, env: &Env) {
        self.reload_state.send_modify(|state| {
            state.reloads += 1;
            state.reloading = true;
        });
        let path = self.chronfile_path.clone();
        let result = match Chronfile::load(&path, env).await {
            Ok(chronfile) => {
                debug!("Reloading chronfile {}", path.display());
                self.start(chronfile).await
            }
            Err(err) => Err(err),
        };
        if let Err(err) = &result {
            error!("Failed to reload chronfile {}\n{err:?}", path.display());
        }
        self.reload_state.send_modify(|state| {
            state.reloading = false;
            state.error = result.err().map(|err| format!("{err:#}"));
        });
    }

    /// Start or restart chron service using the jobs defined in the provided chronfile
    pub async fn start(&mut self, chronfile: Chronfile) -> Result<()> {
        self.prune_logs(chronfile.log_retention);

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

        // Kill removed and changed jobs that weren't reused
        self.kill_jobs(existing_jobs).await?;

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
        if let Some((_, pruner)) = self.pruner.take() {
            pruner.abort();
            // Awaiting the aborted task drops its database reference
            let _ = pruner.await;
        }
        let jobs = take(&mut self.jobs);
        self.kill_jobs(jobs).await
    }

    /// Prune logs with this retention, starting the periodic pruner if it isn't running
    fn prune_logs(&mut self, retention: Duration) {
        if let Some((sender, _)) = &self.pruner {
            sender.send_replace(retention);
            return;
        }
        let sender = watch::Sender::new(retention);
        let handle = tokio::spawn(retention::prune_periodically(
            self.log_dir.clone(),
            Arc::clone(&self.db),
            sender.subscribe(),
        ));
        self.pruner = Some((sender, handle));
    }

    /// Kill a job's running process
    pub async fn kill(&self, name: &str) -> KillResult {
        let Some(task) = self.jobs.get(name) else {
            return KillResult::NotFound;
        };
        let (tx, rx) = oneshot::channel();
        if task.inbox.send(Command::Kill(tx)).await.is_err() {
            return KillResult::NotRunning;
        }
        rx.await.unwrap_or(KillResult::NotRunning)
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

    /// Kill a collection of jobs and wait for all of their tasks complete
    async fn kill_jobs(&self, jobs: HashMap<String, Task>) -> Result<()> {
        if jobs.is_empty() {
            return Ok(());
        }

        // Closing every inbox first lets the tasks' kill grace periods overlap
        let handles = jobs
            .into_iter()
            .map(|(name, Task { handle, .. })| (name, handle))
            .collect::<Vec<_>>();

        // Wait for each of the tasks to complete
        for (name, handle) in handles {
            debug!("{name}: waiting for job to exit...");
            if let Err(err) = handle.await
                && err.is_panic()
            {
                debug!("{name}: failed with error: {err:?}");
            }

            self.db.uninitialize_job(name).await?;
        }
        debug!("Finished waiting for all jobs to exit");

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

        let scheduled_job = if let Some(schedule) = definition.schedule.clone() {
            debug!("{name}: registering new scheduled job");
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
    use crate::chronfile::{Overlap, RetryConfig};

    fn job(shell: Option<&str>) -> Job {
        Job {
            name: "job".to_owned(),
            definition: JobDefinition {
                schedule: None,
                command: "echo".to_owned(),
                working_dir: None,
                shell: shell.map(str::to_owned),
                timeout: None,
                retry: RetryConfig::default(),
                overlap: Overlap::default(),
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

    #[tokio::test]
    async fn test_reload_updates_reload_state() {
        let db = Arc::new(HostDatabase::open_in_memory().await.unwrap());
        let dir = std::env::temp_dir();
        let mut chron = ChronService::new(&dir, db, dir.join("missing-chronfile.toml"));
        let state = chron.watch_reload_state();

        chron.reload(&Env::mock()).await;

        let state = state.borrow().clone();
        assert_eq!(state.reloads, 1);
        assert!(!state.reloading);
        assert!(state.error.is_some());
    }
}
