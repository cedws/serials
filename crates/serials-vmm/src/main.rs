//! serials — a small arm64 VMM on Hypervisor.framework.
//!
//! It creates a VM, maps RAM and UEFI firmware, runs the vCPUs and emulates a
//! QEMU `virt`-style platform: PL011 UART, PSCI, GICv3, PCIe with NVMe, AHCI,
//! virtio-net and virtio-balloon, a TPM, and fw_cfg-delivered ACPI and SMBIOS
//! tables. With `--display` it adds a window (virtio-gpu, ramfb, a keyboard
//! and a USB tablet). It boots Windows 11 ARM64 and Linux.
//!
//! HVF is wrapped by the `applevisor` crate. Networking is deliberately not
//! built on vmnet: the `net` module is a userspace NAT behind a virtio-net
//! device, so the VMM needs only `com.apple.security.hypervisor`.

mod activity;
mod balloon;
mod boot;
mod cli;
mod clipboard;
mod devices;
mod diagnostics;
mod display;
mod exits;
mod gic;
mod machine;
mod net;
mod platform;
mod ram;
mod secondary;
mod shm;
mod stats;
mod status;
mod storage;
mod store;
mod vcpu;
mod vm;

use boot::fdt;
use cli::usage;
use vm::VmExit;

/// `serials dtb PATH [--ram-mb N]`: writes the device tree the VMM would
/// hand the firmware.
fn write_dtb(mut it: impl Iterator<Item = String>) {
    let path = it.next().unwrap_or_else(|| usage());
    let mut ram_mb = 512usize;
    while let Some(arg) = it.next() {
        if arg == "--ram-mb" {
            ram_mb = it
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| usage());
        }
    }
    let dtb = fdt::virt((ram_mb as u64) << 20, 1);
    if let Err(e) = std::fs::write(&path, dtb) {
        eprintln!("cannot write {path}: {e}");
        std::process::exit(1);
    }
}

/// Runs a subcommand that is a plain function of its arguments.
fn subcommand(result: Result<(), String>) {
    if let Err(e) = result {
        eprintln!("serials: {e}");
        std::process::exit(1);
    }
}

fn main() {
    let mut it = std::env::args().skip(1);
    match it.next().as_deref() {
        Some("store") => return subcommand(store::command(it)),
        Some("tools-iso") => return subcommand(serials_installer::build(it)),
        Some("boot-media") => return subcommand(serials_installer::build_boot_media(it)),
        Some("dtb") => return write_dtb(it),
        _ => {}
    }
    let result = vm::run(cli::parse_args()).and_then(|outcome| match outcome {
        VmExit::Stopped => Ok(()),
        // A guest reset starts the VM again from scratch.
        VmExit::Reset => {
            use std::os::unix::process::CommandExt;
            let executable =
                std::env::current_exe().map_err(|e| format!("locate VMM executable: {e}"))?;
            let error = std::process::Command::new(executable)
                .args(std::env::args_os().skip(1))
                .exec();
            Err(format!("restart VM: {error}"))
        }
    });
    if let Err(e) = result {
        eprintln!("serials: {e}");
        std::process::exit(1);
    }
}
