use std::{
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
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

/// Dynamic QoS bandwidth governor for background file transfer & folder sync.
///
/// - When `active_streams() == 0`, transfers are uncapped and `acquire()` returns immediately.
/// - When a remote desktop or OBS stream is active, traffic is throttled to `active_ceiling_bps`
///   and dynamically backs off toward `floor_bps` if UDP media RTT jumps (`> 2ms`) or loss exceeds `0.1%`.
pub struct BandwidthGovernor {
    active_streams: AtomicU32,
    active_ceiling_bps: AtomicU64,
    effective_limit_bps: AtomicU64,
    floor_bps: u64,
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
            floor_bps: floor,
            bucket: Mutex::new(BucketState {
                tokens_bytes: DEFAULT_BURST_BYTES,
                last_refill: Instant::now(),
            }),
        }
    }

    pub fn add_active_stream(&self) -> u32 {
        self.active_streams.fetch_add(1, Ordering::SeqCst) + 1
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

    /// Adjusts the active stream ceiling based on observed UDP media RTT delta and packet loss.
    pub fn report_media_metrics(&self, rtt_delta_us: u64, loss_ppm: u32) {
        let ceiling = self.active_ceiling_bps.load(Ordering::Relaxed);
        let current = self.effective_limit_bps.load(Ordering::Relaxed);

        let next = if rtt_delta_us > 2_000 || loss_ppm > 1_000 {
            (current / 2).max(self.floor_bps)
        } else {
            // Smoothly recover by +25% toward ceiling when media health is clean.
            (current.saturating_add(current / 4)).min(ceiling)
        };
        self.effective_limit_bps.store(next, Ordering::Relaxed);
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
