//! Servicing the exits a vCPU takes: data aborts on device memory, PSCI
//! calls, trapped system registers and WFI/WFE.
//!
//! The primary and the secondary vCPU threads share the decoding and the PSCI
//! implementation here; they differ only in how a device access reaches the
//! bus (see `secondary.rs`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;

use applevisor::prelude::*;

use crate::platform::{Bus, GuestMem};
use crate::ram::Ram;

/// EL1h, DAIF masked.
pub const CPSR_EL1H_DAIF: u64 = 0x3c5;

pub const EC_WFX: u64 = 0x01;
pub const EC_HVC64: u64 = 0x16;
pub const EC_SMC64: u64 = 0x17;
/// A trapped MSR/MRS or system instruction.
pub const EC_SYSREG: u64 = 0x18;
pub const EC_IABT_LOWER: u64 = 0x20;
pub const EC_IABT_SAME: u64 = 0x21;
pub const EC_DABT_LOWER: u64 = 0x24;
pub const EC_DABT_SAME: u64 = 0x25;

const PSCI_VERSION: u64 = 0x8400_0000;
const PSCI_CPU_SUSPEND: u64 = 0xc400_0001;
const PSCI_CPU_OFF: u64 = 0x8400_0002;
const PSCI_CPU_ON: u64 = 0xc400_0003;
const PSCI_AFFINITY_INFO: u64 = 0x8400_0004;
const PSCI_MIGRATE_INFO_TYPE: u64 = 0x8400_0006;
const PSCI_SYSTEM_OFF: u64 = 0x8400_0008;
const PSCI_SYSTEM_RESET: u64 = 0x8400_0009;
const PSCI_FEATURES: u64 = 0x8400_000A;

const PSCI_INVALID_PARAMETERS: u64 = -2i64 as u64;
const PSCI_ALREADY_ON: u64 = -4i64 as u64;
const PSCI_INTERNAL_FAILURE: u64 = -6i64 as u64;

const REGS: [Reg; 31] = [
    Reg::X0,
    Reg::X1,
    Reg::X2,
    Reg::X3,
    Reg::X4,
    Reg::X5,
    Reg::X6,
    Reg::X7,
    Reg::X8,
    Reg::X9,
    Reg::X10,
    Reg::X11,
    Reg::X12,
    Reg::X13,
    Reg::X14,
    Reg::X15,
    Reg::X16,
    Reg::X17,
    Reg::X18,
    Reg::X19,
    Reg::X20,
    Reg::X21,
    Reg::X22,
    Reg::X23,
    Reg::X24,
    Reg::X25,
    Reg::X26,
    Reg::X27,
    Reg::X28,
    Reg::X29,
    Reg::X30,
];

/// General register `index` as an instruction operand: 31 is XZR.
pub fn gpr(vcpu: &Vcpu, index: usize) -> u64 {
    match REGS.get(index) {
        Some(reg) => vcpu.get_reg(*reg).unwrap_or(0),
        None => 0,
    }
}

/// Writes general register `index`; writes to XZR are dropped.
pub fn set_gpr(vcpu: &Vcpu, index: usize, value: u64) {
    if let Some(reg) = REGS.get(index) {
        let _ = vcpu.set_reg(*reg, value);
    }
}

