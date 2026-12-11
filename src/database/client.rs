use super::db::Database;
use super::ipc::{self, Request, Response, TriggerResult};
use super::models::{Job, Run, RunStatus};
use crate::chron_service::KILL_GRACE;
use crate::database::HostServer;
use anyhow::{Context, Result, bail};
use interprocess::local_socket::tokio::Stream;
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::{error::Elapsed, timeout};

/// How long to wait for the host to accept a connection or answer a request
const HOST_TIMEOUT: Duration = Duration::from_secs(2);

/// How long to wait for a job's task to answer, which can be busy killing a run
const JOB_TIMEOUT: Duration = HOST_TIMEOUT.saturating_add(KILL_GRACE);

pub struct HostStatus {
    pub chronfile_path: PathBuf,
    /// The error from the most recent chronfile reload, if it failed
    pub chronfile_error: Option<String>,
    /// How many chronfile reloads have started
    pub reloads: u64,
    pub reloading: bool,
}

pub struct ClientDatabase {
    db: Database,
    /// None once a request fails, because a late response would be read as the next one's
    stream: Mutex<Option<Stream>>,
}

impl ClientDatabase {
    /// Open the database as a read-only client
    /// The database will be able to read job information from an open `Host`.
    pub async fn open(chron_dir: PathBuf) -> Result<Self> {
        let stream = timeout(HOST_TIMEOUT, HostServer::connect(&chron_dir))
            .await
            .context("chron is not responding")??;
        let mut stream = Some(stream);
        handshake(&mut stream).await?;

        let db = Database::new(&chron_dir).await?;
        Ok(Self {
            db,
            stream: Mutex::new(stream),
        })
    }

    /// Verify that the host is still running
    pub async fn check_connected(&self) -> Result<()> {
        handshake(&mut *self.stream.lock().await).await
    }

    /// Return the host's chronfile path and the progress of its chronfile reloads
    pub async fn get_status(&mut self) -> Result<HostStatus> {
        let Response::Status {
            chronfile_path,
            chronfile_error,
            reloads,
            reloading,
        } = self.request(&Request::Status, HOST_TIMEOUT).await?
        else {
            bail!("Unexpected response")
        };
        Ok(HostStatus {
            chronfile_path: PathBuf::from(chronfile_path),
            chronfile_error,
            reloads,
            reloading,
        })
    }

    /// Trigger a one-off job run
    pub async fn trigger_job(&mut self, name: &str) -> Result<TriggerResult> {
        let req = Request::Trigger {
            name: name.to_owned(),
        };
        let Response::Trigger { result } = self.request(&req, JOB_TIMEOUT).await? else {
            bail!("Unexpected response")
        };
        Ok(result)
    }

    /// Kill a running job by name
    pub async fn kill_job(&mut self, name: &str) -> Result<ipc::KillResult> {
        let req = Request::Kill {
            name: name.to_owned(),
        };
        let Response::Kill { result } = self.request(&req, JOB_TIMEOUT).await? else {
            bail!("Unexpected response")
        };
        Ok(result)
    }

    async fn request(&mut self, req: &Request, limit: Duration) -> Result<Response> {
        exchange(self.stream.get_mut(), req, limit).await
    }

    pub async fn get_last_runs(&self, name: String, count: usize) -> Result<Vec<Run>> {
        self.db.get_last_runs(name, count).await
    }

    pub async fn get_run_status(&self, run_id: u32) -> Result<Option<RunStatus>> {
        self.db.get_run_status(run_id).await
    }

    pub async fn get_active_jobs(&self) -> Result<Vec<Job>> {
        self.db.get_active_jobs().await
    }

    pub async fn get_active_job(&self, name: String) -> Result<Option<Job>> {
        self.db.get_active_job(name).await
    }
}

/// Send a request and wait up to `limit` for its response, dropping the connection if either fails
async fn exchange(slot: &mut Option<Stream>, req: &Request, limit: Duration) -> Result<Response> {
    let Some(stream) = slot else {
        bail!("Lost connection to chron");
    };
    let result = timeout(limit, async {
        ipc::send(stream, req).await?;
        ipc::receive::<Response, _>(stream).await
    })
    .await
    .context("chron is not responding")
    .flatten();
    if result.is_err() {
        *slot = None;
    }
    result
}

async fn handshake(slot: &mut Option<Stream>) -> Result<()> {
    match exchange(slot, &Request::Connect, HOST_TIMEOUT).await {
        Ok(Response::Connect) => Ok(()),
        Err(err) if err.is::<Elapsed>() => Err(err),
        _ => bail!("chron is not running"),
    }
}
