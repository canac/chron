use crate::chron_service::ChronService;
use crate::chronfile::Chronfile;
use crate::chronfile::env::Env;
use crate::cli::{JobsArgs, KillArgs, LogsArgs, RunArgs, RunsArgs, StatusArgs, TriggerArgs};
use crate::database::{
    ClientDatabase, HostDatabase, HostServer, Job, JobStatus, KillResult, RunStatus, TriggerResult,
};
use crate::format;
use crate::live;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, Utc};
use colored::Colorize;
use log::{LevelFilter, info};
use notify::RecursiveMode;
use notify_debouncer_mini::{DebounceEventResult, new_debouncer};
use std::fmt::Write as _;
use std::io::{ErrorKind, IsTerminal, Read, Seek, SeekFrom, Write, stdin};
use std::path::PathBuf;
use std::process::exit;
use std::sync::Arc;
use std::time::Duration;
use tokio::fs::OpenOptions;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::runtime::Handle;
use tokio::sync::RwLock;
use tokio::sync::oneshot::channel;

/// Signals that request a shutdown: Ctrl-C everywhere, plus SIGTERM and SIGHUP on unix
struct ShutdownSignals {
    #[cfg(unix)]
    sigterm: tokio::signal::unix::Signal,
    #[cfg(unix)]
    sighup: tokio::signal::unix::Signal,
}

impl ShutdownSignals {
    /// Start listening, which replaces the default actions of exiting immediately
    fn new() -> Result<Self> {
        #[cfg(unix)]
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            #[cfg(unix)]
            sigterm: signal(SignalKind::terminate()).context("Failed to listen for SIGTERM")?,
            #[cfg(unix)]
            sighup: signal(SignalKind::hangup()).context("Failed to listen for SIGHUP")?,
        })
    }

    /// Wait for the next shutdown signal
    async fn recv(&mut self) {
        #[cfg(unix)]
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = self.sigterm.recv() => {}
            _ = self.sighup.recv() => detach_from_terminal(),
        }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Point stdout and stderr at /dev/null, because logging panics when writing to a hung up terminal
#[cfg(unix)]
fn detach_from_terminal() {
    if let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") {
        let _ = nix::unistd::dup2_stdout(&null);
        let _ = nix::unistd::dup2_stderr(&null);
    }
}

/// Implementation for the `run` CLI command
pub async fn run(chron_dir: PathBuf, args: RunArgs) -> Result<()> {
    let RunArgs {
        quiet,
        chronfile: chronfile_path,
    } = args;

    simple_logger::SimpleLogger::new()
        .with_module_level("mio", LevelFilter::Off)
        .with_level(if quiet {
            LevelFilter::Warn
        } else {
            LevelFilter::Debug
        })
        .init()?;

    // Clients may run from another directory, so they need an absolute path to open the chronfile
    let chronfile_path = std::path::absolute(&chronfile_path)?;
    let env = Env::from_host()?;
    let chronfile = Chronfile::load(&chronfile_path, &env).await?;

    let host_server = HostServer::new(&chron_dir).await?;

    let db = Arc::new(HostDatabase::open(&chron_dir).await?);
    let mut chron = ChronService::new(&chron_dir, Arc::clone(&db), chronfile_path.clone());
    chron.start(chronfile).await?;
    let chron_lock = Arc::new(RwLock::new(chron));

    // Watch the directory since some editors save by replacing the file's inode
    let resolved_path = std::fs::canonicalize(&chronfile_path)
        .with_context(|| format!("Failed to resolve {}", chronfile_path.display()))?;
    let watch_dir = resolved_path
        .parent()
        .context("Chronfile has no parent directory")?
        .to_path_buf();

    let watcher_chron = Arc::clone(&chron_lock);
    let handle = Handle::current();
    let mut debouncer = new_debouncer(Duration::from_secs(1), move |res: DebounceEventResult| {
        let Ok(events) = res else {
            return;
        };
        if !events.iter().any(|event| event.path == resolved_path) {
            return;
        }

        handle.block_on(async {
            watcher_chron.write().await.reload(&env).await;
        });
    })
    .context("Failed to create watcher debouncer")?;
    debouncer
        .watcher()
        .watch(&watch_dir, RecursiveMode::NonRecursive)
        .context("Failed to start chronfile watcher")?;

    host_server.start(Arc::clone(&chron_lock)).await;

    let (tx, rx) = channel();
    let mut signals = ShutdownSignals::new()?;
    tokio::spawn(async move {
        signals.recv().await;
        info!("Shutting down gracefully...");
        if stdin().is_terminal() {
            info!("To shut down immediately, press Ctrl-C again");
        }
        let _ = tx.send(());

        signals.recv().await;
        #[cfg(unix)]
        crate::chron_service::kill_all_groups();
        info!("Shutting down forcefully");
        exit(1);
    });

    let _ = rx.await;
    drop(debouncer);

    host_server.close().await?;

    match Arc::try_unwrap(chron_lock) {
        Ok(lock) => {
            lock.into_inner().stop().await?;

            if Arc::into_inner(db).is_none() {
                bail!("Failed to shutdown because the database is still in use")
            }
        }
        // The chron service holds a database reference, so the database is necessarily still in use
        Err(chron_lock) => chron_lock.write().await.stop_in_place().await?,
    }

    Ok(())
}

