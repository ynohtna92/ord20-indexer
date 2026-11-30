//! In-memory telemetry only. No writes to the index or undo journal.
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const WINDOW: Duration = Duration::from_secs(60);
const WARMUP_SECONDS: f64 = 5.0;

#[derive(Clone, Debug)]
struct Sample {
    at: Instant,
    height: Option<u32>,
    source_tip: Option<u32>,
    bytes: u64,
}

#[derive(Clone, Debug)]
pub struct ProgressTracker {
    started: Instant,
    started_unix: u64,
    source_bytes: Arc<AtomicU64>,
    initial_bytes: u64,
    committed_blocks: u64,
    nominal_tip_rate: f64,
    samples: VecDeque<Sample>,
}

pub struct ProgressState<'a> {
    pub start_height: u32,
    pub indexed_height: Option<u32>,
    pub indexed_block_timestamp: Option<u32>,
    pub source_tip: Option<u32>,
    pub phase: &'a str,
    pub source_online: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProgressSnapshot {
    #[serde(default)]
    pub initial_sync: Option<crate::sync_time::InitialSync>,
    pub start_height: u32,
    pub indexed_height: Option<u32>,
    #[serde(default)]
    pub indexed_block_timestamp: Option<u32>,
    #[serde(default)]
    pub indexed_block_time: Option<String>,
    pub source_tip: Option<u32>,
    pub indexed_blocks: u64,
    pub total_blocks: Option<u64>,
    pub remaining_blocks: Option<u64>,
    pub progress_percent: Option<f64>,
    pub started_at_unix_seconds: u64,
    pub elapsed_seconds: u64,
    pub session_committed_blocks: u64,
    pub average_blocks_per_second: f64,
    pub rate_window_seconds: f64,
    pub blocks_per_second: f64,
    pub data_received_bytes: u64,
    pub bytes_per_second: f64,
    pub tip_growth_blocks_per_second: f64,
    pub net_catchup_blocks_per_second: f64,
    pub eta_status: String,
    pub eta_seconds: Option<u64>,
    pub estimated_catchup_at_unix_seconds: Option<u64>,
}

pub fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn block_time(timestamp: u32) -> String {
    // Every u32 Unix timestamp is within jiff's supported range.
    jiff::Timestamp::from_second(i64::from(timestamp))
        .expect("u32 Unix timestamp")
        .to_string()
}

fn count_blocks(height: Option<u32>, start: u32) -> u64 {
    height
        .and_then(|height| height.checked_sub(start))
        .map(|distance| u64::from(distance) + 1)
        .unwrap_or(0)
}

impl Default for ProgressTracker {
    fn default() -> Self {
        Self::new(Arc::new(AtomicU64::new(0)), 0.0)
    }
}

impl ProgressTracker {
    pub fn new(source_bytes: Arc<AtomicU64>, nominal_tip_rate: f64) -> Self {
        Self {
            started: Instant::now(),
            started_unix: unix_seconds(),
            initial_bytes: source_bytes.load(Ordering::Relaxed),
            source_bytes,
            committed_blocks: 0,
            nominal_tip_rate,
            samples: VecDeque::new(),
        }
    }

    pub fn block_committed(&mut self) {
        self.committed_blocks += 1;
    }

    pub fn reset_window(&mut self) {
        self.samples.clear();
    }

    pub fn sample(&mut self, now: Instant, height: Option<u32>, source_tip: Option<u32>) {
        if self
            .samples
            .back()
            .is_some_and(|previous| height < previous.height || source_tip < previous.source_tip)
        {
            self.reset_window();
        }
        self.samples.push_back(Sample {
            at: now,
            height,
            source_tip,
            bytes: self.source_bytes.load(Ordering::Relaxed),
        });
        while self.samples.len() > 1
            && (self.samples.len() > 64
                || now.saturating_duration_since(self.samples.front().expect("sample exists").at)
                    > WINDOW)
        {
            self.samples.pop_front();
        }
    }

    pub fn snapshot(&self, state: ProgressState<'_>) -> ProgressSnapshot {
        self.snapshot_at(Instant::now(), unix_seconds(), state)
    }

