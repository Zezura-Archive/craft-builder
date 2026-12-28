pub mod access;
pub mod fork;
pub mod release;
pub mod repos;

use crate::report;
use anyhow::Result;
use http::{Request, StatusCode};
use octocrab::service::middleware::retry::{RateLimitMetrics, RetryConfig};
use octocrab::{OctoBody, Octocrab};
use std::ops::Deref;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const API_URI: &str = "https://api.github.com";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Read and write timeout. Sending doesn't restart the read timer, so a reply is due this long
/// after the request starts, body included.
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// Read timeout for asset uploads, which has to outlast sending the file. A connection that stops
/// accepting data still ends after the write timeout, [`IDLE_TIMEOUT`].
const UPLOAD_READ_TIMEOUT: Duration = Duration::from_secs(3600);
const MAX_RETRIES: usize = 3;

/// Longest rate-limit wait the run sits out. Octocrab waits until the reset, up to an hour, and has no
/// way to give up, so a longer wait ends the run from [`RetryNotices`].
const MAX_RATE_LIMIT_WAIT: Duration = Duration::from_secs(300);

/// Announces each retry octocrab is about to make for a reply, and exits instead of a long wait.
struct RetryNotices;

impl RateLimitMetrics for RetryNotices {
    fn retry_after_error(&self, _: &Request<OctoBody>, status: StatusCode, retries_left: usize) {
        // Also called for a 403 that isn't retried.
        if !status.is_server_error() {
            return;
        }
        let delay = Duration::from_secs(1 << (MAX_RETRIES - 1 - retries_left));
        eprintln!(
            "GitHub server error ({status}); retrying in {} s.",
            delay.as_secs()
        );
        // Octocrab retries at once, and this synchronous hook is the only place to delay it.
        tokio::task::block_in_place(|| std::thread::sleep(delay));
    }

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

/// The clients for one token. Dereferences to `api`.
pub struct Clients {
    pub api: Octocrab,
    /// For release asset uploads only.
    pub uploads: Octocrab,
}

impl Deref for Clients {
    type Target = Octocrab;

    fn deref(&self) -> &Octocrab {
        &self.api
    }
}

pub fn client(token: &str) -> Result<Clients> {
    Ok(Clients {
        api: build(API_URI, token, IDLE_TIMEOUT)?,
        uploads: build(API_URI, token, UPLOAD_READ_TIMEOUT)?,
    })
}

fn build(base_uri: &str, token: &str, read_timeout: Duration) -> Result<Octocrab> {
    Ok(Octocrab::builder()
        .base_uri(base_uri)?
        .personal_token(token.to_owned())
        .set_connect_timeout(Some(CONNECT_TIMEOUT))
        .set_read_timeout(Some(read_timeout))
        .set_write_timeout(Some(IDLE_TIMEOUT))
        .add_retry_config(RetryConfig::HandleRateLimits {
            metrics: Arc::new(RetryNotices),
            max_retries: MAX_RETRIES,
            min_wait_seconds: 60,
            retry_on_forbidden: false,
        })
        .build()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FakeGitHub;
    use serde_json::{Value, json};

    #[tokio::test(flavor = "multi_thread")]
    async fn server_errors_are_retried_and_a_bare_403_is_not() {
        let gh = FakeGitHub::start(&[
            ("GET /down", 502, json!({ "message": "bad gateway" })),
            ("GET /down", 200, json!({})),
            ("GET /denied", 403, json!({ "message": "denied" })),
        ]);
        let client = build(&gh.base, "tok", IDLE_TIMEOUT).unwrap();
        let get = async |route| client.get::<Value, _, ()>(route, None).await;
        assert!(get("/down").await.is_ok());
        assert!(get("/denied").await.is_err());
        assert_eq!(gh.requests(), ["GET /down", "GET /down", "GET /denied"]);
    }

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
