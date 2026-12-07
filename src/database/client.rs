use super::db::Database;
use super::ipc::{self, Request, Response, TriggerResult};
use super::models::{Job, Run, RunStatus};
use crate::database::HostServer;
use anyhow::{Result, bail};
use interprocess::local_socket::tokio::Stream;
use std::path::PathBuf;
use tokio::sync::Mutex;

pub struct ClientDatabase {
    db: Database,
    stream: Mutex<Stream>,
}

impl ClientDatabase {
    /// Open the database as a read-only client
    /// The database will be able to read job information from an open `Host`.
    pub async fn open(chron_dir: PathBuf) -> Result<Self> {
        let mut stream = HostServer::connect(&chron_dir).await?;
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

    /// Trigger a one-off job run
    pub async fn trigger_job(&mut self, name: &str) -> Result<TriggerResult> {
        let req = Request::Trigger {
            name: name.to_owned(),
        };
        let stream = self.stream.get_mut();
        ipc::send(stream, &req).await?;
        let res = ipc::receive::<Response, _>(stream).await?;
        let Response::Trigger { result } = res else {
            bail!("Unexpected response")
        };
        Ok(result)
    }

    /// Terminate a running job by name
    pub async fn terminate_job(&mut self, name: &str) -> Result<ipc::TerminateResult> {
        let req = Request::Terminate {
            name: name.to_owned(),
        };
        let stream = self.stream.get_mut();
        ipc::send(stream, &req).await?;
        let res = ipc::receive::<Response, _>(stream).await?;
        let Response::Terminate { result } = res else {
            bail!("Unexpected response")
        };
        Ok(result)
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

async fn handshake(stream: &mut Stream) -> Result<()> {
    let connected = async {
        ipc::send(stream, &Request::Connect).await?;
        ipc::receive::<Response, _>(stream).await
    };
    let Ok(Response::Connect) = connected.await else {
        bail!("chron is not running");
    };
    Ok(())
}