/// Format a next run time relative to now on a terminal, or as an absolute timestamp otherwise
fn format_next_run(next_run: DateTime<Utc>) -> String {
    let next_run = next_run.with_timezone(&Local);
    if std::io::stdout().is_terminal() {
        format::relative_date(&next_run)
    } else {
        next_run.to_string()
    }
}

/// Implementation for the `jobs` CLI command
pub async fn jobs(db: ClientDatabase, args: JobsArgs) -> Result<()> {
    live::show(&db, !args.no_live, || render_jobs(&db)).await
}

async fn render_jobs(db: &ClientDatabase) -> Result<String> {
    let jobs = db.get_active_jobs().await?;
    if jobs.is_empty() {
        return Ok(String::from("No jobs are running\n"));
    }

    let mut output = String::new();
    for (index, job) in jobs.into_iter().enumerate() {
        if index > 0 {
            writeln!(output)?;
        }

        writeln!(output, "{}", job.name.bold().underline())?;
        writeln!(output, "{}", job.config.command)?;

        let status = match job.status {
            JobStatus::Running { .. } => "running".green(),
            JobStatus::Waiting { next_run, .. } => {
                format!("next run {}", format_next_run(next_run)).cyan()
            }
            JobStatus::Completed => "next run never".red(),
        };
        writeln!(output, "{status}")?;
    }

    Ok(output)
}

/// Implementation for the `status` CLI command
pub async fn status(db: ClientDatabase, args: StatusArgs) -> Result<()> {
    live::show(&db, !args.no_live, || render_status(&db, &args.job)).await
}

async fn render_status(db: &ClientDatabase, name: &str) -> Result<String> {
    let Some(job) = db.get_active_job(name.to_owned()).await? else {
        bail!("Job {name} not found");
    };

    let mut output = String::new();
    writeln!(output, "command: {}", job.config.command)?;
    if let Some(working_dir) = job.config.working_dir {
        writeln!(output, "working directory: {}", working_dir.display())?;
    }
    if let Some(schedule) = job.config.schedule {
        writeln!(output, "schedule: {schedule}")?;
    }

    let status = match job.status {
        JobStatus::Running { pid, .. } => format!("{} (pid {pid})", "running".green()),
        JobStatus::Completed => "not running".red().to_string(),
        JobStatus::Waiting { next_run, .. } => {
            format!("not running (next run {})", format_next_run(next_run))
                .cyan()
                .to_string()
        }
    };
    writeln!(output, "status: {status}")?;

    Ok(output)
}

/// Implementation for the `runs` CLI command
pub async fn runs(db: ClientDatabase, args: RunsArgs) -> Result<()> {
    live::show(&db, !args.no_live, || render_runs(&db, &args.job)).await
}