/// What the primary vCPU's run loop does after an exit.
pub enum Step {
    Continue,
    Stop(&'static str),
    Reset,
}

/// Where a guest resumes after the VMM has served a trapped exit. HVF reports
/// the PC of an HVC already past the instruction (as the hardware's preferred
/// return address is), but leaves it on every other trap: SMC, WFI/WFE,
/// system register accesses and data aborts. Advancing an HVC as well skips
/// the guest's next instruction: Linux's `__arm_smccc_hvc` lost its
/// `ldr x4, [sp]` and faulted storing the result through x4 = 0. Not
/// advancing the others re-executes them forever. Every handler resumes
/// through here so the rule lives in one place.
pub fn resume_pc(ec: u64, pc: u64) -> u64 {
    if ec == EC_HVC64 {
        pc
    } else {
        pc.wrapping_add(4)
    }
}

/// Serves an exit of the primary vCPU: device accesses on the bus, PSCI,
/// system registers and WFI/WFE.
pub fn handle_exception(
    vcpu: &Vcpu,
    bus: &mut Bus,
    ram: &mut Ram,
    exit: &VcpuExit,
    started: &[AtomicBool],
    cpu_on: &[Sender<(u64, u64)>],
) -> Step {
    let esr = exit.exception.syndrome;
    let ec = (esr >> 26) & 0x3f;
    let pc = vcpu.get_reg(Reg::PC).unwrap_or(0);
    match ec {
        EC_DABT_LOWER | EC_DABT_SAME => {
            let Some(abort) = decode_data_abort(vcpu, exit, pc, ram) else {
                eprintln!(
                    "data abort without syndrome (pc=0x{pc:016x}, ipa=0x{:x}, esr=0x{esr:016x})",
                    exit.exception.physical_address
                );
                return Step::Stop("unhandled data abort");
            };
            for access in &abort.accesses {
                if access.write {
                    // A store from XZR is a very common way to zero a page.
                    let value = gpr(vcpu, access.reg);
                    bus.write_with_mem(access.address, value, access.size, ram);
                } else {
                    // A load into XZR still reads the device, which can have
                    // side effects: a byte of fw_cfg's stream is consumed.
                    let value = bus.read(access.address, access.size);
                    set_gpr(vcpu, access.reg, value);
                }
            }
            if let Some((base, offset)) = abort.writeback {
                set_gpr(vcpu, base, gpr(vcpu, base).wrapping_add(offset as u64));
            }
            if vcpu.set_reg(Reg::PC, resume_pc(ec, pc)).is_err() {
                return Step::Stop("cannot advance pc");
            }
            Step::Continue
        }
        EC_HVC64 | EC_SMC64 => {
            let func = vcpu.get_reg(Reg::X0).unwrap_or(0);
            if crate::platform::trace() {
                eprintln!(
                    "{} func={func:#x} pc={pc:#x}",
                    if ec == EC_HVC64 { "HVC" } else { "SMC" }
                );
            }
            match psci(vcpu, func, started, cpu_on) {
                Psci::SystemOff => Step::Stop("psci system_off"),
                Psci::SystemReset => Step::Reset,
                Psci::CpuOff => Step::Stop("psci cpu_off"),
                Psci::Return(value) => {
                    let _ = vcpu.set_reg(Reg::X0, value);
                    let _ = vcpu.set_reg(Reg::PC, resume_pc(ec, pc));
                    Step::Continue
                }
            }
        }
        EC_WFX => {
            let _ = vcpu.set_reg(Reg::PC, resume_pc(ec, pc));
            Step::Continue
        }
        EC_SYSREG => {
            emulate_sysreg(vcpu, esr, pc);
            Step::Continue
        }
        EC_IABT_LOWER | EC_IABT_SAME => {
            eprintln!(
                "instruction abort at pc=0x{pc:016x} ipa=0x{:x} esr=0x{esr:016x}",
                exit.exception.physical_address
            );
            Step::Stop("instruction abort")
        }
        _ => {
            eprintln!("unhandled exception ec=0x{ec:x} esr=0x{esr:016x} pc=0x{pc:016x}");
            Step::Stop("unhandled exception")
        }
    }
}

/// One device access a data abort asks for.
#[derive(Debug, PartialEq, Eq)]
pub struct Access {
    pub address: u64,
    pub size: usize,
    pub write: bool,
    /// The general register that is the source or destination (31 = XZR).
    pub reg: usize,
}

/// A decoded data abort: the device accesses, in order, and a base register
/// update to apply after them (`(register, signed offset)`).
#[derive(Debug, PartialEq, Eq)]
pub struct DataAbort {
    pub accesses: Vec<Access>,
    pub writeback: Option<(usize, i64)>,
}

/// Decodes the data abort `exit` describes. The syndrome is used when it
/// describes the access (ISV); otherwise the faulting instruction is read and
/// decoded (load/store pairs and the pre/post-indexed forms).
pub fn decode_data_abort(
    vcpu: &Vcpu,
    exit: &VcpuExit,
    pc: u64,
    ram: &dyn GuestMem,
) -> Option<DataAbort> {
    let iss = exit.exception.syndrome & 0x01ff_ffff;
    let address = exit.exception.physical_address;
    let write = iss & (1 << 6) != 0;
    if (iss >> 24) & 1 != 0 {
        return Some(DataAbort {
            accesses: vec![Access {
                address,
                size: 1usize << ((iss >> 22) & 3),
                write,
                reg: ((iss >> 16) & 0x1f) as usize,
            }],
            writeback: None,
        });
    }
    let mut bytes = [0u8; 4];
    let source = guest_instruction_address(vcpu, ram, pc)?;
    if !ram.read_guest(source, &mut bytes) {
        return None;
    }
    let instruction = u32::from_le_bytes(bytes);
    if let Some((size, regs)) = decode_mmio_pair(instruction, write) {
        return Some(DataAbort {
            accesses: regs
                .into_iter()
                .enumerate()
                .map(|(i, reg)| Access {
                    address: address + i as u64 * size as u64,
                    size,
                    write,
                    reg: reg as usize,
                })
                .collect(),
            writeback: None,
        });
    }
    let (size, rt, rn, load, writeback, offset) = decode_mmio_scalar(instruction)?;
    Some(DataAbort {
        accesses: vec![Access {
            address,
            size,
            write: !load,
            reg: rt,
        }],
        writeback: writeback.then_some((rn, offset)),
    })
}

/// The load/store pair `instruction` (signed offset form) as `(size, [rt,
/// rt2])`, if it is one in the direction the abort reports.
pub fn decode_mmio_pair(instruction: u32, write: bool) -> Option<(usize, [u32; 2])> {
    let opc = instruction >> 30;
    let load = instruction & (1 << 22) != 0;
    if instruction & 0x3e00_0000 != 0x2800_0000
        || (instruction >> 23) & 3 != 2
        || !matches!(opc, 0 | 2)
        || load == write
    {
        return None;
    }
    let size = if opc == 0 { 4 } else { 8 };
    Some((size, [instruction & 31, (instruction >> 10) & 31]))
}

/// A single-register load/store of an integer register: `(size, rt, rn,
/// load, writeback, offset)`.
pub fn decode_mmio_scalar(instruction: u32) -> Option<(usize, usize, usize, bool, bool, i64)> {
    if instruction & (1 << 26) != 0 {
        return None;
    }
    let unsigned = instruction & 0x3b00_0000 == 0x3900_0000;
    let unscaled = instruction & 0x3b20_0000 == 0x3800_0000;
    if !unsigned && !unscaled {
        return None;
    }
    let size = 1usize << (instruction >> 30);
    let opc = (instruction >> 22) & 3;
    if opc > 1 {
        return None;
    }
    let rn = ((instruction >> 5) & 31) as usize;
    if rn == 31 {
        return None;
    }
    let rt = (instruction & 31) as usize;
    let (writeback, offset) = if unsigned {
        let immediate = ((instruction >> 10) & 0xfff) as i64;
        (false, immediate * size as i64)
    } else {
        let mode = (instruction >> 10) & 3;
        let immediate = (((instruction >> 12) & 0x1ff) as i64) << 55 >> 55;
        (mode == 1 || mode == 3, immediate)
    };
    Some((size, rt, rn, opc == 1, writeback, offset))
}

/// Translates a guest virtual address through the vCPU's EL1 stage-1 tables
/// (4 KiB granule), to read the instruction a trap came from.
pub fn guest_instruction_address(vcpu: &Vcpu, ram: &dyn GuestMem, address: u64) -> Option<u64> {
    let tcr = vcpu.get_sys_reg(SysReg::TCR_EL1).ok()?;
    let upper = address >> 63 != 0;
    let (size, granule, ttbr) = if upper {
        ((tcr >> 16) & 0x3f, (tcr >> 30) & 3, SysReg::TTBR1_EL1)
    } else {
        (tcr & 0x3f, (tcr >> 14) & 3, SysReg::TTBR0_EL1)
    };
    if granule != if upper { 2 } else { 0 } {
        return None;
    }
    let bits = 64u64.checked_sub(size)?;
    if !(13..=48).contains(&bits) {
        return None;
    }
    let levels = (bits - 12).div_ceil(9);
    let first = 4 - levels;
    let first_shift = 39 - 9 * first;
    let table_alignment = 1u64 << (bits - first_shift + 3);
    let mut table = vcpu.get_sys_reg(ttbr).ok()? & 0x0000_ffff_ffff_ffff & !(table_alignment - 1);
    for level in first..4 {
        let shift = 39 - 9 * level;
        let width = if level == first { bits - shift } else { 9 };
        let index = (address >> shift) & ((1 << width) - 1);
        let mut bytes = [0u8; 8];
        if !ram.read_guest(table + index * 8, &mut bytes) {
            return None;
        }
        let entry = u64::from_le_bytes(bytes);
        if entry & 1 == 0 {
            return None;
        }
        if level == 3 || entry & 2 == 0 {
            let mask = (1u64 << shift) - 1;
            return Some((entry & 0x0000_ffff_ffff_f000 & !mask) | (address & mask));
        }
        table = entry & 0x0000_ffff_ffff_f000;
    }
    None
}

/// What a PSCI call asks the calling vCPU's thread to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Psci {
    /// Return this value in x0 and resume.
    Return(u64),
    /// CPU_OFF: this vCPU stops running.
    CpuOff,
    SystemOff,
    SystemReset,
}

