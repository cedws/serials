//! PCIe ECAM host bridge (QEMU virt compatible).
//!
//! The host bridge is device 0. Endpoints sit at fixed device numbers, which
//! the `_PRT` interrupt routing in `boot/dsdt.asl` depends on: AHCI 1, NVMe 2
//! and 3, virtio-gpu 4, virtio-input 5, virtio-net 6, xHCI 7, virtio-balloon 8
//! and virtio-console 9.

use crate::devices::msix::Msix;
use crate::devices::virtio_balloon::{
    BAR_SIZE as BALLOON_BAR_SIZE, NOTIFY_LENGTH as BALLOON_NOTIFY,
};
use crate::devices::virtio_console::{
    BAR_SIZE as CONSOLE_BAR_SIZE, CONFIG_LENGTH as CONSOLE_CONFIG, NOTIFY_LENGTH as CONSOLE_NOTIFY,
};
use crate::devices::virtio_gpu::BAR_SIZE as GPU_BAR_SIZE;
use crate::devices::virtio_input::BAR_SIZE as INPUT_BAR_SIZE;
use crate::devices::virtio_net::BAR_SIZE as NET_BAR_SIZE;
use crate::devices::xhci::BAR_SIZE as XHCI_BAR_SIZE;
use crate::platform::{MmioDevice, PCI_ECAM_BASE, PCI_ECAM_SIZE};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const CONFIG_SPACE: usize = 4096;
const HOST_VENDOR: u16 = 0x1b36; // Red Hat / QEMU
const HOST_DEVICE: u16 = 0x0008; // QEMU PCIe host bridge

pub struct Pcie {
    host: Vec<u8>,
    ahci: Option<AhciConfig>,
    nvme: [Option<NvmeConfig>; 2],
    gpu: Option<GpuConfig>,
    input: Option<InputConfig>,
    net: Option<NetConfig>,
    xhci: Option<InputConfig>,
    /// Small modern virtio devices (balloon, console): one BAR, INTx.
    simple: Vec<Simple>,
}

/// What differs between the simple virtio devices.
struct Simple {
    slot: u64,
    device_id: u16,
    class: u32,
    bar_size: u32,
    notify_length: u32,
    config_length: u32,
    cfg: InputConfig,
}

struct NetConfig {
    command: u16,
    bar: u32,
    probe: bool,
    base: Arc<AtomicU64>,
    interrupt: Rc<Cell<bool>>,
    interrupt_disabled: Rc<Cell<bool>>,
    msix: Option<Arc<Msix>>,
}

/// Where virtio-net's MSI-X capability sits, after its virtio capabilities.
const NET_MSIX_CAP: usize = 0x84;

struct InputConfig {
    command: u16,
    bar: u32,
    probe: bool,
    base: Rc<Cell<u64>>,
    interrupt: Rc<Cell<bool>>,
    interrupt_disabled: Rc<Cell<bool>>,
}

struct NvmeConfig {
    command: u16,
    bar: u64,
    probe_low: bool,
    probe_high: bool,
    base: Arc<AtomicU64>,
    interrupt: Rc<Cell<bool>>,
    interrupt_disabled: Rc<Cell<bool>>,
    msix: Option<Arc<Msix>>,
}

/// Where the NVMe controllers' MSI-X capability sits in config space.
const NVME_MSIX_CAP: usize = 0x40;

struct AhciConfig {
    command: u16,
    bar: u32,
    probe: bool,
    base: Rc<Cell<u64>>,
    interrupt: Rc<Cell<bool>>,
    interrupt_disabled: Rc<Cell<bool>>,
}

struct GpuConfig {
    command: u16,
    bar: u32,
    probe: bool,
    base: Rc<Cell<u64>>,
    interrupt: Rc<Cell<bool>>,
    interrupt_disabled: Rc<Cell<bool>>,
}

impl Pcie {
    pub fn new() -> Self {
        let mut host = vec![0u8; CONFIG_SPACE];
        // Vendor / device.
        host[0x00..0x02].copy_from_slice(&HOST_VENDOR.to_le_bytes());
        host[0x02..0x04].copy_from_slice(&HOST_DEVICE.to_le_bytes());
        // Command (I/O + memory + bus master off) and status.
        host[0x04..0x06].copy_from_slice(&0u16.to_le_bytes());
        host[0x06..0x08].copy_from_slice(&0x0010u16.to_le_bytes());
        // Class code: bridge / host bridge, revision 0.
        host[0x08] = 0x00;
        host[0x09] = 0x00; // host bridge
        host[0x0a] = 0x00;
        host[0x0b] = 0x06;
        // Header type: normal (host bridge), not multi-function.
        host[0x0e] = 0x00;
        // Cache line size.
        host[0x0c] = 0x10;
        Pcie {
            host,
            ahci: None,
            nvme: [None, None],
            gpu: None,
            input: None,
            net: None,
            xhci: None,
            simple: Vec::new(),
        }
    }

