use super::attempt::Attempt;
use super::runner::Failure;
use super::scheduled_job::ScheduledJob;
use crate::chronfile::{DEFAULT_STARTUP_RETRY_DELAY, Overlap, RetryConfig};
use crate::database::NextRun;
use chrono::{DateTime, Local, TimeDelta, TimeZone, Utc};
use log::{debug, warn};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Initiator {
    /// Started by the schedule, covering every elapsed scheduled time up to `scheduled_at`
    Scheduled {
        scheduled_at: DateTime<Utc>,
    },
    Startup,
    Triggered,
}

/// The attempts of one run, which share a scheduled time and retry config
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Chain {
    pub scheduled_time: DateTime<Utc>,
    pub retry_config: RetryConfig,
    pub initiator: Initiator,
}

impl Chain {
    /// The resume time to save once the chain ends without a retry, if the schedule started it
    pub const fn resume_time(&self) -> Option<DateTime<Utc>> {
        match self.initiator {
            Initiator::Scheduled { scheduled_at } => Some(scheduled_at),
            Initiator::Startup | Initiator::Triggered => None,
        }
    }
}

#[cfg_attr(test, derive(Debug, Eq, PartialEq))]
pub struct ActiveRun<P> {
    pub id: u32,
    pub pid: u32,
    pub process: P,
    pub started_at: DateTime<Utc>,
    pub chain: Chain,
    pub attempt: usize,
}

struct PendingRetry {
    at: DateTime<Utc>,
    chain: Chain,
    attempt: usize,
}

/// How a run's process exited
#[derive(Clone, Copy)]
pub enum Exit {
    Status(Option<i32>),
    /// Waiting for the process failed, so its status is unknown and it is not retried
    WaitFailed,
}

/// A side effect for the job task to carry out, in order
#[cfg_attr(test, derive(Debug, Eq, PartialEq))]
pub enum Action<P> {
    Start {
        chain: Chain,
        attempt: usize,
    },
    /// Kill a run that reached its timeout and record it as timed out
    TimeOut {
        run: ActiveRun<P>,
        next_run: Option<NextRun>,
    },
    /// Kill a run's process group and record the run
    Kill {
        run: ActiveRun<P>,
        next_run: Option<NextRun>,
    },
    /// Record a run that exited on its own
    Complete {
        run_id: u32,
        status_code: Option<i32>,
        next_run: Option<NextRun>,
    },
    RunErrorHandler {
        failure: Failure,
    },
    SaveResumeTime(DateTime<Utc>),
}

#[cfg_attr(test, derive(Debug, Eq, PartialEq))]
pub enum Trigger {
    Running { pid: u32 },
    Start { chain: Chain, attempt: usize },
}

/// How a job's runs are timed out, retried, and overlapped
#[derive(Clone, Copy, Debug, Default)]
pub struct RunPolicy {
    pub timeout: Option<Duration>,
    pub retry: RetryConfig,
    pub overlap: Overlap,
}

/// A job's runtime state and the rules for changing it, without any side effects
/// `P` is the type of a run's process, and `Z` is the time zone of its schedule.
pub struct JobState<P, Z: TimeZone = Local> {
    name: String,
    timeout: Option<Duration>,
    retry_config: RetryConfig,
    overlap: Overlap,
    scheduled_job: Option<ScheduledJob<Z>>,
    run: Option<ActiveRun<P>>,
    retry: Option<PendingRetry>,
}

impl<P, Z: TimeZone> JobState<P, Z> {
    pub const fn new(
        name: String,
        policy: RunPolicy,
        scheduled_job: Option<ScheduledJob<Z>>,
    ) -> Self {
        Self {
            name,
            timeout: policy.timeout,
            retry_config: policy.retry,
            overlap: policy.overlap,
            scheduled_job,
            run: None,
            retry: None,
        }
    }

    pub fn next_tick(&self) -> Option<DateTime<Utc>> {
        self.scheduled_job.as_ref().and_then(ScheduledJob::next_run)
    }

    /// When the active run reaches its timeout, if it has one
    pub fn timeout_at(&self) -> Option<DateTime<Utc>> {
        let timeout = TimeDelta::from_std(self.timeout?).ok()?;
        self.run.as_ref()?.started_at.checked_add_signed(timeout)
    }