/// Implements the PSCI function `func` for the calling vCPU. `started` says
/// which CPUs are on; `cpu_on` hands a started CPU its entry point.
pub fn psci(vcpu: &Vcpu, func: u64, started: &[AtomicBool], cpu_on: &[Sender<(u64, u64)>]) -> Psci {
    let arg = || vcpu.get_reg(Reg::X1).unwrap_or(0);
    match func {
        PSCI_SYSTEM_OFF => Psci::SystemOff,
        PSCI_SYSTEM_RESET => Psci::SystemReset,
        PSCI_CPU_OFF => Psci::CpuOff,
        PSCI_VERSION => Psci::Return(0x0001_0001),
        PSCI_FEATURES => Psci::Return(match arg() {
            PSCI_VERSION
            | PSCI_CPU_SUSPEND
            | PSCI_CPU_OFF
            | PSCI_CPU_ON
            | PSCI_AFFINITY_INFO
            | PSCI_MIGRATE_INFO_TYPE
            | PSCI_SYSTEM_OFF
            | PSCI_SYSTEM_RESET => 0,
            _ => u64::MAX,
        }),
        PSCI_AFFINITY_INFO => Psci::Return(psci_affinity_info(arg(), started)),
        // Not a migration-safe uniprocessor system.
        PSCI_MIGRATE_INFO_TYPE => Psci::Return(2),
        PSCI_CPU_SUSPEND => Psci::Return(0),
        PSCI_CPU_ON => {
            let target = vcpu.get_reg(Reg::X1).unwrap_or(u64::MAX);
            let entry = vcpu.get_reg(Reg::X2).unwrap_or(0);
            let context = vcpu.get_reg(Reg::X3).unwrap_or(0);
            let result = psci_cpu_on(target, entry, context, started, cpu_on);
            if crate::platform::trace() {
                eprintln!("PSCI CPU_ON target={target:#x} entry={entry:#x} result={result:#x}");
            }
            Psci::Return(result)
        }
        _ => Psci::Return(u64::MAX),
    }
}

