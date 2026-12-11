use super::Job;
use super::clock::Clock;
use super::job_state::{Action, ActiveRun, Chain, Exit, JobState, RunPolicy, Trigger};
use super::runner::{Process, Runner};
use super::scheduled_job::ScheduledJob;
use crate::chronfile::RetryLimit;
use crate::database::{HostDatabase, KillResult, NextRun, TriggerResult};
use chrono::{DateTime, Utc};
use log::{debug, info, warn};
use std::future::pending;
use std::io;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot::Sender};
use tokio::task::JoinHandle;

/// A request to a job's task
pub enum Command {
    /// Start a run now, replying once its pid is recorded in the database
    Trigger(Sender<TriggerResult>),
    /// Kill the active run, replying once its completion is recorded in the database
    Kill(Sender<KillResult>),
}

enum Event {
    Exited(io::Result<Option<i32>>),
    TimedOut,
    Command(Command),
    Tick,
    Retry,
    Shutdown,
}

/// An event that a job's task finished handling, reported to tests
#[cfg(test)]
#[derive(Debug, Eq, PartialEq)]
pub enum Handled {
    Startup,
    Exited,
    TimedOut,
    Trigger,
    Kill,
    Tick,
    Retry,
}

/// Runs a job by carrying out the actions that its `JobState` decides on
pub struct JobTask<R: Runner> {
    job: Arc<Job>,
    db: Arc<HostDatabase>,
    clock: Clock,
    runner: Arc<R>,
    state: JobState<R::Process>,
    #[cfg(test)]
    handled: Option<mpsc::UnboundedSender<Handled>>,
}

impl<R: Runner> JobTask<R> {
    /// Spawn the task that runs a job
    /// A job without a schedule runs once immediately. The task runs until the returned sender is dropped, then it
    /// kills and records any active run and exits. It must not be aborted.
    pub fn spawn(
        job: Arc<Job>,
        db: Arc<HostDatabase>,
        scheduled_job: Option<ScheduledJob>,
        clock: Clock,
        runner: Arc<R>,
    ) -> (mpsc::Sender<Command>, JoinHandle<()>) {
        let (tx, rx) = mpsc::channel(16);
        let task = Self::new(job, db, scheduled_job, clock, runner);
        (tx, tokio::spawn(task.run(rx)))
    }

    /// Spawn the task like `spawn`, also returning a receiver that gets each event once the task has handled it
    #[cfg(test)]
    pub fn spawn_observed(
        job: Arc<Job>,
        db: Arc<HostDatabase>,
        scheduled_job: Option<ScheduledJob>,
        clock: Clock,
        runner: Arc<R>,
    ) -> (
        mpsc::Sender<Command>,
        JoinHandle<()>,
        mpsc::UnboundedReceiver<Handled>,
    ) {
        let (tx, rx) = mpsc::channel(16);
        let (handled_tx, handled_rx) = mpsc::unbounded_channel();
        let mut task = Self::new(job, db, scheduled_job, clock, runner);
        task.handled = Some(handled_tx);
        (tx, tokio::spawn(task.run(rx)), handled_rx)
    }

    fn new(
        job: Arc<Job>,
        db: Arc<HostDatabase>,
        scheduled_job: Option<ScheduledJob>,
        clock: Clock,
        runner: Arc<R>,
    ) -> Self {
        let state = JobState::new(
            job.name.clone(),
            RunPolicy {
                timeout: job.definition.timeout,
                retry: job.definition.retry,
                overlap: job.definition.overlap,
            },
            scheduled_job,
        );
        Self {
            job,
            db,
            clock,
            runner,
            state,
            #[cfg(test)]
            handled: None,
        }
    }

    #[cfg(test)]
    fn report(&self, handled: Handled) {
        if let Some(tx) = &self.handled {
            let _ = tx.send(handled);
        }
    }

