//! Secondary vCPUs. Each runs on its own thread and waits for PSCI CPU_ON.
//! Device MMIO is served by the thread that owns the bus (vCPU 0), except for
//! the few devices whose registers are safe to touch from any thread.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use applevisor::prelude::*;

use crate::exits::{
    CPSR_EL1H_DAIF, EC_DABT_LOWER, EC_DABT_SAME, EC_HVC64, EC_SMC64, EC_SYSREG, EC_WFX, Psci,
    decode_data_abort, emulate_sysreg, gpr, psci, resume_pc, set_gpr,
};
use crate::platform::{self, SharedMmio};
use crate::ram::RamView;
use crate::stats::{ExecSampler, note_exit};
use crate::vcpu;

/// A device access a secondary vCPU hands to vCPU 0.
pub struct SecondaryMmio {
    pub address: u64,
    pub size: usize,
    pub write: bool,
    pub value: u64,
    pub response: SyncSender<u64>,
}

/// `shutdown` values: PSCI SYSTEM_OFF and SYSTEM_RESET requested by a
/// secondary CPU for the primary to act on.
pub const SHUTDOWN_OFF: u8 = 1;
pub const SHUTDOWN_RESET: u8 = 2;

/// State every vCPU thread shares.
#[derive(Clone)]
pub struct Shared {
    /// `started[i]`: CPU i is on. The boot CPU always is.
    pub started: Arc<Vec<AtomicBool>>,
    pub shutdown: Arc<AtomicU8>,
    /// The VM is going away: threads end when they notice.
    pub stopping: Arc<AtomicBool>,
    pub primary: u64,
    pub timeout: Duration,
    pub gic: bool,
    /// CPU_ON entry points for CPUs 1.., in order.
    pub cpu_on: Vec<Sender<(u64, u64)>>,
    pub mmio: Sender<SecondaryMmio>,
    /// Device accesses sent to vCPU 0 and not yet answered.
    pub pending: Arc<AtomicUsize>,
    /// Devices every vCPU serves itself instead of forwarding to vCPU 0.
    pub direct: Vec<Arc<dyn SharedMmio>>,
    /// HVF hands out redistributors in vCPU creation order, so the
    /// secondaries create theirs one after another, in MPIDR order (the
    /// primary is 0); this is whose turn it is.
    pub create_turn: Arc<AtomicU64>,
}

/// What a secondary vCPU needs to perform MMIO: devices it serves itself,
/// and the way to have the primary thread perform the rest.
struct Forward<'a>(&'a Shared);

impl Forward<'_> {
    /// Performs one device access: here for a device in `direct`, else on
    /// the primary thread (which owns the bus), kicking it out of the guest
    /// to serve it. `None` if the VM is going away.
    fn access(&self, address: u64, size: usize, write: bool, value: u64) -> Option<u64> {
        let shared = self.0;
        if let Some(device) = shared.direct.iter().find(|d| {
            let base = d.base();
            address >= base && address < base + d.size()
        }) {
            let offset = address - device.base();
            return Some(if write {
                device.write(offset, value, size);
                0
            } else {
                device.read(offset, size)
            });
        }
        let kick = || vcpu::kick(&[shared.primary]);
        let (response, result) = mpsc::sync_channel(1);
        shared.pending.fetch_add(1, Ordering::Release);
        let request = SecondaryMmio {
            address,
            size,
            write,
            value,
            response,
        };
        if shared.mmio.send(request).is_err() {
            shared.pending.fetch_sub(1, Ordering::Release);
            eprintln!("secondary MMIO service stopped");
            return None;
        }
        kick();
        let deadline = Instant::now() + shared.timeout;
        loop {
            if shared.stopping.load(Ordering::Acquire) {
                return None;
            }
            match result.recv_timeout(Duration::from_millis(10)) {
                Ok(value) => return Some(value),
                Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => kick(),
                Err(e) => {
                    eprintln!("secondary MMIO service: {e}");
                    shared.pending.fetch_sub(1, Ordering::Release);
                    kick();
                    return None;
                }
            }
        }
    }
}

/// Handles a secondary vCPU's data abort on device memory. Returns false to
/// stop the vCPU.
fn data_abort(vcpu: &Vcpu, exit: &VcpuExit, pc: u64, ram: &RamView, forward: &Forward) -> bool {
    let Some(abort) = decode_data_abort(vcpu, exit, pc, ram) else {
        eprintln!(
            "secondary data abort without syndrome (pc={pc:#x}, ipa={:#x})",
            exit.exception.physical_address
        );
        return false;
    };
    for access in &abort.accesses {
        let value = if access.write {
            gpr(vcpu, access.reg)
        } else {
            0
        };
        let Some(result) = forward.access(access.address, access.size, access.write, value) else {
            return false;
        };
        if !access.write {
            set_gpr(vcpu, access.reg, result);
        }
    }
    if let Some((base, offset)) = abort.writeback {
        set_gpr(vcpu, base, gpr(vcpu, base).wrapping_add(offset as u64));
    }
    let _ = vcpu.set_reg(Reg::PC, resume_pc(EC_DABT_LOWER, pc));
    true
}

