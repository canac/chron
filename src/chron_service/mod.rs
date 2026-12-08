mod attempt;
mod exec;
mod scheduled_job;
mod sleep;

#[cfg(unix)]
pub use self::exec::kill_all_groups;
use self::exec::exec_command;
use self::scheduled_job::{ElapsedRuns, ScheduledJob};
use self::sleep::sleep_until;
use crate::chronfile::{Chronfile, Config, JobDefinition, RetryConfig};
use crate::database::{HostDatabase, JobConfig, TerminateResult, TriggerResult};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use chrono_humanize::{Accuracy, HumanTime, Tense};
use cron::Schedule;
use log::{debug, warn};
use std::collections::{HashMap, hash_map::Entry};
use std::mem::take;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use tokio::spawn;
use tokio::sync::oneshot::{Receiver, Sender, channel};
use tokio::sync::{Mutex, Notify, RwLock};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub struct Process {
    pub pid: u32,

    /// A oneshot channel to terminate the process and receive a response when the process had finished terminating
    terminate: Option<(Sender<()>, Receiver<()>)>,
}

impl Process {
    /// Terminate the process and wait for it to finish terminating
    /// Returns `true` if the process was terminated successfully
    pub async fn terminate(mut self) -> bool {
        let Some((tx_terminate, rx_terminated)) = self.terminate.take() else {
            return false;
        };
        tx_terminate.send(()).is_ok() && rx_terminated.await.is_ok()
    }
}

pub struct Job {
    pub name: String,
    pub definition: JobDefinition,
    pub config: Arc<Config>,
    pub log_dir: PathBuf,
    /// Current regular and triggered runs keyed by run id
    pub running_processes: RwLock<HashMap<u32, Process>>,
    #[allow(clippy::struct_field_names)]
    pub scheduled_job: Option<RwLock<ScheduledJob>>,
    pub next_attempt: RwLock<Option<DateTime<Utc>>>,
    /// Receives the run id of the next attempt, which a trigger is waiting on
    pub pending_trigger: Mutex<Option<Sender<u32>>>,
    pub retry: Notify,
    pub cancel: CancellationToken,
}

struct JobTick {
    elapsed_runs: Option<ElapsedRuns>,
    next_run: Option<DateTime<Utc>>,
    retry_config: RetryConfig,
}

impl Job {
    /// Return the time that the job is scheduled to run next
    pub async fn next_scheduled_run(&self) -> Option<DateTime<Utc>> {
        match &self.scheduled_job {
            None => None,
            Some(scheduled_job) => scheduled_job.read().await.next_run(),
        }
    }

    /// Tick the scheduler and compute retry config
    async fn tick(&self) -> Result<JobTick> {
        let Some(scheduled_job) = self.scheduled_job.as_ref() else {
            bail!("{}: job is not a scheduled job", self.name);
        };

        // Get the elapsed run since the last tick, if any
        let mut job_guard = scheduled_job.write().await;
        let now = Utc::now();
        let elapsed_runs = job_guard.tick(now);
        let next_run = job_guard.next_run();

        // Retry delay defaults to one sixth of the job's period
        let retry_delay = self.definition.retry.delay.unwrap_or_else(|| {
            job_guard
                .get_current_period(&now.into())
                .unwrap_or_default()
                / 6
        });
        drop(job_guard);

        let retry_config = RetryConfig {
            delay: Some(retry_delay),
            ..self.definition.retry
        };

        Ok(JobTick {
            elapsed_runs,
            next_run,
            retry_config,
        })
    }

    /// Forget any pending retry, failing a trigger that is waiting on it
    pub async fn clear_retry(&self) {
        // Holding the processes lock keeps a trigger from parking between these writes
        let _processes = self.running_processes.write().await;
        *self.next_attempt.write().await = None;
        self.pending_trigger.lock().await.take();
    }

    /// Terminate the running processes and return its pid
    pub async fn terminate(&self) -> Option<u32> {
        let processes = take(&mut *self.running_processes.write().await);
        let mut terminated_pid = None;
        for process in processes.into_values() {
            let pid = process.pid;
            if process.terminate().await {
                terminated_pid = Some(pid);
            }
        }
        terminated_pid
    }
}

