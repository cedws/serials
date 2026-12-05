//! VMM lines for the display's debug overlay: process CPU and memory.
//! Updated at most twice a second, and only while the overlay is showing.

use std::time::{Duration, Instant};

pub struct OverlayStatus {
    last: Instant,
    cpu: Duration,
}

impl Default for OverlayStatus {
    fn default() -> Self {
        Self {
            last: Instant::now(),
            cpu: process_cpu(),
        }
    }
}

/// User plus system time of this process (every vCPU and worker thread).
fn process_cpu() -> Duration {
    // SAFETY: getrusage fills the struct it is given.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
        usage
    };
    let time = |t: libc::timeval| {
        Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
    };
    time(usage.ru_utime) + time(usage.ru_stime)
}

/// The process's physical footprint (what Activity Monitor calls Memory).
fn footprint() -> Option<u64> {
    // SAFETY: the buffer is a rusage_info_v4, the flavour asked for.
    unsafe {
        let mut info: libc::rusage_info_v4 = std::mem::zeroed();
        let status = libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V4,
            (&mut info as *mut libc::rusage_info_v4).cast(),
        );
        (status == 0).then_some(info.ri_phys_footprint)
    }
}

impl OverlayStatus {
    pub fn update(&mut self, display: &serials_display::DisplayPublisher) {
        if !display.overlay_visible() || self.last.elapsed() < Duration::from_millis(500) {
            return;
        }
        let seconds = self.last.elapsed().as_secs_f64();
        self.last = Instant::now();
        let cpu = process_cpu();
        let cores = cpu.saturating_sub(self.cpu).as_secs_f64() / seconds;
        self.cpu = cpu;
        let memory = footprint().map_or_else(
            || "?".into(),
            |bytes| format!("{:.2} GiB", bytes as f64 / (1u64 << 30) as f64),
        );
        display.set_status(
            "vm",
            format!(
                "cpu {cores:4.2} cores  mem {memory}  {} vCPUs",
                crate::vcpu::vcpu_count()
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_measurements_are_available() {
        assert!(footprint().is_some_and(|bytes| bytes > 0));
        let before = process_cpu();
        let mut x = 0u64;
        for i in 0..2_000_000u64 {
            x = x.wrapping_add(std::hint::black_box(i));
        }
        std::hint::black_box(x);
        assert!(process_cpu() >= before);
    }
}
