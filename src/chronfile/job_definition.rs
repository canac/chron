use super::RetryConfig;
use super::expand_tilde::expand_tilde;
use crate::chronfile::env::Env;
use anyhow::{Context, Result};
use cron::Schedule;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct RawJobDefinition {
    pub schedule: Option<String>,
    pub command: String,
    pub working_dir: Option<PathBuf>,
    pub shell: Option<String>,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub retry: RetryConfig,
    #[serde(default)]
    pub env: HashMap<String, String>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct JobDefinition {
    pub schedule: Option<Schedule>,
    pub command: String,
    pub working_dir: Option<PathBuf>,
    pub shell: Option<String>,
    pub retry: RetryConfig,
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
        Ok(Self {
            schedule,
            command: raw.command,
            working_dir: raw.working_dir.map(|path| expand_tilde(&path, env)),
            shell: raw.shell,
            retry: raw.retry,
            env: raw.env,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::RetryLimit;
    use anyhow::Result;
    use std::time::Duration;

    use super::*;

    fn parse_job(input: &'static str) -> Result<JobDefinition> {
        JobDefinition::from_raw("job", toml::from_str(input)?, &Env::mock())
    }

    /// Parse a job and return its retry config
    fn parse_retry(input: &'static str) -> Result<RetryConfig> {
        Ok(parse_job(input)?.retry)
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