    pub fn retry_at(&self) -> Option<DateTime<Utc>> {
        self.retry.as_ref().map(|retry| retry.at)
    }

    /// The sooner of the pending retry and the next tick, since a tick drops the retry
    pub fn next_run(&self) -> Option<NextRun> {
        let tick = self.next_tick().map(|scheduled_at| NextRun {
            scheduled_at,
            retry: false,
        });
        let retry = self.retry_at().map(|scheduled_at| NextRun {
            scheduled_at,
            retry: true,
        });
        // The tick comes first so it wins a tie, as it does in the job task
        [tick, retry]
            .into_iter()
            .flatten()
            .min_by_key(|next| next.scheduled_at)
    }

    pub const fn run_mut(&mut self) -> Option<&mut ActiveRun<P>> {
        self.run.as_mut()
    }

    /// Record that an attempt started
    pub fn started(&mut self, run: ActiveRun<P>) {
        self.run = Some(run);
    }

    /// The job's retry config, with the delay defaulting to one sixth of the schedule's period
    /// or `DEFAULT_STARTUP_RETRY_DELAY` when there is no period
    fn chain_retry_config(&self, now: DateTime<Utc>) -> RetryConfig {
        let delay = self
            .retry_config
            .delay
            .or_else(|| {
                let period = self.scheduled_job.as_ref()?.get_current_period(&now).ok()?;
                Some(period / 6)
            })
            .unwrap_or(DEFAULT_STARTUP_RETRY_DELAY);
        RetryConfig {
            delay: Some(delay),
            ..self.retry_config
        }
    }

    /// Start the first run of a job without a schedule, or tick the schedule
    pub fn on_startup(&mut self, now: DateTime<Utc>) -> Vec<Action<P>> {
        if self.scheduled_job.is_some() {
            return self.on_tick(now);
        }
        let chain = Chain {
            scheduled_time: now,
            retry_config: self.chain_retry_config(now),
            initiator: Initiator::Startup,
        };
        vec![Action::Start { chain, attempt: 0 }]
    }

    /// Record a run that exited on its own and schedule its retry, if any
    pub fn on_exit(&mut self, exit: Exit, now: DateTime<Utc>) -> Vec<Action<P>> {
        let Some(run) = self.run.take() else {
            return Vec::new();
        };
        let (status_code, next_attempt) = match exit {
            Exit::Status(status_code) => {
                let attempt = Attempt {
                    attempt: run.attempt,
                };
                let next_attempt = attempt.next_attempt(status_code, &run.chain.retry_config, now);
                (status_code, next_attempt)
            }
            Exit::WaitFailed => (None, None),
        };

        self.retry = next_attempt.map(|at| PendingRetry {
            at,
            chain: run.chain,
            attempt: run.attempt + 1,
        });
        let mut actions = vec![Action::Complete {
            run_id: run.id,
            status_code,
            next_run: self.next_run(),
        }];
        if let Some(code) = status_code
            && code != 0
        {
            warn!("{}: failed with exit code {code}", self.name);
            actions.push(Action::RunErrorHandler {
                failure: Failure::ExitCode(code),
            });
        }
        if next_attempt.is_none() {
            actions.extend(run.chain.resume_time().map(Action::SaveResumeTime));
        }
        actions
    }

    /// Kill the active run that reached its timeout and schedule its retry, if any
    pub fn on_timeout(&mut self, now: DateTime<Utc>) -> Vec<Action<P>> {
        let Some(run) = self.run.take() else {
            return Vec::new();
        };
        warn!("{}: timed out", self.name);
        let attempt = Attempt {
            attempt: run.attempt,
        };
        let next_attempt = attempt.next_attempt(None, &run.chain.retry_config, now);
        self.retry = next_attempt.map(|at| PendingRetry {
            at,
            chain: run.chain,
            attempt: run.attempt + 1,
        });
        let resume_time = run.chain.resume_time().filter(|_| next_attempt.is_none());
        let mut actions = vec![
            Action::TimeOut {
                run,
                next_run: self.next_run(),
            },
            Action::RunErrorHandler {
                failure: Failure::TimedOut,
            },
        ];
        actions.extend(resume_time.map(Action::SaveResumeTime));
        actions
    }

