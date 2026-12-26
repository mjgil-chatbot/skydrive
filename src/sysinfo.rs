// 0BSD — see LICENSE.
//! Tiny self-measurement helpers for `doctor` (§19 publishes measured numbers).

#[derive(Debug, Clone, Copy)]
pub struct Sample {
    /// User + system CPU time consumed by this process so far, in seconds.
    pub cpu_seconds: Option<f64>,
    /// Peak resident set size in bytes.
    pub peak_rss_bytes: Option<u64>,
}

pub fn sample() -> Sample {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } == 0;
    if !ok {
        return Sample {
            cpu_seconds: None,
            peak_rss_bytes: None,
        };
    }
    let cpu_seconds = usage.ru_utime.tv_sec as f64
        + usage.ru_utime.tv_usec as f64 / 1e6
        + usage.ru_stime.tv_sec as f64
        + usage.ru_stime.tv_usec as f64 / 1e6;
    // ru_maxrss is bytes on macOS and kilobytes on Linux.
    #[cfg(target_os = "macos")]
    let peak_rss_bytes = Some(usage.ru_maxrss as u64);
    #[cfg(not(target_os = "macos"))]
    let peak_rss_bytes = Some((usage.ru_maxrss as u64).saturating_mul(1024));
    Sample {
        cpu_seconds: Some(cpu_seconds),
        peak_rss_bytes,
    }
}

/// CPU percent of this process over `window_ms`, plus the peak RSS seen.
pub fn measure(window_ms: u64) -> (Option<f64>, Option<f64>) {
    let first = sample();
    let start = std::time::Instant::now();
    std::thread::sleep(std::time::Duration::from_millis(window_ms));
    let second = sample();
    let elapsed = start.elapsed().as_secs_f64().max(1e-3);
    let cpu_percent = match (first.cpu_seconds, second.cpu_seconds) {
        (Some(a), Some(b)) => Some(((b - a).max(0.0) / elapsed) * 100.0),
        _ => None,
    };
    let peak_mb = second
        .peak_rss_bytes
        .map(|bytes| bytes as f64 / (1024.0 * 1024.0));
    (cpu_percent, peak_mb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_reports_cpu_and_peak_rss() {
        let s = sample();
        assert!(s.cpu_seconds.unwrap_or(-1.0) >= 0.0);
        assert!(s.peak_rss_bytes.unwrap_or(0) > 0);
    }

    #[test]
    fn measure_returns_small_numbers_for_idle() {
        let (cpu, peak_mb) = measure(50);
        let cpu = cpu.expect("cpu percent");
        assert!(cpu < 200.0, "unexpected cpu percent {cpu}");
        assert!(peak_mb.expect("peak rss") > 0.0);
    }
}
