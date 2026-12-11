use crate::chron_service::Job;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct JobConfig {
    pub schedule: Option<String>,
    pub command: String,
    pub shell: String,
    pub working_dir: Option<PathBuf>,
    pub log_dir: PathBuf,
}

impl JobConfig {
    /// Extract a `JobConfig` from a `Job` reference
    pub fn from_job(job: impl AsRef<Job>) -> Self {
        let job = job.as_ref();
        Self {
            schedule: job
                .definition
                .schedule
                .as_ref()
                .map(|schedule| schedule.source().to_owned()),
            command: job.definition.command.clone(),
            shell: job.shell().to_owned(),
            working_dir: job.definition.working_dir.clone(),
            log_dir: job.log_dir.clone(),
        }
    }

    /// Return the path of the log file for the run with this id
    pub fn log_path(&self, run_id: u32) -> PathBuf {
        self.log_dir.join(format!("{run_id}.log"))
    }
}
