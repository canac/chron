use super::Job;
use super::runner::{Failure, Process, Runner};
use anyhow::{Context, Result, anyhow};
#[cfg(unix)]
use nix::sys::signal::{Signal, killpg};
#[cfg(unix)]
use nix::unistd::Pid;
#[cfg(unix)]
use std::collections::BTreeSet;
use std::io;
use std::process::Stdio;
#[cfg(unix)]
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::fs::{OpenOptions, create_dir_all};
use tokio::process::{Child, Command};
#[cfg(unix)]
use tokio::time::{Instant, sleep, timeout_at};

/// How long a killed process group has to exit after SIGTERM before it receives SIGKILL
pub const KILL_GRACE: Duration = Duration::from_secs(5);

/// Runs jobs' commands with their shell, each in its own process group
pub struct ShellRunner;

impl Runner for ShellRunner {
    type Process = RunningProcess;

    async fn spawn(&self, job: &Job, run_id: u32) -> Result<RunningProcess> {
        spawn_command(job, run_id).await
    }

    async fn run_error_handler(&self, job: &Job, failure: Failure) -> Result<()> {
        run_error_handler(job, failure).await
    }
}

#[derive(Debug, Eq, PartialEq)]
enum ShellKind {
    Posix,
    Cmd,
    PowerShell,
}

/// Identifies a shell by its file name, ignoring case and any `.exe` extension
fn shell_kind(shell: &str) -> ShellKind {
    let name = shell
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(shell)
        .to_ascii_lowercase();
    match name.strip_suffix(".exe").unwrap_or(&name) {
        "cmd" => ShellKind::Cmd,
        "powershell" | "pwsh" => ShellKind::PowerShell,
        _ => ShellKind::Posix,
    }
}

/// Builds a command that runs `script` in `shell` with the flags that shell expects
fn shell_command(shell: &str, script: &str) -> Command {
    let mut command = Command::new(shell);
    match shell_kind(shell) {
        ShellKind::Posix => {
            command.args(["-c", script]);
        }
        ShellKind::Cmd => {
            // cmd parses its own command line, so normal argument quoting would mangle the script
            #[cfg(windows)]
            command.raw_arg(format!("/d /s /c \"{script}\""));
            #[cfg(not(windows))]
            command.args(["/d", "/s", "/c", script]);
        }
        ShellKind::PowerShell => {
            command.args(["-NoProfile", "-NonInteractive", "-Command", script]);
        }
    }
    command
}

