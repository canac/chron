use crate::database::HostDatabase;
use chrono::{DateTime, NaiveDateTime, TimeDelta, Utc};
use log::debug;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::fs::{read_dir, remove_dir, remove_file};
use tokio::sync::watch;
use tokio::time::sleep;

/// How often logs are pruned when the retention doesn't change
const PRUNE_INTERVAL: Duration = Duration::from_hours(24);

/// Prune logs now, whenever the retention is sent, and every `PRUNE_INTERVAL`, until the sender
/// is dropped
/// Running every prune in this one task keeps prunes from overlapping.
pub async fn prune_periodically(
    log_dir: PathBuf,
    db: Arc<HostDatabase>,
    mut retention: watch::Receiver<Duration>,
) {
    loop {
        let current = *retention.borrow_and_update();
        prune_logs(&log_dir, &db, current, Utc::now()).await;
        tokio::select! {
            () = sleep(PRUNE_INTERVAL) => {}
            changed = retention.changed() => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

/// Delete the logs of completed runs that started more than `retention` before `now`, keeping
/// each job's latest run, and delete stray files in the job log directories
/// Errors are logged and skipped.
pub async fn prune_logs(
    log_dir: &Path,
    db: &HostDatabase,
    retention: Duration,
    now: DateTime<Utc>,
) {
    debug!(
        "Pruning logs older than {}",
        humantime_serde::re::humantime::format_duration(retention)
    );
    let cutoff = TimeDelta::from_std(retention)
        .ok()
        .and_then(|retention| now.checked_sub_signed(retention))
        .map(|cutoff| cutoff.naive_utc());

    let mut job_dirs = match read_dir(log_dir).await {
        Ok(entries) => entries,
        Err(err) => {
            debug!("Failed to read log dir {}: {err}", log_dir.display());
            return;
        }
    };
    while let Ok(Some(entry)) = job_dirs.next_entry().await {
        if !entry
            .file_type()
            .await
            .is_ok_and(|file_type| file_type.is_dir())
        {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        prune_job_dir(&entry.path(), name, db, cutoff).await;
    }
}

/// Prune one job's log directory, removing it if it ends up empty
async fn prune_job_dir(dir: &Path, name: String, db: &HostDatabase, cutoff: Option<NaiveDateTime>) {
    let mut entries = match read_dir(dir).await {
        Ok(entries) => entries,
        Err(err) => {
            debug!("Failed to read log dir {}: {err}", dir.display());
            return;
        }
    };

    let mut logs = HashMap::new();
    let mut strays = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        if !entry
            .file_type()
            .await
            .is_ok_and(|file_type| file_type.is_file())
        {
            continue;
        }
        let run_id = entry
            .file_name()
            .to_str()
            .and_then(|file_name| file_name.strip_suffix(".log"))
            .and_then(|id| {
                id.parse::<u32>()
                    .ok()
                    .filter(|run_id| run_id.to_string() == id)
            });
        match run_id {
            Some(run_id) => {
                logs.insert(run_id, entry.path());
            }
            None => strays.push(entry.path()),
        }
    }

    let runs = match db
        .get_runs_by_id(name, logs.keys().copied().collect())
        .await
    {
        Ok(runs) => runs,
        Err(err) => {
            debug!("Failed to look up runs for {}: {err:?}", dir.display());
            return;
        }
    };
    let latest = runs.iter().map(|run| run.id).max();
    for run in runs {
        let Some(path) = logs.remove(&run.id) else {
            continue;
        };
        let expired = cutoff.is_some_and(|cutoff| run.started_at < cutoff);
        if run.completed && expired && Some(run.id) != latest {
            delete(&path).await;
        }
    }
    // Logs left over have no run of this job
    strays.extend(logs.into_values());
    for path in strays {
        delete(&path).await;
    }

    // Fails harmlessly unless the directory is empty
    let _ = remove_dir(dir).await;
}

async fn delete(path: &Path) {
    debug!("Deleting log {}", path.display());
    if let Err(err) = remove_file(path).await
        && err.kind() != std::io::ErrorKind::NotFound
    {
        debug!("Failed to delete {}: {err}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{create_dir_all, write};

    /// A temporary data directory, removed when dropped
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("chron-retention-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn touch(&self, path: &str) -> PathBuf {
            let path = self.0.join(path);
            create_dir_all(path.parent().unwrap()).unwrap();
            write(&path, "output").unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const RETENTION: Duration = Duration::from_hours(90 * 24);

    async fn open_db(jobs: &[&str]) -> HostDatabase {
        let db = HostDatabase::open_in_memory().await.unwrap();
        db.create_jobs(jobs.iter().map(|&job| job.to_owned()).collect())
            .await
            .unwrap();
        db
    }

    async fn running_run(db: &HostDatabase, name: &str) -> u32 {
        let id = db
            .insert_run(
                name.to_owned(),
                Utc::now().naive_utc(),
                0,
                crate::chronfile::RetryLimit::Limited(0),
            )
            .await
            .unwrap();
        db.set_run_pid(id, 0).await.unwrap();
        id
    }

    async fn completed_run(db: &HostDatabase, name: &str) -> u32 {
        let id = running_run(db, name).await;
        db.complete_run(name.to_owned(), id, Some(0), false, None)
            .await
            .unwrap();
        id
    }

    fn later() -> DateTime<Utc> {
        Utc::now() + TimeDelta::days(91)
    }

    #[tokio::test]
    async fn test_old_completed_deleted_and_latest_kept() {
        let dir = TempDir::new("old");
        let db = open_db(&["job"]).await;
        let old = completed_run(&db, "job").await;
        let latest = completed_run(&db, "job").await;
        let old_log = dir.touch(&format!("job/{old}.log"));
        let latest_log = dir.touch(&format!("job/{latest}.log"));

        prune_logs(&dir.0, &db, RETENTION, later()).await;

        assert!(!old_log.exists());
        assert!(latest_log.exists());
    }

    #[tokio::test]
    async fn test_recent_kept() {
        let dir = TempDir::new("recent");
        let db = open_db(&["job"]).await;
        let recent = completed_run(&db, "job").await;
        completed_run(&db, "job").await;
        let recent_log = dir.touch(&format!("job/{recent}.log"));

        prune_logs(&dir.0, &db, RETENTION, Utc::now()).await;

        assert!(recent_log.exists());
    }

    #[tokio::test]
    async fn test_running_kept() {
        let dir = TempDir::new("running");
        let db = open_db(&["job"]).await;
        let running = running_run(&db, "job").await;
        let latest = completed_run(&db, "job").await;
        let running_log = dir.touch(&format!("job/{running}.log"));
        dir.touch(&format!("job/{latest}.log"));

        prune_logs(&dir.0, &db, RETENTION, later()).await;

        assert!(running_log.exists());
    }

    #[tokio::test]
    async fn test_strays_deleted() {
        let dir = TempDir::new("strays");
        let db = open_db(&["job", "other"]).await;
        let other = completed_run(&db, "other").await;
        let latest = completed_run(&db, "job").await;
        let text = dir.touch("job/foo.txt");
        let no_run = dir.touch("job/999.log");
        let padded = dir.touch(&format!("job/0{latest}.log"));
        let wrong_job = dir.touch(&format!("job/{other}.log"));
        let latest_log = dir.touch(&format!("job/{latest}.log"));

        prune_logs(&dir.0, &db, RETENTION, Utc::now()).await;

        assert!(!text.exists());
        assert!(!no_run.exists());
        assert!(!padded.exists());
        assert!(!wrong_job.exists());
        assert!(latest_log.exists());
    }

    #[tokio::test]
    async fn test_empty_dir_removed() {
        let dir = TempDir::new("empty");
        let db = open_db(&["job"]).await;
        dir.touch("job/foo.txt");

        prune_logs(&dir.0, &db, RETENTION, Utc::now()).await;

        assert!(!dir.0.join("job").exists());
    }

    #[tokio::test]
    async fn test_removed_job_pruned() {
        let dir = TempDir::new("removed");
        let db = open_db(&["removed"]).await;
        let old = completed_run(&db, "removed").await;
        let latest = completed_run(&db, "removed").await;
        let old_log = dir.touch(&format!("removed/{old}.log"));
        let latest_log = dir.touch(&format!("removed/{latest}.log"));
        db.uninitialize_job("removed".to_owned()).await.unwrap();

        prune_logs(&dir.0, &db, RETENTION, later()).await;

        assert!(!old_log.exists());
        assert!(latest_log.exists());
    }
}