    /// Tick the schedule and, if a run elapsed, handle any active run according to the overlap mode
    /// A new run always replaces a pending retry
    pub fn on_tick(&mut self, now: DateTime<Utc>) -> Vec<Action<P>> {
        let Some(scheduled_job) = self.scheduled_job.as_mut() else {
            return Vec::new();
        };
        let elapsed_runs = scheduled_job.tick(now);
        let retry_config = self.chain_retry_config(now);
        let Some(elapsed_runs) = elapsed_runs else {
            return Vec::new();
        };
        let chain = Chain {
            scheduled_time: elapsed_runs.oldest,
            retry_config,
            initiator: Initiator::Scheduled {
                scheduled_at: elapsed_runs.newest,
            },
        };

        let name = &self.name;
        if let Some(run) = &mut self.run {
            match self.overlap {
                Overlap::Kill => {}
                Overlap::Skip => {
                    warn!("{name}: skipping run because the previous run is still running");
                    return match &mut run.chain.initiator {
                        // Saving now would be overwritten by the older time when the run ends
                        Initiator::Scheduled { scheduled_at } => {
                            *scheduled_at = elapsed_runs.newest;
                            Vec::new()
                        }
                        Initiator::Startup | Initiator::Triggered => {
                            vec![Action::SaveResumeTime(elapsed_runs.newest)]
                        }
                    };
                }
            }
        }

        let replaced_run = self.run.take();
        let replaced_chain = replaced_run
            .as_ref()
            .map(|run| run.chain)
            .or_else(|| self.retry.take().map(|retry| retry.chain));
        match (replaced_chain.map(|chain| chain.initiator), &replaced_run) {
            (Some(Initiator::Scheduled { .. }), _) => warn!("{name}: killing existing run"),
            (Some(_), Some(_)) => warn!("{name}: killing triggered run"),
            _ => {}
        }
        let scheduled_time = chain.scheduled_time;
        let late = crate::format::duration(&(now - scheduled_time));
        debug!("{name}: scheduled for {scheduled_time} ({late} late)");

        let mut actions = Vec::new();
        if let Some(run) = replaced_run {
            let next_run = self.next_run();
            actions.push(Action::Kill { run, next_run });
        }
        actions.extend(
            replaced_chain
                .and_then(|chain| chain.resume_time())
                .map(Action::SaveResumeTime),
        );
        actions.push(Action::Start { chain, attempt: 0 });
        actions
    }

    /// Report the active run, start a pending retry now, or start a new triggered run
    pub fn on_trigger(&mut self, now: DateTime<Utc>) -> Trigger {
        if let Some(run) = &self.run {
            return Trigger::Running { pid: run.pid };
        }
        if let Some(retry) = self.retry.take() {
            return Trigger::Start {
                chain: retry.chain,
                attempt: retry.attempt,
            };
        }
        let retry_config = if self.next_tick().is_some() {
            RetryConfig::default()
        } else {
            self.chain_retry_config(now)
        };
        let chain = Chain {
            scheduled_time: now,
            retry_config,
            initiator: Initiator::Triggered,
        };
        Trigger::Start { chain, attempt: 0 }
    }

    /// Kill the active run without retrying it, keeping any pending retry
    /// Returns the killed run's pid, or `None` if nothing is running.
    pub fn on_kill(&mut self) -> Option<(u32, Vec<Action<P>>)> {
        let run = self.run.take()?;
        let pid = run.pid;
        let resume_time = run.chain.resume_time();
        let mut actions = vec![Action::Kill {
            run,
            next_run: self.next_run(),
        }];
        actions.extend(resume_time.map(Action::SaveResumeTime));
        Some((pid, actions))
    }

    /// Start a pending retry whose time has come
    pub fn on_retry_due(&mut self) -> Vec<Action<P>> {
        self.retry
            .take()
            .map(|retry| Action::Start {
                chain: retry.chain,
                attempt: retry.attempt,
            })
            .into_iter()
            .collect()
    }

    /// Kill the active run
    /// The resume time is not saved, so a scheduled run killed by shutdown runs again after restart.
    pub fn on_shutdown(&mut self) -> Vec<Action<P>> {
        let next_run = self.next_run();
        self.run
            .take()
            .map(|run| Action::Kill { run, next_run })
            .into_iter()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chronfile::RetryLimit;
    use chrono::TimeZone;
    use cron::Schedule;
    use std::assert_matches;
    use std::str::FromStr;
    use std::time::Duration;

    const RUN_ID: u32 = 1;
    const PID: u32 = 100;

    fn start_time() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
    }

