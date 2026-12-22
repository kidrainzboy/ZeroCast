use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use tokio::sync::Mutex;

const DEFAULT_ACTIVE_CEILING_BPS: u64 = 10_000_000; // 10 Mbps
const DEFAULT_FLOOR_BPS: u64 = 1_000_000; // 1 Mbps
const DEFAULT_BURST_BYTES: f64 = 128.0 * 1024.0;

struct BucketState {
    tokens_bytes: f64,
    last_refill: Instant,
}

/// RAII guard that increments `BandwidthGovernor::active_streams` on creation
/// and decrements it on drop (including early returns, panics, and task aborts).
pub struct ActiveStreamGuard {
    governor: Arc<BandwidthGovernor>,
}

impl Drop for ActiveStreamGuard {
    fn drop(&mut self) {
        self.governor.remove_active_stream();
    }
}

/// Dynamic QoS bandwidth governor for background file transfer & folder sync.
///
/// - When `active_streams() == 0`, transfers are uncapped and `acquire()` returns immediately.
/// - When a remote desktop or OBS stream is active, traffic is throttled to `active_ceiling_bps`.
pub struct BandwidthGovernor {
    active_streams: AtomicU32,
    active_ceiling_bps: AtomicU64,
    effective_limit_bps: AtomicU64,
    bucket: Mutex<BucketState>,
}

impl Default for BandwidthGovernor {
    fn default() -> Self {
        Self::new(DEFAULT_ACTIVE_CEILING_BPS, DEFAULT_FLOOR_BPS)
    }
}

impl BandwidthGovernor {
    pub fn new(active_ceiling_bps: u64, floor_bps: u64) -> Self {
        let floor = floor_bps.max(64_000);
        let ceiling = active_ceiling_bps.max(floor);
        Self {
            active_streams: AtomicU32::new(0),
            active_ceiling_bps: AtomicU64::new(ceiling),
            effective_limit_bps: AtomicU64::new(ceiling),
            bucket: Mutex::new(BucketState {
                tokens_bytes: DEFAULT_BURST_BYTES,
                last_refill: Instant::now(),
            }),
        }
    }

    pub fn add_active_stream(&self) -> u32 {
        self.active_streams.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn track_active_stream(self: &Arc<Self>) -> ActiveStreamGuard {
        self.add_active_stream();
        ActiveStreamGuard {
            governor: Arc::clone(self),
        }
    }

    pub fn remove_active_stream(&self) -> u32 {
        let mut cur = self.active_streams.load(Ordering::SeqCst);
        let now = loop {
            let next = cur.saturating_sub(1);
            match self.active_streams.compare_exchange_weak(
                cur,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break next,
                Err(actual) => cur = actual,
            }
        };
        if now == 0 {
            let ceiling = self.active_ceiling_bps.load(Ordering::Relaxed);
            self.effective_limit_bps.store(ceiling, Ordering::Relaxed);
        }
        now
    }

    pub fn active_streams(&self) -> u32 {
        self.active_streams.load(Ordering::Acquire)
    }

    /// Returns `None` when idle (uncapped), or `Some(bits_per_sec)` when streams are active.
    pub fn effective_limit_bps(&self) -> Option<u64> {
        if self.active_streams() == 0 {
            None
        } else {
            Some(self.effective_limit_bps.load(Ordering::Relaxed))
        }
    }

    /// Acquires permission to send `bytes` on a background transfer/sync stream.
    pub async fn acquire(&self, bytes: usize) {
        if self.active_streams() == 0 || bytes == 0 {
            return;
        }

        let mut remaining = bytes as f64;
        loop {
            let Some(bps) = self.effective_limit_bps() else {
                return;
            };
            let bytes_per_sec = (bps as f64 / 8.0).max(1_024.0);
            let max_burst = (bytes_per_sec * 0.25).clamp(4_096.0, DEFAULT_BURST_BYTES);

            let wait_duration = {
                let mut state = self.bucket.lock().await;
                let now = Instant::now();
                let elapsed = now.duration_since(state.last_refill).as_secs_f64();
                state.last_refill = now;
                state.tokens_bytes = (state.tokens_bytes + elapsed * bytes_per_sec).min(max_burst);

                if state.tokens_bytes >= remaining {
                    state.tokens_bytes -= remaining;
                    return;
                }

                if state.tokens_bytes > 0.0 {
                    remaining -= state.tokens_bytes;
                    state.tokens_bytes = 0.0;
                }

                let needed = remaining.min(max_burst);
                Duration::from_secs_f64(needed / bytes_per_sec)
            };

            tokio::time::sleep(wait_duration).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_stream_guard_decrements_on_drop_and_unwind() {
        let gov = Arc::new(BandwidthGovernor::default());
        assert_eq!(gov.active_streams(), 0);
        assert_eq!(gov.effective_limit_bps(), None);

        {
            let _g1 = gov.track_active_stream();
            assert_eq!(gov.active_streams(), 1);
            assert!(gov.effective_limit_bps().is_some());
            {
                let _g2 = gov.track_active_stream();
                assert_eq!(gov.active_streams(), 2);
            }
            assert_eq!(gov.active_streams(), 1);
        }
        assert_eq!(gov.active_streams(), 0);
        assert_eq!(gov.effective_limit_bps(), None);

        let gov_unwind = Arc::clone(&gov);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _g = gov_unwind.track_active_stream();
            assert_eq!(gov_unwind.active_streams(), 1);
            panic!("simulated stream panic");
        }));
        assert!(res.is_err());
        assert_eq!(gov.active_streams(), 0);
    }
}
