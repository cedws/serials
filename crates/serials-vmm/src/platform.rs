#![allow(dead_code)] // some map entries are used by later milestones
//! Platform address map and MMIO bus.

pub const RAM_BASE: u64 = 0x4000_0000;
pub const RAM_SIZE_DEFAULT: usize = 128 * 1024 * 1024;
/// 512 KiB into RAM, leaving room for firmware in real configurations.
pub const ENTRY_OFFSET: usize = 0x0008_0000;

// QEMU `virt`-compatible platform map.
pub const FLASH_CODE_BASE: u64 = 0x0000_0000;
pub const FLASH_CODE_SIZE: usize = 64 * 1024 * 1024;
pub const FLASH_VARS_BASE: u64 = 0x0400_0000;
pub const FLASH_VARS_SIZE: usize = 64 * 1024 * 1024;

pub const GIC_DIST_BASE: u64 = 0x0800_0000;
pub const GIC_REDIST_BASE: u64 = 0x080a_0000;
pub const GIC_MSI_BASE: u64 = 0x0b00_0000;

pub const UART_BASE: u64 = 0x0900_0000;
pub const UART_SIZE: u64 = 0x1000;
pub const UART_IRQ: u32 = 33;

pub const RTC_BASE: u64 = 0x0901_0000;
pub const RTC_SIZE: u64 = 0x1000;
pub const RTC_IRQ: u32 = 34;

pub const FW_CFG_BASE: u64 = 0x0902_0000;
pub const FW_CFG_SIZE: u64 = 0x1000;
pub const FW_CFG_IRQ: u32 = 35;

pub const VIRTIO_MMIO_BASE: u64 = 0x0a00_0000;
pub const VIRTIO_MMIO_SIZE: u64 = 0x4000;

pub const PCI_ECAM_BASE: u64 = 0x1000_0000;
pub const PCI_ECAM_SIZE: u64 = 0x1000_0000;
pub const PCI_MMIO_BASE: u64 = 0x3f00_0000;
pub const PCI_MMIO_SIZE: u64 = 0x0100_0000;

pub const VIRTIO_NET_BASE: u64 = VIRTIO_MMIO_BASE;
pub const VIRTIO_NET_SIZE: u64 = 0x1000;
pub const VIRTIO_NET_IRQ: u32 = 48;

/// Whether the environment variable `$name` is set, read once per use site
/// (device paths check their trace switches on every access).
#[macro_export]
macro_rules! env_flag {
    ($name:literal) => {{
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os($name).is_some())
    }};
}

/// SERIALS_TRACE.
pub fn trace() -> bool {
    crate::env_flag!("SERIALS_TRACE")
}

/// Guest physical memory, used by devices that DMA (currently fw_cfg).
pub trait GuestMem {
    fn read_guest(&self, addr: u64, buf: &mut [u8]) -> bool;
    fn write_guest(&mut self, addr: u64, buf: &[u8]) -> bool;
}

/// Guest RAM through its host mapping, for device threads other than vCPU
/// 0's (the NVMe I/O workers). Guest RAM may change underneath, as it does
/// for the guest itself.
pub trait HostMem: Send + Sync {
    /// The host address of `len` bytes of guest RAM at `addr`, if all of
    /// them are RAM.
    fn host(&self, addr: u64, len: usize) -> Option<*mut u8>;

    fn read_host(&self, addr: u64, buf: &mut [u8]) -> bool {
        let Some(src) = self.host(addr, buf.len()) else {
            return false;
        };
        // SAFETY: `host` vouches for `buf.len()` mapped bytes.
        unsafe { std::ptr::copy_nonoverlapping(src, buf.as_mut_ptr(), buf.len()) };
        true
    }

    fn write_host(&self, addr: u64, buf: &[u8]) -> bool {
        let Some(dst) = self.host(addr, buf.len()) else {
            return false;
        };
        // SAFETY: as above; guest RAM is mapped writable.
        unsafe { std::ptr::copy_nonoverlapping(buf.as_ptr(), dst, buf.len()) };
        true
    }
}

/// Guest RAM through its host mapping, as `GuestMem`, for device code
/// that runs on any thread.
pub struct HostAccess<'a>(pub &'a dyn HostMem);

impl GuestMem for HostAccess<'_> {
    fn read_guest(&self, addr: u64, buf: &mut [u8]) -> bool {
        self.0.read_host(addr, buf)
    }
    fn write_guest(&mut self, addr: u64, buf: &[u8]) -> bool {
        self.0.write_host(addr, buf)
    }
}

/// A device whose registers any vCPU thread may access directly, without
/// handing the access to the thread that owns the bus.
pub trait SharedMmio: Send + Sync {
    fn base(&self) -> u64;
    fn size(&self) -> u64;
    fn read(&self, offset: u64, size: usize) -> u64;
    fn write(&self, offset: u64, value: u64, size: usize);
}

pub trait MmioDevice {
    fn base(&self) -> u64;
    fn size(&self) -> u64;
    fn read(&mut self, offset: u64, size: usize) -> u64;
    fn write(&mut self, offset: u64, value: u64, size: usize);

    fn poll(&mut self, _mem: &mut dyn GuestMem) {}

    /// A write that may need to touch guest memory (e.g. fw_cfg DMA).
    fn write_with_mem(&mut self, offset: u64, value: u64, size: usize, _mem: &mut dyn GuestMem) {
        self.write(offset, value, size);
    }
}

#[derive(Default)]
pub struct Bus {
    devices: Vec<Box<dyn MmioDevice>>,
}

impl Bus {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, dev: Box<dyn MmioDevice>) {
        self.devices.push(dev);
    }

    pub fn poll(&mut self, mem: &mut dyn GuestMem) {
        for device in &mut self.devices {
            device.poll(mem);
        }
    }

    fn find(&mut self, addr: u64) -> Option<&mut Box<dyn MmioDevice>> {
        self.devices.iter_mut().find(|d| {
            let base = d.base();
            addr >= base && addr < base + d.size()
        })
    }

    pub fn read(&mut self, addr: u64, size: usize) -> u64 {
        match self.find(addr) {
            Some(dev) => {
                let base = dev.base();
                dev.read(addr - base, size)
            }
            None => {
                eprintln!("mmio: unmapped read at 0x{addr:016x} (size {size})");
                0
            }
        }
    }

    pub fn write(&mut self, addr: u64, value: u64, size: usize) {
        match self.find(addr) {
            Some(dev) => {
                let base = dev.base();
                dev.write(addr - base, value, size);
            }
            None => {
                eprintln!("mmio: unmapped write at 0x{addr:016x} = 0x{value:x}")
            }
        }
    }

    pub fn write_with_mem(&mut self, addr: u64, value: u64, size: usize, mem: &mut dyn GuestMem) {
        match self.find(addr) {
            Some(dev) => {
                let base = dev.base();
                dev.write_with_mem(addr - base, value, size, mem);
            }
            None => {
                eprintln!("mmio: unmapped write at 0x{addr:016x} = 0x{value:x}")
            }
        }
    }
}