    fn retry(limit: usize) -> RetryConfig {
        RetryConfig {
            limit: RetryLimit::Limited(limit),
            delay: Some(Duration::from_mins(5)),
        }
    }

    fn unscheduled(retry: RetryConfig) -> JobState<()> {
        let policy = RunPolicy {
            retry,
            ..RunPolicy::default()
        };
        JobState::new("job".to_owned(), policy, None)
    }

    /// A job that runs at the start of every minute
    fn every_minute(retry: RetryConfig) -> JobState<()> {
        overlapping(Overlap::Kill, retry)
    }

    fn overlapping(overlap: Overlap, retry: RetryConfig) -> JobState<()> {
        scheduled(RunPolicy {
            timeout: None,
            retry,
            overlap,
        })
    }

    /// A job that runs every minute and times out after 30 seconds
    fn timing_out(retry: RetryConfig) -> JobState<()> {
        scheduled(RunPolicy {
            timeout: Some(Duration::from_secs(30)),
            retry,
            overlap: Overlap::Kill,
        })
    }

    fn scheduled(policy: RunPolicy) -> JobState<()> {
        let schedule = Schedule::from_str("0 * * * * *").unwrap();
        let scheduled_job = ScheduledJob::new(schedule, start_time());
        JobState::new("job".to_owned(), policy, Some(scheduled_job))
    }

    fn minute(minute: i64) -> DateTime<Utc> {
        start_time() + chrono::Duration::minutes(minute)
    }

    /// Treat the last action, which must be a `Start`, as a run that started
    fn start(state: &mut JobState<()>, actions: Vec<Action<()>>) -> Chain {
        let Some(Action::Start { chain, attempt }) = actions.into_iter().last() else {
            panic!("expected the last action to start a run");
        };
        state.started(ActiveRun {
            id: RUN_ID,
            pid: PID,
            process: (),
            started_at: chain.scheduled_time,
            chain,
            attempt,
        });
        chain
    }

    fn scheduled_chain(state: &mut JobState<()>, minute: i64) -> Chain {
        let now = start_time() + chrono::Duration::minutes(minute);
        let actions = state.on_tick(now);
        start(state, actions)
    }

    #[test]
    fn test_startup_starts_unscheduled_job() {
        let mut state = unscheduled(retry(0));

        assert_eq!(
            state.on_startup(start_time()),
            [Action::Start {
                chain: Chain {
                    scheduled_time: start_time(),
                    retry_config: retry(0),
                    initiator: Initiator::Startup,
                },
                attempt: 0,
            }]
        );
    }

    #[test]
    fn test_startup_waits_for_schedule() {
        let mut state = every_minute(retry(0));

        assert_eq!(state.on_startup(start_time()), []);
        assert_eq!(
            state.next_tick(),
            Some(start_time() + chrono::Duration::minutes(1))
        );
    }

    #[test]
    fn test_timeout_counts_from_attempt_start() {
        let mut state = timing_out(retry(0));
        assert_eq!(state.timeout_at(), None);

        let chain = scheduled_chain(&mut state, 1);

        assert_eq!(
            state.timeout_at(),
            Some(chain.scheduled_time + Duration::from_secs(30))
        );
    }

    #[test]
    fn test_no_timeout_without_config() {
        let mut state = every_minute(retry(0));
        scheduled_chain(&mut state, 1);

        assert_eq!(state.timeout_at(), None);
    }

    #[test]
    fn test_timeout_kills_and_schedules_retry() {
        let mut state = timing_out(retry(1));
        scheduled_chain(&mut state, 1);
        let now = minute(1) + Duration::from_secs(30);
        let retry_at = now + Duration::from_mins(5);

        let actions = state.on_timeout(now);

        assert_matches!(
            actions.as_slice(),
            [
                Action::TimeOut { run, next_run: Some(next) },
                Action::RunErrorHandler { failure: Failure::TimedOut },
            ] if run.id == RUN_ID && next.scheduled_at == state.next_tick().unwrap()
        );
        assert_eq!(state.retry_at(), Some(retry_at));
        assert_eq!(state.timeout_at(), None);
    }