async fn render_runs(db: &ClientDatabase, name: &str) -> Result<String> {
    if db.get_active_job(name.to_owned()).await?.is_none() {
        bail!("Job {name} not found")
    }
    let runs = db.get_last_runs(name.to_owned(), 10).await?;
    if runs.is_empty() {
        bail!("No runs found for job {name}");
    }

    let rows = runs
        .iter()
        .map(|run| {
            let status = match run.status {
                RunStatus::Running { pid } => format!("{} (pid {pid})", "running".green()),
                RunStatus::Completed { status_code: 0, .. } => "0".green().to_string(),
                RunStatus::Completed { status_code, .. } => {
                    status_code.to_string().red().to_string()
                }
                RunStatus::TimedOut { .. } => "timed out".red().to_string(),
                RunStatus::Killed => "killed".yellow().to_string(),
            };
            let execution_time = run
                .execution_time()
                .map_or_default(|duration| format::duration(&duration));
            (
                format::relative_date(&run.started_at()),
                execution_time,
                status,
            )
        })
        .collect::<Vec<_>>();

    let time_width = rows
        .iter()
        .map(|(time, _, _)| time.chars().count())
        .chain([format::MAX_DURATION_WIDTH + " ago".len()])
        .max()
        .unwrap_or_default();
    let execution_width = rows
        .iter()
        .map(|(_, execution_time, _)| execution_time.chars().count())
        .chain([format::MAX_DURATION_WIDTH])
        .max()
        .unwrap_or_default();
    let mut output = String::new();
    writeln!(
        output,
        "{}  {}  {}",
        format!("{:<time_width$}", "time").bold(),
        format!("{:<execution_width$}", "execution time").bold(),
        "status".bold()
    )?;
    for (time, execution_time, status) in rows {
        writeln!(
            output,
            "{time:<time_width$}  {execution_time:<execution_width$}  {status}"
        )?;
    }

    Ok(output)
}

/// Open a run's log file, explaining when it is gone because it expired or was deleted
async fn open_log(job: &Job, run_id: u32) -> Result<tokio::fs::File> {
    match OpenOptions::new()
        .read(true)
        .open(job.config.log_path(run_id))
        .await
    {
        Err(err) if err.kind() == ErrorKind::NotFound => bail!(
            "Log for run {run_id} of job {} is unavailable (expired or deleted)",
            job.name
        ),
        result => result.context("Failed to open log file"),
    }
}

/// Return the offset where the last `num_lines` lines of `file` start, scanning backward from its end
fn tail_start(file: &mut (impl Read + Seek), num_lines: usize) -> std::io::Result<u64> {
    const CHUNK: usize = 8192;

    let len = file.seek(SeekFrom::End(0))?;
    if num_lines == 0 {
        return Ok(len);
    }

    let mut buf = [0; CHUNK];
    let mut pos = len;
    let mut found = 0;
    while pos > 0 {
        let size = usize::try_from(pos).map_or(CHUNK, |pos| pos.min(CHUNK));
        pos -= size as u64;
        let chunk = &mut buf[..size];
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(chunk)?;
        for (offset, _) in chunk
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, byte)| **byte == b'\n')
        {
            let newline = pos + offset as u64;
            // A trailing newline ends the last line instead of starting another
            if newline + 1 == len {
                continue;
            }
            found += 1;
            if found == num_lines {
                return Ok(newline + 1);
            }
        }
    }
    Ok(0)
}