/// Starts the thread for secondary vCPU `mpidr` (1..). It creates its vCPU
/// in turn, publishes its handle on `handles`, then waits for CPU_ON.
pub fn spawn<Gic: Clone + Send + Sync + 'static>(
    vm: &VirtualMachineInstance<Gic>,
    mpidr: u64,
    shared: Shared,
    cpu_on: Receiver<(u64, u64)>,
    handles: Sender<VcpuHandle>,
    ram: RamView,
) -> JoinHandle<()> {
    let vm = (*vm).clone();
    std::thread::spawn(move || {
        vcpu::interactive_qos();
        while shared.create_turn.load(Ordering::Acquire) != mpidr {
            std::thread::yield_now();
        }
        let created = vm.vcpu_create();
        shared.create_turn.store(mpidr + 1, Ordering::Release);
        let vcpu = match created {
            Ok(vcpu) => vcpu,
            Err(e) => {
                eprintln!("create secondary vCPU: {e}");
                return;
            }
        };
        if let Err(e) = vcpu::configure(&vcpu, mpidr, shared.gic) {
            eprintln!("initialize secondary vCPU {mpidr}: {e}");
            return;
        }
        if let Err(e) = handles.send(vcpu.get_handle()) {
            eprintln!("publish secondary vCPU: {e}");
            return;
        }
        serve(&vcpu, mpidr, &shared, &cpu_on, &ram);
    })
}

/// The secondary's life: wait for CPU_ON, run until CPU_OFF, repeat.
fn serve(vcpu: &Vcpu, mpidr: u64, shared: &Shared, cpu_on: &Receiver<(u64, u64)>, ram: &RamView) {
    let forward = Forward(shared);
    let stopping = || shared.stopping.load(Ordering::Acquire);
    let mut exits = 0u64;
    loop {
        if stopping() {
            return;
        }
        let (entry, context) = match cpu_on.recv_timeout(Duration::from_millis(20)) {
            Ok(request) => request,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if platform::trace() {
            eprintln!("secondary CPU_ON entry={entry:#x}");
        }
        for (name, result) in [
            ("PC", vcpu.set_reg(Reg::PC, entry)),
            ("CPSR", vcpu.set_reg(Reg::CPSR, CPSR_EL1H_DAIF)),
            ("X0", vcpu.set_reg(Reg::X0, context)),
            (
                "CPACR_EL1",
                vcpu.set_sys_reg(SysReg::CPACR_EL1, 0x0030_0000),
            ),
            ("vtimer mask", vcpu.set_vtimer_mask(false)),
        ] {
            if let Err(e) = result {
                eprintln!("start secondary vCPU {name}: {e}");
                return;
            }
        }
        let mut vtimer_masked = false;
        let mut sampler = ExecSampler::new(mpidr as usize);
        loop {
            if stopping() {
                return;
            }
            vcpu::sync_vtimer(vcpu, &mut vtimer_masked);
            if let Err(e) = vcpu.run() {
                eprintln!("secondary vCPU failed: {e}");
                return;
            }
            let exit = vcpu.get_exit_info();
            sampler.sample(vcpu);
            let handling = Instant::now();
            exits += 1;
            if exits % 20000 == 1 && platform::trace() {
                eprintln!(
                    "secondary exit #{exits} reason={:?} ec={:#x} pc={:#x}",
                    exit.reason,
                    (exit.exception.syndrome >> 26) & 0x3f,
                    vcpu.get_reg(Reg::PC).unwrap_or(0)
                );
            }
            match exit.reason {
                // hv_vcpus_exit is also used to kick vCPUs for MMIO service,
                // so only a stopping VM ends this thread.
                ExitReason::CANCELED => {
                    if stopping() {
                        return;
                    }
                }
                ExitReason::VTIMER_ACTIVATED => {
                    if let Err(e) = vcpu::inject_vtimer(vcpu, &mut vtimer_masked, shared.gic) {
                        eprintln!("secondary vCPU {mpidr}: {e}");
                        return;
                    }
                }
                ExitReason::EXCEPTION => {
                    let ec = (exit.exception.syndrome >> 26) & 0x3f;
                    let pc = vcpu.get_reg(Reg::PC).unwrap_or(0);
                    match ec {
                        EC_SYSREG => emulate_sysreg(vcpu, exit.exception.syndrome, pc),
                        EC_DABT_LOWER | EC_DABT_SAME => {
                            if !data_abort(vcpu, &exit, pc, ram, &forward) {
                                return;
                            }
                        }
                        EC_HVC64 | EC_SMC64 => {
                            let func = vcpu.get_reg(Reg::X0).unwrap_or(0);
                            if platform::trace() {
                                eprintln!("secondary PSCI {func:#x} pc={pc:#x}");
                            }
                            // Windows may issue any PSCI call on any CPU, so
                            // this mirrors the primary's handler.
                            match psci(vcpu, func, &shared.started, &shared.cpu_on) {
                                Psci::CpuOff => {
                                    shared.started[mpidr as usize].store(false, Ordering::Release);
                                    break;
                                }
                                Psci::Return(value) => {
                                    let _ = vcpu.set_reg(Reg::X0, value);
                                }
                                request @ (Psci::SystemOff | Psci::SystemReset) => {
                                    shared.shutdown.store(
                                        if request == Psci::SystemOff {
                                            SHUTDOWN_OFF
                                        } else {
                                            SHUTDOWN_RESET
                                        },
                                        Ordering::Release,
                                    );
                                    vcpu::kick(&[shared.primary]);
                                    let _ = vcpu.set_reg(Reg::X0, 0);
                                }
                            }
                            let _ = vcpu.set_reg(Reg::PC, resume_pc(ec, pc));
                        }
                        EC_WFX => {
                            let _ = vcpu.set_reg(Reg::PC, resume_pc(ec, pc));
                        }
                        _ => {
                            eprintln!("secondary vCPU unsupported exit: {exit:?}");
                            return;
                        }
                    }
                }
                other => {
                    eprintln!("secondary vCPU exit: {other:?}");
                    return;
                }
            }
            note_exit(mpidr as usize, &exit, handling.elapsed());
        }
    }
}