    #[test]
    fn test_timeout_without_retry_saves_resume_time() {
        let mut state = timing_out(retry(0));
        scheduled_chain(&mut state, 1);

        let actions = state.on_timeout(minute(1) + Duration::from_secs(30));

        assert_eq!(actions.last(), Some(&Action::SaveResumeTime(minute(1))));
        assert_eq!(state.retry_at(), None);
    }

    #[test]
    fn test_timeout_without_run_does_nothing() {
        let mut state = timing_out(retry(1));

        assert_eq!(state.on_timeout(minute(1)), []);
    }

    #[test]
    fn test_failed_exit_schedules_retry() {
        let mut state = unscheduled(retry(1));
        let actions = state.on_startup(start_time());
        start(&mut state, actions);
        let now = start_time() + chrono::Duration::seconds(10);
        let retry_at = now + Duration::from_mins(5);

        assert_eq!(
            state.on_exit(Exit::Status(Some(2)), now),
            [
                Action::Complete {
                    run_id: RUN_ID,
                    status_code: Some(2),
                    next_run: Some(NextRun {
                        scheduled_at: retry_at,
                        retry: true,
                    }),
                },
                Action::RunErrorHandler {
                    failure: Failure::ExitCode(2)
                },
            ]
        );
        assert_eq!(state.retry_at(), Some(retry_at));
    }

    #[test]
    fn test_exit_next_run_prefers_tick() {
        let mut state = every_minute(retry(1));
        let chain = scheduled_chain(&mut state, 1);

        let actions = state.on_exit(Exit::Status(Some(1)), chain.scheduled_time);

        assert_matches!(
            actions.first(),
            Some(Action::Complete { next_run: Some(next), .. })
                if Some(next.scheduled_at) == state.next_tick() && !next.retry
        );
    }

    #[test]
    fn test_exit_next_run_prefers_retry() {
        let mut state = every_minute(RetryConfig {
            limit: RetryLimit::Limited(1),
            delay: Some(Duration::from_secs(10)),
        });
        let chain = scheduled_chain(&mut state, 1);

        let actions = state.on_exit(Exit::Status(Some(1)), chain.scheduled_time);

        let retry_at = chain.scheduled_time + Duration::from_secs(10);
        assert_eq!(state.retry_at(), Some(retry_at));
        assert_matches!(
            actions.first(),
            Some(Action::Complete { next_run: Some(next), .. })
                if next.scheduled_at == retry_at && next.retry
        );
    }

    #[test]
    fn test_retry_due_starts_next_attempt() {
        let mut state = unscheduled(retry(1));
        let actions = state.on_startup(start_time());
        let chain = start(&mut state, actions);
        state.on_exit(Exit::Status(Some(1)), start_time());

        assert_eq!(state.on_retry_due(), [Action::Start { chain, attempt: 1 }]);
        assert_eq!(state.retry_at(), None);
    }

    #[test]
    fn test_wait_failure_is_not_retried() {
        let mut state = unscheduled(retry(1));
        let actions = state.on_startup(start_time());
        start(&mut state, actions);

        assert_eq!(
            state.on_exit(Exit::WaitFailed, start_time()),
            [Action::Complete {
                run_id: RUN_ID,
                status_code: None,
                next_run: None,
            }]
        );
        assert_eq!(state.retry_at(), None);
    }

    #[test]
    fn test_success_saves_resume_time() {
        let mut state = every_minute(retry(1));
        let chain = scheduled_chain(&mut state, 1);
        let next_tick = start_time() + chrono::Duration::minutes(2);

        assert_eq!(
            state.on_exit(Exit::Status(Some(0)), chain.scheduled_time),
            [
                Action::Complete {
                    run_id: RUN_ID,
                    status_code: Some(0),
                    next_run: Some(NextRun {
                        scheduled_at: next_tick,
                        retry: false,
                    }),
                },
                Action::SaveResumeTime(chain.scheduled_time),
            ]
        );
    }

    #[test]
    fn test_tick_covers_every_missed_run() {
        let mut state = every_minute(retry(0));
        let chain = scheduled_chain(&mut state, 3);

        assert_eq!(
            chain.scheduled_time,
            start_time() + chrono::Duration::minutes(1)
        );
        assert_eq!(
            chain.resume_time(),
            Some(start_time() + chrono::Duration::minutes(3))
        );
    }

