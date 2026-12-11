use super::Job;
use anyhow::Result;
use std::future::Future;
use std::io;

/// The process of one of a job's runs
pub trait Process: Send + Sync + 'static {
    fn pid(&self) -> u32;

    /// Wait for the process to exit and return its exit code, which is `None` if a signal ended it
    /// Must be cancel safe.
    fn wait(&mut self) -> impl Future<Output = io::Result<Option<i32>>> + Send;

    /// Kill the process and wait for it to exit, returning its exit code
    fn kill(&mut self) -> impl Future<Output = Result<Option<i32>>> + Send;
}

/// Why a run failed, for the job's error handler
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Failure {
    ExitCode(i32),
    TimedOut,
}

/// Starts the processes that jobs run
pub trait Runner: Send + Sync + 'static {
    type Process: Process;

    /// Start a run of the job's command
    fn spawn(&self, job: &Job, run_id: u32) -> impl Future<Output = Result<Self::Process>> + Send;

    /// Run the job's error handler, if it has one, after a run fails
    fn run_error_handler(
        &self,
        job: &Job,
        failure: Failure,
    ) -> impl Future<Output = Result<()>> + Send;
}