    pub fn add_ahci(
        &mut self,
        base: Rc<Cell<u64>>,
        interrupt: Rc<Cell<bool>>,
        interrupt_disabled: Rc<Cell<bool>>,
    ) {
        self.ahci = Some(AhciConfig {
            command: 0,
            bar: 0,
            probe: false,
            base,
            interrupt,
            interrupt_disabled,
        });
    }

    /// `msix` adds an MSI-X capability (table and pending bits in BAR 0,
    /// see devices::nvme).
    pub fn add_nvme(
        &mut self,
        base: Arc<AtomicU64>,
        interrupt: Rc<Cell<bool>>,
        interrupt_disabled: Rc<Cell<bool>>,
        msix: Option<Arc<Msix>>,
    ) {
        let slot = self
            .nvme
            .iter_mut()
            .find(|slot| slot.is_none())
            .expect("too many NVMe controllers");
        *slot = Some(NvmeConfig {
            command: 0,
            bar: 0,
            probe_low: false,
            probe_high: false,
            base,
            interrupt,
            interrupt_disabled,
            msix,
        });
    }

    pub fn add_gpu(
        &mut self,
        base: Rc<Cell<u64>>,
        interrupt: Rc<Cell<bool>>,
        interrupt_disabled: Rc<Cell<bool>>,
    ) {
        self.gpu = Some(GpuConfig {
            command: 0,
            bar: 0,
            probe: false,
            base,
            interrupt,
            interrupt_disabled,
        });
    }

    pub fn add_input(
        &mut self,
        base: Rc<Cell<u64>>,
        interrupt: Rc<Cell<bool>>,
        interrupt_disabled: Rc<Cell<bool>>,
    ) {
        self.input = Some(InputConfig {
            command: 0,
            bar: 0,
            probe: false,
            base,
            interrupt,
            interrupt_disabled,
        });
    }

    /// `msix` adds an MSI-X capability (see devices::virtio_net).
    pub fn add_net(
        &mut self,
        base: Arc<AtomicU64>,
        interrupt: Rc<Cell<bool>>,
        interrupt_disabled: Rc<Cell<bool>>,
        msix: Option<Arc<Msix>>,
    ) {
        self.net = Some(NetConfig {
            command: 0,
            bar: 0,
            probe: false,
            base,
            interrupt,
            interrupt_disabled,
            msix,
        });
    }

    /// xHCI controller (device 7) for the USB tablet.
    pub fn add_xhci(
        &mut self,
        base: Rc<Cell<u64>>,
        interrupt: Rc<Cell<bool>>,
        interrupt_disabled: Rc<Cell<bool>>,
    ) {
        self.xhci = Some(InputConfig {
            command: 0,
            bar: 0,
            probe: false,
            base,
            interrupt,
            interrupt_disabled,
        });
    }

    /// virtio-balloon (device 8): memory returned to the host.
    pub fn add_balloon(
        &mut self,
        base: Rc<Cell<u64>>,
        interrupt: Rc<Cell<bool>>,
        interrupt_disabled: Rc<Cell<bool>>,
    ) {
        self.add_simple(
            8,
            0x1045,
            0x00ff_0001,
            BALLOON_BAR_SIZE as u32,
            BALLOON_NOTIFY,
            8,
            base,
            interrupt,
            interrupt_disabled,
        );
    }