    async fn run(mut self, mut inbox: mpsc::Receiver<Command>) {
        let actions = self.state.on_startup(self.clock.now());
        self.apply(actions).await;
        #[cfg(test)]
        self.report(Handled::Startup);

        loop {
            let next_tick = self.state.next_tick();
            let timeout_at = self.state.timeout_at();
            let retry_at = self.state.retry_at();
            // Every branch must be cancel safe, so all state changes wait until after the select
            let event = tokio::select! {
                biased;
                status = wait_run(self.state.run_mut()) => Event::Exited(status),
                () = sleep_opt(&self.clock, timeout_at) => Event::TimedOut,
                command = inbox.recv() => command.map_or(Event::Shutdown, Event::Command),
                () = sleep_opt(&self.clock, next_tick) => Event::Tick,
                () = sleep_opt(&self.clock, retry_at) => Event::Retry,
            };

            let now = self.clock.now();
            match event {
                Event::Exited(status) => {
                    let exit = match status {
                        Ok(status_code) => Exit::Status(status_code),
                        Err(err) => {
                            self.log_error(
                                &anyhow::Error::from(err).context("Failed to wait for process"),
                            );
                            Exit::WaitFailed
                        }
                    };
                    let actions = self.state.on_exit(exit, now);
                    self.apply(actions).await;
                    #[cfg(test)]
                    self.report(Handled::Exited);
                }
                Event::TimedOut => {
                    let actions = self.state.on_timeout(now);
                    self.apply(actions).await;
                    #[cfg(test)]
                    self.report(Handled::TimedOut);
                }
                Event::Command(Command::Trigger(reply)) => {
                    // A requester that is gone, such as an IPC connection closed by teardown, gets no run
                    if !reply.is_closed() {
                        let result = match self.state.on_trigger(now) {
                            Trigger::Running { pid } => Some(TriggerResult::Running { pid }),
                            Trigger::Start { chain, attempt } => self
                                .start(chain, attempt)
                                .await
                                .map(|run_id| TriggerResult::Started { run_id }),
                        };
                        // Dropping the reply tells the caller that the run failed to start
                        if let Some(result) = result {
                            let _ = reply.send(result);
                        }
                    }
                    #[cfg(test)]
                    self.report(Handled::Trigger);
                }
                Event::Command(Command::Kill(reply)) => {
                    let result = match self.state.on_kill() {
                        Some((pid, actions)) => {
                            self.apply(actions).await;
                            KillResult::Killed { pid }
                        }
                        None => KillResult::NotRunning,
                    };
                    let _ = reply.send(result);
                    #[cfg(test)]
                    self.report(Handled::Kill);
                }
                Event::Tick => {
                    let actions = self.state.on_tick(now);
                    self.apply(actions).await;
                    #[cfg(test)]
                    self.report(Handled::Tick);
                }
                Event::Retry => {
                    let actions = self.state.on_retry_due();
                    self.apply(actions).await;
                    #[cfg(test)]
                    self.report(Handled::Retry);
                }
                Event::Shutdown => {
                    let actions = self.state.on_shutdown();
                    self.apply(actions).await;
                    return;
                }
            }
        }
    }

    async fn apply(&mut self, actions: Vec<Action<R::Process>>) {
        for action in actions {
            match action {
                Action::Start { chain, attempt } => {
                    self.start(chain, attempt).await;
                }
                Action::TimeOut { run, next_run } => self.kill(run, next_run, true).await,
                Action::Kill { run, next_run } => self.kill(run, next_run, false).await,
                Action::Complete {
                    run_id,
                    status_code,
                    next_run,
                } => self.complete(run_id, status_code, false, next_run).await,
                Action::RunErrorHandler { failure } => {
                    let job = Arc::clone(&self.job);
                    let runner = Arc::clone(&self.runner);
                    tokio::spawn(async move {
                        if let Err(err) = runner.run_error_handler(&job, failure).await {
                            warn!("Failed to run error handler: {err}");
                        }
                    });
                }
                Action::SaveResumeTime(resume_time) => self.save_resume_time(resume_time).await,
            }
        }
    }

