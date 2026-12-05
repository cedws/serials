//! Creating the VM and running its primary vCPU.
//!
//! vCPU 0 owns the device bus: it services its own exits, device accesses
//! forwarded by the secondary vCPUs, host events (the kicker thread pulls it
//! out of the guest when a device has data) and the interrupt lines.

use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

use applevisor::prelude::*;
use std::result::Result;

use crate::activity::VmActivity;
use crate::cli::Args;
use crate::exits::{CPSR_EL1H_DAIF, Step, handle_exception};
use crate::gic::{self, raise_spi_edge};
use crate::machine::Machine;
use crate::platform::{GIC_DIST_BASE, GIC_REDIST_BASE, trace};
use crate::secondary::{self, SHUTDOWN_OFF, SHUTDOWN_RESET};
use crate::stats::{ExecSampler, ExitReport, init_exit_stats, note_exit, report_exits};
use crate::vcpu::{self, inject_vtimer, interactive_qos, kick, sync_vtimer, vcpu_count};
use crate::{devices, diagnostics};

pub enum VmExit {
    Stopped,
    Reset,
}

/// Refuses a variable store that is not a regular file of its own.
fn check_vars_store(args: &Args) -> Result<(), String> {
    if args.vars_store.is_some() && args.firmware.is_none() {
        return Err("--vars-store requires --firmware".into());
    }
    let Some(store) = &args.vars_store else {
        return Ok(());
    };
    let Ok(meta) = std::fs::metadata(store) else {
        return Ok(());
    };
    use std::os::unix::fs::MetadataExt;
    if !meta.is_file() {
        return Err("variable store must be a regular file".into());
    }
    for path in [
        args.firmware.as_ref(),
        args.vars.as_ref(),
        args.disk.as_ref(),
        args.nvme.as_ref(),
        args.nvme_target.as_ref(),
        args.iso.as_ref(),
        args.nvme_iso.as_ref(),
        args.tools_iso.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        let other = std::fs::metadata(path)
            .map_err(|e| format!("cannot access {}: {e}", path.display()))?;
        if meta.dev() == other.dev() && meta.ino() == other.ino() {
            return Err("variable store must be a separate file".into());
        }
    }
    Ok(())
}

pub fn run(args: Args) -> Result<VmExit, String> {
    check_vars_store(&args)?;
    let _activity = VmActivity::new();

    let mut vm_config = VirtualMachineConfig::default();
    if let Ok(ipa) = VirtualMachineConfig::get_default_ipa_size() {
        let _ = vm_config.set_ipa_size(ipa);
    }
    const NEEDS_SIGNING: &str = "is the binary signed with com.apple.security.hypervisor?";
    if args.no_gic {
        let vm = VirtualMachine::with_config(vm_config)
            .map_err(|e| format!("hv_vm_create failed: {e} ({NEEDS_SIGNING})"))?;
        return run_or_show(vm, args, false);
    }

    let mut gic_config = GicConfig::default();
    gic_config
        .set_distributor_base(GIC_DIST_BASE)
        .map_err(|e| format!("GIC distributor: {e}"))?;
    gic_config
        .set_redistributor_base(GIC_REDIST_BASE)
        .map_err(|e| format!("GIC redistributor: {e}"))?;
    gic::configure_msi(&mut gic_config)?;
    let vm = VirtualMachine::with_gic(vm_config, gic_config)
        .map_err(|e| format!("hv_vm_create/GIC failed: {e} ({NEEDS_SIGNING})"))?;
    run_or_show(vm, args, true)
}

/// Runs the VM on this thread, or, with `--display`, on a thread of its own
/// while this one (the process's main thread, which AppKit needs) runs the
/// window.
fn run_or_show<Gic: Clone + Send + Sync + 'static>(
    vm: VirtualMachineInstance<Gic>,
    args: Args,
    gic: bool,
) -> Result<VmExit, String> {
    if !args.display {
        return run_vm(&vm, &args, gic, None);
    }
    let (mut window, publisher) = serials_display::NativeDisplay::open()?;
    let (result_sender, result_receiver) = mpsc::channel();
    let worker = std::thread::Builder::new()
        .name("serials-vmm".into())
        .spawn(move || {
            let result = run_vm(&vm, &args, gic, Some(publisher));
            let _ = result_sender.send(result);
        })
        .map_err(|e| format!("start VMM thread: {e}"))?;
    loop {
        window.pump();
        if let Ok(result) = result_receiver.try_recv() {
            worker
                .join()
                .map_err(|_| "VMM thread panicked".to_string())?;
            return result;
        }
    }
}

