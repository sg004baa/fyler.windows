use std::time::{Duration, Instant};

/// Adaptive delay between bounded index batches. Query backlog gets priority;
/// otherwise CPU activity and low storage apply backpressure.
#[derive(Debug)]
pub struct BuildLoad {
    idle_since: Option<Instant>,
    delay: Duration,
    parked: Duration,
    cpu_times: Option<(u64, u64, u64)>,
}

impl Default for BuildLoad {
    fn default() -> Self {
        Self::new()
    }
}

impl BuildLoad {
    pub fn new() -> Self {
        Self {
            idle_since: None,
            delay: Duration::ZERO,
            parked: Duration::ZERO,
            cpu_times: None,
        }
    }

    /// Time actually spent waiting for adaptive build pacing.
    pub fn parked_duration(&self) -> Duration {
        self.parked
    }

    /// Pace after a completed batch, never while a query is waiting.
    pub fn after_batch(&mut self, pending_query: bool, free_bytes: u64) -> anyhow::Result<()> {
        let now = Instant::now();
        let cpu = sample_cpu_busy(&mut self.cpu_times, system_times()?);
        let pressure = if free_bytes < 512 * 1024 * 1024 {
            Some(1.0)
        } else {
            cpu
        };
        if let Some(pressure) = pressure {
            self.delay = adjust_delay(self.delay, &mut self.idle_since, pressure, now);
        }

        if !pending_query && !self.delay.is_zero() {
            let parked = Instant::now();
            std::thread::park_timeout(self.delay);
            self.parked += parked.elapsed();
        }
        Ok(())
    }
}

fn adjust_delay(
    delay: Duration,
    idle_since: &mut Option<Instant>,
    pressure: f32,
    now: Instant,
) -> Duration {
    if pressure >= 0.80 {
        *idle_since = None;
        (delay + Duration::from_millis(10)).min(Duration::from_millis(100))
    } else {
        let idle = idle_since.get_or_insert(now);
        if now.duration_since(*idle) >= Duration::from_secs(2) {
            *idle_since = Some(now);
            let relaxed = delay / 2;
            if relaxed <= Duration::from_millis(5) {
                Duration::ZERO
            } else {
                relaxed
            }
        } else {
            delay
        }
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
struct FileTime {
    low: u32,
    high: u32,
}

impl FileTime {
    fn ticks(self) -> u64 {
        u64::from(self.high) << 32 | u64::from(self.low)
    }
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetSystemTimes(idle: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
}

fn system_times() -> anyhow::Result<(u64, u64, u64)> {
    let (mut idle, mut kernel, mut user) = (
        FileTime { low: 0, high: 0 },
        FileTime { low: 0, high: 0 },
        FileTime { low: 0, high: 0 },
    );
    // SAFETY: GetSystemTimes writes one FILETIME to each valid pointer.
    anyhow::ensure!(
        unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } != 0,
        "could not sample system CPU times"
    );
    Ok((idle.ticks(), kernel.ticks(), user.ticks()))
}

fn sample_cpu_busy(
    previous: &mut Option<(u64, u64, u64)>,
    current: (u64, u64, u64),
) -> Option<f32> {
    // A discontinuity invalidates the interval, not the new baseline.
    let old = previous.replace(current)?;
    let idle = current.0.checked_sub(old.0)?;
    let kernel = current.1.checked_sub(old.1)?;
    let user = current.2.checked_sub(old.2)?;
    let total = kernel.checked_add(user)?;
    (total != 0 && idle <= total).then(|| (total - idle) as f32 / total as f32)
}

#[cfg(test)]
mod tests {
    use super::{BuildLoad, adjust_delay, sample_cpu_busy};
    use std::time::{Duration, Instant};

    #[test]
    fn cpu_sampling_recovers_on_the_next_interval_after_a_counter_reset() {
        for old in [(11, 20, 30), (10, 21, 30), (10, 20, 31), (10, 20, 30)] {
            let mut previous = Some(old);
            assert_eq!(sample_cpu_busy(&mut previous, (10, 20, 30)), None);
            assert_eq!(sample_cpu_busy(&mut previous, (12, 24, 34)), Some(0.75));
        }
    }

    #[test]
    fn idle_counter_reset_does_not_abort_a_build_or_disable_storage_pacing() {
        let mut load = BuildLoad::new();
        load.cpu_times = Some((u64::MAX, 0, 0));
        load.after_batch(true, 0).unwrap();
        assert!(!load.delay.is_zero());
        assert!(load.parked_duration().is_zero());
    }

    #[test]
    fn high_cpu_pressure_adds_a_bounded_delay() {
        let now = Instant::now();
        let mut idle_since = None;
        let delay = adjust_delay(Duration::ZERO, &mut idle_since, 0.9, now);
        assert_eq!(delay, Duration::from_millis(10));
    }

    #[test]
    fn idle_resource_window_halves_pressure_delay() {
        let now = Instant::now();
        let mut idle_since = Some(now - Duration::from_secs(3));
        let delay = adjust_delay(Duration::from_millis(50), &mut idle_since, 0.1, now);
        assert_eq!(delay, Duration::from_millis(25));
    }

    #[test]
    fn sustained_idle_windows_halve_delay_and_clear_small_remainder() {
        let now = Instant::now();
        let mut idle_since = Some(now - Duration::from_secs(2));
        let delay = adjust_delay(Duration::from_millis(80), &mut idle_since, 0.1, now);
        assert_eq!(delay, Duration::from_millis(40));
        let next_window = now + Duration::from_secs(2);
        let delay = adjust_delay(delay, &mut idle_since, 0.1, next_window);
        assert_eq!(delay, Duration::from_millis(20));
        let next_window = next_window + Duration::from_secs(2);
        let delay = adjust_delay(delay, &mut idle_since, 0.1, next_window);
        assert_eq!(delay, Duration::from_millis(10));
        let next_window = next_window + Duration::from_secs(2);
        let delay = adjust_delay(delay, &mut idle_since, 0.1, next_window);
        assert_eq!(delay, Duration::ZERO);
    }

    #[test]
    fn pressure_interrupts_idle_recovery_window() {
        let now = Instant::now();
        let mut idle_since = Some(now - Duration::from_secs(1));
        let delay = adjust_delay(Duration::from_millis(80), &mut idle_since, 0.9, now);
        assert_eq!(delay, Duration::from_millis(90));
        assert!(idle_since.is_none());
        let resumed_idle = now + Duration::from_secs(1);
        let delay = adjust_delay(
            delay,
            &mut idle_since,
            0.1,
            resumed_idle + Duration::from_secs(1),
        );
        assert_eq!(delay, Duration::from_millis(90));
        let next_window = resumed_idle + Duration::from_secs(3);
        let delay = adjust_delay(delay, &mut idle_since, 0.1, next_window);
        assert_eq!(delay, Duration::from_millis(45));
    }

    #[test]
    fn moderate_cpu_pressure_eventually_releases_build_delay() {
        let now = Instant::now();
        let mut idle_since = None;
        let first = adjust_delay(Duration::from_millis(80), &mut idle_since, 0.6, now);
        assert_eq!(first, Duration::from_millis(80));
        let recovered = adjust_delay(first, &mut idle_since, 0.6, now + Duration::from_secs(2));
        assert_eq!(recovered, Duration::from_millis(40));
    }
}
