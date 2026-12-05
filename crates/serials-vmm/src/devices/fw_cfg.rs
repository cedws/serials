//! QEMU-compatible fw_cfg MMIO device (selector/data/DMA ports).

use crate::platform::{FW_CFG_BASE, FW_CFG_SIZE, GuestMem, MmioDevice};
use std::cell::RefCell;
use std::rc::Rc;

const SIGNATURE: &[u8] = b"QEMU";
const ID: u32 = 3;
const FILE_DIR: u16 = 0x0019;
// QEMU's legacy items for `-kernel`: the firmware loads and runs a Linux
// image from them (see `FwCfg::add_kernel`).
const KERNEL_SIZE: u16 = 0x0008;
const INITRD_SIZE: u16 = 0x000b;
const KERNEL_DATA: u16 = 0x0011;
const INITRD_DATA: u16 = 0x0012;
const CMDLINE_SIZE: u16 = 0x0014;
const CMDLINE_DATA: u16 = 0x0015;

struct File {
    name: &'static str,
    selector: u16,
    data: Vec<u8>,
    writable: bool,
    shared: Option<Rc<RefCell<Vec<u8>>>>,
}

pub struct FwCfg {
    files: Vec<File>,
    /// Items at fixed selectors outside the file directory.
    legacy: Vec<(u16, Vec<u8>)>,
    directory: Vec<u8>,
    selector: u16,
    offset: usize,
    dma_high: u32,
}

impl FwCfg {
    pub fn new() -> Self {
        let mut cfg = FwCfg {
            files: Vec::new(),
            legacy: Vec::new(),
            directory: Vec::new(),
            selector: 0,
            offset: 0,
            dma_high: 0,
        };
        cfg.rebuild_directory();
        cfg
    }

    /// Add a file; selectors start at 0x0020 as QEMU does.
    pub fn add_file(&mut self, name: &'static str, data: Vec<u8>) {
        self.add_file_with_access(name, data, false);
    }

    fn add_file_with_access(&mut self, name: &'static str, data: Vec<u8>, writable: bool) {
        assert!(name.is_ascii() && !name.contains('\0') && name.len() < 56);
        assert!(self.files.len() < 0x4000 - 0x20);
        assert!(u32::try_from(data.len()).is_ok());
        let selector = 0x0020 + self.files.len() as u16;
        self.files.push(File {
            name,
            selector,
            data,
            writable,
            shared: None,
        });
        self.rebuild_directory();
    }

    /// Offers a Linux kernel image, an optional initial RAM disk and a
    /// command line the way QEMU's `-kernel`, `-initrd` and `-append` do, so
    /// the firmware boots them directly.
    pub fn add_kernel(&mut self, kernel: Vec<u8>, initrd: Option<Vec<u8>>, cmdline: &str) {
        let size = |data: &[u8]| (data.len() as u32).to_le_bytes().to_vec();
        let mut cmdline = cmdline.as_bytes().to_vec();
        cmdline.push(0);
        self.legacy.push((KERNEL_SIZE, size(&kernel)));
        self.legacy.push((KERNEL_DATA, kernel));
        self.legacy.push((CMDLINE_SIZE, size(&cmdline)));
        self.legacy.push((CMDLINE_DATA, cmdline));
        if let Some(initrd) = initrd {
            self.legacy.push((INITRD_SIZE, size(&initrd)));
            self.legacy.push((INITRD_DATA, initrd));
        }
    }

    pub fn add_ramfb(&mut self) -> Rc<RefCell<Vec<u8>>> {
        let data = Rc::new(RefCell::new(vec![0; 28]));
        self.add_file_with_access("etc/ramfb", vec![0; 28], true);
        self.files.last_mut().unwrap().shared = Some(Rc::clone(&data));
        data
    }

    fn rebuild_directory(&mut self) {
        let mut d = Vec::with_capacity(4 + self.files.len() * 64);
        d.extend_from_slice(&(self.files.len() as u32).to_be_bytes());
        for f in &self.files {
            d.extend_from_slice(&(f.data.len() as u32).to_be_bytes());
            d.extend_from_slice(&f.selector.to_be_bytes());
            d.extend_from_slice(&0u16.to_be_bytes()); // reserved
            let mut name = [0u8; 56];
            name[..f.name.len()].copy_from_slice(f.name.as_bytes());
            d.extend_from_slice(&name);
        }
        self.directory = d;
    }

