use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Returned by `TokenBucket::acquire` when the wait is cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitCancelled;

impl std::fmt::Display for RateLimitCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "rate limit wait cancelled")
    }
}

impl std::error::Error for RateLimitCancelled {}

/// Token bucket pacing body reads at `rate_bps` bytes/second with a burst
/// capacity of one second of tokens. Acquirers reserve tokens up-front
/// (the balance may go negative as scheduling debt) and sleep for the
/// computed wait, so concurrent acquirers queue behind each other fairly.
/// Cancellation is polled during the wait so pause stays responsive.
pub struct TokenBucket {
    rate_bps: f64,
    capacity: f64,
    inner: Mutex<Inner>,
}

struct Inner {
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    #[must_use]
    pub fn new(rate_bps: u64) -> Self {
        let rate = rate_bps as f64;
        Self {
            rate_bps: rate,
            capacity: rate.max(1.0),
            inner: Mutex::new(Inner {
                tokens: rate.max(1.0),
                last: Instant::now(),
            }),
        }
    }

    /// Reserves `n` bytes and waits until the bucket affords them.
    /// Returns `Err(RateLimitCancelled)` when `cancel` is set during the wait.
    pub async fn acquire(&self, n: usize, cancel: &AtomicBool) -> Result<(), RateLimitCancelled> {
        if self.rate_bps <= 0.0 || n == 0 {
            return Ok(());
        }
        let wait = {
            let mut inner = self.inner.lock().expect("token bucket poisoned");
            let now = Instant::now();
            let elapsed = now.duration_since(inner.last).as_secs_f64();
            inner.tokens = (inner.tokens + elapsed * self.rate_bps).min(self.capacity);
            inner.last = now;
            inner.tokens -= n as f64;
            if inner.tokens < 0.0 {
                Duration::from_secs_f64(-inner.tokens / self.rate_bps)
            } else {
                Duration::ZERO
            }
        };
        let deadline = Instant::now() + wait;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(RateLimitCancelled);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(());
            }
            tokio::time::sleep(remaining.min(Duration::from_millis(25))).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn burst_then_paces_at_rate() {
        let bucket = TokenBucket::new(2000);
        let cancel = AtomicBool::new(false);
        let start = Instant::now();
        // Capacity 2000: first two 1000-byte acquires are immediate.
        bucket.acquire(1000, &cancel).await.unwrap();
        bucket.acquire(1000, &cancel).await.unwrap();
        assert!(start.elapsed() < Duration::from_millis(200));
        // Third must wait ~0.5s for 1000 more tokens at 2000 B/s.
        bucket.acquire(1000, &cancel).await.unwrap();
        assert!(start.elapsed() >= Duration::from_millis(400));
    }

    #[tokio::test]
    async fn cancel_aborts_wait() {
        let bucket = TokenBucket::new(100);
        let cancel = AtomicBool::new(true);
        // Drain the burst first so the next acquire would block.
        let off = AtomicBool::new(false);
        bucket.acquire(100, &off).await.unwrap();
        assert!(bucket.acquire(100, &cancel).await.is_err());
    }
}