/// PSCI AFFINITY_INFO for an Aff0-only MPIDR: 0 ON, 1 OFF, or
/// INVALID_PARAMETERS.
fn psci_affinity_info(target: u64, started: &[AtomicBool]) -> u64 {
    match started.get(target as usize).filter(|_| target >> 8 == 0) {
        Some(on) if on.load(Ordering::Acquire) => 0,
        Some(_) => 1,
        None => PSCI_INVALID_PARAMETERS,
    }
}

/// PSCI CPU_ON: hands `entry` and `context` to the target's thread. Returns
/// SUCCESS, ALREADY_ON, INVALID_PARAMETERS or INTERNAL_FAILURE.
fn psci_cpu_on(
    target: u64,
    entry: u64,
    context: u64,
    started: &[AtomicBool],
    cpu_on: &[Sender<(u64, u64)>],
) -> u64 {
    let Some(on) = started.get(target as usize).filter(|_| target >> 8 == 0) else {
        return PSCI_INVALID_PARAMETERS;
    };
    if target == 0
        || on
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
    {
        return PSCI_ALREADY_ON;
    }
    if cpu_on[target as usize - 1].send((entry, context)).is_ok() {
        0
    } else {
        on.store(false, Ordering::Release);
        PSCI_INTERNAL_FAILURE
    }
}