    fn selected(&self) -> Option<&[u8]> {
        match self.selector {
            0x0000 => Some(SIGNATURE),
            0x0001 => None, // ID is handled specially
            FILE_DIR => Some(&self.directory),
            s => self
                .legacy
                .iter()
                .find(|(selector, _)| *selector == s)
                .map(|(_, data)| data.as_slice())
                .or_else(|| {
                    self.files
                        .iter()
                        .find(|f| f.selector == s)
                        .map(|f| f.data.as_slice())
                }),
        }
    }

    fn read_byte(&mut self) -> u8 {
        if self.selector == 0x0001 {
            let bytes = ID.to_le_bytes();
            let b = bytes.get(self.offset).copied().unwrap_or(0);
            self.offset += 1;
            return b;
        }
        let Some(data) = self.selected() else {
            return 0;
        };
        let b = data.get(self.offset).copied().unwrap_or(0);
        self.offset += 1;
        b
    }
}

impl Default for FwCfg {
    fn default() -> Self {
        Self::new()
    }
}

impl MmioDevice for FwCfg {
    fn base(&self) -> u64 {
        FW_CFG_BASE
    }

    fn size(&self) -> u64 {
        FW_CFG_SIZE
    }

    fn read(&mut self, offset: u64, size: usize) -> u64 {
        match offset & !7 {
            0x00 => {
                // Data port: the guest sees a byte stream in increasing address
                // order, so a little-endian load assembles the first byte low.
                let mut value = 0u64;
                for i in 0..size {
                    value |= (self.read_byte() as u64) << (8 * i);
                }
                value
            }
            0x08 => self.selector as u64,
            0x10 => {
                let signature = b"QEMU CFG";
                let start = (offset - 0x10) as usize;
                let mut value = 0;
                for i in 0..size.min(8 - start) {
                    value |= u64::from(signature[start + i]) << (8 * i);
                }
                value
            }
            _ => 0,
        }
    }

    fn write(&mut self, offset: u64, value: u64, size: usize) {
        match offset & !7 {
            0x00 => { /* writes to fw_cfg data are ignored */ }
            0x08 => {
                // The selector is a big-endian 16-bit register; EDK2 writes
                // SwapBytes16(selector), so recover it by swapping back.
                let v = value as u16;
                self.selector = if size == 1 { v } else { v.swap_bytes() };
                self.offset = 0;
                if crate::platform::trace() {
                    let name = self
                        .files
                        .iter()
                        .find(|f| f.selector == self.selector)
                        .map(|f| f.name)
                        .unwrap_or("<sig/id/dir>");
                    eprintln!("fw_cfg select 0x{:04x} {name}", self.selector);
                }
            }
            0x10 => { /* non-8-byte writes are ignored */ }
            _ => {}
        }
    }

    fn write_with_mem(&mut self, offset: u64, value: u64, size: usize, mem: &mut dyn GuestMem) {
        match (offset, size) {
            (0x10, 8) => {
                self.dma(value.swap_bytes(), mem);
                self.dma_high = 0;
            }
            (0x10, 4) => self.dma_high = (value as u32).swap_bytes(),
            (0x14, 4) => {
                let address =
                    (u64::from(self.dma_high) << 32) | u64::from((value as u32).swap_bytes());
                self.dma_high = 0;
                self.dma(address, mem);
            }
            _ => self.write(offset, value, size),
        }
    }
}

