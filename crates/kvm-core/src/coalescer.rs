use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::time::Duration;

/// Classified local network condition driving adaptive mouse flush frequency.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum NetworkQuality {
    /// Wired gigabit Ethernet: 1000 Hz flush target (1 ms interval).
    Ethernet,
    /// Healthy Wi-Fi: 500 Hz flush target (2 ms interval).
    WifiGood,
    /// Congested or high-jitter Wi-Fi: 250 Hz flush target (4 ms interval).
    WifiJitter,
}

impl NetworkQuality {
    /// Target flush rate in packets per second.
    pub const fn target_rate_hz(self) -> u32 {
        match self {
            Self::Ethernet => 1000,
            Self::WifiGood => 500,
            Self::WifiJitter => 250,
        }
    }

    /// Interval between scheduled delta drains.
    pub const fn flush_interval(self) -> Duration {
        match self {
            Self::Ethernet => Duration::from_millis(1),
            Self::WifiGood => Duration::from_millis(2),
            Self::WifiJitter => Duration::from_millis(4),
        }
    }

    /// Fraction of raw packets eliminated for a given mouse polling rate (e.g., 8000 Hz -> 0.9375 at 500 Hz).
    pub fn packet_reduction_ratio(self, input_polling_hz: u32) -> f64 {
        let input = input_polling_hz.max(1);
        let target = self.target_rate_hz().min(input);
        f64::from(input - target) / f64::from(input)
    }
}

/// Aggregated mouse movement drained atomically from [`LockFreeDeltaCoalescer`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CoalescedDelta {
    pub dx: i32,
    pub dy: i32,
    pub report_count: u64,
}

impl CoalescedDelta {
    pub const fn is_empty(self) -> bool {
        self.dx == 0 && self.dy == 0 && self.report_count == 0
    }
}

/// Lock-free, zero-allocation atomic accumulator for 1000Hz-8000Hz mouse deltas.
///
/// Designed to be updated directly inside OS low-level input threads without locks,
/// heap allocations, or blocking syscalls so hook timeouts cannot fire.
#[derive(Debug, Default)]
pub struct LockFreeDeltaCoalescer {
    dx: AtomicI32,
    dy: AtomicI32,
    reports: AtomicU64,
}

impl LockFreeDeltaCoalescer {
    pub const fn new() -> Self {
        Self {
            dx: AtomicI32::new(0),
            dy: AtomicI32::new(0),
            reports: AtomicU64::new(0),
        }
    }

    /// Accumulates a raw relative mouse delta `(dx, dy)` using wait-free atomics.
    #[inline]
    pub fn push_delta(&self, dx: i32, dy: i32) {
        if dx != 0 {
            self.dx.fetch_add(dx, Ordering::Relaxed);
        }
        if dy != 0 {
            self.dy.fetch_add(dy, Ordering::Relaxed);
        }
        self.reports.fetch_add(1, Ordering::Release);
    }

    /// Atomically drains accumulated `(dx, dy)` and report count, resetting them to zero.
    ///
    /// Also used as a zero-wait flush immediately before discrete clicks, scroll events, or key presses.
    #[inline]
    pub fn drain(&self) -> CoalescedDelta {
        let dx = self.dx.swap(0, Ordering::AcqRel);
        let dy = self.dy.swap(0, Ordering::AcqRel);
        let report_count = self.reports.swap(0, Ordering::AcqRel);
        CoalescedDelta {
            dx,
            dy,
            report_count,
        }
    }
}
