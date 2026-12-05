//! The machine: guest RAM, firmware and every device, wired to the bus and to
//! interrupt lines.

use std::cell::Cell;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use applevisor::prelude::*;
use std::result::Result;

use crate::boot::{acpi, fdt, firmware, smbios};
use crate::cli::Args;
use crate::devices::{self, nvme::Signal};
use crate::display;
use crate::gic::{
    MSI_FRAME, SPI_AHCI, SPI_GPU, SPI_INPUT, SPI_NET, SPI_NVME, SPI_XHCI, SpiLine, raise_spi_edge,
    send_msi,
};
use crate::platform::{self, Bus, ENTRY_OFFSET, RAM_BASE, SharedMmio};
use crate::ram::Ram;
use crate::secondary::Shared;
use crate::stats::note_interrupt;
use crate::vcpu::{kick, vcpu_count};
use crate::{balloon, clipboard, ram, storage};
use serials_display::{DisplayPublisher, Waker};

/// An NVMe controller whose worker threads raise the line themselves.
pub struct NvmeIrq {
    /// Index of the controller's line in [`Machine::lines`].
    pub line: usize,
    pub signal: Arc<Signal>,
    /// Edges the workers had raised when the line was last serviced.
    pub raised_seen: u64,
}

pub struct Machine {
    pub ram: Ram,
    pub bus: Bus,
    /// The primary vCPU's initial `x0`..`x3`.
    pub boot_args: [u64; 4],
    /// Where the primary vCPU starts.
    pub entry: u64,
    pub lines: Vec<SpiLine>,
    pub nvme: Vec<NvmeIrq>,
    /// The NIC's INTx level, set from any thread, mirrored into its line.
    pub net: Option<(Arc<AtomicBool>, Rc<Cell<bool>>)>,
    /// Devices every vCPU serves itself instead of forwarding to vCPU 0.
    pub direct: Vec<Arc<dyn SharedMmio>>,
    pub waker: Arc<Waker>,
    /// The window's end of the display, when there is one.
    pub display: Option<display::Bridge>,
    /// The primary vCPU's id, once it exists: the NVMe workers use it to
    /// kick vCPU 0 out of the guest when there is no GIC to raise lines.
    pub primary_kick: Arc<AtomicU64>,
    _firmware: Option<firmware::Firmware>,
}

/// The ramfb configuration the guest's firmware driver writes through fw_cfg.
type Ramfb = Rc<std::cell::RefCell<Vec<u8>>>;

fn irq() -> (Rc<Cell<bool>>, Rc<Cell<bool>>) {
    (Rc::new(Cell::new(false)), Rc::new(Cell::new(false)))
}

fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

/// Refuses configurations that would hand the guest the same file twice, or
/// a writable disk that is also install media.
fn check_files(args: &Args) -> Result<(), String> {
    let meta = |path: &PathBuf| std::fs::metadata(path).map_err(|e| e.to_string());
    let writable = [
        args.disk.as_ref(),
        args.nvme.as_ref(),
        args.nvme_target.as_ref(),
    ];
    for (index, first) in writable.iter().enumerate() {
        let Some(first) = *first else { continue };
        let a = meta(first)?;
        for second in writable.iter().skip(index + 1).flatten() {
            if same_file(&a, &meta(second)?) {
                return Err("writable disk images must be different files".into());
            }
        }
    }
    for disk in writable.into_iter().flatten() {
        let disk_meta = meta(disk)?;
        for media in [
            args.iso.as_ref(),
            args.nvme_iso.as_ref(),
            args.tools_iso.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if same_file(&disk_meta, &meta(media)?) {
                return Err("writable disks and installation media must be different files".into());
            }
        }
    }
    Ok(())
}

/// Host standard input as the guest's serial input.
fn serial_input(waker: Arc<Waker>) -> std::sync::mpsc::Receiver<u8> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut input = std::io::stdin().lock();
        let mut bytes = [0u8; 256];
        while let Ok(count) = input.read(&mut bytes) {
            if count == 0 {
                break;
            }
            for byte in &bytes[..count] {
                if sender.send(*byte).is_err() {
                    return;
                }
            }
            waker.wake();
        }
    });
    receiver
}

