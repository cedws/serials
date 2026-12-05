//! The state dump a traced run (`SERIALS_TRACE`) prints when the guest stops,
//! to see where it was and what the interrupt controller held.

use applevisor::prelude::*;

use crate::exits::guest_instruction_address;
use crate::platform::GuestMem;
use crate::ram::Ram;

/// Prints the primary vCPU's registers, interrupt controller state, call
/// chain (by frame pointer) and the instructions around the stop.
pub fn dump(vcpu: &Vcpu, ram: &Ram, gic: bool) {
    let pc = vcpu.get_reg(Reg::PC).unwrap_or(0);
    for (name, reg) in [
        ("ELR_EL1", SysReg::ELR_EL1),
        ("ESR_EL1", SysReg::ESR_EL1),
        ("FAR_EL1", SysReg::FAR_EL1),
        ("SPSR_EL1", SysReg::SPSR_EL1),
        ("SP_EL1", SysReg::SP_EL1),
        ("SCTLR_EL1", SysReg::SCTLR_EL1),
        ("VBAR_EL1", SysReg::VBAR_EL1),
        ("TTBR0_EL1", SysReg::TTBR0_EL1),
        ("TTBR1_EL1", SysReg::TTBR1_EL1),
        ("TCR_EL1", SysReg::TCR_EL1),
        ("CNTV_CTL_EL0", SysReg::CNTV_CTL_EL0),
        ("CNTV_CVAL_EL0", SysReg::CNTV_CVAL_EL0),
        ("CNTP_CTL_EL0", SysReg::CNTP_CTL_EL0),
        ("ID_AA64MMFR1_EL1", SysReg::ID_AA64MMFR1_EL1),
    ] {
        if let Ok(v) = vcpu.get_sys_reg(reg) {
            eprintln!("{name}=0x{v:016x}");
        }
    }
    if gic {
        use applevisor::gic::{GicIccReg, GicIchReg};
        for (name, reg) in [
            ("ISENABLER0", GicRedistributorReg::ISENABLER0),
            ("ISPENDR0", GicRedistributorReg::ISPENDR0),
            ("ISACTIVER0", GicRedistributorReg::ISACTIVER0),
            ("IGROUPR0", GicRedistributorReg::IGROUPR0),
        ] {
            eprintln!("GICR {name}={:x?}", vcpu.get_redistributor_reg(reg));
        }
        for (name, reg) in [
            ("PMR", GicIccReg::PMR_EL1),
            ("RPR", GicIccReg::RPR_EL1),
            ("IGRPEN1", GicIccReg::IGRPEN1_EL1),
            ("SRE_EL1", GicIccReg::SRE_EL1),
            ("AP1R0", GicIccReg::AP1R0_EL1),
        ] {
            eprintln!("ICC {name}={:x?}", vcpu.get_icc_reg(reg));
        }
        eprintln!("ICH_HCR={:x?}", vcpu.get_ich_reg(GicIchReg::HCR_EL2));
    }
    eprintln!(
        "CPSR=0x{:x} vtimer_mask={:?} vtimer_offset={:?}",
        vcpu.get_reg(Reg::CPSR).unwrap_or(0),
        vcpu.get_vtimer_mask(),
        vcpu.get_vtimer_offset()
    );

    // The call chain: PC, LR, then the saved frame pointers.
    let mut frames = vec![pc, vcpu.get_reg(Reg::X30).unwrap_or(0)];
    let mut fp = vcpu.get_reg(Reg::X29).unwrap_or(0);
    for _ in 0..16 {
        let mut frame = [0u8; 16];
        if fp == 0 || fp & 7 != 0 || !ram.read_guest(fp, &mut frame) {
            break;
        }
        fp = u64::from_le_bytes(frame[0..8].try_into().unwrap());
        frames.push(u64::from_le_bytes(frame[8..16].try_into().unwrap()));
    }
    for (depth, address) in frames.iter().enumerate() {
        eprintln!("stack[{depth}] {address:#x}");
    }

    let elr = vcpu.get_sys_reg(SysReg::ELR_EL1).unwrap_or(0);
    for (name, address) in [("PC", pc), ("ELR", elr)] {
        let physical = guest_instruction_address(vcpu, ram, address).unwrap_or(address);
        let mut instruction = [0u8; 32];
        if ram.read_guest(physical, &mut instruction) {
            eprintln!(
                "instructions at {name} {address:#x} (IPA {physical:#x}): {instruction:02x?}"
            );
        }
    }
    for reg in [
        Reg::X0,
        Reg::X1,
        Reg::X2,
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
    ] {
        eprintln!("{reg:?}={:#018x}", vcpu.get_reg(reg).unwrap_or(0));
    }
}
