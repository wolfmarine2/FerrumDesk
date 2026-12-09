use std::time::{Duration, Instant};

use fdp_protocol::ServerStats;

/// Rolling telemetry tracker for frame rate, capture/encode timing, dirty tile ratio, and kbps.
pub struct MetricsTracker {
    window_start: Instant,
    frames_in_window: u32,
    total_frames: u64,
    bytes_in_window: u64,
    capture_us_sum: u64,
    encode_us_sum: u64,
    dirty_tiles_sum: u64,
    total_tiles_sum: u64,
}

impl Default for MetricsTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricsTracker {
    pub fn new() -> Self {
        Self {
            window_start: Instant::now(),
            frames_in_window: 0,
            total_frames: 0,
            bytes_in_window: 0,
            capture_us_sum: 0,
            encode_us_sum: 0,
            dirty_tiles_sum: 0,
            total_tiles_sum: 0,
        }
    }

    pub fn record_frame(
        &mut self,
        capture_us: u64,
        encode_us: u64,
        encoded_bytes: usize,
        dirty_tiles: usize,
        total_tiles: usize,
    ) {
        self.frames_in_window += 1;
        self.total_frames += 1;
        self.bytes_in_window += encoded_bytes as u64;
        self.capture_us_sum += capture_us;
        self.encode_us_sum += encode_us;
        self.dirty_tiles_sum += dirty_tiles as u64;
        self.total_tiles_sum += total_tiles as u64;
    }

    /// Emit a [`ServerStats`] snapshot when at least `interval` has elapsed, resetting window counters.
    pub fn maybe_snapshot(
        &mut self,
        interval: Duration,
        backend_name: &str,
    ) -> Option<ServerStats> {
        let elapsed = self.window_start.elapsed();
        if elapsed < interval {
            return None;
        }
        let secs = elapsed.as_secs_f64().max(0.001);
        let fps_x10 = ((self.frames_in_window as f64 / secs) * 10.0)
            .round()
            .min(u16::MAX as f64) as u16;
        let kbps = (((self.bytes_in_window as f64) * 8.0) / 1000.0 / secs)
            .round()
            .min(u32::MAX as f64) as u32;
        let denom = u64::from(self.frames_in_window.max(1));
        let capture_us = (self.capture_us_sum / denom).min(u64::from(u32::MAX)) as u32;
        let encode_us = (self.encode_us_sum / denom).min(u64::from(u32::MAX)) as u32;
        let dirty_pct = (self.dirty_tiles_sum * 100)
            .checked_div(self.total_tiles_sum)
            .map(|v| v.min(100) as u8)
            .unwrap_or(0);

        self.window_start = Instant::now();
        self.frames_in_window = 0;
        self.bytes_in_window = 0;
        self.capture_us_sum = 0;
        self.encode_us_sum = 0;
        self.dirty_tiles_sum = 0;
        self.total_tiles_sum = 0;

        Some(ServerStats {
            fps_x10,
            capture_us,
            encode_us,
            kbps,
            dirty_tile_ratio_pct: dirty_pct,
            frames_sent: self.total_frames,
            backend_name: backend_name.to_string(),
            encoder_name: String::new(),
        })
    }
}
