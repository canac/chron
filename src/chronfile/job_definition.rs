use super::expand_tilde::expand_tilde;
use super::{Overlap, RetryConfig};
use crate::chronfile::env::Env;
use anyhow::{Context, Result, bail};
use cron::Schedule;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct RawJobDefinition {
    pub schedule: Option<String>,
    pub command: String,
    pub working_dir: Option<PathBuf>,
    pub shell: Option<String>,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default, with = "humantime_serde")]
    pub timeout: Option<Duration>,
    #[serde(default)]
    pub retry: RetryConfig,
    pub overlap: Option<Overlap>,
    #[serde(default)]
    pub env: HashMap<String, String>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct JobDefinition {
    pub schedule: Option<Schedule>,
    pub command: String,
    pub working_dir: Option<PathBuf>,
    pub shell: Option<String>,
    pub timeout: Option<Duration>,
    pub retry: RetryConfig,
    pub overlap: Overlap,
    pub env: HashMap<String, String>,
}

impl JobDefinition {
    pub(super) fn from_raw(name: &str, raw: RawJobDefinition, env: &Env) -> Result<Self> {
        let schedule = raw
            .schedule
            .map(|schedule| {
                Schedule::from_str(&schedule).with_context(|| {
                    format!("Failed to parse schedule expression {schedule} in job {name}")
                })
            })
            .transpose()?;
        if raw.timeout == Some(Duration::ZERO) {
            bail!("Job {name} sets `timeout` to zero");
        }
        if schedule.is_none() && raw.overlap.is_some() {
            bail!("Job {name} sets `overlap` without a `schedule`");
        }
        Ok(Self {
            schedule,
            command: raw.command,
            working_dir: raw.working_dir.map(|path| expand_tilde(&path, env)),
            shell: raw.shell,
            timeout: raw.timeout,
            retry: raw.retry,
            overlap: raw.overlap.unwrap_or_default(),
            env: raw.env,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::RetryLimit;
    use anyhow::Result;

    use super::*;

    fn parse_job(input: &'static str) -> Result<JobDefinition> {
        JobDefinition::from_raw("job", toml::from_str(input)?, &Env::mock())
    }

    /// Parse a job and return its retry config
    fn parse_retry(input: &'static str) -> Result<RetryConfig> {
        Ok(parse_job(input)?.retry)
    }

    #[test]
    fn test_timeout() -> Result<()> {
        let job = parse_job("command = 'echo'\ntimeout = '1h 30m'")?;
        assert_eq!(job.timeout, Some(Duration::from_mins(90)));
        Ok(())
    }

    #[test]
    fn test_timeout_omitted() -> Result<()> {
        assert_eq!(parse_job("command = 'echo'")?.timeout, None);
        Ok(())
    }

    #[test]
    fn test_timeout_zero() {
        let error = parse_job("command = 'echo'\ntimeout = '0s'").unwrap_err();
        assert!(error.to_string().contains("`timeout`"), "{error}");
    }

    #[test]
    fn test_startup_job_retry_omitted() -> Result<()> {
        assert_eq!(
            parse_retry("command = 'echo'")?,
            RetryConfig {
                limit: RetryLimit::Limited(0),
                delay: None,
            },
        );
        Ok(())
    }

    #[test]
    fn test_startup_job_retry() -> Result<()> {
        assert_eq!(
            parse_retry("command = 'echo'\nretry = { limit = 3, delay = '10m' }")?,
            RetryConfig {
                limit: RetryLimit::Limited(3),
                delay: Some(Duration::from_mins(10)),
            },
        );
        Ok(())
    }

    #[test]
    fn test_scheduled_job_retry_omitted() -> Result<()> {
        assert_eq!(
            parse_retry("command = 'echo'\nschedule = '* * * * * *'")?,
            RetryConfig {
                limit: RetryLimit::Limited(0),
                delay: None,
            },
        );
        Ok(())
    }

    #[test]
    fn test_scheduled_job_retry() -> Result<()> {
        assert_eq!(
            parse_retry(
                "command = 'echo'\nschedule = '* * * * * *'\nretry = { limit = 3, delay = '10m' }"
            )?,
            RetryConfig {
                limit: RetryLimit::Limited(3),
                delay: Some(Duration::from_mins(10)),
            },
        );
        Ok(())
    }

    #[test]
    fn test_working_dir() -> Result<()> {
        let job = parse_job("command = 'echo'\nworkingDir = '~/project'")?;
        assert_eq!(job.working_dir, Some(PathBuf::from("/Users/user/project")));
        Ok(())
    }

    #[test]
    fn test_shell() -> Result<()> {
        let job = parse_job("command = 'echo'\nshell = '/bin/bash'")?;
        assert_eq!(job.shell.as_deref(), Some("/bin/bash"));
        Ok(())
    }

    #[test]
    fn test_shell_omitted() -> Result<()> {
        assert_eq!(parse_job("command = 'echo'")?.shell, None);
        Ok(())
    }

    #[test]
    fn test_overlap() -> Result<()> {
        let job = parse_job("command = 'echo'\nschedule = '* * * * * *'\noverlap = 'skip'")?;
        assert_eq!(job.overlap, Overlap::Skip);
        Ok(())
    }

    #[test]
    fn test_overlap_omitted() -> Result<()> {
        let job = parse_job("command = 'echo'\nschedule = '* * * * * *'")?;
        assert_eq!(job.overlap, Overlap::Kill);
        Ok(())
    }

    #[test]
    fn test_overlap_invalid() {
        let error =
            parse_job("command = 'echo'\nschedule = '* * * * * *'\noverlap = 'foo'").unwrap_err();
        assert!(
            error.to_string().contains("unknown variant `foo`"),
            "{error}"
        );
    }

    #[test]
    fn test_overlap_without_schedule() {
        let error = parse_job("command = 'echo'\noverlap = 'skip'").unwrap_err();
        assert!(
            error.to_string().contains("without a `schedule`"),
            "{error}"
        );
    }

    #[test]
    fn test_env() -> Result<()> {
        let job = parse_job("command = 'echo'\nenv = { FOO = 'foo', BAR = 'bar' }")?;
        assert_eq!(
            job.env,
            HashMap::from([
                ("FOO".to_owned(), "foo".to_owned()),
                ("BAR".to_owned(), "bar".to_owned()),
            ]),
        );
        Ok(())
    }

    #[test]
    fn test_env_omitted() -> Result<()> {
        assert_eq!(parse_job("command = 'echo'")?.env, HashMap::new());
        Ok(())
    }

    #[test]
    fn test_env_non_string() {
        let error = parse_job("command = 'echo'\nenv = { NO_COLOR = 1 }").unwrap_err();
        assert!(error.to_string().contains("expected a string"), "{error}");
    }
}
