use crate::chronfile::{RetryConfig, RetryLimit};
use chrono::{DateTime, TimeDelta, Utc};

pub struct Attempt {
    pub attempt: usize,
}

impl Attempt {
    /// Given a command's status code and its retry config, determine when its next attempt should be made, if any
    pub fn next_attempt(
        &self,
        status_code: Option<i32>,
        retry_config: &RetryConfig,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        if let RetryLimit::Limited(limit) = retry_config.limit
            && self.attempt >= limit
        {
            // There are no more remaining attempts
            return None;
        }

        if status_code == Some(0) {
            return None;
        }
        // A delay too large to represent as a date means the run is never retried
        let delay = TimeDelta::from_std(retry_config.delay.unwrap_or_default()).ok()?;
        now.checked_add_signed(delay)
    }
}

#[cfg(test)]
mod tests {
    use crate::chronfile::RetryLimit;
    use std::time::Duration;

    use super::*;

    const SUCCESS_CODE: Option<i32> = Some(0);
    const FAILURE_CODE: Option<i32> = Some(1);

    #[test]
    fn test_next_attempt_no_retries() {
        let retry_config = RetryConfig {
            limit: RetryLimit::Limited(0),
            delay: None,
        };

        let now = Utc::now();
        assert!(
            Attempt { attempt: 0 }
                .next_attempt(SUCCESS_CODE, &retry_config, now)
                .is_none()
        );
        assert!(
            Attempt { attempt: 0 }
                .next_attempt(FAILURE_CODE, &retry_config, now)
                .is_none()
        );
    }

    #[test]
    fn test_next_attempt() {
        let retry_config = RetryConfig {
            limit: RetryLimit::Unlimited,
            delay: None,
        };

        let now = Utc::now();
        assert!(
            Attempt { attempt: 0 }
                .next_attempt(SUCCESS_CODE, &retry_config, now)
                .is_none()
        );
        assert!(
            Attempt { attempt: 0 }
                .next_attempt(FAILURE_CODE, &retry_config, now)
                .is_some()
        );
    }

    #[test]
    fn test_next_attempt_limited_retries() {
        let retry_config = RetryConfig {
            limit: RetryLimit::Limited(2),
            delay: None,
        };

        let now = Utc::now();
        assert!(
            Attempt { attempt: 0 }
                .next_attempt(FAILURE_CODE, &retry_config, now)
                .is_some()
        );
        assert!(
            Attempt { attempt: 1 }
                .next_attempt(FAILURE_CODE, &retry_config, now)
                .is_some()
        );
        assert!(
            Attempt { attempt: 2 }
                .next_attempt(FAILURE_CODE, &retry_config, now)
                .is_none()
        );
    }

    #[test]
    fn test_next_attempt_unlimited_retries() {
        let retry_config = RetryConfig {
            limit: RetryLimit::Unlimited,
            delay: None,
        };

        let now = Utc::now();
        assert!(
            Attempt { attempt: 0 }
                .next_attempt(FAILURE_CODE, &retry_config, now)
                .is_some()
        );
        assert!(
            Attempt { attempt: 1000 }
                .next_attempt(FAILURE_CODE, &retry_config, now)
                .is_some()
        );
        assert!(
            Attempt {
                attempt: usize::MAX,
            }
            .next_attempt(FAILURE_CODE, &retry_config, now)
            .is_some()
        );
    }

    #[test]
    fn test_next_attempt_delay_overflow() {
        let now = Utc::now();
        let retry_config = RetryConfig {
            limit: RetryLimit::Unlimited,
            delay: Some(Duration::MAX),
        };

        let next_attempt = Attempt { attempt: 0 }.next_attempt(FAILURE_CODE, &retry_config, now);

        assert_eq!(next_attempt, None);
    }
}
