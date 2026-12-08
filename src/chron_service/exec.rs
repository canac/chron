use super::attempt::Attempt;
use super::sleep::sleep_until;
use super::{Job, RetryConfig};
use crate::chron_service::Process;
use crate::chronfile::RetryLimit;
use crate::database::HostDatabase;
use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use log::{debug, info, warn};
#[cfg(unix)]
use nix::sys::signal::{Signal, killpg};
#[cfg(unix)]
use nix::unistd::Pid;
#[cfg(unix)]
use std::collections::BTreeSet;
use std::process::Stdio;
use std::sync::Arc;
#[cfg(unix)]
use std::sync::{Mutex, MutexGuard, PoisonError};
use tokio::fs::{OpenOptions, create_dir_all};
use tokio::process::{Child, Command};
use tokio::sync::oneshot::{Sender, channel};

/// Handle job failure by running the job's `error_command` script if configured
async fn run_error_handler(job: &Arc<Job>, exit_code: i32) -> Result<()> {
    let Some(on_error_script) = &job.config.on_error else {
        return Ok(());
    };
    let mut command = Command::new(&job.config.shell);
    command
        .args(["-c", on_error_script])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("CHRON_JOB", &job.name)
        .env("CHRON_COMMAND", &job.definition.command)
        .env("CHRON_EXIT_CODE", exit_code.to_string());
    if let Some(working_dir) = &job.definition.working_dir {
        command.current_dir(working_dir);
    }
    command.spawn()?.wait().await?;
    Ok(())
}

/// Process groups that have not been reaped, so that a forced exit can kill them
#[cfg(unix)]
static LIVE_GROUPS: Mutex<BTreeSet<i32>> = Mutex::new(BTreeSet::new());

#[cfg(unix)]
fn live_groups() -> MutexGuard<'static, BTreeSet<i32>> {
    LIVE_GROUPS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Kill the process group of every job that has not been reaped
/// For exits that skip normal cleanup, because jobs do not share chron's process group.
#[cfg(unix)]
pub fn kill_all_groups() {
    for pgid in live_groups().iter() {
        let _ = killpg(Pid::from_raw(*pgid), Signal::SIGKILL);
    }
}

/// Kills a process group when dropped, unless disarmed
#[cfg(unix)]
struct GroupGuard(Option<Pid>);

#[cfg(unix)]
impl GroupGuard {
    fn new(pgid: Pid) -> Self {
        live_groups().insert(pgid.as_raw());
        Self(Some(pgid))
    }

    /// Must be called once the group leader is reaped, because its pgid can then be reused
    fn disarm(&mut self) {
        if let Some(pgid) = self.0.take() {
            live_groups().remove(&pgid.as_raw());
        }
    }
}

#[cfg(unix)]
impl Drop for GroupGuard {
    fn drop(&mut self) {
        if let Some(pgid) = self.0.take() {
            let _ = killpg(pgid, Signal::SIGKILL);
            live_groups().remove(&pgid.as_raw());
        }
    }
}

