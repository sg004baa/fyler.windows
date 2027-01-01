use std::time::{Duration, Instant};

/// Adaptive delay between bounded index batches. Query backlog gets priority;
/// otherwise CPU activity, slow batches, and low storage apply backpressure.
#[derive(Debug)]
pub struct BuildLoad {
    last_batch: Instant,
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
            last_batch: Instant::now(),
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
        let elapsed = now.saturating_duration_since(self.last_batch);
        let cpu_busy = sample_cpu_busy(&mut self.cpu_times)?.unwrap_or(0.0);
        let disk_pressure = elapsed > Duration::from_millis(250);
        let storage_pressure = if free_bytes < 512 * 1024 * 1024 {
            1.0
        } else {
            0.0
        };
        self.delay = adjust_delay(
            self.delay,
            &mut self.idle_since,
            cpu_busy.max(storage_pressure),
            disk_pressure,
            now,
        );

        if !pending_query && !self.delay.is_zero() {
            let parked = Instant::now();
            std::thread::park_timeout(self.delay);
            self.parked += parked.elapsed();
        }
        // Exclude the worker's own pacing sleep from the next batch sample.
        self.last_batch = Instant::now();
        Ok(())
    }
}

fn adjust_delay(
    delay: Duration,
    idle_since: &mut Option<Instant>,
    pressure: f32,
    disk_pressure: bool,
    now: Instant,
) -> Duration {
    if pressure >= 0.80 || disk_pressure {
        *idle_since = None;
        (delay + Duration::from_millis(10)).min(Duration::from_millis(100))
    } else if pressure < 0.50 {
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
    } else {
        *idle_since = None;
        delay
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

fn sample_cpu_busy(previous: &mut Option<(u64, u64, u64)>) -> anyhow::Result<Option<f32>> {
    let current = system_times()?;
    let Some(old) = previous.replace(current) else {
        return Ok(None);
    };
    let Some(idle) = current.0.checked_sub(old.0) else {
        anyhow::bail!("system idle CPU counter moved backwards");
    };
    let Some(kernel) = current.1.checked_sub(old.1) else {
        anyhow::bail!("system kernel CPU counter moved backwards");
    };
    let Some(user) = current.2.checked_sub(old.2) else {
        anyhow::bail!("system user CPU counter moved backwards");
    };
    let total = kernel.saturating_add(user);
    Ok((total != 0).then(|| 1.0 - (idle as f32 / total as f32).clamp(0.0, 1.0)))
}

#[cfg(test)]
mod tests {
    use super::adjust_delay;
    use std::time::{Duration, Instant};

    #[test]
    fn resource_pressure_adds_a_bounded_delay() {
        let now = Instant::now();
        let mut idle_since = None;
        let delay = adjust_delay(Duration::ZERO, &mut idle_since, 0.9, false, now);
        assert_eq!(delay, Duration::from_millis(10));
    }

    #[test]
    fn idle_resource_window_halves_pressure_delay() {
        let now = Instant::now();
        let mut idle_since = Some(now - Duration::from_secs(3));
        let delay = adjust_delay(Duration::from_millis(50), &mut idle_since, 0.1, false, now);
        assert_eq!(delay, Duration::from_millis(25));
    }

    #[test]
    fn sustained_idle_windows_halve_delay_and_clear_small_remainder() {
        let now = Instant::now();
        let mut idle_since = Some(now - Duration::from_secs(2));
        let delay = adjust_delay(Duration::from_millis(80), &mut idle_since, 0.1, false, now);
        assert_eq!(delay, Duration::from_millis(40));
        let next_window = now + Duration::from_secs(2);
        let delay = adjust_delay(delay, &mut idle_since, 0.1, false, next_window);
        assert_eq!(delay, Duration::from_millis(20));
        let next_window = next_window + Duration::from_secs(2);
        let delay = adjust_delay(delay, &mut idle_since, 0.1, false, next_window);
        assert_eq!(delay, Duration::from_millis(10));
        let next_window = next_window + Duration::from_secs(2);
        let delay = adjust_delay(delay, &mut idle_since, 0.1, false, next_window);
        assert_eq!(delay, Duration::ZERO);
    }

    #[test]
    fn pressure_interrupts_idle_recovery_window() {
        let now = Instant::now();
        let mut idle_since = Some(now - Duration::from_secs(1));
        let delay = adjust_delay(Duration::from_millis(80), &mut idle_since, 0.6, false, now);
        assert_eq!(delay, Duration::from_millis(80));
        assert!(idle_since.is_none());
        let resumed_idle = now + Duration::from_secs(1);
        let delay = adjust_delay(
            delay,
            &mut idle_since,
            0.1,
            false,
            resumed_idle + Duration::from_secs(1),
        );
        assert_eq!(delay, Duration::from_millis(80));
        let next_window = resumed_idle + Duration::from_secs(3);
        let delay = adjust_delay(delay, &mut idle_since, 0.1, false, next_window);
        assert_eq!(delay, Duration::from_millis(40));
    }

    #[test]
    fn a_slow_disk_batch_adds_pressure_without_unbounded_throttle() {
        let now = Instant::now();
        let mut idle_since = Some(now - Duration::from_secs(3));
        let delay = adjust_delay(Duration::from_millis(100), &mut idle_since, 0.1, true, now);
        assert_eq!(delay, Duration::from_millis(100));
        assert!(idle_since.is_none());
    }
}