impl FwCfg {
    fn dma(&mut self, gpa: u64, mem: &mut dyn GuestMem) -> bool {
        const ERROR: u32 = 0x01;
        const READ: u32 = 0x02;
        const SKIP: u32 = 0x04;
        const SELECT: u32 = 0x08;
        const WRITE: u32 = 0x10;

        let mut desc = [0u8; 16];
        if !mem.read_guest(gpa, &mut desc) {
            return false;
        }
        let control = u32::from_be_bytes(desc[0..4].try_into().unwrap());
        let len = u32::from_be_bytes(desc[4..8].try_into().unwrap()) as usize;
        let address = u64::from_be_bytes(desc[8..16].try_into().unwrap());
        if control & (READ | SKIP | SELECT | WRITE) == 0 {
            return false;
        }

        let selector = (control >> 16) as u16;
        // QEMU clears the whole control word (including the selector bits)
        // when the transfer completes; only ERROR survives.
        let mut new_control = 0u32;
        if control & SELECT != 0 {
            self.selector = selector;
            self.offset = 0;
        }

        if control & READ != 0 {
            let src = if self.selector == 0x0001 {
                ID.to_le_bytes().to_vec()
            } else {
                self.selected().map(|d| d.to_vec()).unwrap_or_default()
            };
            let mut done = 0usize;
            while done < len {
                let count = (len - done).min(4096);
                let mut buf = [0u8; 4096];
                let start = self.offset.saturating_add(done);
                let available = src.len().saturating_sub(start).min(count);
                if available > 0 {
                    buf[..available].copy_from_slice(&src[start..start + available]);
                }
                if address
                    .checked_add(done as u64)
                    .is_none_or(|target| !mem.write_guest(target, &buf[..count]))
                {
                    new_control |= ERROR;
                    break;
                }
                done += count;
            }
            self.offset = self.offset.saturating_add(len);
        } else if control & WRITE != 0 {
            if let Some(file) = self.files.iter_mut().find(|f| {
                f.selector == self.selector
                    && f.writable
                    && self
                        .offset
                        .checked_add(len)
                        .is_some_and(|end| end <= f.data.len())
            }) {
                if mem.read_guest(address, &mut file.data[self.offset..self.offset + len]) {
                    self.offset += len;
                    if let Some(shared) = &file.shared {
                        shared.borrow_mut().copy_from_slice(&file.data);
                    }
                } else {
                    new_control |= ERROR;
                }
            } else {
                new_control |= ERROR;
            }
        } else if control & SKIP != 0 {
            self.offset = self.offset.saturating_add(len);
        }

        desc[0..4].copy_from_slice(&new_control.to_be_bytes());
        let _ = mem.write_guest(gpa, &desc);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_bytes(cfg: &mut FwCfg, n: usize) -> Vec<u8> {
        (0..n).map(|_| cfg.read_byte()).collect()
    }

    #[test]
    fn signature_and_id() {
        let mut cfg = FwCfg::new();
        cfg.write(0x08, 0u16.swap_bytes() as u64, 2);
        assert_eq!(read_bytes(&mut cfg, 4), b"QEMU");
        cfg.write(0x08, 1u16.swap_bytes() as u64, 2);
        assert_eq!(read_bytes(&mut cfg, 4), [3, 0, 0, 0]);
    }

    #[test]
    fn directory_lists_files_and_data_reads() {
        let mut cfg = FwCfg::new();
        cfg.add_file("opt/test", b"hello".to_vec());
        cfg.add_file("opt/second", b"world!".to_vec());
        cfg.write(0x08, FILE_DIR.swap_bytes() as u64, 2);
        let dir_len = cfg.directory.len();
        let dir = read_bytes(&mut cfg, dir_len);
        assert!(dir.windows(9).any(|w| w == b"opt/test\0"));
        // First entry: size=5, selector=0x20, reserved=0.
        assert_eq!(dir.len(), 4 + 2 * 64);
        assert_eq!(&dir[0..4], &2u32.to_be_bytes());
        assert_eq!(&dir[4..8], &5u32.to_be_bytes());
        assert_eq!(&dir[8..10], &0x20u16.to_be_bytes());
        assert_eq!(&dir[12..21], b"opt/test\0");
        assert!(dir[21..68].iter().all(|b| *b == 0));
        assert_eq!(&dir[68..72], &6u32.to_be_bytes());
        assert_eq!(&dir[72..74], &0x21u16.to_be_bytes());
        assert_eq!(&dir[76..87], b"opt/second\0");

        cfg.write(0x08, 0x20u16.swap_bytes() as u64, 2);
        assert_eq!(read_bytes(&mut cfg, 5), b"hello");
        // Reading past the end returns zeroes.
        assert_eq!(cfg.read_byte(), 0);
    }

    #[test]
    fn data_port_is_little_endian_for_guest_loads() {
        let mut cfg = FwCfg::new();
        cfg.add_file("opt/bytes", vec![0x11, 0x22, 0x33, 0x44]);
        cfg.write(0x08, 0x20u16.swap_bytes() as u64, 2);
        assert_eq!(cfg.read(0, 4), 0x4433_2211);
    }

    struct TestMem(Vec<u8>);

    impl GuestMem for TestMem {
        fn read_guest(&self, addr: u64, buf: &mut [u8]) -> bool {
            let start = addr as usize;
            let Some(dst) = self.0.get(start..start + buf.len()) else {
                return false;
            };
            buf.copy_from_slice(dst);
            true
        }

        fn write_guest(&mut self, addr: u64, buf: &[u8]) -> bool {
            let start = addr as usize;
            let Some(dst) = self.0.get_mut(start..start + buf.len()) else {
                return false;
            };
            dst.copy_from_slice(buf);
            true
        }
    }

    #[test]
    fn dma_read_copies_file_and_clears_control() {
        let mut cfg = FwCfg::new();
        cfg.add_file("opt/dma", b"hello".to_vec());
        let mut mem = TestMem(vec![0u8; 0x1000]);

        // Descriptor: SELECT|READ, selector 0x20, length 5, address 0x200.
        let control = 0x08u32 | 0x02 | (0x20 << 16);
        mem.0[0x100..0x104].copy_from_slice(&control.to_be_bytes());
        mem.0[0x104..0x108].copy_from_slice(&5u32.to_be_bytes());
        mem.0[0x108..0x110].copy_from_slice(&0x200u64.to_be_bytes());

        cfg.write_with_mem(0x10, 0x100u64.swap_bytes(), 8, &mut mem);

        assert_eq!(&mem.0[0x200..0x205], b"hello");
        assert_eq!(
            u32::from_be_bytes(mem.0[0x100..0x104].try_into().unwrap()),
            0
        );
    }

    #[test]
    fn dma_write_honours_file_permissions_and_split_address() {
        let mut cfg = FwCfg::new();
        cfg.add_file("opt/readonly", vec![0; 4]);
        cfg.add_file_with_access("opt/writable", vec![0; 4], true);
        let mut mem = TestMem(vec![0; 0x400]);
        mem.0[0x200..0x204].copy_from_slice(b"test");
        for (selector, expected) in [(0x20u32, 1u32), (0x21, 0)] {
            let control = (selector << 16) | 0x18;
            mem.0[0x100..0x104].copy_from_slice(&control.to_be_bytes());
            mem.0[0x104..0x108].copy_from_slice(&4u32.to_be_bytes());
            mem.0[0x108..0x110].copy_from_slice(&0x200u64.to_be_bytes());
            cfg.write_with_mem(0x10, 0, 4, &mut mem);
            cfg.write_with_mem(0x14, 0x100u32.swap_bytes() as u64, 4, &mut mem);
            assert_eq!(
                u32::from_be_bytes(mem.0[0x100..0x104].try_into().unwrap()),
                expected
            );
        }
        assert_eq!(cfg.files[0].data, [0; 4]);
        assert_eq!(cfg.files[1].data, b"test");
    }

    #[test]
    fn ramfb_configuration_is_shared_after_guest_dma() {
        let mut cfg = FwCfg::new();
        let framebuffer = cfg.add_ramfb();
        let mut mem = TestMem(vec![0; 0x400]);
        let control = (0x20u32 << 16) | 0x18;
        mem.0[0x100..0x104].copy_from_slice(&control.to_be_bytes());
        mem.0[0x104..0x108].copy_from_slice(&28u32.to_be_bytes());
        mem.0[0x108..0x110].copy_from_slice(&0x200u64.to_be_bytes());
        mem.0[0x200..0x21c].copy_from_slice(&[0x5a; 28]);
        cfg.write_with_mem(0x10, 0x100u64.swap_bytes(), 8, &mut mem);
        assert_eq!(&*framebuffer.borrow(), &[0x5a; 28]);
        assert_eq!(&mem.0[0x100..0x104], &[0; 4]);
    }

    #[test]
    fn kernel_items_use_qemus_legacy_selectors() {
        let mut cfg = FwCfg::new();
        cfg.add_kernel(vec![1, 2, 3, 4, 5], Some(vec![9, 9]), "console=ttyAMA0");
        let read = |cfg: &mut FwCfg, selector: u16, n: usize| {
            cfg.write(0x08, u64::from(selector.swap_bytes()), 2);
            read_bytes(cfg, n)
        };
        assert_eq!(read(&mut cfg, 0x08, 4), 5u32.to_le_bytes());
        assert_eq!(read(&mut cfg, 0x11, 5), [1, 2, 3, 4, 5]);
        assert_eq!(read(&mut cfg, 0x0b, 4), 2u32.to_le_bytes());
        assert_eq!(read(&mut cfg, 0x12, 2), [9, 9]);
        // The command line is NUL-terminated and its size counts the NUL.
        assert_eq!(read(&mut cfg, 0x14, 4), 16u32.to_le_bytes());
        assert_eq!(read(&mut cfg, 0x15, 16), b"console=ttyAMA0\0");
        // No setup data: its size reads as zero.
        assert_eq!(read(&mut cfg, 0x17, 4), [0, 0, 0, 0]);
    }
}
