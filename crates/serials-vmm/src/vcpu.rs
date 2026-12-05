//! vCPU setup shared by the primary and the secondary threads, and the
//! virtual timer bookkeeping every vCPU needs.

use applevisor::prelude::*;
use std::result::Result;

use crate::platform::GIC_REDIST_BASE;

/// Mark the calling vCPU thread user-interactive: macOS otherwise treats it
/// as default-QoS work and may run it on an efficiency core at a lower clock.
pub fn interactive_qos() {
    // SAFETY: only changes the calling thread's scheduling class.
    let rc = unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0)
    };
    if rc != 0 {
        eprintln!("[serials] cannot set vCPU thread QoS: {rc}");
    }
}

/// Number of vCPUs: `SERIALS_CPUS` (1..=8), default 4. `SERIALS_SINGLE_CPU`
/// still means 1.
pub fn vcpu_count() -> usize {
    if std::env::var_os("SERIALS_SINGLE_CPU").is_some() {
        return 1;
    }
    std::env::var("SERIALS_CPUS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(4)
        .clamp(1, crate::boot::acpi::MAX_CPUS)
}

/// The reset state every vCPU gets: its MPIDR, the CPU features the platform
/// advertises, and the registers firmware expects QEMU's reset to have set.
/// `mpidr` is the CPU's Aff0 (its index); with a GIC its redistributor must
/// be the matching one, which HVF assigns in vCPU creation order.
pub fn configure(vcpu: &Vcpu, mpidr: u64, gic: bool) -> Result<(), String> {
    vcpu.set_sys_reg(SysReg::MPIDR_EL1, mpidr)
        .map_err(|e| format!("set CPU affinity: {e}"))?;
    if gic {
        let base = vcpu
            .get_redistributor_base()
            .map_err(|e| format!("GIC redistributor: {e}"))?;
        let expected = GIC_REDIST_BASE + 0x2_0000 * mpidr;
        if base != expected {
            return Err(format!(
                "unexpected GIC redistributor base: {base:#x} (wanted {expected:#x})"
            ));
        }
        // Advertise the virtual PMU.
        let dfr = vcpu
            .get_sys_reg(SysReg::ID_AA64DFR0_EL1)
            .map_err(|e| format!("read CPU debug features: {e}"))?;
        vcpu.set_sys_reg(SysReg::ID_AA64DFR0_EL1, (dfr & !(0xf << 8)) | (1 << 8))
            .map_err(|e| format!("enable virtual PMU: {e}"))?;
    }
    // QEMU advertises GICv3 system-register support in ID_AA64PFR0.
    if let Ok(pfr) = vcpu.get_sys_reg(SysReg::ID_AA64PFR0_EL1) {
        let _ = vcpu.set_sys_reg(SysReg::ID_AA64PFR0_EL1, pfr | (1 << 24));
    }
    // QEMU's ARM reset state enables FP/SIMD (FPEN=3); HVF does not, and
    // AAVMF's PEI uses NEON in its memory routines.
    vcpu.set_sys_reg(SysReg::CPACR_EL1, 0x0030_0000)
        .map_err(|e| format!("CPACR_EL1: {e}"))?;
    // QEMU's HVF reset SCTLR (Asahi M1 default, SPAN disabled).
    vcpu.set_sys_reg(SysReg::SCTLR_EL1, 0x3090_0180)
        .map_err(|e| format!("SCTLR_EL1: {e}"))?;
    vcpu.set_sys_reg(SysReg::MDSCR_EL1, 0)
        .map_err(|e| format!("MDSCR_EL1: {e}"))?;
    Ok(())
}

/// Unmasks the virtual timer once the guest has dealt with the tick that
/// masked it (QEMU's `hvf_sync_vtimer`). HVF masks the timer when it fires
/// and leaves unmasking to the VMM: left masked, the timer can no longer
/// wake an idle vCPU, so the guest only ran when something else (device
/// interrupts, the host tick) woke it.
pub fn sync_vtimer(vcpu: &Vcpu, masked: &mut bool) {
    if !*masked {
        return;
    }
    let ctl = vcpu.get_sys_reg(SysReg::CNTV_CTL_EL0).unwrap_or(0);
    // ENABLE set, IMASK clear and ISTATUS set: the tick is still pending.
    if ctl & 0b111 != 0b101 {
        let _ = vcpu.set_vtimer_mask(false);
        *masked = false;
    }
}

/// HVF reported the virtual timer's expiry: mask it and, with a GIC, make
/// PPI 27 pending in the guest. [`sync_vtimer`] unmasks the timer once the
/// guest has handled the interrupt.
pub fn inject_vtimer(vcpu: &Vcpu, masked: &mut bool, gic: bool) -> Result<(), String> {
    let _ = vcpu.set_vtimer_mask(true);
    *masked = true;
    if gic {
        vcpu.set_redistributor_reg(GicRedistributorReg::ISPENDR0, 1u64 << 27)
            .map_err(|e| format!("vtimer injection failed: {e}"))?;
    }
    Ok(())
}

/// Kicks the given vCPUs out of the guest (`hv_vcpus_exit`).
pub fn kick(ids: &[u64]) {
    // SAFETY: the ids are live vCPUs of this VM; the call is thread-safe.
    unsafe {
        let _ = applevisor_sys::hv_vcpus_exit(ids.as_ptr(), ids.len() as u32);
    }
}