/// Handle job failure by running the job's `error_command` script if configured
async fn run_error_handler(job: &Job, failure: Failure) -> Result<()> {
    let Some(on_error_script) = &job.config.on_error else {
        return Ok(());
    };
    let mut command = shell_command(&job.config.shell, on_error_script);
    command
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("CHRON_JOB", &job.name)
        .env("CHRON_COMMAND", &job.definition.command);
    match failure {
        Failure::ExitCode(exit_code) => command.env("CHRON_EXIT_CODE", exit_code.to_string()),
        Failure::TimedOut => command.env("CHRON_TIMED_OUT", "1"),
    };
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

/// A job's spawned command
/// Dropping it before the process is reaped kills the process and its entire process group.
pub struct RunningProcess {
    pid: u32,
    child: Child,
    #[cfg(unix)]
    group_guard: GroupGuard,
}

impl Process for RunningProcess {
    fn pid(&self) -> u32 {
        self.pid
    }

    async fn wait(&mut self) -> io::Result<Option<i32>> {
        let status = self.child.wait().await?;
        #[cfg(unix)]
        self.group_guard.disarm();
        Ok(status.code())
    }

    /// Kill the process along with its process group, and wait for it to exit
    async fn kill(&mut self) -> Result<Option<i32>> {
        #[cfg(unix)]
        {
            self.kill_within(KILL_GRACE).await
        }
        #[cfg(not(unix))]
        {
            match self.child.kill().await {
                Ok(()) => {}
                // InvalidInput means the process already exited
                Err(err) if err.kind() == io::ErrorKind::InvalidInput => {}
                Err(err) => return Err(err.into()),
            }
            Ok(self.wait().await?)
        }
    }
}

#[cfg(unix)]
impl RunningProcess {
    /// Send SIGTERM to the process group, then SIGKILL to whatever is left of it after `grace`
    async fn kill_within(&mut self, grace: Duration) -> Result<Option<i32>> {
        let pgid = Pid::from_raw(i32::try_from(self.pid)?);
        let deadline = Instant::now() + grace;
        signal_group(pgid, Signal::SIGTERM)?;
        let status = timeout_at(deadline, self.wait()).await;
        // The pgid cannot be reused while members remain, so it is safe to signal after reaping the leader
        while status.is_ok() && group_exists(pgid) && Instant::now() < deadline {
            sleep(Duration::from_millis(50)).await;
        }
        if status.is_err() || group_exists(pgid) {
            signal_group(pgid, Signal::SIGKILL)?;
        }
        match status {
            Ok(status) => Ok(status?),
            Err(_) => Ok(self.wait().await?),
        }
    }
}

#[cfg(unix)]
fn signal_group(pgid: Pid, signal: Signal) -> Result<()> {
    use nix::errno::Errno;

    // ESRCH means the group already exited, and macOS gives EPERM when only an unreaped leader remains
    match killpg(pgid, signal) {
        Ok(()) | Err(Errno::ESRCH | Errno::EPERM) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

#[cfg(unix)]
fn group_exists(pgid: Pid) -> bool {
    killpg(pgid, None).is_ok()
}

/// Open the run's log file and spawn the job's command in its own process group
async fn spawn_command(job: &Job, run_id: u32) -> Result<RunningProcess> {
    // Open the log file, creating the directory if necessary
    create_dir_all(&job.log_dir)
        .await
        .with_context(|| format!("Failed to create log dir {}", job.log_dir.display()))?;
    let log_path = job.log_dir.join(format!("{run_id}.log"));
    let mut open_options = OpenOptions::new();
    open_options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    open_options.mode(0o600);
    let log_file = open_options
        .open(&log_path)
        .await
        .with_context(|| format!("Failed to open log file {}", log_path.display()))?
        .into_std()
        .await;

    let mut command = shell_command(job.shell(), &job.definition.command);
    command
        .stdin(Stdio::null())
        .stdout(log_file.try_clone().context("Failed to clone log file")?)
        .stderr(log_file)
        .envs(&job.definition.env)
        .kill_on_drop(true);
    // Its own process group lets kill reach the commands the shell starts
    #[cfg(unix)]
    command.process_group(0);
    if let Some(working_dir) = &job.definition.working_dir {
        command.current_dir(working_dir);
    }
    let child = command
        .spawn()
        .with_context(|| format!("Failed to run command {}", job.definition.command))?;

    let pid = child
        .id()
        .ok_or_else(|| anyhow!("Process has already exited"))?;
    Ok(RunningProcess {
        pid,
        // kill_on_drop only reaches the shell, so this covers the rest of the group
        #[cfg(unix)]
        group_guard: GroupGuard::new(Pid::from_raw(i32::try_from(pid)?)),
        child,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_shell_kind() {
        assert_eq!(shell_kind("cmd.exe"), ShellKind::Cmd);
        assert_eq!(shell_kind(r"C:\Windows\System32\CMD.EXE"), ShellKind::Cmd);
        assert_eq!(shell_kind("powershell"), ShellKind::PowerShell);
        assert_eq!(shell_kind("/usr/local/bin/pwsh"), ShellKind::PowerShell);
        assert_eq!(shell_kind("/bin/sh"), ShellKind::Posix);
        assert_eq!(
            shell_kind(r"C:\Program Files\Git\bin\bash.exe"),
            ShellKind::Posix
        );
    }

    #[cfg(unix)]
    mod kill {
        use super::*;
        use nix::errno::Errno;
        use std::time::Duration;
        use tokio::io::{AsyncBufReadExt, BufReader};
        use tokio::time::{Instant, sleep};

        /// Spawn a script in its own group and wait for it to print a line, once its traps are set
        async fn spawn_ready(script: &str) -> (RunningProcess, String) {
            let mut child = Command::new("sh")
                .args(["-c", script])
                .stdout(Stdio::piped())
                .process_group(0)
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut line = String::new();
            BufReader::new(child.stdout.take().unwrap())
                .read_line(&mut line)
                .await
                .unwrap();
            let pid = child.id().unwrap();
            let group_guard = GroupGuard::new(Pid::from_raw(i32::try_from(pid).unwrap()));
            let process = RunningProcess {
                pid,
                child,
                group_guard,
            };
            (process, line.trim().to_owned())
        }

        #[tokio::test]
        async fn test_kill_lets_process_handle_sigterm() {
            let (mut process, _) =
                spawn_ready("trap 'exit 3' TERM; sh -c 'echo; exec sleep 30' & wait").await;
            let start = Instant::now();

            assert_eq!(
                process.kill_within(Duration::from_secs(5)).await.unwrap(),
                Some(3)
            );
            assert!(start.elapsed() < Duration::from_secs(5));
        }

        #[tokio::test]
        async fn test_kill_escalates_when_sigterm_ignored() {
            let (mut process, _) = spawn_ready("trap '' TERM; echo; sleep 30").await;

            assert_eq!(
                process
                    .kill_within(Duration::from_millis(200))
                    .await
                    .unwrap(),
                None
            );
        }

        #[tokio::test]
        async fn test_kill_reaches_group_after_leader_exits() {
            let (mut process, straggler) =
                spawn_ready("sh -c 'trap \"\" TERM; echo $$; exec sleep 30' & wait").await;
            let straggler = Pid::from_raw(straggler.parse().unwrap());

            assert_eq!(
                process
                    .kill_within(Duration::from_millis(200))
                    .await
                    .unwrap(),
                None
            );
            // The killed straggler lingers as a zombie until init reaps it
            let deadline = Instant::now() + Duration::from_secs(5);
            while nix::sys::signal::kill(straggler, None) != Err(Errno::ESRCH) {
                assert!(Instant::now() < deadline, "straggler survived");
                sleep(Duration::from_millis(10)).await;
            }
        }
    }
}