    #[test]
    fn test_tick_replaces_active_run() {
        let mut state = every_minute(retry(0));
        let old_chain = scheduled_chain(&mut state, 1);

        let actions = state.on_tick(start_time() + chrono::Duration::minutes(2));

        let [
            Action::Kill { run, .. },
            Action::SaveResumeTime(resume_time),
            Action::Start { chain, attempt: 0 },
        ] = actions.as_slice()
        else {
            panic!("expected kill, save resume time and start, got {actions:?}");
        };
        assert_eq!(run.chain, old_chain);
        assert_eq!(*resume_time, old_chain.scheduled_time);
        assert!(chain.scheduled_time > old_chain.scheduled_time);
    }

    #[test]
    fn test_tick_drops_pending_retry() {
        let mut state = every_minute(retry(1));
        let old_chain = scheduled_chain(&mut state, 1);
        state.on_exit(Exit::Status(Some(1)), old_chain.scheduled_time);

        let actions = state.on_tick(start_time() + chrono::Duration::minutes(2));

        assert_matches!(
            actions.as_slice(),
            [Action::SaveResumeTime(time), Action::Start { attempt: 0, .. }]
                if *time == old_chain.scheduled_time
        );
        assert_eq!(state.retry_at(), None);
    }

    #[test]
    fn test_default_startup_delay() {
        let mut state = unscheduled(RetryConfig {
            limit: RetryLimit::Limited(1),
            delay: None,
        });
        let actions = state.on_startup(start_time());
        let chain = start(&mut state, actions);

        assert_eq!(chain.retry_config.delay, Some(Duration::from_secs(5)));
    }

    #[test]
    fn test_default_scheduled_delay() {
        let mut state = every_minute(RetryConfig {
            limit: RetryLimit::Limited(1),
            delay: None,
        });
        let chain = scheduled_chain(&mut state, 1);

        assert_eq!(chain.retry_config.delay, Some(Duration::from_secs(10)));
    }

    #[test]
    fn test_trigger_while_running_reports_pid() {
        let mut state = unscheduled(retry(0));
        let actions = state.on_startup(start_time());
        start(&mut state, actions);

        assert_eq!(
            state.on_trigger(start_time()),
            Trigger::Running { pid: PID }
        );
    }

    #[test]
    fn test_trigger_starts_pending_retry() {
        let mut state = unscheduled(retry(1));
        let actions = state.on_startup(start_time());
        let chain = start(&mut state, actions);
        state.on_exit(Exit::Status(Some(1)), start_time());

        assert_eq!(
            state.on_trigger(start_time()),
            Trigger::Start { chain, attempt: 1 }
        );
        assert_eq!(state.retry_at(), None);
    }

    #[test]
    fn test_trigger_before_tick_never_retries() {
        let mut state = every_minute(retry(3));

        assert_eq!(
            state.on_trigger(start_time()),
            Trigger::Start {
                chain: Chain {
                    scheduled_time: start_time(),
                    retry_config: RetryConfig::default(),
                    initiator: Initiator::Triggered,
                },
                attempt: 0,
            }
        );
    }

    #[test]
    fn test_kill_saves_resume_time() {
        let mut state = every_minute(retry(0));
        let chain = scheduled_chain(&mut state, 1);

        let Some((pid, actions)) = state.on_kill() else {
            panic!("expected a run to be killed");
        };

        assert_eq!(pid, PID);
        assert_matches!(
            actions.as_slice(),
            [Action::Kill { .. }, Action::SaveResumeTime(time)] if *time == chain.scheduled_time
        );
        assert!(state.on_kill().is_none());
    }

    #[test]
    fn test_shutdown_keeps_resume_time() {
        let mut state = every_minute(retry(0));
        scheduled_chain(&mut state, 1);

        assert_matches!(state.on_shutdown().as_slice(), [Action::Kill { .. }]);
        assert_eq!(state.on_shutdown(), []);
    }

    #[test]
    fn test_tick_replaces_triggered_run() {
        let mut state = every_minute(retry(0));
        let Trigger::Start { chain, attempt } = state.on_trigger(start_time()) else {
            panic!("expected the trigger to start a run");
        };
        start(&mut state, vec![Action::Start { chain, attempt }]);

        let actions = state.on_tick(start_time() + chrono::Duration::minutes(1));

        assert_matches!(
            actions.as_slice(),
            [Action::Kill { .. }, Action::Start { attempt: 0, .. }]
        );
    }