    fn snapshot_at(&self, now: Instant, unix: u64, state: ProgressState<'_>) -> ProgressSnapshot {
        let elapsed = now.saturating_duration_since(self.started);
        let bytes = self.source_bytes.load(Ordering::Relaxed);
        let indexed = count_blocks(state.indexed_height, state.start_height);
        let total = state
            .source_tip
            .map(|height| count_blocks(Some(height), state.start_height));
        let remaining = total.map(|total| total.saturating_sub(indexed));
        let percent = total.map(|total| {
            if total == 0 {
                0.0
            } else {
                100.0 * indexed.min(total) as f64 / total as f64
            }
        });
        let mut window = 0.0;
        let mut blocks_rate = 0.0;
        let mut byte_rate = 0.0;
        let mut observed_growth: f64 = 0.0;
        if let Some(first) = self.samples.front() {
            window = now.saturating_duration_since(first.at).as_secs_f64();
            if window > 0.0 {
                blocks_rate = indexed.saturating_sub(count_blocks(first.height, state.start_height))
                    as f64
                    / window;
                byte_rate = bytes.saturating_sub(first.bytes) as f64 / window;
                if let (Some(before), Some(after)) = (first.source_tip, state.source_tip) {
                    observed_growth = after.saturating_sub(before) as f64 / window;
                }
            }
        }
        if state.phase != "indexing" {
            blocks_rate = 0.0;
        }
        let growth = self.nominal_tip_rate.max(observed_growth);
        let net_rate = blocks_rate - growth;
        let (eta_status, eta) = if !state.source_online {
            ("source_offline", None)
        } else if !matches!(state.phase, "indexing" | "tip") || remaining.is_none() {
            ("unavailable", None)
        } else if remaining == Some(0) {
            ("caught_up", Some(0))
        } else if window < WARMUP_SECONDS {
            ("warming_up", None)
        } else if blocks_rate <= 0.0 {
            ("stalled", None)
        } else if net_rate <= 0.0 {
            ("not_gaining", None)
        } else {
            let seconds = (remaining.unwrap_or(0) as f64 / net_rate).ceil();
            if seconds.is_finite() && seconds < u64::MAX as f64 {
                ("estimating", Some(seconds as u64))
            } else {
                ("unavailable", None)
            }
        };
        ProgressSnapshot {
            initial_sync: None,
            start_height: state.start_height,
            indexed_height: state.indexed_height,
            indexed_block_timestamp: state.indexed_block_timestamp,
            indexed_block_time: state.indexed_block_timestamp.map(block_time),
            source_tip: state.source_tip,
            indexed_blocks: indexed,
            total_blocks: total,
            remaining_blocks: remaining,
            progress_percent: percent,
            started_at_unix_seconds: self.started_unix,
            elapsed_seconds: elapsed.as_secs(),
            session_committed_blocks: self.committed_blocks,
            average_blocks_per_second: if elapsed.is_zero() {
                0.0
            } else {
                self.committed_blocks as f64 / elapsed.as_secs_f64()
            },
            rate_window_seconds: window,
            blocks_per_second: blocks_rate,
            data_received_bytes: bytes.saturating_sub(self.initial_bytes),
            bytes_per_second: byte_rate,
            tip_growth_blocks_per_second: growth,
            net_catchup_blocks_per_second: net_rate,
            eta_status: eta_status.to_string(),
            eta_seconds: eta,
            estimated_catchup_at_unix_seconds: eta.and_then(|seconds| unix.checked_add(seconds)),
        }
    }
}

fn duration(seconds: u64) -> String {
    let days = seconds / 86_400;
    let clock = format!(
        "{:02}:{:02}:{:02}",
        (seconds / 3600) % 24,
        (seconds / 60) % 60,
        seconds % 60
    );
    if days == 0 {
        clock
    } else {
        format!("{days}d {clock}")
    }
}

fn size(mut bytes: f64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut unit = 0;
    while bytes >= 1024.0 && unit < units.len() - 1 {
        bytes /= 1024.0;
        unit += 1;
    }
    format!("{bytes:.2} {}", units[unit])
}

impl ProgressSnapshot {
    pub fn summary(&self, phase: &str) -> String {
        self.display(phase).replace('\n', " | ")
    }

    pub fn display(&self, phase: &str) -> String {
        let percent = self
            .progress_percent
            .map(|value| format!("{value:.2}%"))
            .unwrap_or_else(|| "unknown".into());
        let height = self
            .indexed_height
            .map(|height| height.to_string())
            .unwrap_or_else(|| "none".into());
        let target = self
            .source_tip
            .map(|height| height.to_string())
            .unwrap_or_else(|| "unknown".into());
        let remaining = self
            .remaining_blocks
            .map(|blocks| blocks.to_string())
            .unwrap_or_else(|| "unknown".into());
        let eta = self
            .eta_seconds
            .map(duration)
            .unwrap_or_else(|| self.eta_status.replace('_', " "));
        let time = self.indexed_block_time.as_deref().unwrap_or("none");
        let mut display = format!("State: {phase}  Height: {height}/{target}\nLast block: {time}\nReplay: {percent}  Remaining: {remaining} blocks  Elapsed: {}\nRate: {:.3} blocks/s  Download: {}/s  Received: {}\nETA: {eta}  (recent {:.0}s throughput)", duration(self.elapsed_seconds), self.blocks_per_second, size(self.bytes_per_second), size(self.data_received_bytes as f64), self.rate_window_seconds);
        if let Some(sync) = &self.initial_sync {
            let state = if sync.complete {
                "complete"
            } else {
                "in progress"
            };
            let scope = if sync.full_history {
                "full replay".into()
            } else {
                format!("observed from height {}", sync.observed_from_height)
            };
            display.push_str(&format!(
                "\nInitial sync: {} ({state}; {scope})",
                duration(sync.elapsed_seconds)
            ));
        }
        display
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(height: u32, tip: u32) -> ProgressState<'static> {
        ProgressState {
            start_height: 100,
            indexed_height: Some(height),
            indexed_block_timestamp: Some(1_704_340_143),
            source_tip: Some(tip),
            phase: "indexing",
            source_online: true,
        }
    }

