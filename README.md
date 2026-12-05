# Serials

A small hypervisor for Apple Silicon Macs. It runs ARM64 guests — primarily
Windows 11 on ARM — on top of `Hypervisor.framework`, with a
QEMU-`virt`-style platform. It runs headless, driven over a serial console
(Windows Special Administration Console), the network and the disk, or with a
native window and a SwiftUI Manager app.

Everything is written in Rust and runs inside the macOS App Sandbox.

## What it provides

| Area         | Devices and services                                                           |
| ------------ | ------------------------------------------------------------------------------ |
| CPU          | up to the host's cores, EL1 guests, PSCI over HVC/SMC, GICv3 with an MSI frame |
| Firmware     | AAVMF/EDK2 on CFI pflash (code + persistent variables), ACPI/SMBIOS via fw_cfg |
| Console      | PL011 UART (host stdout, optional FIFO input), PL031 RTC                       |
| Display      | virtio-gpu (2D) and the firmware's ramfb in an AppKit window that follows its size |
| Input        | virtio-input keyboard, xHCI USB tablet (absolute pointer), Mac shortcuts mapped |
| Clipboard    | optional text clipboard over a virtio-console SPICE agent port                 |
| Storage      | NVMe (x2), AHCI CD-ROM                                                         |
| Network      | virtio-net with a userspace NAT (slirp), no host privileges needed             |
| Memory       | virtio-balloon with a host-pressure-driven automatic mode                      |
| Security     | swtpm-backed TPM 2.0, Secure Boot variables                                    |
| Power        | ACPI power button (`SIGUSR1`), PSCI reset/off                                  |
| Provisioning | unattended Windows install image, tools ISO builder, VM store, Manager app     |

## Requirements