/// Pulls vCPU 0 out of the guest when a host thread has data for a device
/// (and, slowly, for work nobody wakes it for, such as re-raising a line the
/// guest missed). HVF's GIC delivers the guest's timers and IPIs itself, so
/// the other vCPUs need no tick.
fn spawn_kicker(
    waker: std::sync::Arc<serials_display::Waker>,
    primary: u64,
) -> (
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let thread_stop = std::sync::Arc::clone(&stop);
    let thread = std::thread::spawn(move || {
        interactive_qos();
        waker.register();
        let tick = Duration::from_millis(20);
        let mut last_tick = Instant::now();
        while !thread_stop.load(Ordering::Acquire) {
            if waker.kick_due() || last_tick.elapsed() >= tick {
                last_tick = Instant::now();
                kick(&[primary]);
            }
            std::thread::park_timeout(tick.saturating_sub(last_tick.elapsed()));
        }
    });
    (stop, thread)
}

/// SIGUSR1 presses the ACPI power button (a host-side "shut down").
fn spawn_power_button() {
    devices::power::install_handler();
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(Duration::from_millis(50));
            if devices::power::take_press() {
                eprintln!("[serials] power button pressed");
                // SAFETY: the GIC exists for the VM's lifetime, and HVF's GIC
                // calls are thread-safe.
                unsafe { raise_spi_edge(devices::power::IRQ) };
            }
        }
    });
}