pub struct Task {
    pub job: Arc<Job>,
    pub handle: JoinHandle<()>,
    pub trigger_handle: Option<JoinHandle<()>>,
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
        match self.get_job(name) {
            Some(job) => job
                .terminate()
                .await
                .map_or(TerminateResult::NotRunning, |pid| {
                    TerminateResult::Terminated { pid }
                }),
            None => TerminateResult::NotFound,
        }
    }

    /// Trigger a one-off job run if it's not already running, or start a pending retry now
    pub async fn trigger(&mut self, name: &str) -> Result<TriggerResult> {
        let Some(task) = self.jobs.get_mut(name) else {
            return Ok(TriggerResult::NotFound);
        };
        let job = Arc::clone(&task.job);
        let processes_guard = job.running_processes.read().await;
        if let Some(process) = processes_guard.values().next() {
            return Ok(TriggerResult::Running { pid: process.pid });
        }
        let (tx, rx) = channel();
        if job.next_attempt.read().await.is_some() {
            // The retry loop takes tx when it starts the next attempt, which needs the processes lock held here
            *job.pending_trigger.lock().await = Some(tx);
            drop(processes_guard);

            job.retry.notify_one();
        } else {
            drop(processes_guard);

            let db = Arc::clone(&self.db);
            task.trigger_handle = Some(spawn(async move {
                exec_command(&db, &job, &RetryConfig::default(), &Utc::now(), Some(tx)).await;
            }));
        }

        Ok(TriggerResult::Started {
            run_id: rx.await.context("Run was canceled before it started")?,
        })
    }

    /// Terminate a collection of jobs and wait for all of their tasks complete
    async fn terminate_jobs(&self, jobs: HashMap<String, Task>) -> Result<()> {
        if jobs.is_empty() {
            return Ok(());
        }

        // Wait for each of the tasks to complete
        for (name, task) in jobs {
            debug!("{name}: waiting for job to terminate...");
            task.job.cancel.cancel();
            task.job.terminate().await;
            task.handle.abort();

            if let Err(err) = task.handle.await
                && err.is_panic()
            {
                debug!("{name}: failed with error: {err:?}");
            }

            if let Some(trigger_handle) = task.trigger_handle {
                trigger_handle.abort();
                let _ = trigger_handle.await;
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

        if let Some(schedule_str) = &definition.schedule {
            let schedule = Schedule::from_str(schedule_str).with_context(|| {
                format!("Failed to parse schedule expression {schedule_str} in job {name}")
            })?;
            self.schedule(name, definition, schedule, config).await
        } else {
            self.startup(name, definition, config).await
        }
    }

    /// Add a new job to be run on startup
    async fn startup(
        &mut self,
        name: &str,
        definition: JobDefinition,
        config: Arc<Config>,
    ) -> Result<()> {
        debug!("{name}: registering new startup job");

        let job = Arc::new(Job {
            name: name.to_owned(),
            definition,
            config,
            log_dir: self.calculate_log_dir(name),
            running_processes: RwLock::default(),
            scheduled_job: None,
            next_attempt: RwLock::default(),
            pending_trigger: Mutex::default(),
            retry: Notify::new(),
            cancel: CancellationToken::new(),
        });
        let job_copy = Arc::clone(&job);

        self.db
            .initialize_job(
                name.to_owned(),
                JobConfig::from_job(&job),
                Some(&Utc::now()),
            )
            .await?;

        let db = Arc::clone(&self.db);
        let handle = spawn(async move {
            exec_command(&db, &job, &job.definition.retry, &Utc::now(), None).await;
        });
        self.jobs.insert(
            job_copy.name.clone(),
            Task {
                job: job_copy,
                handle,
                trigger_handle: None,
            },
        );

        Ok(())
    }

    /// Add a new job to be run on the given schedule
    async fn schedule(
        &mut self,
        name: &str,
        definition: JobDefinition,
        schedule: Schedule,
        config: Arc<Config>,
    ) -> Result<()> {
        debug!("{name}: registering new scheduled job");

        // Resume the job scheduler from the saved resume time, which is the scheduled time of the last successful (i.e.
        // not retried) run
        let resume_time = self.db.get_resume_time(name.to_owned()).await?;
        let scheduled_job = ScheduledJob::new(schedule, resume_time);
        let next_run = scheduled_job.next_run();
        let job = Arc::new(Job {
            name: name.to_owned(),
            definition,
            config,
            log_dir: self.calculate_log_dir(name),
            running_processes: RwLock::default(),
            scheduled_job: Some(RwLock::new(scheduled_job)),
            next_attempt: RwLock::default(),
            pending_trigger: Mutex::default(),
            retry: Notify::new(),
            cancel: CancellationToken::new(),
        });
        let job_copy = Arc::clone(&job);

        self.db
            .initialize_job(
                name.to_owned(),
                JobConfig::from_job(&job),
                next_run.as_ref(),
            )
            .await?;

        let db = Arc::clone(&self.db);
        let name = name.to_owned();
        let handle = spawn(async move {
            let run = async {
                loop {
                    let JobTick {
                        elapsed_runs,
                        next_run,
                        retry_config,
                    } = job.tick().await?;

                    if let Some(elapsed_runs) = elapsed_runs {
                        let scheduled_time = elapsed_runs.oldest;
                        let late = HumanTime::from(scheduled_time)
                            .to_text_en(Accuracy::Precise, Tense::Present);
                        debug!("{name}: scheduled for {scheduled_time} ({late} late)");

                        if job.terminate().await.is_some() {
                            warn!("{name}: terminating triggered run");
                        }
                        let mut handle = {
                            let db = Arc::clone(&db);
                            let job = Arc::clone(&job);
                            spawn(async move {
                                exec_command(&db, &job, &retry_config, &scheduled_time, None).await;
                            })
                        };
                        if let Some(next_run) = next_run {
                            tokio::select! {
                                result = &mut handle => result?,
                                () = sleep_until(next_run) => {
                                    warn!("{name}: terminating existing run");
                                    job.terminate().await;
                                    handle.abort();
                                    job.clear_retry().await;
                                }
                            }
                        } else {
                            handle.await?;
                        }

                        let resume_time = elapsed_runs.newest;
                        debug!("{name}: updating resume time {resume_time}");
                        db.set_resume_time(name.clone(), &resume_time).await?;
                    }

                    let Some(next_run) = next_run else { break };
                    // Wait until the next run before ticking again
                    sleep_until(next_run).await;
                }

                Ok::<(), anyhow::Error>(())
            };

            if let Err(err) = run.await {
                debug!("{name}: failed with error:\n{err:?}");
            }
        });

        self.jobs.insert(
            job_copy.name.clone(),
            Task {
                job: job_copy,
                handle,
                trigger_handle: None,
            },
        );

        Ok(())
    }

    /// Calculate the log file directory for a job
    fn calculate_log_dir(&self, name: &str) -> PathBuf {
        self.log_dir.join(name)
    }
}