/// A system register access HVF left to the VMM (EC 0x18): reads as zero,
/// writes are ignored, and each register is logged once so a guest probing
/// something unexpected shows up in the run log.
pub fn emulate_sysreg(vcpu: &Vcpu, esr: u64, pc: u64) {
    static SEEN: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());
    let iss = esr & 0x01ff_ffff;
    let read = iss & 1 == 1;
    let rt = ((iss >> 5) & 0x1f) as usize;
    // Op0, Op2, Op1, CRn, CRm: the register, without Rt and direction.
    let key = iss & 0x3f_fc1e;
    if SEEN.lock().is_ok_and(|mut seen| {
        let new = !seen.contains(&key);
        if new {
            seen.push(key);
        }
        new
    }) {
        eprintln!(
            "[serials] guest {} unhandled system register S{}_{}_C{}_C{}_{} at pc={pc:#x}: {}",
            if read { "read of" } else { "write to" },
            (iss >> 20) & 3,
            (iss >> 14) & 7,
            (iss >> 10) & 0xf,
            (iss >> 1) & 0xf,
            (iss >> 17) & 7,
            if read { "reads as zero" } else { "ignored" },
        );
    }
    if read {
        set_gpr(vcpu, rt, 0);
    }
    let _ = vcpu.set_reg(Reg::PC, resume_pc(EC_SYSREG, pc));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_a_load_pair_of_32_bit_registers() {
        // ldp w1, w8, [x10, #0x18]: the register pair a TPM driver reads.
        assert_eq!(decode_mmio_pair(0x2943_2141, false), Some((4, [1, 8])));
        assert_eq!(decode_mmio_pair(0x2943_2141, true), None);
        assert_eq!(decode_mmio_pair(0x28c3_2141, false), None);
    }

    #[test]
    fn decodes_scalar_loads_and_stores() {
        // ldr w0, [x1, #4] (unsigned offset, scaled by the size).
        assert_eq!(
            decode_mmio_scalar(0xb940_0420),
            Some((4, 0, 1, true, false, 4))
        );
        // str w0, [x1], #8 (post-indexed: the base moves).
        assert_eq!(
            decode_mmio_scalar(0xb800_8420),
            Some((4, 0, 1, false, true, 8))
        );
        // Vector registers and the stack pointer as a base are not decoded.
        assert_eq!(decode_mmio_scalar(0xbd40_0420), None);
        assert_eq!(decode_mmio_scalar(0xb940_03e0), None);
    }

    /// HVF reports an HVC with the PC already past the instruction, so the
    /// VMM must not advance it again; it leaves every other trap on the
    /// instruction, so the VMM must step over it. Getting either wrong either
    /// skips a guest instruction (Linux's `__arm_smccc_hvc`) or re-executes
    /// the trap forever (WFI).
    #[test]
    fn only_hvc_resumes_in_place_and_every_other_trap_steps_over_its_instruction() {
        assert_eq!(resume_pc(EC_HVC64, 0x1008), 0x1008);
        for ec in [
            EC_SMC64,
            EC_WFX,
            EC_SYSREG,
            EC_DABT_LOWER,
            EC_DABT_SAME,
            EC_IABT_LOWER,
        ] {
            assert_eq!(resume_pc(ec, 0x1004), 0x1008, "ec {ec:#x}");
        }
        // The address space wraps rather than panicking.
        assert_eq!(resume_pc(EC_SMC64, u64::MAX - 3), 0);
    }

    #[test]
    fn affinity_info_reports_on_off_and_invalid() {
        let started = [AtomicBool::new(true), AtomicBool::new(false)];
        assert_eq!(psci_affinity_info(0, &started), 0);
        assert_eq!(psci_affinity_info(1, &started), 1);
        assert_eq!(psci_affinity_info(2, &started), PSCI_INVALID_PARAMETERS);
        // Only Aff0 is meaningful.
        assert_eq!(psci_affinity_info(0x100, &started), PSCI_INVALID_PARAMETERS);
    }

    #[test]
    fn cpu_on_starts_a_secondary_once() {
        let started = [AtomicBool::new(true), AtomicBool::new(false)];
        let (sender, receiver) = std::sync::mpsc::channel();
        let senders = [sender];
        assert_eq!(psci_cpu_on(1, 0x8000, 7, &started, &senders), 0);
        assert_eq!(receiver.try_recv(), Ok((0x8000, 7)));
        assert_eq!(
            psci_cpu_on(1, 0x8000, 7, &started, &senders),
            PSCI_ALREADY_ON
        );
        // The boot CPU is already on, and CPU 2 does not exist.
        assert_eq!(psci_cpu_on(0, 0, 0, &started, &senders), PSCI_ALREADY_ON);
        assert_eq!(
            psci_cpu_on(2, 0, 0, &started, &senders),
            PSCI_INVALID_PARAMETERS
        );
    }

    #[test]
    fn cpu_on_to_a_stopped_thread_fails_and_leaves_the_cpu_off() {
        let started = [AtomicBool::new(true), AtomicBool::new(false)];
        let (sender, receiver) = std::sync::mpsc::channel();
        drop(receiver);
        assert_eq!(
            psci_cpu_on(1, 0x8000, 7, &started, &[sender]),
            PSCI_INTERNAL_FAILURE
        );
        assert!(!started[1].load(Ordering::Acquire));
    }

    /// Checks the convention [`resume_pc`] relies on against the hypervisor
    /// itself, so an OS update that changes it fails here instead of in a
    /// guest. Each trap is followed by a marker write to x3 that a wrongly
    /// advanced resume would skip.
    #[test]
    #[ignore = "requires a signed executable with the Hypervisor entitlement"]
    fn hvf_reports_hvc_past_the_instruction_and_other_traps_on_it() {
        use crate::boot::payload::{NOP, hvc, movz};
        use crate::shm::SharedMem;
        const BASE: u64 = crate::platform::RAM_BASE;
        // MRS x1, S3_7_C15_C15_7: an implementation-defined register that
        // HVF leaves to the VMM.
        const MRS_IMPDEF: u32 = 0xd53f_ffe1;
        const SMC: u32 = 0xd400_0003;
        let code = [
            hvc(0),
            movz(3, 1, 0),
            SMC,
            movz(3, 2, 0),
            MRS_IMPDEF,
            movz(3, 3, 0),
            hvc(0),
            NOP,
        ];
        let _vm = VirtualMachine::with_config(VirtualMachineConfig::default()).unwrap();
        let ram = SharedMem::new(1 << 20).unwrap();
        ram.map_into_guest(
            BASE,
            applevisor_sys::HV_MEMORY_READ
                | applevisor_sys::HV_MEMORY_WRITE
                | applevisor_sys::HV_MEMORY_EXEC,
        )
        .unwrap();
        for (i, word) in code.iter().enumerate() {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    word.to_le_bytes().as_ptr(),
                    ram.host().add(i * 4),
                    4,
                );
            }
        }
        let vcpu = _vm.vcpu_create().unwrap();
        vcpu.set_reg(Reg::CPSR, CPSR_EL1H_DAIF).unwrap();
        vcpu.set_sys_reg(SysReg::SCTLR_EL1, 0x3090_0180).unwrap();
        vcpu.set_reg(Reg::PC, BASE).unwrap();
        // (exception class, instruction index it traps, marker x3 so far)
        for (ec, index, marker) in [
            (EC_HVC64, 0u64, 0u64),
            (EC_SMC64, 2, 1),
            (EC_SYSREG, 4, 2),
            (EC_HVC64, 6, 3),
        ] {
            vcpu.run().unwrap();
            let exit = vcpu.get_exit_info();
            assert_eq!(exit.reason, ExitReason::EXCEPTION);
            let seen = (exit.exception.syndrome >> 26) & 0x3f;
            assert_eq!(seen, ec, "exception class at instruction {index}");
            assert_eq!(
                vcpu.get_reg(Reg::X3).unwrap(),
                marker,
                "an earlier resume skipped or repeated an instruction"
            );
            let pc = vcpu.get_reg(Reg::PC).unwrap();
            let trap = BASE + index * 4;
            let expected = if ec == EC_HVC64 { trap + 4 } else { trap };
            assert_eq!(pc, expected, "HVF's PC for exception class {ec:#x}");
            vcpu.set_reg(Reg::PC, resume_pc(ec, pc)).unwrap();
        }
    }
}
