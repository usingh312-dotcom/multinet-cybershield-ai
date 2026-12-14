use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{Mutex, Notify};
use tokio::time::{Duration, Instant};

#[derive(Debug)]
struct BucketState {
    tokens: f64,
    last_refill: Instant,
}

/// Thread-safe, dynamically updatable token-bucket rate limiter shared across
/// all concurrent workers of a download (and optionally globally across downloads).
#[derive(Debug, Clone)]
pub struct SharedTokenBucket {
    bytes_per_sec: Arc<AtomicU64>,
    state: Arc<Mutex<BucketState>>,
    notify: Arc<Notify>,
}

impl SharedTokenBucket {
    /// Creates a new token bucket. `0` disables throttling (unlimited).
    pub fn new(bytes_per_sec: u64) -> Self {
        let cap = burst_capacity(bytes_per_sec);
        Self {
            bytes_per_sec: Arc::new(AtomicU64::new(bytes_per_sec)),
            state: Arc::new(Mutex::new(BucketState {
                tokens: cap,
                last_refill: Instant::now(),
            })),
            notify: Arc::new(Notify::new()),
        }
    }

    pub fn rate_bps(&self) -> u64 {
        self.bytes_per_sec.load(Ordering::Acquire)
    }

    /// Updates the rate dynamically without restarting active transfers.
    pub async fn set_rate_bps(&self, new_bytes_per_sec: u64) {
        self.bytes_per_sec.store(new_bytes_per_sec, Ordering::Release);
        {
            let mut st = self.state.lock().await;
            let cap = burst_capacity(new_bytes_per_sec);
            if st.tokens > cap {
                st.tokens = cap;
            }
            st.last_refill = Instant::now();
        }
        self.notify.notify_waiters();
    }

    /// Waits until `requested_bytes` are permitted under the configured rate.
    /// Splits large chunks internally so a live rate update takes effect rapidly.
    pub async fn acquire(&self, mut requested_bytes: usize) {
        if requested_bytes == 0 {
            return;
        }
        while requested_bytes > 0 {
            let rate = self.bytes_per_sec.load(Ordering::Acquire);
            if rate == 0 {
                return;
            }
            let max_slice = (burst_capacity(rate) as usize).max(4096);
            let step = requested_bytes.min(max_slice);

            let wait_for = {
                let mut st = self.state.lock().await;
                let now = Instant::now();
                let elapsed = now.saturating_duration_since(st.last_refill).as_secs_f64();
                let cap = burst_capacity(rate);
                st.tokens = (st.tokens + elapsed * (rate as f64)).min(cap);
                st.last_refill = now;

                if st.tokens >= step as f64 {
                    st.tokens -= step as f64;
                    None
                } else {
                    let deficit = (step as f64) - st.tokens;
                    // Deduct now so multiple waiters serialize cleanly at the target rate.
                    st.tokens -= step as f64;
                    let secs = (deficit / (rate as f64)).max(0.001);
                    Some(Duration::from_secs_f64(secs.min(1.0)))
                }
            };

            if let Some(delay) = wait_for {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = self.notify.notified() => {}
                }
            }
            requested_bytes -= step;
        }
    }
}

fn burst_capacity(bytes_per_sec: u64) -> f64 {
    if bytes_per_sec == 0 {
        return 0.0;
    }
    ((bytes_per_sec as f64) * 0.25).clamp(16_384.0, 512_000.0)
}
