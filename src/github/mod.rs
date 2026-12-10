pub mod access;
pub mod fork;
pub mod release;
pub mod repos;

use crate::report;
use anyhow::Result;
use http::{Request, StatusCode};
use octocrab::service::middleware::retry::{RateLimitMetrics, RetryConfig};
use octocrab::{OctoBody, Octocrab};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest idle gap on the socket, not a total deadline: a release upload can sit
/// waiting for GitHub's reply while its body is still being sent.
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// Longest rate-limit wait the run sits out. Octocrab waits until the reset, up to an hour, and has no
/// way to give up, so a longer wait ends the run from [`RateLimitWaits`].
const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(300);

/// Announces each wait octocrab is about to make for a rate limit, and exits instead of a long one.
struct RateLimitWaits;

impl RateLimitMetrics for RateLimitWaits {
    fn retry_after_error(&self, _: &Request<OctoBody>, _: StatusCode, _: usize) {}

    fn rate_limited(&self, _: &Request<OctoBody>, status: StatusCode, _: usize, wait_secs: u64) {
        let wait = Duration::from_secs(wait_secs);
        let resets = reset_time(SystemTime::now(), wait);
        if wait > MAX_RATE_LIMIT_WAIT {
            eprintln!(
                "Error: GitHub rate limit exceeded ({status}); it resets at {resets}, too long to wait. Run again after that."
            );
            report::exit_killing_builds(1);
        }
        eprintln!("GitHub rate limit exceeded ({status}); retrying at {resets}.");
    }
}

/// `now + wait` as a UTC time of day and the minutes to wait, e.g. `14:05:07 UTC (in 47 min)`.
fn reset_time(now: SystemTime, wait: Duration) -> String {
    let secs = (now + wait)
        .duration_since(UNIX_EPOCH)
        .map_or(0, |t| t.as_secs())
        % 86_400;
    format!(
        "{:02}:{:02}:{:02} UTC (in {} min)",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60,
        wait.as_secs().div_ceil(60)
    )
}

pub fn client(token: &str) -> Result<Octocrab> {
    Ok(Octocrab::builder()
        .personal_token(token.to_owned())
        .set_connect_timeout(Some(CONNECT_TIMEOUT))
        .set_read_timeout(Some(IDLE_TIMEOUT))
        .set_write_timeout(Some(IDLE_TIMEOUT))
        .add_retry_config(RetryConfig::HandleRateLimits {
            metrics: Arc::new(RateLimitWaits),
            max_retries: 3,
            min_wait_seconds: 60,
            retry_on_forbidden: false,
        })
        .build()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_time_is_a_utc_clock_and_minutes() {
        let now = UNIX_EPOCH + Duration::from_secs(3 * 86_400 + 13 * 3600 + 18 * 60 + 7);
        assert_eq!(
            reset_time(now, Duration::from_secs(47 * 60)),
            "14:05:07 UTC (in 47 min)"
        );
        assert_eq!(
            reset_time(now, Duration::from_secs(61)),
            "13:19:08 UTC (in 2 min)"
        );
    }
}
