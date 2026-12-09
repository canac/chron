use chrono::{DateTime, Utc};
use std::time::Duration;
#[cfg(test)]
use tokio::sync::watch;
use tokio::time::sleep;

/// The source of the current time for a job's task
#[derive(Clone)]
pub enum Clock {
    System,
    /// A clock that only moves when advanced
    #[cfg(test)]
    Manual(watch::Sender<DateTime<Utc>>),
}

impl Clock {
    /// Create a manual clock that starts at `start`
    #[cfg(test)]
    pub fn manual(start: DateTime<Utc>) -> Self {
        Self::Manual(watch::Sender::new(start))
    }

    /// Move a manual clock forward, waking any sleepers whose time has come
    #[cfg(test)]
    pub fn advance(&self, duration: Duration) {
        let Self::Manual(now) = self else {
            panic!("only a manual clock can be advanced");
        };
        now.send_modify(|now| *now += duration);
    }

    pub fn now(&self) -> DateTime<Utc> {
        match self {
            Self::System => Utc::now(),
            #[cfg(test)]
            Self::Manual(now) => *now.borrow(),
        }
    }

    /// Sleep until the specified timestamp, preventing oversleeping during hibernation
    pub async fn sleep_until(&self, timestamp: DateTime<Utc>) {
        match self {
            Self::System => {
                let max_sleep = Duration::from_secs(60);
                // to_std returns Err if the duration is negative, in which case we have hit the timestamp
                while let Ok(duration) = timestamp.signed_duration_since(Utc::now()).to_std() {
                    // Waking at least once a minute keeps a hibernating computer from oversleeping
                    sleep(std::cmp::min(duration, max_sleep)).await;
                }
            }
            #[cfg(test)]
            Self::Manual(now) => {
                // The sender lives in self, so the channel cannot close while waiting
                let _ = now.subscribe().wait_for(|now| *now >= timestamp).await;
            }
        }
    }
}
