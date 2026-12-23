use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Asynchronous token-bucket rate limiter (bytes per second; `0` means unlimited).
#[derive(Clone)]
pub struct SpeedLimiter {
    bytes_per_sec: Arc<AtomicU64>,
    state: Arc<Mutex<BucketState>>,
}

struct BucketState {
    tokens: f64,
    last_refill: Instant,
}

impl SpeedLimiter {
    pub fn new(bytes_per_sec: u64) -> Self {
        Self {
            bytes_per_sec: Arc::new(AtomicU64::new(bytes_per_sec)),
            state: Arc::new(Mutex::new(BucketState {
                tokens: bytes_per_sec as f64,
                last_refill: Instant::now(),
            })),
        }
    }

    pub fn unlimited() -> Self {
        Self::new(0)
    }

    pub fn set_limit(&self, bytes_per_sec: u64) {
        self.bytes_per_sec.store(bytes_per_sec, Ordering::Relaxed);
    }

    pub fn limit(&self) -> u64 {
        self.bytes_per_sec.load(Ordering::Relaxed)
    }

    /// Consumes `bytes` from the bucket, sleeping if necessary to stay within the rate limit.
    pub async fn acquire(&self, bytes: usize) {
        let mut remaining = bytes as f64;
        while remaining > 0.0 {
            let rate = self.bytes_per_sec.load(Ordering::Relaxed);
            if rate == 0 {
                return;
            }
            let rate_f = rate as f64;
            let burst = rate_f.max(64.0 * 1024.0);

            let wait = {
                let mut st = self.state.lock().await;
                let now = Instant::now();
                let elapsed = now.duration_since(st.last_refill).as_secs_f64();
                st.last_refill = now;
                st.tokens = (st.tokens + elapsed * rate_f).min(burst);

                let take = remaining.min(burst);
                if st.tokens >= take {
                    st.tokens -= take;
                    remaining -= take;
                    None
                } else {
                    let deficit = take - st.tokens;
                    let secs = (deficit / rate_f).min(1.0);
                    Some(Duration::from_secs_f64(secs))
                }
            };

            if let Some(dur) = wait {
                tokio::time::sleep(dur).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unlimited_returns_immediately() {
        let limiter = SpeedLimiter::unlimited();
        let start = Instant::now();
        limiter.acquire(10_000_000).await;
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn limited_throttles_sustained_bytes() {
        let limiter = SpeedLimiter::new(200_000);
        // Drain initial burst.
        limiter.acquire(200_000).await;
        let start = Instant::now();
        limiter.acquire(40_000).await;
        assert!(start.elapsed() >= Duration::from_millis(120));
    }
}