fn run_vm<Gic: Clone + Send + Sync + 'static>(
    vm: &VirtualMachineInstance<Gic>,
    args: &Args,
    gic: bool,
    display: Option<serials_display::DisplayPublisher>,
) -> Result<VmExit, String> {
    interactive_qos();
    let cpus = vcpu_count();
    init_exit_stats(cpus);
    let mut machine = Machine::build(vm, args, gic, display)?;

    let vcpu = vm.vcpu_create().map_err(|e| e.to_string())?;
    vcpu::configure(&vcpu, 0, gic)?;
    vcpu.set_reg(Reg::PC, machine.entry)
        .map_err(|e| e.to_string())?;
    vcpu.set_reg(Reg::CPSR, CPSR_EL1H_DAIF)
        .map_err(|e| e.to_string())?;
    for (reg, value) in [Reg::X0, Reg::X1, Reg::X2, Reg::X3]
        .into_iter()
        .zip(machine.boot_args)
    {
        vcpu.set_reg(reg, value).map_err(|e| e.to_string())?;
    }
    // QEMU's reset value: do not trap FP/SIMD to EL2. HVF's default can
    // otherwise fault AAVMF's NEON memory routines before its vectors exist.
    let _ = vcpu.set_sys_reg(SysReg::CPTR_EL2, 0x33ff);
    let _ = vcpu.set_vtimer_offset(0);
    let _ = vcpu.set_vtimer_mask(false);
    if trace() {
        for (name, reg) in [
            ("ID_AA64PFR0_EL1", SysReg::ID_AA64PFR0_EL1),
            ("ID_AA64MMFR0_EL1", SysReg::ID_AA64MMFR0_EL1),
            ("ID_AA64ISAR0_EL1", SysReg::ID_AA64ISAR0_EL1),
            ("MIDR_EL1", SysReg::MIDR_EL1),
            ("MPIDR_EL1", SysReg::MPIDR_EL1),
        ] {
            if let Ok(v) = vcpu.get_sys_reg(reg) {
                eprintln!("{name}=0x{v:016x}");
            }
        }
        eprintln!(
            "default IPA bits={:?}",
            VirtualMachineConfig::get_default_ipa_size()
        );
    }

    // One thread per secondary vCPU (MPIDR Aff0 = 1..cpus). Each waits for
    // PSCI CPU_ON on its own channel.
    let primary = vcpu.id();
    machine.primary_kick.store(primary, Ordering::Release);
    let (cpu_on, cpu_on_receivers): (Vec<_>, Vec<_>) = (1..cpus).map(|_| mpsc::channel()).unzip();
    let (mmio_tx, mmio_rx) = mpsc::channel();
    let shared = machine.shared_state(gic, primary, args.timeout, cpu_on, mmio_tx, cpus);
    let (handle_tx, handle_rx) = mpsc::channel();
    let secondaries: Vec<_> = cpu_on_receivers
        .into_iter()
        .enumerate()
        .map(|(index, receiver)| {
            secondary::spawn(
                vm,
                index as u64 + 1,
                shared.clone(),
                receiver,
                handle_tx.clone(),
                machine.ram.view(),
            )
        })
        .collect();
    drop(handle_tx);
    let mut vcpu_ids = vec![primary];
    for _ in 1..cpus {
        let handle: VcpuHandle = handle_rx
            .recv()
            .map_err(|e| format!("secondary vCPU startup: {e}"))?;
        vcpu_ids.push(handle.id());
    }
    let (kicker_stop, kicker) = spawn_kicker(std::sync::Arc::clone(&machine.waker), primary);

    // If the guest never exits (e.g. a bad payload spins), ask HVF to cancel.
    let run_deadline = Instant::now() + args.timeout;
    {
        let timeout = args.timeout;
        let stopping = std::sync::Arc::clone(&shared.stopping);
        let ids = vcpu_ids.clone();
        std::thread::spawn(move || {
            std::thread::sleep(timeout);
            stopping.store(true, Ordering::Release);
            kick(&ids);
        });
    }
    if gic {
        spawn_power_button();
    }

    let trace = trace();
    let trace_every = std::env::var("SERIALS_TRACE_EXIT_EVERY")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|n| *n > 0);
    let mut exits: u64 = 0;
    let mut poll_now = false;
    let mut vtimer_masked = false;
    let mut exit_report = ExitReport::new();
    let mut sampler = ExecSampler::new(0);
    let mut outcome = VmExit::Stopped;
    let reason = 'run: loop {
        match shared.shutdown.load(Ordering::Acquire) {
            SHUTDOWN_OFF => break 'run "psci system_off",
            SHUTDOWN_RESET => {
                outcome = VmExit::Reset;
                break 'run "psci system_reset";
            }
            _ => {}
        }
        exits += 1;
        // Host events wake the vCPUs with hv_vcpus_exit (CANCELED below), so
        // poll right after a wake-up; an idle guest exits only a few times a
        // second and would otherwise sit on queued data.
        if poll_now || exits & 0xf == 0 {
            machine.waker.polled();
            machine.bus.poll(&mut machine.ram);
            poll_now = false;
        }
        loop {
            let request = match mmio_rx.try_recv() {
                Ok(request) => request,
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            };
            if trace {
                eprintln!(
                    "secondary MMIO serviced address={:#x} write={} size={}",
                    request.address, request.write, request.size
                );
            }
            let value = if request.write {
                machine.bus.write_with_mem(
                    request.address,
                    request.value,
                    request.size,
                    &mut machine.ram,
                );
                0
            } else {
                machine.bus.read(request.address, request.size)
            };
            let _ = request.response.send(value);
            shared.pending.fetch_sub(1, Ordering::Release);
        }
        if Instant::now() >= run_deadline && shared.pending.load(Ordering::Acquire) == 0 {
            break 'run "timeout";
        }
        machine.sync_lines();
        if let Some(display) = &mut machine.display {
            display.service(&machine.ram);
        }
        if gic {
            for line in &mut machine.lines {
                line.service(trace)?;
            }
        }
        sync_vtimer(&vcpu, &mut vtimer_masked);
        if let Err(e) = vcpu.run() {
            eprintln!("hv_vcpu_run failed: {e}");
            break "hv_vcpu_run error";
        }
        let exit = vcpu.get_exit_info();
        sampler.sample(&vcpu);
        report_exits(&mut exit_report);
        // SERIALS_TRACE_EXIT_EVERY=N also traces every Nth exit after the first 40.
        if trace && (exits <= 40 || trace_every.is_some_and(|n| exits.is_multiple_of(n))) {
            let pc_now = vcpu.get_reg(Reg::PC).unwrap_or(0);
            let cpsr = vcpu.get_reg(Reg::CPSR).unwrap_or(0);
            eprintln!(
                "exit {exits}: {:?} pc=0x{pc_now:016x} cpsr=0x{cpsr:016x} esr=0x{:016x} ipa=0x{:x}",
                exit.reason, exit.exception.syndrome, exit.exception.physical_address
            );
        }
        let handling = Instant::now();
        match exit.reason {
            ExitReason::EXCEPTION => {
                match handle_exception(
                    &vcpu,
                    &mut machine.bus,
                    &mut machine.ram,
                    &exit,
                    &shared.started,
                    &shared.cpu_on,
                ) {
                    Step::Continue => {}
                    Step::Stop(reason) => break reason,
                    Step::Reset => {
                        outcome = VmExit::Reset;
                        break "psci system_reset";
                    }
                }
            }
            ExitReason::CANCELED => {
                if Instant::now() >= run_deadline {
                    break "timeout";
                }
                poll_now = true;
                note_exit(0, &exit, handling.elapsed());
                continue;
            }
            ExitReason::VTIMER_ACTIVATED => {
                if let Err(e) = inject_vtimer(&vcpu, &mut vtimer_masked, gic) {
                    eprintln!("{e}");
                    break "vtimer injection failed";
                }
            }
            ExitReason::UNKNOWN => break "unknown exit",
        }
        note_exit(0, &exit, handling.elapsed());
    };

    kicker_stop.store(true, Ordering::Release);
    let _ = kicker.join();
    shared.stopping.store(true, Ordering::Release);
    kick(&vcpu_ids);
    for secondary in secondaries {
        let _ = secondary.join();
    }

    let pc = vcpu.get_reg(Reg::PC).unwrap_or(0);
    if trace {
        diagnostics::dump(&vcpu, &machine.ram, gic);
    }
    let (flushes, fua) = devices::nvme::command_totals();
    let ram_mb = args.ram_mb;
    println!(
        "\n[serials] halted: {reason} after {exits} exits, pc=0x{pc:016x}, ram={ram_mb} MiB, \
         nvme flushes={flushes} fua={fua}"
    );
    Ok(outcome)
}