    #[test]
    fn test_retries_stop_at_limit() {
        let mut state = every_minute(retry(2));
        let chain = scheduled_chain(&mut state, 1);
        for attempt in 1..=2 {
            let actions = state.on_exit(Exit::Status(Some(1)), chain.scheduled_time);
            assert!(
                !actions
                    .iter()
                    .any(|action| matches!(action, Action::SaveResumeTime(_)))
            );
            let actions = state.on_retry_due();
            assert_eq!(actions, [Action::Start { chain, attempt }]);
            start(&mut state, actions);
        }

        let actions = state.on_exit(Exit::Status(Some(1)), chain.scheduled_time);

        assert_matches!(
            actions.as_slice(),
            [
                Action::Complete { .. },
                Action::RunErrorHandler { .. },
                Action::SaveResumeTime(time),
            ] if *time == chain.scheduled_time
        );
        assert_eq!(state.retry_at(), None);
    }

    #[test]
    fn test_unscheduled_job_runs_once() {
        let mut state = unscheduled(retry(0));
        let actions = state.on_startup(start_time());
        start(&mut state, actions);

        assert_eq!(
            state.on_exit(Exit::Status(Some(0)), start_time()),
            [Action::Complete {
                run_id: RUN_ID,
                status_code: Some(0),
                next_run: None,
            }]
        );
        assert_eq!(state.next_run(), None);
    }

    fn trigger(state: &mut JobState<()>, now: DateTime<Utc>) -> Chain {
        let Trigger::Start { chain, attempt } = state.on_trigger(now) else {
            panic!("expected the trigger to start a run");
        };
        start(state, vec![Action::Start { chain, attempt }])
    }

    #[test]
    fn test_skip_keeps_active_run() {
        let mut state = overlapping(Overlap::Skip, retry(0));
        scheduled_chain(&mut state, 1);

        assert_eq!(state.on_tick(minute(2)), []);
        assert_eq!(state.on_trigger(minute(2)), Trigger::Running { pid: PID });
    }

    #[test]
    fn test_skip_counts_skipped_tick_as_handled() {
        let mut state = overlapping(Overlap::Skip, retry(0));
        scheduled_chain(&mut state, 1);
        state.on_tick(minute(2));

        let actions = state.on_exit(Exit::Status(Some(0)), minute(2));

        assert_matches!(
            actions.as_slice(),
            [Action::Complete { .. }, Action::SaveResumeTime(time)] if *time == minute(2)
        );
    }

    #[test]
    fn test_skip_during_triggered_run_saves_resume_time() {
        let mut state = overlapping(Overlap::Skip, retry(0));
        trigger(&mut state, start_time());

        assert_eq!(
            state.on_tick(minute(1)),
            [Action::SaveResumeTime(minute(1))]
        );
    }

    #[test]
    fn test_skip_tick_replaces_pending_retry() {
        let mut state = overlapping(Overlap::Skip, retry(1));
        scheduled_chain(&mut state, 1);
        state.on_exit(Exit::Status(Some(1)), minute(1));

        assert_matches!(
            state.on_tick(minute(2)).as_slice(),
            [Action::SaveResumeTime(_), Action::Start { attempt: 0, .. }]
        );
        assert_eq!(state.retry_at(), None);
    }

    /// A job that ran every minute in 2026, resumed after that year ended
    fn ended(retry: RetryConfig) -> JobState<()> {
        let schedule = Schedule::from_str("0 * * * * * 2026").unwrap();
        let resume_at = Utc.with_ymd_and_hms(2027, 1, 2, 0, 0, 0).unwrap();
        let policy = RunPolicy {
            retry,
            ..RunPolicy::default()
        };
        JobState::new(
            "job".to_owned(),
            policy,
            Some(ScheduledJob::new(schedule, resume_at)),
        )
    }