    #[test]
    fn resumed_progress_uses_ordinal_range_and_rates_use_only_this_session() {
        let counter = Arc::new(AtomicU64::new(500));
        let mut tracker = ProgressTracker::new(counter.clone(), 0.0);
        let now = tracker.started;
        tracker.sample(now, Some(149), Some(199));
        counter.store(2500, Ordering::Relaxed);
        for _ in 0..10 {
            tracker.block_committed();
        }
        let result = tracker.snapshot_at(now + Duration::from_secs(10), 1000, state(159, 199));
        assert_eq!(result.indexed_blocks, 60);
        assert_eq!(result.progress_percent, Some(60.0));
        assert_eq!(result.blocks_per_second, 1.0);
        assert_eq!(result.bytes_per_second, 200.0);
        assert_eq!(result.data_received_bytes, 2000);
        assert_eq!(result.average_blocks_per_second, 1.0);
        assert_eq!(result.eta_seconds, Some(40));
        assert_eq!(result.estimated_catchup_at_unix_seconds, Some(1040));
        assert!(result.display("indexing").contains("Elapsed: 00:00:10"));
    }

    #[test]
    fn moving_tip_and_stalls_do_not_produce_false_catchup_estimates() {
        let mut tracker = ProgressTracker::default();
        let now = tracker.started;
        tracker.sample(now, Some(109), Some(199));
        let fast_tip = tracker.snapshot_at(now + Duration::from_secs(10), 1000, state(119, 219));
        assert_eq!(fast_tip.eta_status, "not_gaining");
        assert_eq!(fast_tip.eta_seconds, None);
        let stalled = tracker.snapshot_at(now + Duration::from_secs(10), 1000, state(109, 199));
        assert_eq!(stalled.eta_status, "stalled");
        let growing = tracker.snapshot_at(now + Duration::from_secs(10), 1000, state(129, 209));
        assert_eq!(growing.eta_seconds, Some(80));
        let warm = tracker.snapshot_at(now + Duration::from_secs(1), 1000, state(110, 199));
        assert_eq!(warm.eta_status, "warming_up");
        let caught_up = tracker.snapshot_at(now + Duration::from_secs(10), 1000, state(199, 199));
        assert_eq!(caught_up.eta_seconds, Some(0));
    }

    #[test]
    fn recovery_and_offline_states_hide_eta_and_reorgs_reset_the_window() {
        let mut tracker = ProgressTracker::default();
        let now = tracker.started;
        tracker.sample(now, Some(149), Some(199));
        let mut recovery = state(159, 199);
        recovery.phase = "recovering";
        let result = tracker.snapshot_at(now + Duration::from_secs(10), 1000, recovery);
        assert_eq!(result.eta_seconds, None);
        assert_eq!(result.blocks_per_second, 0.0);
        let mut offline = state(159, 199);
        offline.source_online = false;
        assert_eq!(
            tracker
                .snapshot_at(now + Duration::from_secs(10), 1000, offline)
                .eta_status,
            "source_offline"
        );
        tracker.sample(now + Duration::from_secs(10), Some(139), Some(199));
        assert_eq!(tracker.samples.len(), 1);
        assert_eq!(
            tracker
                .snapshot_at(now + Duration::from_secs(11), 1000, state(140, 199))
                .eta_status,
            "warming_up"
        );
    }

    #[test]
    fn rolling_window_is_bounded_and_a_stall_ages_out_previous_speed() {
        let mut tracker = ProgressTracker::default();
        let now = tracker.started;
        for second in 0..=120 {
            tracker.sample(
                now + Duration::from_secs(second),
                Some(149 + second.min(20) as u32),
                Some(199),
            );
        }
        assert!(tracker.samples.len() <= 64);
        let result = tracker.snapshot_at(now + Duration::from_secs(120), 1000, state(169, 199));
        assert_eq!(result.blocks_per_second, 0.0);
        assert_eq!(result.eta_status, "stalled");
        assert!(result.rate_window_seconds <= 60.0);
    }
}