- An Apple Silicon Mac and a recent macOS with Xcode installed (the build is
  pinned to Xcode's SDK; see `.cargo/config.toml`).
- Rust (the toolchain is pinned by `rust-toolchain.toml`) and [`just`](https://just.systems).
- `wimlib` (`wimlib-imagex`) for building install media.
- Swift (Xcode) with the macOS 26 SDK to build the Manager app.
- A Windows 11 ARM64 ISO, and AAVMF firmware images, for guest use.

`nix develop` provides the Rust toolchain, `just`, `swtpm` and `wimlib`.

## Quick start

```sh
just build                       # release VMM, signed with the hypervisor entitlement
just run                         # boot the installed guest

just signing-identity            # one-off: create a local code-signing certificate
just prepare-media Win11_ARM64.iso   # build the unattended install image
WINDOWS_ISO=Win11_ARM64.iso just run install
```

### The Manager app

```sh
just gui                         # builds and signs target/Serials Manager.app
open "target/Serials Manager.app"
```

The Manager creates machines (it can download Windows from Microsoft or use a
local ISO), builds the install media, starts the VMM with `--display` and shows
the guest in a window. It drives the same `serials` binary and VM store as the
command line; `just gui-check` runs its tests. Windows has no inbox
virtio-gpu driver: until the virtio-win GPU driver (`viogpudo`) is installed
the window shows the firmware's ramfb. Add the driver to the tools ISO with
`serials tools-iso --drivers DIR`.

Run `just` to list every task. Tasks are implemented in the `xtask` crate, so
`cargo xtask --help` works too.

A bare `target/release/serials` cannot start a VM: Hypervisor.framework
refuses processes that are not signed with `com.apple.security.hypervisor`.
`just build` / `just bundle` produce a signed `target/Serials.app` that carries
the entitlements in `crates/serials-vmm/serials.entitlements`. If no
"Serials Local Signing" identity exists the bundle is signed ad hoc; with a real
identity macOS also keeps other processes out of the VM's sandbox container.

### The VM store

Inside the sandbox the VMM can only touch its own container, so disks,
firmware and NVRAM live in a *VM store*. Any path argument may be written as
`store:RELATIVE` to refer to a file in it:

```sh
just store import disk/windows.img < windows.img
just store ls
just store create disk/windows.img 128     # sparse, size in GiB
just store export disk/windows.img > backup.img
```

`just run` expects firmware in `vm/firmware/` (`AAVMF_CODE.secboot.fd`,
`AAVMF_VARS.ms.fd`) and the tools ISO in `vm/media/`; it copies them into the
store as needed. Logs go to `vm/logs/` (`SERIALS_LOG_DIR` overrides).

### Talking to the guest

The unattended install enables SAC on the serial port, and the installed
guest keeps it. Commands are sent through the UART FIFO:

```sh
just login                  # log the SAC channel in (user/password serials/serials)
just sac "ipconfig"         # run a command, print its output
just reboot
just stop
just logs                   # follow the VMM log
```

`SERIALS_SAC_USER` and `SERIALS_SAC_PASSWORD` override the credentials. Change
the defaults in `crates/serials-installer/src/autounattend.xml` before
installing anything you care about.

### Memory balloon

The balloon is automatic: `just run` and the Manager add a virtio-balloon that
takes memory back from the guest when the Mac is under pressure and returns it
when things calm down. Windows needs the virtio-win balloon driver
(`balloon`) for it to do anything. `SERIALS_BALLOON=0` turns it off.

## Running the VMM directly

```
serials run [--ram-mb N] [--timeout-secs N] [--payload hello|raw:PATH]
            [--firmware CODE.fd] [--vars VARS.fd] [--vars-store PATH]
            [--nvme DISK.img] [--nvme-target DISK.img] [--nvme-iso WINDOWS.iso]
            [--iso WINDOWS.iso] [--tools-iso DRIVERS.iso]
            [--tpm-socket PATH | --tpm-state DIR] [--identity TEXT]
            [--kernel Image [--initrd FILE] [--cmdline STRING]]
            [--display] [--serial-input] [--dtb FILE] [--no-gic]
serials boot-media INPUT.img OUTPUT.img [--image-name NAME] [--product-key-file PATH] [--disk-id N]
serials tools-iso OUTPUT [--boot-drivers DIR] [--drivers DIR] [--fod DIR] [...]
serials dtb PATH [--ram-mb N]
serials store path|has|ls|rm|import|export|create ...
```

With no arguments the VMM runs a tiny built-in payload that prints to the UART
and exits, which makes a handy smoke test of the signed bundle. A Linux
`Image` can be booted directly with `--kernel`.

### Environment switches

| Variable                                | Effect                                           |
| --------------------------------------- | ------------------------------------------------ |
| `SERIALS_CPUS=N`, `SERIALS_SINGLE_CPU`  | vCPU count                                       |
| `SERIALS_CPU_MHZ=N`                     | clock speed advertised in SMBIOS                 |
| `SERIALS_TIMEOUT=SECS`                  | wall-clock limit used by `just run`              |
| `SERIALS_BALLOON=auto\|0\|1`, `_MB`, `_MAX_MB`, `_CONTROL`, `_STATUS` | balloon mode, target, cap, command FIFO and status file (see `balloon.rs`); the launchers default to `auto` |
| `SERIALS_SWTPM=PATH`                    | swtpm binary                                     |
| `SERIALS_NO_NET`, `SERIALS_NO_FWCFG`, `SERIALS_NO_MSI`, `SERIALS_NO_HOST_CACHE` | disable a subsystem |
| `SERIALS_NO_RAMFB`, `SERIALS_GPU_SIZE=WxH`, `SERIALS_RETINA`, `SERIALS_VM_NAME` | display: no ramfb, fixed guest size, backing scale, window title |
| `SERIALS_CMD_AS_WIN`, `SERIALS_VIRTIO_MOUSE`, `SERIALS_CLIPBOARD=1` | input: Command is the Windows key, relative mouse, shared clipboard |
| `SERIALS_DBG2`                          | add an ACPI DBG2 table                           |
| `SERIALS_TRACE`, `_UART`, `_NET`, `_NET_STATS`, `_EXITS`, `_EXIT_EVERY` | diagnostics |

## Architecture

```
crates/
  serials-vmm/        the hypervisor (binary)
    src/vm.rs         VM setup and the primary vCPU loop
    src/vcpu.rs       vCPU configuration, secondary vCPU threads (secondary.rs)
    src/exits.rs      exception decoding, data aborts, PSCI
    src/gic.rs        GICv3 + MSI frame configuration
    src/machine.rs    builds RAM, firmware and the device bus
    src/platform.rs   physical address map, MMIO bus
    src/devices/      pl011, pl031, cfi, fw_cfg, pcie, nvme, ahci, msix,
                      virtio_net, virtio_balloon, virtio_gpu, virtio_input,
                      virtio_console, xhci, tpm, power
    src/display.rs    publishes virtio-gpu/ramfb frames and the cursor to the window
    src/clipboard.rs  the host end of the SPICE agent clipboard
    src/boot/         ACPI, SMBIOS, FDT, firmware and payload loading
    src/net/          userspace NAT (slirp) for virtio-net
    src/store.rs      the sandboxed VM store
    src/shm.rs        guest RAM in POSIX shared memory (app-group scoped)
    src/balloon.rs    balloon control and host-pressure controller
  serials-display/    the AppKit window: IOSurface frames, keyboard and pointer
  serials-installer/  unattended Windows install image and tools ISO
  serials-media/      Windows ISO downloader (pure Rust)
macos/                the SwiftUI Manager app
xtask/                build, bundle/sign, run, Manager and SAC tooling
```

### Guest physical map

| Range                       | What                                  |
| --------------------------- | ------------------------------------- |
| `0x0000_0000`–`0x03ff_ffff` | flash 0: firmware code                |
| `0x0400_0000`–`0x07ff_ffff` | flash 1: UEFI variables               |
| `0x0800_0000`               | GICv3 distributor                     |
| `0x080a_0000`               | GICv3 redistributors                  |
| `0x0900_0000`               | PL011 UART                            |
| `0x0901_0000`               | PL031 RTC                             |
| `0x0902_0000`               | fw_cfg                                |
| `0x0a00_0000`               | virtio-mmio                           |
| `0x0b00_0000`               | GIC MSI frame                         |
| `0x1000_0000`–`0x1fff_ffff` | PCIe ECAM                             |
| `0x3f00_0000`–`0x3fff_ffff` | PCIe MMIO window                      |
| `0x4000_0000`–              | RAM                                   |

PCIe slot assignments are fixed and mirrored by the `_PRT` in the ACPI DSDT
(`crates/serials-vmm/src/boot/dsdt.asl`, compiled to `dsdt.aml`): AHCI at
device 1, NVMe at 2 and 3, virtio-gpu at 4, virtio-input at 5, virtio-net at 6,
xHCI at 7, virtio-balloon at 8 and virtio-console at 9. Change a
slot and the interrupt routing has to change with it.

## Development

```sh
just check      # rustfmt, clippy (-D warnings) and the tests
```

- Everything must work inside the App Sandbox: no files outside the container,
  no `fork`/`exec` of unsigned helpers, no privileged networking.
- Entitlements live in `crates/serials-vmm/*.entitlements`. The app-group
  identifier in them must match `SHM_GROUP` in `src/shm.rs`.
- Device models are small and register-level; each has unit tests that drive
  the MMIO interface directly. Tests that need Hypervisor.framework are
  `#[ignore]`d and run from a signed binary.
- The `serials-media` tests for WIM handling need `wimlib-imagex` on `PATH`.
- If the DSDT source is changed, recompile it with `iasl` and commit both files.

## Licence

No licence has been chosen for the workspace yet. `serials-media` declares
`MIT OR Apache-2.0`.