/// Kill a job's process along with its process group, and wait for it to exit
async fn kill_process(process: &mut Child, pid: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use nix::errno::Errno;

        // ESRCH means the group already exited, and macOS gives EPERM when only an unreaped leader remains
        match killpg(Pid::from_raw(i32::try_from(pid)?), Signal::SIGKILL) {
            Ok(()) | Err(Errno::ESRCH | Errno::EPERM) => {}
            Err(err) => return Err(err.into()),
        }
        process.wait().await?;
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        match process.kill().await {
            Ok(()) => {}
            // InvalidInput means the process already exited
            Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

/// Execute the specified command without retries
/// Return its next attempt time, if any
#[allow(clippy::too_many_lines)]
async fn exec_command_once(
    db: &Arc<HostDatabase>,
    job: &Arc<Job>,
    retry_config: &RetryConfig,
    attempt: &Attempt<'_>,
    run_id_tx: Option<Sender<u32>>,
) -> Result<Option<DateTime<Utc>>> {
    let name = job.name.clone();
    info!(
        "{name}: running \"{}\" with shell \"{}\"{}",
        job.definition.command,
        job.config.shell,
        job.definition
            .working_dir
            .as_ref()
            .map_or_default(|dir| format!(" in directory \"{}\"", dir.to_string_lossy()))
    );

    // Record the run in the database
    let run = db
        .insert_run(
            name.clone(),
            attempt.scheduled_time.naive_utc(),
            attempt.attempt,
            retry_config.limit,
        )
        .await?;

    // Open the log file, creating the directory if necessary
    create_dir_all(&job.log_dir)
        .await
        .with_context(|| format!("Failed to create log dir {}", job.log_dir.display()))?;
    let log_path = job.log_dir.join(format!("{}.log", run.id));
    let mut open_options = OpenOptions::new();
    open_options.create(true).append(true);
    #[cfg(unix)]
    open_options.mode(0o600);
    let log_file = open_options
        .open(&log_path)
        .await
        .with_context(|| format!("Failed to open log file {}", log_path.display()))?
        .into_std()
        .await;

    // Run the command
    let mut command = Command::new(&job.config.shell);
    command
        .args(["-c", &job.definition.command])
        .stdin(Stdio::null())
        .stdout(log_file.try_clone().context("Failed to clone log file")?)
        .stderr(log_file)
        .kill_on_drop(true);
    // Its own process group lets kill reach the commands the shell starts
    #[cfg(unix)]
    command.process_group(0);
    if let Some(working_dir) = &job.definition.working_dir {
        command.current_dir(working_dir);
    }
    let mut process = command
        .spawn()
        .with_context(|| format!("Failed to run command {}", job.definition.command))?;

    let pid = process
        .id()
        .ok_or_else(|| anyhow!("Process has already exited"))?;
    // kill_on_drop only reaches the shell, so this covers the rest of the group on early returns
    #[cfg(unix)]
    let mut group_guard = GroupGuard::new(Pid::from_raw(i32::try_from(pid)?));

    let (tx_terminate, rx_terminate) = channel();
    let (tx_terminated, rx_terminated) = channel();
    let mut processes = job.running_processes.write().await;
    let run_id_tx = match run_id_tx {
        Some(tx) => Some(tx),
        None => job.pending_trigger.lock().await.take(),
    };
    processes.insert(
        run.id,
        Process {
            pid,
            terminate: Some((tx_terminate, rx_terminated)),
        },
    );
    drop(processes);

    let result = async {
        // Link the process to the database run
        db.set_run_pid(run.id, pid).await?;
        if let Some(tx) = run_id_tx {
            let _ = tx.send(run.id);
        }

        // Wait for the process to exit
        let (status_code, terminated) = tokio::select! {
            Ok(()) = rx_terminate => {
                info!("{}: killing running process \"{}\"", job.name, job.definition.command);

                kill_process(&mut process, pid).await.with_context(|| {
                    format!("Failed to terminate command {}", job.definition.command)
                })?;
                #[cfg(unix)]
                group_guard.disarm();
                (None, true)
            }
            status = process.wait() => {
                let status = status?;
                #[cfg(unix)]
                group_guard.disarm();
                (status.code(), false)
            }
        };

        // Update the run status code in the database
        let next_attempt = if terminated {
            None
        } else {
            attempt.next_attempt(status_code, retry_config)
        };
        *job.next_attempt.write().await = next_attempt;
        let next_scheduled_run = job.next_scheduled_run().await;
        db.complete_run(
            name.clone(),
            run.id,
            status_code,
            next_attempt.or(next_scheduled_run).as_ref(),
        )
        .await?;

        Ok::<_, anyhow::Error>((status_code, terminated, next_attempt))
    }
    .await;

    // Clear the process only after saving the run status to the database and even on error for data consistency
    job.running_processes.write().await.remove(&run.id);
    let (status_code, terminated, next_attempt) = result?;

    if let Some(code) = status_code
        && code != 0
    {
        warn!("{name}: failed with exit code {code}");
        if let Err(err) = run_error_handler(job, code).await {
            warn!("Failed to run error handler: {err}");
        }
    }

    // Notify the caller that post-termination cleanup is complete
    if terminated {
        let _ = tx_terminated.send(());
    }

    Ok(next_attempt)
}

/// Execute the job's command, handling retries
pub async fn exec_command(
    db: &Arc<HostDatabase>,
    job: &Arc<Job>,
    retry_config: &RetryConfig,
    scheduled_time: &DateTime<Utc>,
    run_id_tx: Option<Sender<u32>>,
) {
    let name = job.name.clone();
    let num_attempts = match retry_config.limit {
        RetryLimit::Unlimited => "unlimited".to_owned(),
        RetryLimit::Limited(limit) => limit.to_string(),
    };
    let mut run_id_tx = run_id_tx;
    'attempts: for attempt in 0.. {
        if attempt > 0 {
            debug!("{name}: retry attempt {attempt} of {num_attempts}");
        }

        let attempt = Attempt {
            scheduled_time,
            attempt,
        };
        match exec_command_once(db, job, retry_config, &attempt, run_id_tx.take()).await {
            // Wait until the next attempt before looping again
            Ok(Some(next_attempt)) => loop {
                tokio::select! {
                    biased;
                    () = job.cancel.cancelled() => {
                        job.clear_retry().await;
                        break 'attempts;
                    }
                    () = sleep_until(next_attempt) => break,
                    () = job.retry.notified() => {
                        // A wakeup left over from a trigger that an earlier attempt already served
                        if job.pending_trigger.lock().await.is_some() {
                            break;
                        }
                    }
                }
            },
            // There are no more attempts
            Ok(None) => break,
            Err(err) => {
                debug!("{name}: failed with error:\n{err:?}");
                job.clear_retry().await;
                break;
            }
        }
    }
}
