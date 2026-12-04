//! Retry with exponential backoff for rate-limited (429) and transient (5xx) calls.

use std::future::Future;
use std::time::Duration;

use crate::domain::error::BackendError;

#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub base: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self { max_attempts: 6, base: Duration::from_secs(2), max_delay: Duration::from_secs(60) }
    }
}

impl RetryPolicy {
    fn delay(&self, attempt: u32, hint: Option<Duration>) -> Duration {
        let exp = self.base.saturating_mul(1u32 << attempt.min(16));
        hint.unwrap_or(exp).min(self.max_delay)
    }
}

/// Only `RateLimited` and `Transient` are retried; every other error is returned immediately.
pub async fn with_retry<T, F, Fut>(policy: RetryPolicy, mut op: F) -> Result<T, BackendError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, BackendError>>,
{
    let mut attempt = 0;
    loop {
        match op().await {
            Err(BackendError::RateLimited(hint)) if attempt + 1 < policy.max_attempts => {
                tokio::time::sleep(policy.delay(attempt, hint)).await;
                attempt += 1;
            }
            Err(BackendError::Transient(_)) if attempt + 1 < policy.max_attempts => {
                tokio::time::sleep(policy.delay(attempt, None)).await;
                attempt += 1;
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    fn fast() -> RetryPolicy {
        RetryPolicy { max_attempts: 3, base: Duration::from_millis(1), max_delay: Duration::from_millis(5) }
    }

    #[tokio::test]
    async fn with_retry_should_succeed_When_rate_limit_clears() {
        let calls = Cell::new(0);
        let r = with_retry(fast(), || {
            calls.set(calls.get() + 1);
            let n = calls.get();
            async move { if n < 3 { Err(BackendError::RateLimited(None)) } else { Ok(n) } }
        })
        .await;
        assert_eq!(r.unwrap(), 3);
    }

    #[tokio::test]
    async fn with_retry_should_give_up_When_attempts_exhausted() {
        let calls = Cell::new(0);
        let r: Result<(), _> = with_retry(fast(), || {
            calls.set(calls.get() + 1);
            async { Err(BackendError::RateLimited(None)) }
        })
        .await;
        assert!(matches!(r, Err(BackendError::RateLimited(_))));
        assert_eq!(calls.get(), 3);
    }

    #[tokio::test]
    async fn with_retry_should_retry_When_server_error_is_transient() {
        let calls = Cell::new(0);
        let r = with_retry(fast(), || {
            calls.set(calls.get() + 1);
            let n = calls.get();
            async move { if n < 3 { Err(BackendError::Transient("HTTP 503".into())) } else { Ok(n) } }
        })
        .await;
        assert_eq!(r.unwrap(), 3);
    }

    #[tokio::test]
    async fn with_retry_should_not_retry_When_error_is_not_rate_limit() {
        let calls = Cell::new(0);
        let r: Result<(), _> = with_retry(fast(), || {
            calls.set(calls.get() + 1);
            async { Err(BackendError::Command("boom".into())) }
        })
        .await;
        assert!(r.is_err());
        assert_eq!(calls.get(), 1);
    }
}
