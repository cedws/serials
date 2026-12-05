//! Exit statistics for SERIALS_TRACE_EXITS: per vCPU counts by reason (MMIO
//! by 4 KiB page), the time each reason spent in its handler, SPIs raised
//! per line, and the guest-run time HVF reports.
//!
//! One slot per vCPU so an exit only ever locks its own slot; vCPU 0 merges
//! them once a second. A global mutex here used to serialise every exit of
//! every vCPU, which is a measurement artefact on the hot path.

use std::time::{Duration, Instant};

use applevisor::prelude::*;

use crate::env_flag;
use crate::exits::{EC_DABT_LOWER, EC_DABT_SAME, EC_HVC64, EC_SMC64, EC_SYSREG, EC_WFX};

struct ExitStats {
    /// reason -> (count, nanoseconds spent handling it)
    counts: std::collections::BTreeMap<String, (u64, u64)>,
    /// `hv_vcpu_get_exec_time` as last sampled by the owning thread, in ns.
    guest_ns: u64,
}

/// One slot per vCPU plus a last one for device interrupts, which any thread
/// may raise.
static EXIT_SLOTS: std::sync::OnceLock<Vec<std::sync::Mutex<ExitStats>>> =
    std::sync::OnceLock::new();

pub fn init_exit_stats(cpus: usize) {
    let _ = EXIT_SLOTS.get_or_init(|| {
        (0..=cpus)
            .map(|_| {
                std::sync::Mutex::new(ExitStats {
                    counts: Default::default(),
                    guest_ns: 0,
                })
            })
            .collect()
    });
}

fn exit_slot(index: usize) -> Option<&'static std::sync::Mutex<ExitStats>> {
    EXIT_SLOTS.get().and_then(|slots| slots.get(index))
}

fn exit_label(exit: &VcpuExit) -> String {
    match exit.reason {
        ExitReason::CANCELED => "kick".into(),
        ExitReason::VTIMER_ACTIVATED => "vtimer".into(),
        ExitReason::EXCEPTION => match (exit.exception.syndrome >> 26) & 0x3f {
            EC_DABT_LOWER | EC_DABT_SAME => {
                format!("mmio {:#x}", exit.exception.physical_address & !0xfff)
            }
            EC_WFX => "wfx".into(),
            EC_HVC64 | EC_SMC64 => "psci".into(),
            EC_SYSREG => "sysreg".into(),
            ec => format!("ec {ec:#x}"),
        },
        reason => format!("{reason:?}"),
    }
}

/// Records one exit of `cpu`: why it left the guest, and how long the VMM
/// took to handle it (measured around the handler, so it includes the MMIO
/// or device work the exit caused).
pub fn note_exit(cpu: usize, exit: &VcpuExit, handled: Duration) {
    if !env_flag!("SERIALS_TRACE_EXITS") {
        return;
    }
    let Some(slot) = exit_slot(cpu) else {
        return;
    };
    let Ok(mut stats) = slot.lock() else {
        return;
    };
    let entry = stats.counts.entry(exit_label(exit)).or_default();
    entry.0 += 1;
    entry.1 += handled.as_nanos() as u64;
}

/// Stores the vCPU's cumulative guest execution time. Called by the owning
/// thread: HVF requires that for `hv_vcpu_get_exec_time`.
pub fn note_exec(cpu: usize, guest_ns: u64) {
    if !env_flag!("SERIALS_TRACE_EXITS") {
        return;
    }
    if let Some(slot) = exit_slot(cpu)
        && let Ok(mut stats) = slot.lock()
    {
        stats.guest_ns = guest_ns;
    }
}

pub fn note_interrupt(spi: u32) {
    if !env_flag!("SERIALS_TRACE_EXITS") {
        return;
    }
    let Some(index) = EXIT_SLOTS.get().map(Vec::len) else {
        return;
    };
    if let Some(slot) = exit_slot(index - 1)
        && let Ok(mut stats) = slot.lock()
    {
        stats.counts.entry(format!("spi {spi}")).or_default().0 += 1;
    }
}

/// Reporter state, owned by vCPU 0.
pub struct ExitReport {
    since: Instant,
    guest_ns: Vec<u64>,
}

impl ExitReport {
    pub fn new() -> Self {
        Self {
            since: Instant::now(),
            guest_ns: Vec::new(),
        }
    }
}

/// Periodic sampling of a vCPU's guest execution time, for the exit report.
pub struct ExecSampler {
    cpu: usize,
    last: Instant,
}

impl ExecSampler {
    pub fn new(cpu: usize) -> Self {
        Self {
            cpu,
            last: Instant::now(),
        }
    }

    /// Once a second, hands `vcpu`'s cumulative guest time to the report.
    pub fn sample(&mut self, vcpu: &Vcpu) {
        if self.last.elapsed() >= Duration::from_secs(1) {
            if let Ok(ns) = vcpu.get_exec_time() {
                note_exec(self.cpu, ns);
            }
            self.last = Instant::now();
        }
    }
}

/// Prints and resets the merged counts once a second (called by vCPU 0).
pub fn report_exits(report: &mut ExitReport) {
    if !env_flag!("SERIALS_TRACE_EXITS") {
        return;
    }
    let elapsed = report.since.elapsed();
    if elapsed < Duration::from_secs(1) {
        return;
    }
    let Some(slots) = EXIT_SLOTS.get() else {
        return;
    };
    let cpus = slots.len().saturating_sub(1);
    let per_second = |n: u64| (n as f64 / elapsed.as_secs_f64()).round() as u64;
    let mut line = String::from("exits/s:");
    let mut handled_ns = 0u64;
    let mut guest_ns = 0u64;
    report.guest_ns.resize(cpus, 0);
    for (index, slot) in slots.iter().enumerate() {
        let Ok(mut stats) = slot.lock() else {
            continue;
        };
        let cpu = if index == cpus {
            "irq".to_string()
        } else {
            format!("cpu{index}")
        };
        let mut reasons: Vec<_> = std::mem::take(&mut stats.counts).into_iter().collect();
        reasons.sort_by_key(|entry| std::cmp::Reverse(entry.1.0));
        for (what, (count, ns)) in reasons {
            handled_ns += ns;
            let average_us = if count == 0 {
                0.0
            } else {
                ns as f64 / count as f64 / 1000.0
            };
            let count = per_second(count);
            // Per-reason handler time, so "which exit is expensive" needs no
            // second experiment.
            line.push_str(&format!(" {cpu} {what}={count}@{average_us:.2}us"));
        }
        if index < cpus {
            let last = std::mem::replace(&mut report.guest_ns[index], stats.guest_ns);
            // The first sample covers boot; report no delta for it.
            guest_ns += if last == 0 {
                0
            } else {
                stats.guest_ns.saturating_sub(last)
            };
        }
    }
    line.push_str(&format!(
        " | guest={}ms/s handled={}ms/s",
        guest_ns / 1_000_000,
        handled_ns / 1_000_000
    ));
    eprintln!("{line}");
    report.since = Instant::now();
}