    /// Start an attempt and return its run id, or end the chain if it fails to start
    async fn start(&mut self, chain: Chain, attempt: usize) -> Option<u32> {
        let job = &self.job;
        let name = &job.name;
        if attempt > 0 {
            let num_attempts = match chain.retry_config.limit {
                RetryLimit::Unlimited => "unlimited".to_owned(),
                RetryLimit::Limited(limit) => limit.to_string(),
            };
            debug!("{name}: retry attempt {attempt} of {num_attempts}");
        }
        info!(
            "{name}: running \"{}\" with shell \"{}\"{}",
            job.definition.command,
            job.shell(),
            job.definition
                .working_dir
                .as_ref()
                .map_or_default(|dir| format!(" in directory \"{}\"", dir.to_string_lossy()))
        );

        let run_id = match self
            .db
            .insert_run(
                name.clone(),
                chain.scheduled_time.naive_utc(),
                attempt,
                chain.retry_config.limit,
            )
            .await
        {
            Ok(run_id) => run_id,
            Err(err) => {
                self.log_error(&err);
                self.end_failed_chain(chain).await;
                return None;
            }
        };

        let result = async {
            let process = self.runner.spawn(job, run_id).await?;
            self.db.set_run_pid(run_id, process.pid()).await?;
            Ok::<_, anyhow::Error>(process)
        }
        .await;
        match result {
            Ok(process) => {
                self.state.started(ActiveRun {
                    id: run_id,
                    pid: process.pid(),
                    process,
                    started_at: self.clock.now(),
                    chain,
                    attempt,
                });
                Some(run_id)
            }
            Err(err) => {
                self.log_error(&err);
                self.complete(run_id, None, false, self.state.next_run())
                    .await;
                self.end_failed_chain(chain).await;
                None
            }
        }
    }

    /// Save the resume time of a chain whose attempt failed to start
    async fn end_failed_chain(&self, chain: Chain) {
        if let Some(resume_time) = chain.resume_time() {
            self.save_resume_time(resume_time).await;
        }
    }

    /// Kill a run's process group and record it, marking whether it reached its timeout
    async fn kill(
        &self,
        mut run: ActiveRun<R::Process>,
        next_run: Option<NextRun>,
        timed_out: bool,
    ) {
        info!(
            "{}: killing running process \"{}\"",
            self.job.name, self.job.definition.command
        );
        let status_code = match run.process.kill().await {
            Ok(status_code) => status_code,
            Err(err) => {
                self.log_error(&err.context(format!(
                    "Failed to kill command {}",
                    self.job.definition.command
                )));
                None
            }
        };
        self.complete(run.id, status_code, timed_out, next_run)
            .await;
    }

    async fn complete(
        &self,
        run_id: u32,
        status_code: Option<i32>,
        timed_out: bool,
        next_run: Option<NextRun>,
    ) {
        if let Err(err) = self
            .db
            .complete_run(
                self.job.name.clone(),
                run_id,
                status_code,
                timed_out,
                next_run,
            )
            .await
        {
            self.log_error(&err);
        }
    }

    async fn save_resume_time(&self, resume_time: DateTime<Utc>) {
        debug!("{}: updating resume time {resume_time}", self.job.name);
        if let Err(err) = self
            .db
            .set_resume_time(self.job.name.clone(), &resume_time)
            .await
        {
            self.log_error(&err);
        }
    }

    fn log_error(&self, err: &anyhow::Error) {
        debug!("{}: failed with error:\n{err:?}", self.job.name);
    }
}

/// Wait for the active run's process to exit, or forever if there is none
async fn wait_run<P: Process>(run: Option<&mut ActiveRun<P>>) -> io::Result<Option<i32>> {
    match run {
        Some(run) => run.process.wait().await,
        None => pending().await,
    }
}