    /// A job that runs only at the start of 2026, so its schedule has no period
    fn once(retry: RetryConfig) -> JobState<()> {
        let schedule = Schedule::from_str("0 0 0 1 1 * 2026").unwrap();
        let resume_at = start_time() - chrono::Duration::days(2);
        let policy = RunPolicy {
            retry,
            ..RunPolicy::default()
        };
        JobState::new(
            "job".to_owned(),
            policy,
            Some(ScheduledJob::new(schedule, resume_at)),
        )
    }

    fn default_delay(limit: usize) -> RetryConfig {
        RetryConfig {
            limit: RetryLimit::Limited(limit),
            delay: None,
        }
    }

    fn triggered_chain(now: DateTime<Utc>, retry_config: RetryConfig) -> Trigger {
        Trigger::Start {
            chain: Chain {
                scheduled_time: now,
                retry_config,
                initiator: Initiator::Triggered,
            },
            attempt: 0,
        }
    }

    #[test]
    fn test_trigger_restarts_exhausted_retries() {
        let mut state = unscheduled(retry(1));
        let actions = state.on_startup(start_time());
        start(&mut state, actions);
        state.on_exit(Exit::Status(Some(1)), start_time());
        let actions = state.on_retry_due();
        start(&mut state, actions);
        state.on_exit(Exit::Status(Some(1)), start_time());
        assert_eq!(state.retry_at(), None);

        assert_eq!(
            state.on_trigger(minute(10)),
            triggered_chain(minute(10), retry(1))
        );
    }

    #[test]
    fn test_trigger_unscheduled_default_delay() {
        let mut state = unscheduled(default_delay(1));
        let actions = state.on_startup(start_time());
        start(&mut state, actions);
        state.on_exit(Exit::Status(Some(0)), start_time());

        assert_eq!(
            state.on_trigger(minute(10)),
            triggered_chain(
                minute(10),
                RetryConfig {
                    limit: RetryLimit::Limited(1),
                    delay: Some(Duration::from_secs(5)),
                }
            )
        );
    }

    #[test]
    fn test_trigger_after_kill_restarts_retries() {
        let mut state = unscheduled(retry(1));
        let actions = state.on_startup(start_time());
        start(&mut state, actions);
        state.on_kill();

        assert_eq!(
            state.on_trigger(minute(1)),
            triggered_chain(minute(1), retry(1))
        );
    }

    #[test]
    fn test_trigger_after_success_restarts_retries() {
        let mut state = unscheduled(retry(2));
        let actions = state.on_startup(start_time());
        start(&mut state, actions);
        state.on_exit(Exit::Status(Some(0)), start_time());

        assert_eq!(
            state.on_trigger(minute(1)),
            triggered_chain(minute(1), retry(2))
        );
    }

    #[test]
    fn test_trigger_ended_schedule_restarts() {
        let mut state = ended(retry(1));
        let now = Utc.with_ymd_and_hms(2027, 1, 3, 0, 0, 0).unwrap();
        assert_eq!(state.next_tick(), None);

        assert_eq!(state.on_trigger(now), triggered_chain(now, retry(1)));
    }

    #[test]
    fn test_trigger_ended_schedule_default_delay() {
        let mut state = once(default_delay(1));
        let only_run = state.next_tick().unwrap();
        let actions = state.on_tick(only_run);
        start(&mut state, actions);
        state.on_exit(Exit::Status(Some(0)), only_run);
        let now = only_run + chrono::Duration::minutes(1);

        assert_eq!(
            state.on_trigger(now),
            triggered_chain(
                now,
                RetryConfig {
                    limit: RetryLimit::Limited(1),
                    delay: Some(Duration::from_secs(5)),
                }
            )
        );
    }

    #[test]
    fn test_trigger_starts_scheduled_retry() {
        let mut state = every_minute(retry(1));
        let chain = scheduled_chain(&mut state, 1);
        state.on_exit(Exit::Status(Some(1)), minute(1));

        assert_eq!(
            state.on_trigger(minute(1)),
            Trigger::Start { chain, attempt: 1 }
        );
        assert_eq!(state.retry_at(), None);
    }

    #[test]
    fn test_tick_without_period_default_delay() {
        let mut state = once(default_delay(1));
        let only_run = state.next_tick().unwrap();

        let actions = state.on_tick(only_run);
        let chain = start(&mut state, actions);

        assert_eq!(state.next_tick(), None);
        assert_eq!(chain.retry_config.delay, Some(Duration::from_secs(5)));
    }
}