impl Machine {
    pub fn build<Gic>(
        vm: &VirtualMachineInstance<Gic>,
        args: &Args,
        gic: bool,
        publisher: Option<DisplayPublisher>,
    ) -> Result<Self, String> {
        let ram_len = args
            .ram_mb
            .checked_mul(1024 * 1024)
            .filter(|len| *len > 0)
            .ok_or("invalid RAM size")?;
        let mut ram = ram::Ram::new(vm, ram_len)?;
        let mut firmware = match &args.firmware {
            Some(path) => Some(firmware::Firmware::load(
                vm,
                path,
                args.vars.as_deref(),
                args.vars_store.as_deref(),
            )?),
            None => None,
        };

        // Without firmware the payload runs at its entry; with it, the
        // firmware starts at reset and is handed a device tree.
        let mut boot_args = [0u64; 4];
        let entry = if firmware.is_some() {
            let mut dtb = match &args.dtb {
                Some(path) => std::fs::read(path)
                    .map_err(|e| format!("cannot read {}: {e}", path.display()))?,
                None => fdt::virt(ram_len as u64, vcpu_count()),
            };
            fdt::prepare_boot(&mut dtb)?;
            if !ram.write(RAM_BASE, &dtb) {
                return Err("device tree does not fit in RAM".into());
            }
            boot_args[0] = RAM_BASE;
            0
        } else {
            let entry = RAM_BASE + ENTRY_OFFSET as u64;
            if !ram.write(entry, &args.payload) {
                return Err("payload does not fit in RAM".into());
            }
            entry
        };

        let mut bus = Bus::new();
        if let Some(flash) = firmware.as_mut().and_then(|fw| fw.vars.take()) {
            bus.add(Box::new(flash));
        }
        // Host-side producers (input, the NAT, the serial console) wake vCPU
        // 0, which owns the devices, through this as soon as they have data.
        let waker = publisher
            .as_ref()
            .map_or_else(Default::default, DisplayPublisher::wake_flag);
        let uart = if args.serial_input {
            devices::pl011::Pl011::with_input(serial_input(Arc::clone(&waker)))
        } else {
            devices::pl011::Pl011::default()
        };
        let mut lines = vec![SpiLine::new(
            platform::UART_IRQ,
            uart.interrupt(),
            Rc::new(Cell::new(false)),
        )];
        bus.add(Box::new(uart));
        bus.add(Box::new(devices::pl031::Pl031::default()));
        let mut framebuffer = None;
        if std::env::var_os("SERIALS_NO_FWCFG").is_none() {
            let (fw_cfg, ramfb) = Self::fw_cfg(args, publisher.is_some())?;
            framebuffer = ramfb;
            bus.add(Box::new(fw_cfg));
        }
        if args.tpm_socket.is_some() && args.tpm_state.is_some() {
            return Err("--tpm-socket and --tpm-state are exclusive".into());
        }
        if let Some(path) = &args.tpm_socket {
            bus.add(Box::new(devices::tpm::Tpm::connect(path)?));
        }
        if let Some(state) = &args.tpm_state {
            bus.add(Box::new(devices::tpm::Tpm::spawn(
                &devices::tpm::swtpm_path(),
                state,
            )?));
        }

        let mut pcie = devices::pcie::Pcie::new();
        let mut direct: Vec<Arc<dyn SharedMmio>> = Vec::new();
        let msi = gic && MSI_FRAME.get().is_some();

        // virtio-net (PCI device 6), behind the userspace NAT.
        let net_base = Arc::new(AtomicU64::new(0));
        let (net_interrupt, net_disabled) = irq();
        let net_msix = msi.then(|| Arc::new(devices::virtio_net::msix(Box::new(send_msi))));
        pcie.add_net(
            Arc::clone(&net_base),
            Rc::clone(&net_interrupt),
            Rc::clone(&net_disabled),
            net_msix.clone(),
        );
        lines.push(SpiLine::new(
            SPI_NET,
            Rc::clone(&net_interrupt),
            net_disabled,
        ));
        let mut net = None;
        if std::env::var_os("SERIALS_NO_NET").is_none() {
            let net_waker = Arc::clone(&waker);
            let device = devices::virtio_net::VirtioNet::new(
                net_base,
                Arc::new(ram.view()),
                Box::new(move || net_waker.wake()),
                net_msix,
            );
            net = Some((device.level(), net_interrupt));
            direct.push(device.registers());
            bus.add(Box::new(device));
        }

        // Display and input (only with a window): virtio-gpu (PCI device 4),
        // virtio-input keyboard (5) and the xHCI USB tablet (7).
        let mut display = None;
        if let Some(publisher) = publisher {
            let gpu_irq = irq();
            let gpu_base = Rc::new(Cell::new(0));
            pcie.add_gpu(
                Rc::clone(&gpu_base),
                Rc::clone(&gpu_irq.0),
                Rc::clone(&gpu_irq.1),
            );
            let mut gpu = devices::virtio_gpu::VirtioGpu::new(gpu_base, Rc::clone(&gpu_irq.0));
            let fixed_size = Self::gpu_size();
            if let Some((width, height)) = fixed_size.or_else(|| {
                Some(publisher.view_size())
                    .filter(|(w, h)| *w >= 640 && *h >= 480)
                    .or_else(|| publisher.screen_size())
            }) {
                gpu.set_preferred_size(width, height);
            }
            let handles = display::GpuHandles {
                frame: gpu.frame(),
                cursor: gpu.cursor(),
                generation: gpu.generation(),
                cursor_generation: gpu.cursor_generation(),
                damage: gpu.damage(),
                resize: gpu.resize_request(),
            };
            lines.push(SpiLine::new(SPI_GPU, gpu_irq.0, gpu_irq.1));
            bus.add(Box::new(gpu));

            let input_base = Rc::new(Cell::new(0));
            let input_irq = irq();
            pcie.add_input(
                Rc::clone(&input_base),
                Rc::clone(&input_irq.0),
                Rc::clone(&input_irq.1),
            );
            bus.add(Box::new(devices::virtio_input::VirtioInput::new(
                input_base,
                Rc::clone(&input_irq.0),
                publisher.input_queue(),
            )));
            lines.push(SpiLine::new(SPI_INPUT, input_irq.0, input_irq.1));

            let xhci_base = Rc::new(Cell::new(0));
            let xhci_irq = irq();
            pcie.add_xhci(
                Rc::clone(&xhci_base),
                Rc::clone(&xhci_irq.0),
                Rc::clone(&xhci_irq.1),
            );
            bus.add(Box::new(devices::xhci::Xhci::new(
                xhci_base,
                Rc::clone(&xhci_irq.0),
                publisher.pointer_queue(),
            )));
            lines.push(SpiLine::new(SPI_XHCI, xhci_irq.0, xhci_irq.1));

            // Shared clipboard (SERIALS_CLIPBOARD=1; see clipboard.rs): a
            // virtio serial port for the guest's SPICE agent, PCI device 9.
            if std::env::var_os("SERIALS_CLIPBOARD").is_some_and(|value| value == "1") {
                let base = Rc::new(Cell::new(0));
                let (interrupt, disabled) = irq();
                pcie.add_console(
                    Rc::clone(&base),
                    Rc::clone(&interrupt),
                    Rc::clone(&disabled),
                );
                let link = devices::virtio_console::Link::new();
                bus.add(Box::new(devices::virtio_console::VirtioConsole::new(
                    base,
                    Rc::clone(&interrupt),
                    Arc::clone(&link),
                )));
                let clipboard_waker = Arc::clone(&waker);
                clipboard::spawn(
                    link,
                    clipboard::MacPasteboard,
                    Arc::new(move || clipboard_waker.wake()),
                );
                lines.push(SpiLine::new(
                    devices::virtio_console::IRQ,
                    interrupt,
                    disabled,
                ));
            }
            display = Some(display::Bridge::new(
                publisher,
                Some(handles),
                framebuffer,
                fixed_size.is_some(),
            ));
        }

        // Memory balloon (SERIALS_BALLOON; see balloon.rs): PCI device 8.
        if let Some(config) = balloon::Config::from_env() {
            let base = Rc::new(Cell::new(0));
            let (interrupt, disabled) = irq();
            pcie.add_balloon(
                Rc::clone(&base),
                Rc::clone(&interrupt),
                Rc::clone(&disabled),
            );
            let host_page = devices::virtio_balloon::host_page_size();
            let shared = Arc::new(devices::virtio_balloon::Shared::new(
                (args.ram_mb as u64) << 20,
                host_page as u64,
            ));
            let reclaim = devices::virtio_balloon::RamReclaim::new(Arc::new(ram.view()), host_page);
            bus.add(Box::new(devices::virtio_balloon::VirtioBalloon::new(
                base,
                Rc::clone(&interrupt),
                Arc::clone(&shared),
                reclaim,
            )));
            let balloon_waker = Arc::clone(&waker);
            balloon::spawn(shared, config, Arc::new(move || balloon_waker.wake()));
            lines.push(SpiLine::new(
                devices::virtio_balloon::IRQ,
                interrupt,
                disabled,
            ));
        }

        check_files(args)?;
        let primary_kick = Arc::new(AtomicU64::new(u64::MAX));
        let mut nvme = Vec::new();
        for (index, (path, kind)) in [
            (args.nvme.as_ref(), storage::Kind::Disk),
            (args.nvme_target.as_ref(), storage::Kind::Disk),
            (args.nvme_iso.as_ref(), storage::Kind::ReadOnlyDisk),
        ]
        .into_iter()
        .filter_map(|(path, kind)| Some((path?, kind)))
        .enumerate()
        {
            let disk = storage::Storage::open(path, kind)
                .map_err(|e| format!("cannot open NVMe disk {}: {e}", path.display()))?;
            let bar = Arc::new(AtomicU64::new(0));
            let (interrupt, disabled) = irq();
            let msix = msi.then(|| Arc::new(devices::nvme::msix(Box::new(send_msi))));
            pcie.add_nvme(
                Arc::clone(&bar),
                Rc::clone(&interrupt),
                Rc::clone(&disabled),
                msix.clone(),
            );
            let spi = SPI_NVME + index as u32;
            let primary = Arc::clone(&primary_kick);
            // With HVF's GIC the workers pulse the SPI themselves (QEMU
            // raises interrupts from its I/O threads too); without it, vCPU
            // 0 must.
            let raise: Box<dyn Fn() + Send + Sync> = if gic {
                Box::new(move || {
                    note_interrupt(spi);
                    // SAFETY: the GIC exists for the VM's lifetime.
                    unsafe { raise_spi_edge(spi) };
                })
            } else {
                Box::new(move || {
                    let id = primary.load(Ordering::Acquire);
                    if id != u64::MAX {
                        kick(&[id]);
                    }
                })
            };
            let device = devices::nvme::Nvme::new(bar, disk, Arc::new(ram.view()), raise, msix);
            nvme.push(NvmeIrq {
                line: lines.len(),
                signal: device.signal(),
                raised_seen: 0,
            });
            direct.push(device.registers());
            lines.push(SpiLine::new(spi, interrupt, disabled));
            bus.add(Box::new(device));
        }

        if args.disk.is_some() || args.iso.is_some() || args.tools_iso.is_some() {
            let open = |path: &PathBuf, kind, what: &str| {
                storage::Storage::open(path, kind)
                    .map_err(|e| format!("cannot open {what} {}: {e}", path.display()))
            };
            let disk = args
                .disk
                .as_ref()
                .map(|path| open(path, storage::Kind::Disk, "disk"))
                .transpose()?;
            let cd = args
                .iso
                .as_ref()
                .map(|path| open(path, storage::Kind::Optical, "ISO"))
                .transpose()?;
            let tools = args
                .tools_iso
                .as_ref()
                .map(|path| open(path, storage::Kind::Optical, "tools ISO"))
                .transpose()?;
            let bar = Rc::new(Cell::new(0));
            let (interrupt, disabled) = irq();
            pcie.add_ahci(Rc::clone(&bar), Rc::clone(&interrupt), Rc::clone(&disabled));
            lines.push(SpiLine::new(SPI_AHCI, Rc::clone(&interrupt), disabled));
            bus.add(Box::new(devices::ahci::Ahci::new(
                bar, disk, cd, tools, interrupt,
            )));
        }
        bus.add(Box::new(pcie));

        Ok(Self {
            ram,
            bus,
            boot_args,
            entry,
            lines,
            nvme,
            net,
            direct,
            waker,
            display,
            primary_kick,
            _firmware: firmware,
        })
    }