/// Stream a run's log file to stdout until the run completes
async fn stream_logs(
    db: &ClientDatabase,
    run_id: u32,
    reader: &mut BufReader<tokio::fs::File>,
) -> Result<Option<RunStatus>> {
    let mut last_status_check = tokio::time::Instant::now();
    loop {
        let mut line = String::new();
        let bytes_read = reader.read_line(&mut line).await?;
        if bytes_read > 0 {
            print!("{line}");
            if last_status_check.elapsed() < Duration::from_millis(500) {
                continue;
            }
        }
        last_status_check = tokio::time::Instant::now();

        let status = db.get_run_status(run_id).await?;
        if !matches!(status, Some(RunStatus::Running { .. })) {
            let mut remaining = String::new();
            reader.read_to_string(&mut remaining).await?;
            if !remaining.is_empty() {
                print!("{remaining}");
            }
            return Ok(status);
        }

        if bytes_read == 0 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Implementation for the `logs` CLI command
pub async fn logs(db: ClientDatabase, args: LogsArgs) -> Result<()> {
    let LogsArgs {
        job: name,
        lines,
        follow,
    } = args;

    let Some(job) = db.get_active_job(name.clone()).await? else {
        bail!("Job {name} not found")
    };
    let Some(run_id) = db
        .get_last_runs(name.clone(), 1)
        .await?
        .first()
        .map(|run| run.id)
    else {
        bail!("No runs found for job {name}")
    };

    let mut file = open_log(&job, run_id).await?.into_std().await;
    let start = match lines {
        Some(lines) => tail_start(&mut file, lines).context("Failed to read log file")?,
        None => 0,
    };
    file.seek(SeekFrom::Start(start))
        .context("Failed to read log file")?;
    let mut reader = BufReader::new(tokio::fs::File::from_std(file));

    let mut logs = String::new();
    reader
        .read_to_string(&mut logs)
        .await
        .context("Failed to read log file")?;
    let mut stdout = std::io::stdout();
    stdout.write_all(logs.as_bytes())?;
    stdout.flush()?;

    if follow {
        stream_logs(&db, run_id, &mut reader).await?;
    }

    Ok(())
}

/// Implementation for the `trigger` CLI command
pub async fn trigger(mut db: ClientDatabase, args: TriggerArgs) -> Result<()> {
    let TriggerArgs { job, wait } = args;
    let (run_id, job) = match (
        db.trigger_job(&job).await?,
        db.get_active_job(job.clone()).await?,
    ) {
        (TriggerResult::Started { run_id }, Some(job)) => (run_id, job),
        (TriggerResult::Running { pid }, _) => bail!("Job {job} is already running (pid {pid})"),
        _ => bail!("Job {job} not found"),
    };

    if !wait {
        println!("Triggered job {}", job.name);
        return Ok(());
    }

    let file = open_log(&job, run_id).await?;
    let mut reader = BufReader::new(file);
    let status = stream_logs(&db, run_id, &mut reader).await?;

    match status {
        Some(RunStatus::Completed { status_code, .. }) => exit(status_code),
        Some(RunStatus::TimedOut { .. }) => bail!("Run timed out"),
        _ => Ok(()),
    }
}

/// Implementation for the `kill` CLI command
pub async fn kill(mut db: ClientDatabase, args: KillArgs) -> Result<()> {
    let KillArgs { job } = args;
    match db.kill_job(&job).await? {
        KillResult::Killed { pid } => println!("Killed process {pid}"),
        KillResult::NotRunning => bail!("Job {job} is not running"),
        KillResult::NotFound => bail!("Job {job} not found"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn tail(content: &str, num_lines: usize) -> &str {
        let start = tail_start(&mut Cursor::new(content), num_lines).unwrap();
        &content[usize::try_from(start).unwrap()..]
    }

    #[test]
    fn test_tail_trailing_newline() {
        assert_eq!(tail("1\n2\n3\n", 2), "2\n3\n");
    }

    #[test]
    fn test_tail_no_trailing_newline() {
        assert_eq!(tail("1\n2\n3", 2), "2\n3");
    }

    #[test]
    fn test_tail_more_than_available() {
        assert_eq!(tail("1\n2\n", 5), "1\n2\n");
        assert_eq!(tail("", 5), "");
    }

    #[test]
    fn test_tail_zero_lines() {
        assert_eq!(tail("1\n2\n", 0), "");
    }

    #[test]
    fn test_tail_blank_lines() {
        assert_eq!(tail("1\n\n\n", 2), "\n\n");
    }

    #[test]
    fn test_tail_across_chunks() {
        let long = "x".repeat(20_000);
        let content = format!("1\n{long}\n2\n");
        assert_eq!(tail(&content, 2), format!("{long}\n2\n"));
    }
}
