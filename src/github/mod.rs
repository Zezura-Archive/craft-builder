pub mod access;
pub mod fork;
pub mod release;
pub mod repos;

use anyhow::Result;
use octocrab::Octocrab;
use octocrab::service::middleware::retry::{NoOpRateLimitMetrics, RetryConfig};
use std::sync::Arc;
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest idle gap on the socket, not a total deadline: a release upload can sit
/// waiting for GitHub's reply while its body is still being sent.
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);

pub fn client(token: &str) -> Result<Octocrab> {
    Ok(Octocrab::builder()
        .personal_token(token.to_owned())
        .set_connect_timeout(Some(CONNECT_TIMEOUT))
        .set_read_timeout(Some(IDLE_TIMEOUT))
        .set_write_timeout(Some(IDLE_TIMEOUT))
        .add_retry_config(RetryConfig::HandleRateLimits {
            metrics: Arc::new(NoOpRateLimitMetrics),
            max_retries: 3,
            min_wait_seconds: 60,
            retry_on_forbidden: false,
        })
        .build()?)
}