    /// `SERIALS_GPU_SIZE=WxH`: a fixed size for the guest's display.
    fn gpu_size() -> Option<(u32, u32)> {
        let value = std::env::var("SERIALS_GPU_SIZE").ok()?;
        let (width, height) = value.split_once('x')?;
        Some((width.parse().ok()?, height.parse().ok()?))
    }

    /// The firmware configuration device: ACPI and SMBIOS tables and, with
    /// `--kernel`, a Linux image for the firmware to boot. With a window it
    /// also offers ramfb, the framebuffer the firmware draws on before the
    /// guest's own display driver is up (`SERIALS_NO_RAMFB` leaves it out).
    fn fw_cfg(
        args: &Args,
        window: bool,
    ) -> Result<(devices::fw_cfg::FwCfg, Option<Ramfb>), String> {
        let mut fw_cfg = devices::fw_cfg::FwCfg::new();
        fw_cfg.add_file("opt/serials/version", b"serials 0.1\n".to_vec());
        let tables = acpi::build(
            args.tpm_socket.is_some() || args.tpm_state.is_some(),
            vcpu_count(),
            MSI_FRAME.get().copied(),
            &devices::power::aml(),
        );
        let [tables_name, loader_name] = acpi::file_names();
        fw_cfg.add_file(tables_name, tables.tables);
        fw_cfg.add_file(loader_name, tables.loader);
        let (cpu_name, cpu_mhz) = smbios::host_cpu();
        let seed = args.identity.clone().or_else(|| {
            args.nvme_target
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
        });
        let smbios = smbios::build(
            vcpu_count(),
            (args.ram_mb as u64) << 20,
            &cpu_name,
            cpu_mhz,
            smbios::uuid_from(seed.unwrap_or_default().as_bytes()),
        );
        if let Some(kernel) = &args.kernel {
            let read = |path: &std::path::Path| {
                std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))
            };
            let initrd = args.initrd.as_deref().map(read).transpose()?;
            fw_cfg.add_kernel(read(kernel)?, initrd, &args.cmdline);
        }
        fw_cfg.add_file(smbios::TABLES_FILE, smbios.tables);
        fw_cfg.add_file(smbios::ANCHOR_FILE, smbios.anchor);
        let ramfb =
            (window && std::env::var_os("SERIALS_NO_RAMFB").is_none()).then(|| fw_cfg.add_ramfb());
        Ok((fw_cfg, ramfb))
    }

    /// Mirrors device state into the interrupt lines: the NIC's INTx level
    /// and the NVMe workers' signals. Called by vCPU 0 before it raises
    /// lines.
    pub fn sync_lines(&mut self) {
        if let Some((level, interrupt)) = &self.net {
            interrupt.set(level.load(Ordering::SeqCst));
        }
        for nvme in &mut self.nvme {
            let line = &mut self.lines[nvme.line];
            nvme.signal.set_disabled(line.disabled.get());
            let (level, raised) = nvme.signal.take();
            line.level.set(level);
            // The completing thread already raised an edge for this: no
            // second one, and the line counts as freshly pulsed.
            if raised != nvme.raised_seen {
                nvme.raised_seen = raised;
                line.last = level;
                line.pulsed = std::time::Instant::now();
            }
        }
    }

    /// The state the secondary vCPU threads share, given the primary's id.
    pub fn shared_state(
        &self,
        gic: bool,
        primary: u64,
        timeout: std::time::Duration,
        cpu_on: Vec<std::sync::mpsc::Sender<(u64, u64)>>,
        mmio: std::sync::mpsc::Sender<crate::secondary::SecondaryMmio>,
        cpus: usize,
    ) -> Shared {
        Shared {
            started: Arc::new((0..cpus).map(|cpu| AtomicBool::new(cpu == 0)).collect()),
            shutdown: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            stopping: Arc::new(AtomicBool::new(false)),
            primary,
            timeout,
            gic,
            cpu_on,
            mmio,
            pending: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            direct: self.direct.clone(),
            create_turn: Arc::new(AtomicU64::new(1)),
        }
    }
}
