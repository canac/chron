use serde::Deserialize;
use std::time::Duration;

#[cfg(not(target_os = "windows"))]
pub const DEFAULT_SHELL: &str = "/bin/sh";
#[cfg(target_os = "windows")]
pub const DEFAULT_SHELL: &str = "cmd.exe";

pub const DEFAULT_STARTUP_RETRY_DELAY: Duration = Duration::from_secs(5);
pub const DEFAULT_LOG_RETENTION: Duration = Duration::from_hours(90 * 24);

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct RawConfig {
    pub shell: Option<String>,
    pub on_error: Option<String>,
    #[serde(default, with = "humantime_serde")]
    pub log_retention: Option<Duration>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Config {
    pub shell: String,
    pub on_error: Option<String>,
}