    /// virtio-console (device 9): the host clipboard agent's serial port.
    pub fn add_console(
        &mut self,
        base: Rc<Cell<u64>>,
        interrupt: Rc<Cell<bool>>,
        interrupt_disabled: Rc<Cell<bool>>,
    ) {
        self.add_simple(
            9,
            0x1043,
            0x0780_0001,
            CONSOLE_BAR_SIZE as u32,
            CONSOLE_NOTIFY,
            CONSOLE_CONFIG,
            base,
            interrupt,
            interrupt_disabled,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn add_simple(
        &mut self,
        slot: u64,
        device_id: u16,
        class: u32,
        bar_size: u32,
        notify_length: u32,
        config_length: u32,
        base: Rc<Cell<u64>>,
        interrupt: Rc<Cell<bool>>,
        interrupt_disabled: Rc<Cell<bool>>,
    ) {
        self.simple.push(Simple {
            slot,
            device_id,
            class,
            bar_size,
            notify_length,
            config_length,
            cfg: InputConfig {
                command: 0,
                bar: 0,
                probe: false,
                base,
                interrupt,
                interrupt_disabled,
            },
        });
    }

    fn decode(&self, offset: u64) -> Option<usize> {
        if offset >= PCI_ECAM_SIZE {
            return None;
        }
        let bus = (offset >> 20) & 0xff;
        let dev = (offset >> 15) & 0x1f;
        let func = (offset >> 12) & 0x7;
        let reg = (offset & 0xfff) as usize;
        if bus == 0 && dev == 0 && func == 0 && reg < CONFIG_SPACE {
            Some(reg)
        } else {
            None
        }
    }
}

impl Default for Pcie {
    fn default() -> Self {
        Self::new()
    }
}

impl MmioDevice for Pcie {
    fn base(&self) -> u64 {
        PCI_ECAM_BASE
    }

    fn size(&self) -> u64 {
        PCI_ECAM_SIZE
    }

    fn read(&mut self, offset: u64, size: usize) -> u64 {
        if matches!(offset >> 12, 16 | 24) {
            let slot = ((offset >> 12) - 16) as usize / 8;
            if let Some(nvme) = &self.nvme[slot] {
                let mut data = [0u8; 256];
                data[0..2].copy_from_slice(&0x1b36u16.to_le_bytes());
                data[2..4].copy_from_slice(&0x0010u16.to_le_bytes());
                data[4..6].copy_from_slice(&nvme.command.to_le_bytes());
                if nvme.interrupt.get() && !nvme.interrupt_disabled.get() {
                    data[6] |= 8;
                }
                data[8..12].copy_from_slice(&0x0108_0201u32.to_le_bytes());
                let low = if nvme.probe_low {
                    0xffff_c004
                } else {
                    nvme.bar as u32 | 4
                };
                let high = if nvme.probe_high {
                    u32::MAX
                } else {
                    (nvme.bar >> 32) as u32
                };
                data[0x10..0x14].copy_from_slice(&low.to_le_bytes());
                data[0x14..0x18].copy_from_slice(&high.to_le_bytes());
                data[0x3d] = 1;
                if let Some(msix) = &nvme.msix {
                    let cap = NVME_MSIX_CAP;
                    data[6] |= 0x10;
                    data[0x34] = cap as u8;
                    set_msix_cap(&mut data, cap, 0, msix);
                }
                let reg = (offset & 0xfff) as usize;
                let mut value = 0;
                for i in 0..size {
                    value |= u64::from(data.get(reg + i).copied().unwrap_or(0)) << (i * 8);
                }
                return value;
            }
        }
        if (offset >> 12) == 8
            && let Some(ahci) = &self.ahci
        {
            if crate::platform::trace() {
                eprintln!("ahci config read {:#x} size {size}", offset & 0xfff);
            }
            let mut data = [0u8; 256];
            data[0..2].copy_from_slice(&0x8086u16.to_le_bytes());
            data[2..4].copy_from_slice(&0x2922u16.to_le_bytes());
            data[4..6].copy_from_slice(&ahci.command.to_le_bytes());
            if ahci.interrupt.get() && !ahci.interrupt_disabled.get() {
                data[6] |= 8;
            }
            data[8..12].copy_from_slice(&0x0106_0102u32.to_le_bytes());
            data[0x24..0x28]
                .copy_from_slice(&(if ahci.probe { 0xffff_f000 } else { ahci.bar }).to_le_bytes());
            data[0x3d] = 1;
            let reg = (offset & 0xfff) as usize;
            let mut value = 0u64;
            for i in 0..size {
                value |= u64::from(data.get(reg + i).copied().unwrap_or(0)) << (i * 8);
            }
            return value;
        }
        if (offset >> 12) == 32
            && let Some(gpu) = &self.gpu
        {
            let mut data = [0u8; CONFIG_SPACE];
            data[0..2].copy_from_slice(&0x1af4u16.to_le_bytes());
            data[2..4].copy_from_slice(&0x1050u16.to_le_bytes());
            data[4..6].copy_from_slice(&gpu.command.to_le_bytes());
            data[6..8].copy_from_slice(&0x0010u16.to_le_bytes());
            if gpu.interrupt.get() && !gpu.interrupt_disabled.get() {
                data[6] |= 8;
            }
            data[8..12].copy_from_slice(&0x0380_0001u32.to_le_bytes());
            data[0x0e] = 0;
            data[0x10..0x14].copy_from_slice(
                &(if gpu.probe {
                    !(GPU_BAR_SIZE as u32 - 1)
                } else {
                    gpu.bar
                })
                .to_le_bytes(),
            );
            data[0x2c..0x2e].copy_from_slice(&0x1af4u16.to_le_bytes());
            data[0x2e..0x30].copy_from_slice(&0x0050u16.to_le_bytes());
            data[0x34] = 0x40;
            set_virtio_cap(&mut data, 0x40, 0x50, 16, 1, 0, 0x100);
            set_virtio_cap(&mut data, 0x50, 0x64, 20, 2, 0x100, 8);
            data[0x60..0x64].copy_from_slice(&4u32.to_le_bytes());
            set_virtio_cap(&mut data, 0x64, 0x74, 16, 3, 0x200, 1);
            set_virtio_cap(&mut data, 0x74, 0, 16, 4, 0x300, 0x10);
            data[0x3d] = 1;
            let reg = (offset & 0xfff) as usize;
            let mut value = 0;
            for i in 0..size {
                value |= u64::from(data.get(reg + i).copied().unwrap_or(0)) << (i * 8);
            }
            return value;
        }
        if (offset >> 12) == 40
            && let Some(input) = &self.input
        {
            let mut data = [0u8; CONFIG_SPACE];
            data[0..2].copy_from_slice(&0x1af4u16.to_le_bytes());
            data[2..4].copy_from_slice(&0x1052u16.to_le_bytes());
            data[4..6].copy_from_slice(&input.command.to_le_bytes());
            data[6..8].copy_from_slice(&0x0010u16.to_le_bytes());
            if input.interrupt.get() && !input.interrupt_disabled.get() {
                data[6] |= 8;
            }
            data[8..12].copy_from_slice(&0x0980_0001u32.to_le_bytes());
            data[0x10..0x14].copy_from_slice(
                &(if input.probe {
                    !(INPUT_BAR_SIZE as u32 - 1)
                } else {
                    input.bar
                })
                .to_le_bytes(),
            );
            data[0x2c..0x2e].copy_from_slice(&0x0052u16.to_le_bytes());
            data[0x2e..0x30].copy_from_slice(&0x1af4u16.to_le_bytes());
            data[0x34] = 0x40;
            set_virtio_cap(&mut data, 0x40, 0x50, 16, 1, 0, 0x100);
            set_virtio_cap(&mut data, 0x50, 0x64, 20, 2, 0x100, 8);
            data[0x60..0x64].copy_from_slice(&4u32.to_le_bytes());
            set_virtio_cap(&mut data, 0x64, 0x74, 16, 3, 0x200, 1);
            set_virtio_cap(&mut data, 0x74, 0, 16, 4, 0x300, 0x88);
            data[0x3d] = 1;
            let reg = (offset & 0xfff) as usize;
            let mut value = 0;
            for i in 0..size {
                value |= u64::from(data.get(reg + i).copied().unwrap_or(0)) << (i * 8);
            }
            return value;
        }
        if (offset >> 12) == 48
            && let Some(net) = &self.net
        {
            let mut data = [0u8; CONFIG_SPACE];
            data[0..2].copy_from_slice(&0x1af4u16.to_le_bytes());
            data[2..4].copy_from_slice(&0x1041u16.to_le_bytes());
            data[4..6].copy_from_slice(&net.command.to_le_bytes());
            data[6..8].copy_from_slice(&0x0010u16.to_le_bytes());
            if net.interrupt.get() && !net.interrupt_disabled.get() {
                data[6] |= 8;
            }
            data[8..12].copy_from_slice(&0x0200_0001u32.to_le_bytes());
            data[0x10..0x14].copy_from_slice(
                &(if net.probe {
                    !(NET_BAR_SIZE as u32 - 1)
                } else {
                    net.bar
                })
                .to_le_bytes(),
            );
            data[0x2c..0x2e].copy_from_slice(&0x1af4u16.to_le_bytes());
            data[0x2e..0x30].copy_from_slice(&0x0001u16.to_le_bytes());
            data[0x34] = 0x40;
            set_virtio_cap(&mut data, 0x40, 0x50, 16, 1, 0, 0x100);
            set_virtio_cap(&mut data, 0x50, 0x64, 20, 2, 0x100, 8);
            data[0x60..0x64].copy_from_slice(&4u32.to_le_bytes());
            set_virtio_cap(&mut data, 0x64, 0x74, 16, 3, 0x200, 1);
            let next = if net.msix.is_some() {
                NET_MSIX_CAP as u8
            } else {
                0
            };
            set_virtio_cap(&mut data, 0x74, next, 16, 4, 0x300, 8);
            if let Some(msix) = &net.msix {
                set_msix_cap(&mut data, NET_MSIX_CAP, 0, msix);
            }
            data[0x3d] = 1;
            let reg = (offset & 0xfff) as usize;
            let mut value = 0;
            for i in 0..size {
                value |= u64::from(data.get(reg + i).copied().unwrap_or(0)) << (i * 8);
            }
            return value;
        }
        if (offset >> 12) == 56
            && let Some(xhci) = &self.xhci
        {
            let mut data = [0u8; 256];
            // QEMU's xHCI IDs; Windows binds usbxhci by class 0c0330.
            data[0..2].copy_from_slice(&0x1b36u16.to_le_bytes());
            data[2..4].copy_from_slice(&0x000du16.to_le_bytes());
            data[4..6].copy_from_slice(&xhci.command.to_le_bytes());
            if xhci.interrupt.get() && !xhci.interrupt_disabled.get() {
                data[6] |= 8;
            }
            data[8..12].copy_from_slice(&0x0c03_3001u32.to_le_bytes());
            data[0x10..0x14].copy_from_slice(
                &(if xhci.probe {
                    !(XHCI_BAR_SIZE as u32 - 1)
                } else {
                    xhci.bar
                })
                .to_le_bytes(),
            );
            data[0x2c..0x2e].copy_from_slice(&0x1af4u16.to_le_bytes());
            data[0x2e..0x30].copy_from_slice(&0x1100u16.to_le_bytes());
            data[0x3d] = 1;
            // SBRN (USB 3.0) and FLADJ, as real controllers report.
            data[0x60] = 0x30;
            data[0x61] = 0x20;
            let reg = (offset & 0xfff) as usize;
            let mut value = 0;
            for i in 0..size {
                value |= u64::from(data.get(reg + i).copied().unwrap_or(0)) << (i * 8);
            }
            return value;
        }
        if let Some(device) = self.simple.iter().find(|d| offset >> 12 == d.slot * 8) {
            let cfg = &device.cfg;
            let mut data = [0u8; CONFIG_SPACE];
            // A modern (1.x) virtio device, identified as QEMU's is, which
            // is what Red Hat's Windows drivers bind to.
            data[0..2].copy_from_slice(&0x1af4u16.to_le_bytes());
            data[2..4].copy_from_slice(&device.device_id.to_le_bytes());
            data[4..6].copy_from_slice(&cfg.command.to_le_bytes());
            data[6..8].copy_from_slice(&0x0010u16.to_le_bytes());
            if cfg.interrupt.get() && !cfg.interrupt_disabled.get() {
                data[6] |= 8;
            }
            data[8..12].copy_from_slice(&device.class.to_le_bytes());
            data[0x10..0x14].copy_from_slice(
                &(if cfg.probe {
                    !(device.bar_size - 1)
                } else {
                    cfg.bar
                })
                .to_le_bytes(),
            );
            data[0x2c..0x2e].copy_from_slice(&0x1af4u16.to_le_bytes());
            data[0x2e..0x30].copy_from_slice(&0x1100u16.to_le_bytes());
            data[0x34] = 0x40;
            set_virtio_cap(&mut data, 0x40, 0x50, 16, 1, 0, 0x100);
            set_virtio_cap(&mut data, 0x50, 0x64, 20, 2, 0x100, device.notify_length);
            data[0x60..0x64].copy_from_slice(&4u32.to_le_bytes());
            set_virtio_cap(&mut data, 0x64, 0x74, 16, 3, 0x200, 1);
            set_virtio_cap(&mut data, 0x74, 0, 16, 4, 0x300, device.config_length);
            data[0x3d] = 1;
            let reg = (offset & 0xfff) as usize;
            let mut value = 0;
            for i in 0..size {
                value |= u64::from(data.get(reg + i).copied().unwrap_or(0)) << (i * 8);
            }
            return value;
        }
        let Some(reg) = self.decode(offset) else {
            // No device at this address: config reads return all ones.
            return if size >= 8 {
                u64::MAX
            } else {
                (1u64 << (8 * size)) - 1
            };
        };
        let mut value = 0u64;
        for i in 0..size {
            if reg + i < CONFIG_SPACE {
                value |= (self.host[reg + i] as u64) << (8 * i);
            } else {
                value |= 0xffu64 << (8 * i);
            }
        }
        value
    }

    fn write(&mut self, offset: u64, value: u64, size: usize) {
        if matches!(offset >> 12, 16 | 24) {
            let slot = ((offset >> 12) - 16) as usize / 8;
            if let Some(nvme) = &mut self.nvme[slot] {
                let reg = offset & 0xfff;
                if reg == 4 && (size == 2 || size == 4) {
                    nvme.command = value as u16 & 0x0407;
                    nvme.interrupt_disabled.set(nvme.command & 0x400 != 0);
                } else if reg == 0x10 && size == 4 {
                    nvme.probe_low = value as u32 == u32::MAX;
                    if !nvme.probe_low {
                        nvme.bar = (nvme.bar & !0xffff_ffff) | (value & 0xffff_c000);
                    }
                } else if reg == 0x14 && size == 4 {
                    nvme.probe_high = value as u32 == u32::MAX;
                    if !nvme.probe_high {
                        nvme.bar = (nvme.bar & 0xffff_ffff) | ((value as u32 as u64) << 32);
                    }
                } else if let Some(msix) = &nvme.msix {
                    write_msix_control(msix, NVME_MSIX_CAP, reg as usize, value, size);
                }
                nvme.base.store(
                    if nvme.command & 2 != 0 { nvme.bar } else { 0 },
                    Ordering::Release,
                );
            }
            return;
        }
        if (offset >> 12) == 8 {
            if let Some(ahci) = &mut self.ahci {
                if crate::platform::trace() {
                    eprintln!(
                        "ahci config write {:#x} = {value:#x} size {size}",
                        offset & 0xfff
                    );
                }
                let reg = (offset & 0xfff) as usize;
                if reg == 4 && (size == 2 || size == 4) {
                    ahci.command = value as u16 & 0x0407;
                    ahci.interrupt_disabled.set(ahci.command & 0x400 != 0);
                } else if reg == 0x24 && size == 4 {
                    ahci.probe = value as u32 == u32::MAX;
                    if !ahci.probe {
                        ahci.bar = value as u32 & 0xffff_f000;
                    }
                }
                ahci.base.set(if ahci.command & 2 != 0 {
                    u64::from(ahci.bar)
                } else {
                    0
                });
            }
            return;
        }
        if (offset >> 12) == 32 {
            if let Some(gpu) = &mut self.gpu {
                let reg = (offset & 0xfff) as usize;
                if reg == 4 && (size == 2 || size == 4) {
                    gpu.command = value as u16 & 0x0407;
                    gpu.interrupt_disabled.set(gpu.command & 0x400 != 0);
                } else if reg == 0x10 && size == 4 {
                    gpu.probe = value as u32 == u32::MAX;
                    if !gpu.probe {
                        gpu.bar = value as u32 & !(GPU_BAR_SIZE as u32 - 1);
                    }
                }
                gpu.base.set(if gpu.command & 2 != 0 {
                    u64::from(gpu.bar)
                } else {
                    0
                });
            }
            return;
        }
        if (offset >> 12) == 40 {
            if let Some(input) = &mut self.input {
                let reg = (offset & 0xfff) as usize;
                if reg == 4 && (size == 2 || size == 4) {
                    input.command = value as u16 & 0x0407;
                    input.interrupt_disabled.set(input.command & 0x400 != 0);
                } else if reg == 0x10 && size == 4 {
                    input.probe = value as u32 == u32::MAX;
                    if !input.probe {
                        input.bar = value as u32 & !(INPUT_BAR_SIZE as u32 - 1);
                    }
                }
                input.base.set(if input.command & 2 != 0 {
                    u64::from(input.bar)
                } else {
                    0
                });
            }
            return;
        }
        if (offset >> 12) == 48 {
            if let Some(net) = &mut self.net {
                let reg = (offset & 0xfff) as usize;
                if reg == 4 && (size == 2 || size == 4) {
                    net.command = value as u16 & 0x0407;
                    net.interrupt_disabled.set(net.command & 0x400 != 0);
                } else if reg == 0x10 && size == 4 {
                    net.probe = value as u32 == u32::MAX;
                    if !net.probe {
                        net.bar = value as u32 & !(NET_BAR_SIZE as u32 - 1);
                    }
                } else if let Some(msix) = &net.msix {
                    write_msix_control(msix, NET_MSIX_CAP, reg, value, size);
                }
                net.base.store(
                    if net.command & 2 != 0 {
                        u64::from(net.bar)
                    } else {
                        0
                    },
                    Ordering::Release,
                );
            }
            return;
        }
        if (offset >> 12) == 56 {
            if let Some(xhci) = &mut self.xhci {
                let reg = (offset & 0xfff) as usize;
                if reg == 4 && (size == 2 || size == 4) {
                    xhci.command = value as u16 & 0x0407;
                    xhci.interrupt_disabled.set(xhci.command & 0x400 != 0);
                } else if reg == 0x10 && size == 4 {
                    xhci.probe = value as u32 == u32::MAX;
                    if !xhci.probe {
                        xhci.bar = value as u32 & !(XHCI_BAR_SIZE as u32 - 1);
                    }
                }
                xhci.base.set(if xhci.command & 2 != 0 {
                    u64::from(xhci.bar)
                } else {
                    0
                });
            }
            return;
        }
        if let Some(device) = self.simple.iter_mut().find(|d| offset >> 12 == d.slot * 8) {
            let reg = (offset & 0xfff) as usize;
            let mask = !(device.bar_size - 1);
            let cfg = &mut device.cfg;
            if reg == 4 && (size == 2 || size == 4) {
                cfg.command = value as u16 & 0x0407;
                cfg.interrupt_disabled.set(cfg.command & 0x400 != 0);
            } else if reg == 0x10 && size == 4 {
                cfg.probe = value as u32 == u32::MAX;
                if !cfg.probe {
                    cfg.bar = value as u32 & mask;
                }
            }
            cfg.base.set(if cfg.command & 2 != 0 {
                u64::from(cfg.bar)
            } else {
                0
            });
            return;
        }
        let Some(reg) = self.decode(offset) else {
            return;
        };
        for i in 0..size {
            if reg + i < CONFIG_SPACE {
                self.host[reg + i] = (value >> (8 * i)) as u8;
            }
        }
        // Vendor/device are read-only.
        self.host[0x00..0x02].copy_from_slice(&HOST_VENDOR.to_le_bytes());
        self.host[0x02..0x04].copy_from_slice(&HOST_DEVICE.to_le_bytes());
    }
}

/// An MSI-X capability at `at` (next pointer `next`), its table and pending
/// bits in BAR 0.
fn set_msix_cap(data: &mut [u8], at: usize, next: u8, msix: &Msix) {
    data[at] = 0x11;
    data[at + 1] = next;
    data[at + 2..at + 4].copy_from_slice(&msix.control().to_le_bytes());
    data[at + 4..at + 8].copy_from_slice(&(msix.table_offset() as u32).to_le_bytes());
    data[at + 8..at + 12].copy_from_slice(&(msix.pba_offset() as u32).to_le_bytes());
}

/// Message control writes to an MSI-X capability at `cap` (the upper half
/// of its first dword).
fn write_msix_control(msix: &Msix, cap: usize, reg: usize, value: u64, size: usize) {
    match (reg, size) {
        (r, 2) if r == cap + 2 => msix.set_control(value as u16),
        (r, 4) if r == cap => msix.set_control((value >> 16) as u16),
        _ => {}
    }
}

fn set_virtio_cap(
    data: &mut [u8],
    at: usize,
    next: u8,
    length: u8,
    kind: u8,
    offset: u32,
    region_length: u32,
) {
    data[at] = 9;
    data[at + 1] = next;
    data[at + 2] = length;
    data[at + 3] = kind;
    data[at + 4] = 0;
    data[at + 8..at + 12].copy_from_slice(&offset.to_le_bytes());
    data[at + 12..at + 16].copy_from_slice(&region_length.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_bridge_identity() {
        let mut p = Pcie::new();
        assert_eq!(
            p.read(0x00, 4),
            ((HOST_DEVICE as u64) << 16) | HOST_VENDOR as u64
        );
        assert_eq!(p.read(0x0a, 1), 0x00);
        assert_eq!(p.read(0x0b, 1), 0x06);
    }

    #[test]
    fn absent_device_returns_ones() {
        let mut p = Pcie::new();
        // Bus 0, device 1, function 0.
        let off = 1u64 << 15;
        assert_eq!(p.read(off, 4), 0xffff_ffff);
    }

    #[test]
    fn command_register_is_writable_vendor_is_not() {
        let mut p = Pcie::new();
        p.write(0x04, 0x0006, 2);
        assert_eq!(p.read(0x04, 2), 0x0006);
        p.write(0x00, 0xdead_beef, 4);
        assert_eq!(
            p.read(0x00, 4),
            ((HOST_DEVICE as u64) << 16) | HOST_VENDOR as u64
        );
    }

    #[test]
    fn ahci_bar_probe_and_memory_enable() {
        let mut p = Pcie::new();
        let base = Rc::new(Cell::new(0));
        p.add_ahci(
            Rc::clone(&base),
            Rc::new(Cell::new(false)),
            Rc::new(Cell::new(false)),
        );
        let dev = 1 << 15;
        assert_eq!(p.read(dev, 4), 0x2922_8086);
        assert_eq!(p.read(dev + 8, 4), 0x0106_0102);
        p.write(dev + 0x24, u32::MAX as u64, 4);
        assert_eq!(p.read(dev + 0x24, 4), 0xffff_f000);
        p.write(dev + 0x24, 0x3f00_0000, 4);
        assert_eq!(base.get(), 0);
        p.write(dev + 4, 6, 2);
        assert_eq!(base.get(), 0x3f00_0000);
        p.write(dev + 4, 0, 2);
        assert_eq!(base.get(), 0);
    }

    #[test]
    fn nvme_controllers_have_independent_bars() {
        let mut pcie = Pcie::new();
        let first = Arc::new(AtomicU64::new(0));
        let second = Arc::new(AtomicU64::new(0));
        pcie.add_nvme(
            Arc::clone(&first),
            Rc::new(Cell::new(false)),
            Rc::new(Cell::new(false)),
            None,
        );
        pcie.add_nvme(
            Arc::clone(&second),
            Rc::new(Cell::new(false)),
            Rc::new(Cell::new(false)),
            None,
        );
        let one = 2 << 15;
        let two = 3 << 15;
        for device in [one, two] {
            assert_eq!(pcie.read(device, 4), 0x0010_1b36);
            pcie.write(device + 0x10, u32::MAX as u64, 4);
            assert_eq!(pcie.read(device + 0x10, 4), 0xffff_c004);
        }
        pcie.write(one + 0x10, 0x3f00_0000, 4);
        pcie.write(two + 0x10, 0x3f00_4000, 4);
        pcie.write(one + 4, 6, 2);
        pcie.write(two + 4, 6, 2);
        assert_eq!(first.load(Ordering::Relaxed), 0x3f00_0000);
        assert_eq!(second.load(Ordering::Relaxed), 0x3f00_4000);
        // No MSI-X: no capability list.
        assert_eq!(pcie.read(one + 6, 2) & 0x10, 0);
    }

    #[test]
    fn nvme_msix_capability_controls_the_device() {
        let mut pcie = Pcie::new();
        let msix = Arc::new(crate::devices::nvme::msix(Box::new(|_, _| {})));
        pcie.add_nvme(
            Arc::new(AtomicU64::new(0)),
            Rc::new(Cell::new(false)),
            Rc::new(Cell::new(false)),
            Some(Arc::clone(&msix)),
        );
        let device = 2 << 15;
        assert_eq!(pcie.read(device + 6, 2) & 0x10, 0x10);
        let cap = pcie.read(device + 0x34, 1);
        assert_eq!(cap, NVME_MSIX_CAP as u64);
        let header = pcie.read(device + cap, 4);
        assert_eq!(header & 0xff, 0x11);
        assert_eq!(
            (header >> 16) & 0x7ff,
            crate::devices::nvme::VECTORS as u64 - 1
        );
        assert_eq!(
            pcie.read(device + cap + 4, 4),
            crate::devices::nvme::MSIX_TABLE
        );
        assert_eq!(
            pcie.read(device + cap + 8, 4),
            crate::devices::nvme::MSIX_PBA
        );
        pcie.write(device + cap + 2, 0x8000, 2);
        assert_eq!(msix.control() & 0xc000, 0x8000);
        pcie.write(device + cap, 0xc000_0000, 4);
        assert_eq!(msix.control() & 0xc000, 0xc000);
    }

    #[test]
    fn balloon_is_a_modern_virtio_device_with_a_probeable_bar() {
        let mut pcie = Pcie::new();
        let base = Rc::new(Cell::new(0));
        pcie.add_balloon(
            Rc::clone(&base),
            Rc::new(Cell::new(false)),
            Rc::new(Cell::new(false)),
        );
        let device = 8 << 15;
        assert_eq!(pcie.read(device, 4), 0x1045_1af4);
        assert_eq!(pcie.read(device + 0x2c, 4), 0x1100_1af4);
        assert_eq!(pcie.read(device + 8, 4), 0x00ff_0001);
        pcie.write(device + 0x10, u32::MAX as u64, 4);
        assert_eq!(
            pcie.read(device + 0x10, 4),
            !(BALLOON_BAR_SIZE as u32 - 1) as u64
        );
        pcie.write(device + 0x10, 0x3f00_5000, 4);
        pcie.write(device + 4, 2, 2);
        assert_eq!(base.get(), 0x3f00_5000);
        // The capability list reaches the device configuration (type 4).
        let mut at = pcie.read(device + 0x34, 1);
        let mut kinds = Vec::new();
        while at != 0 {
            kinds.push(pcie.read(device + at + 3, 1));
            at = pcie.read(device + at + 1, 1);
        }
        assert_eq!(kinds, [1, 2, 3, 4]);
        // Device 9 is empty until a console is added.
        assert_eq!(pcie.read(9 << 15, 4), 0xffff_ffff);
    }

    #[test]
    fn console_is_a_modern_virtio_serial_controller() {
        let mut pcie = Pcie::new();
        let base = Rc::new(Cell::new(0));
        pcie.add_console(
            Rc::clone(&base),
            Rc::new(Cell::new(false)),
            Rc::new(Cell::new(false)),
        );
        let device = 9 << 15;
        assert_eq!(pcie.read(device, 4), 0x1043_1af4);
        assert_eq!(pcie.read(device + 8, 4), 0x0780_0001);
        pcie.write(device + 0x10, u32::MAX as u64, 4);
        assert_eq!(
            pcie.read(device + 0x10, 4),
            !(CONSOLE_BAR_SIZE as u32 - 1) as u64
        );
        pcie.write(device + 0x10, 0x3f00_6000, 4);
        pcie.write(device + 4, 2, 2);
        assert_eq!(base.get(), 0x3f00_6000);
        // Its device configuration (type 4) is as long as the console's.
        assert_eq!(pcie.read(device + 0x74 + 12, 4), CONSOLE_CONFIG as u64);
        assert_eq!(pcie.read(10 << 15, 4), 0xffff_ffff);
    }
}