/// Sleep until a timestamp, or forever if there is none
async fn sleep_opt(clock: &Clock, timestamp: Option<DateTime<Utc>>) {
    match timestamp {
        Some(timestamp) => clock.sleep_until(timestamp).await,
        None => pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::Handled::{Exited, Retry, Startup, Tick, TimedOut};
    use super::*;
    use crate::chron_service::runner::Failure;
    use crate::chronfile::{Config, JobDefinition, Overlap, RetryConfig};
    use crate::database::{Run, RunStatus};
    use anyhow::{Result, anyhow};
    use chrono::TimeZone;
    use cron::Schedule;
    use std::assert_matches;
    use std::collections::HashMap;
    use std::future::{Future, ready};
    use std::str::FromStr;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::time::Duration;
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    const NAME: &str = "job";
    const TIMEOUT: Duration = Duration::from_secs(5);

    fn start_time() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
    }

    /// Lets a test end a fake process
    struct FakeControl {
        pid: u32,
        exit: oneshot::Sender<Option<i32>>,
    }

    impl FakeControl {
        fn exit(self, code: i32) {
            let _ = self.exit.send(Some(code));
        }
    }

    /// How fake processes respond to kill
    #[derive(Default)]
    struct FakeKills {
        fail: AtomicBool,
        code: Mutex<Option<i32>>,
    }

    /// A process that exits when its `FakeControl` says so, and fails to wait if the control is dropped
    struct FakeProcess {
        pid: u32,
        exit: oneshot::Receiver<Option<i32>>,
        kills: Arc<FakeKills>,
    }

    impl Process for FakeProcess {
        fn pid(&self) -> u32 {
            self.pid
        }

        async fn wait(&mut self) -> io::Result<Option<i32>> {
            (&mut self.exit)
                .await
                .map_err(|_| io::Error::other("fake process control dropped"))
        }

        fn kill(&mut self) -> impl Future<Output = Result<Option<i32>>> + Send {
            if self.kills.fail.load(Ordering::SeqCst) {
                return ready(Err(anyhow!("fake kill failure")));
            }
            ready(Ok(*self.kills.code.lock().unwrap()))
        }
    }

    struct FakeRunner {
        next_pid: AtomicU32,
        fail_spawns: AtomicBool,
        kills: Arc<FakeKills>,
        spawned: mpsc::UnboundedSender<FakeControl>,
        error_handlers: mpsc::UnboundedSender<Failure>,
    }

    impl Runner for FakeRunner {
        type Process = FakeProcess;

        fn spawn(
            &self,
            _job: &Job,
            _run_id: u32,
        ) -> impl Future<Output = Result<FakeProcess>> + Send {
            if self.fail_spawns.load(Ordering::SeqCst) {
                return ready(Err(anyhow!("fake spawn failure")));
            }
            let pid = self.next_pid.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = oneshot::channel();
            let _ = self.spawned.send(FakeControl { pid, exit: tx });
            ready(Ok(FakeProcess {
                pid,
                exit: rx,
                kills: Arc::clone(&self.kills),
            }))
        }

        fn run_error_handler(
            &self,
            _job: &Job,
            failure: Failure,
        ) -> impl Future<Output = Result<()>> + Send {
            let _ = self.error_handlers.send(failure);
            ready(Ok(()))
        }
    }

    struct Harness {
        db: Arc<HostDatabase>,
        clock: Clock,
        runner: Arc<FakeRunner>,
        inbox: mpsc::Sender<Command>,
        handle: JoinHandle<()>,
        handled: mpsc::UnboundedReceiver<Handled>,
        spawned: mpsc::UnboundedReceiver<FakeControl>,
        error_handlers: mpsc::UnboundedReceiver<Failure>,
    }

    impl Harness {
        async fn spawn(schedule: Option<&str>, retry: RetryConfig) -> Self {
            let policy = RunPolicy {
                retry,
                ..RunPolicy::default()
            };
            Self::spawn_resuming(schedule, policy, start_time()).await
        }

        async fn spawn_overlapping(schedule: &str, overlap: Overlap) -> Self {
            let policy = RunPolicy {
                overlap,
                ..RunPolicy::default()
            };
            Self::spawn_resuming(Some(schedule), policy, start_time()).await
        }

        async fn spawn_timing_out(timeout: Duration, retry: RetryConfig) -> Self {
            let policy = RunPolicy {
                timeout: Some(timeout),
                retry,
                overlap: Overlap::Kill,
            };
            Self::spawn_resuming(None, policy, start_time()).await
        }

        async fn spawn_resuming(
            schedule: Option<&str>,
            policy: RunPolicy,
            resume_at: DateTime<Utc>,
        ) -> Self {
            let schedule = schedule.map(|schedule| Schedule::from_str(schedule).unwrap());
            let db = Arc::new(HostDatabase::open_in_memory().await.unwrap());
            db.create_jobs(vec![NAME.to_owned()]).await.unwrap();
            db.set_resume_time(NAME.to_owned(), &resume_at)
                .await
                .unwrap();
            let job = Arc::new(Job {
                name: NAME.to_owned(),
                definition: JobDefinition {
                    schedule: schedule.clone(),
                    command: "fake".to_owned(),
                    working_dir: None,
                    shell: None,
                    timeout: policy.timeout,
                    retry: policy.retry,
                    overlap: policy.overlap,
                    env: HashMap::new(),
                },
                config: Arc::new(Config {
                    shell: "sh".to_owned(),
                    on_error: None,
                }),
                log_dir: std::env::temp_dir(),
            });
            let scheduled_job = schedule.map(|schedule| ScheduledJob::new(schedule, resume_at));
            let clock = Clock::manual(start_time());
            let (spawned_tx, spawned) = mpsc::unbounded_channel();
            let (error_handlers_tx, error_handlers) = mpsc::unbounded_channel();
            let runner = Arc::new(FakeRunner {
                next_pid: AtomicU32::new(100),
                fail_spawns: AtomicBool::new(false),
                kills: Arc::default(),
                spawned: spawned_tx,
                error_handlers: error_handlers_tx,
            });
            let (inbox, handle, handled) = JobTask::spawn_observed(
                job,
                Arc::clone(&db),
                scheduled_job,
                clock.clone(),
                Arc::clone(&runner),
            );
            Self {
                db,
                clock,
                runner,
                inbox,
                handle,
                handled,
                spawned,
                error_handlers,
            }
        }

        /// Wait for the task to handle exactly these events, in order
        async fn expect(&mut self, expected: &[Handled]) {
            for expected in expected {
                let handled = timeout(TIMEOUT, self.handled.recv())
                    .await
                    .expect("timed out waiting for an event")
                    .unwrap();
                assert_eq!(&handled, expected);
            }
        }

        /// Take the process that the last handled event spawned
        fn spawned(&mut self) -> FakeControl {
            self.spawned
                .try_recv()
                .expect("expected a process to be spawned")
        }

        fn assert_nothing_spawned(&mut self) {
            assert!(self.spawned.try_recv().is_err(), "expected no process");
        }

        /// Assert that the task has no event left to handle and nothing running
        async fn assert_idle(&mut self) {
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            // Kill also waits out any event the task is still handling, which `expect` would see first
            assert_matches!(self.kill().await, KillResult::NotRunning);
            self.assert_nothing_spawned();
        }

        async fn runs(&self) -> Vec<Run> {
            self.db.get_all_runs(NAME.to_owned()).await.unwrap()
        }

        async fn send_trigger(&mut self) -> Option<TriggerResult> {
            let (tx, rx) = oneshot::channel();
            self.inbox.send(Command::Trigger(tx)).await.unwrap();
            let result = rx.await.ok();
            self.expect(&[Handled::Trigger]).await;
            result
        }

        async fn trigger(&mut self) -> TriggerResult {
            self.send_trigger()
                .await
                .expect("expected the trigger to get a reply")
        }

        async fn kill(&mut self) -> KillResult {
            let (tx, rx) = oneshot::channel();
            self.inbox.send(Command::Kill(tx)).await.unwrap();
            let result = rx.await.unwrap();
            self.expect(&[Handled::Kill]).await;
            result
        }

        async fn shutdown(self) -> Vec<Run> {
            self.shutdown_with_resume_time().await.0
        }

        async fn shutdown_with_resume_time(self) -> (Vec<Run>, DateTime<Utc>) {
            drop(self.inbox);
            timeout(TIMEOUT, self.handle).await.unwrap().unwrap();
            let runs = self.db.get_all_runs(NAME.to_owned()).await.unwrap();
            let resume_time = self.db.get_resume_time(NAME.to_owned()).await.unwrap();
            (runs, resume_time)
        }
    }

    fn states(runs: &[Run]) -> Vec<&str> {
        runs.iter()
            .map(|run| match run.status {
                RunStatus::Running { .. } => "running",
                RunStatus::Completed { .. } | RunStatus::TimedOut { .. } | RunStatus::Killed => {
                    "completed"
                }
            })
            .collect()
    }

    fn no_retry() -> RetryConfig {
        RetryConfig::default()
    }

    fn one_retry(delay: Duration) -> RetryConfig {
        RetryConfig {
            limit: RetryLimit::Limited(1),
            delay: Some(delay),
        }
    }

    #[tokio::test]
    async fn test_exit_runs_error_handler() {
        let mut harness = Harness::spawn(None, no_retry()).await;
        harness.expect(&[Startup]).await;

        harness.spawned().exit(3);
        harness.expect(&[Exited]).await;

        let runs = harness.runs().await;
        assert_eq!(states(&runs), ["completed"]);
        assert_matches!(runs[0].status, RunStatus::Completed { status_code: 3, .. });
        let exit_code = timeout(TIMEOUT, harness.error_handlers.recv()).await;
        assert_eq!(exit_code.unwrap(), Some(Failure::ExitCode(3)));

        harness.shutdown().await;
    }

    #[tokio::test]
    async fn test_timeout_kills_and_records_run() {
        let mut harness = Harness::spawn_timing_out(Duration::from_secs(30), no_retry()).await;
        harness.expect(&[Startup]).await;
        let _process = harness.spawned();

        harness.clock.advance(Duration::from_secs(30));
        harness.expect(&[TimedOut]).await;

        let runs = harness.runs().await;
        assert_matches!(runs[0].status, RunStatus::TimedOut { .. });
        let failure = timeout(TIMEOUT, harness.error_handlers.recv()).await;
        assert_eq!(failure.unwrap(), Some(Failure::TimedOut));
        harness.assert_idle().await;
        harness.shutdown().await;
    }

    #[tokio::test]
    async fn test_timeout_restarts_for_each_retry() {
        let mut harness =
            Harness::spawn_timing_out(Duration::from_secs(30), one_retry(Duration::from_mins(1)))
                .await;
        harness.expect(&[Startup]).await;
        let _first = harness.spawned();
        harness.clock.advance(Duration::from_secs(30));
        harness.expect(&[TimedOut]).await;
        harness.clock.advance(Duration::from_mins(1));
        harness.expect(&[Retry]).await;
        let second = harness.spawned();

        harness.clock.advance(Duration::from_secs(29));
        second.exit(0);
        harness.expect(&[Exited]).await;

        let runs = harness.runs().await;
        assert_matches!(runs[0].status, RunStatus::TimedOut { .. });
        assert_matches!(runs[1].status, RunStatus::Completed { status_code: 0, .. });
        assert_eq!(runs[1].attempt, 1);
        harness.shutdown().await;
    }

    #[tokio::test]
    async fn test_exit_beats_simultaneous_timeout() {
        let mut harness = Harness::spawn_timing_out(Duration::from_secs(30), no_retry()).await;
        harness.expect(&[Startup]).await;

        harness.spawned().exit(1);
        harness.clock.advance(Duration::from_secs(30));
        harness.expect(&[Exited]).await;

        let runs = harness.runs().await;
        assert_matches!(runs[0].status, RunStatus::Completed { status_code: 1, .. });
        harness.assert_idle().await;
        harness.shutdown().await;
    }

    #[tokio::test]
    async fn test_retry_starts_after_delay() {
        let mut harness = Harness::spawn(None, one_retry(Duration::from_mins(10))).await;
        harness.expect(&[Startup]).await;
        harness.spawned().exit(1);
        harness.expect(&[Exited]).await;

        harness.clock.advance(Duration::from_mins(10));
        harness.expect(&[Retry]).await;
        harness.spawned().exit(1);
        harness.expect(&[Exited]).await;

        let runs = harness.runs().await;
        assert_eq!(states(&runs), ["completed", "completed"]);
        assert_eq!(runs[1].attempt, 1);
        assert_eq!(runs[1].scheduled_at, runs[0].scheduled_at);

        harness.shutdown().await;
    }

    #[tokio::test]
    async fn test_wait_failure_is_not_retried() {
        let mut harness = Harness::spawn(None, one_retry(Duration::from_mins(10))).await;
        harness.expect(&[Startup]).await;

        drop(harness.spawned());
        harness.expect(&[Exited]).await;

        // A pending retry would make the trigger start attempt 1
        let TriggerResult::Started { run_id } = harness.trigger().await else {
            panic!("expected a run to start");
        };
        let runs = harness.runs().await;
        assert_eq!(runs[0].status, RunStatus::Killed);
        assert_eq!(runs[1].id, run_id);
        assert_eq!(runs[1].attempt, 0);

        harness.shutdown().await;
    }

    #[tokio::test]
    async fn test_spawn_failure_drops_trigger_reply() {
        let mut harness = Harness::spawn(None, no_retry()).await;
        harness.expect(&[Startup]).await;
        harness.spawned().exit(0);
        harness.expect(&[Exited]).await;
        harness.runner.fail_spawns.store(true, Ordering::SeqCst);

        assert!(harness.send_trigger().await.is_none());

        harness.assert_nothing_spawned();
        let runs = harness.shutdown().await;
        assert_eq!(states(&runs), ["completed", "completed"]);
    }

    #[tokio::test]
    async fn test_trigger_while_running() {
        let mut harness = Harness::spawn(None, no_retry()).await;
        harness.expect(&[Startup]).await;
        let process = harness.spawned();

        assert_matches!(
            harness.trigger().await,
            TriggerResult::Running { pid } if pid == process.pid
        );
        harness.assert_nothing_spawned();

        harness.shutdown().await;
    }

    #[tokio::test]
    async fn test_kill_records_run_before_replying() {
        let mut harness = Harness::spawn(None, no_retry()).await;
        harness.expect(&[Startup]).await;
        let process = harness.spawned();

        assert_matches!(
            harness.kill().await,
            KillResult::Killed { pid } if pid == process.pid
        );
        let runs = harness.runs().await;
        assert_eq!(states(&runs), ["completed"]);
        assert_eq!(runs[0].status, RunStatus::Killed);

        assert_matches!(harness.kill().await, KillResult::NotRunning);

        harness.shutdown().await;
    }

    #[tokio::test]
    async fn test_trigger_without_requester() {
        let mut harness = Harness::spawn(None, no_retry()).await;
        harness.expect(&[Startup]).await;
        harness.spawned().exit(0);
        harness.expect(&[Exited]).await;

        let (tx, rx) = oneshot::channel();
        drop(rx);
        harness.inbox.send(Command::Trigger(tx)).await.unwrap();
        harness.expect(&[Handled::Trigger]).await;

        harness.assert_nothing_spawned();
        let runs = harness.shutdown().await;
        assert_eq!(states(&runs), ["completed"]);
    }

    #[tokio::test]
    async fn test_trigger_replies_once_running() {
        let mut harness = Harness::spawn(None, no_retry()).await;
        harness.expect(&[Startup]).await;
        let _first = harness.spawned();
        harness.kill().await;

        let TriggerResult::Started { run_id } = harness.trigger().await else {
            panic!("expected a run to start");
        };
        let process = harness.spawned();
        let runs = harness.runs().await;
        let run = runs.iter().find(|run| run.id == run_id).unwrap();
        assert_eq!(run.status, RunStatus::Running { pid: process.pid });

        harness.shutdown().await;
    }

    const HOURLY: Option<&str> = Some("0 0 * * * *");

    #[tokio::test]
    async fn test_kill_failure_records_run() {
        let mut harness = Harness::spawn(None, no_retry()).await;
        harness.expect(&[Startup]).await;
        let process = harness.spawned();
        harness.runner.kills.fail.store(true, Ordering::SeqCst);

        assert_matches!(
            harness.kill().await,
            KillResult::Killed { pid } if pid == process.pid
        );

        let runs = harness.runs().await;
        assert_eq!(states(&runs), ["completed"]);
        assert_eq!(runs[0].status, RunStatus::Killed);
        assert_matches!(harness.trigger().await, TriggerResult::Started { .. });
        harness.shutdown().await;
    }

    #[tokio::test]
    async fn test_kill_records_exit_code() {
        let mut harness = Harness::spawn(None, no_retry()).await;
        harness.expect(&[Startup]).await;
        let _process = harness.spawned();
        *harness.runner.kills.code.lock().unwrap() = Some(0);

        harness.kill().await;

        let runs = harness.shutdown().await;
        assert_matches!(runs[0].status, RunStatus::Completed { status_code: 0, .. });
    }

    #[tokio::test]
    async fn test_exit_beats_simultaneous_tick() {
        let mut harness = Harness::spawn(Some("* * * * * *"), no_retry()).await;
        harness.expect(&[Startup]).await;
        harness.clock.advance(Duration::from_secs(1));
        harness.expect(&[Tick]).await;

        harness.spawned().exit(0);
        harness.clock.advance(Duration::from_secs(1));
        harness.expect(&[Exited, Tick]).await;

        let _second = harness.spawned();
        let runs = harness.runs().await;
        assert_eq!(states(&runs), ["completed", "running"]);
        assert_matches!(runs[0].status, RunStatus::Completed { status_code: 0, .. });
        harness.shutdown().await;
    }

    #[tokio::test]
    async fn test_spawn_failure_is_not_retried() {
        let mut harness = Harness::spawn(HOURLY, one_retry(Duration::from_mins(1))).await;
        harness.expect(&[Startup]).await;
        harness.runner.fail_spawns.store(true, Ordering::SeqCst);

        harness.clock.advance(Duration::from_hours(1));
        harness.expect(&[Tick]).await;
        harness.clock.advance(Duration::from_mins(1));
        harness.assert_idle().await;

        let (runs, resume_time) = harness.shutdown_with_resume_time().await;
        assert_eq!(states(&runs), ["completed"]);
        assert_eq!(runs[0].status, RunStatus::Killed);
        assert_eq!(resume_time, start_time() + Duration::from_hours(1));
    }

    #[tokio::test]
    async fn test_skip_lets_active_run_finish() {
        let mut harness = Harness::spawn_overlapping("0 0 * * * *", Overlap::Skip).await;
        harness.expect(&[Startup]).await;
        harness.clock.advance(Duration::from_hours(1));
        harness.expect(&[Tick]).await;
        let process = harness.spawned();

        harness.clock.advance(Duration::from_hours(1));
        harness.expect(&[Tick]).await;
        harness.assert_nothing_spawned();
        process.exit(0);
        harness.expect(&[Exited]).await;

        let (runs, resume_time) = harness.shutdown_with_resume_time().await;
        assert_eq!(states(&runs), ["completed"]);
        assert_matches!(runs[0].status, RunStatus::Completed { status_code: 0, .. });
        assert_eq!(resume_time, start_time() + Duration::from_hours(2));
    }
}
