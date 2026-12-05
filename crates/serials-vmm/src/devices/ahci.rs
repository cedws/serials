use std::cell::Cell;
use std::rc::Rc;

use crate::platform::{GuestMem, MmioDevice};
use crate::storage::{Kind, Storage};

pub const BAR_SIZE: u64 = 0x1000;
const MAX_TRANSFER: usize = 16 * 1024 * 1024;

#[derive(Default)]
struct Port {
    clb: u64,
    fb: u64,
    is: u32,
    ie: u32,
    cmd: u32,
    tfd: u32,
    sctl: u32,
    serr: u32,
    ci: u32,
    device: Option<Storage>,
}

pub struct Ahci {
    base: Rc<Cell<u64>>,
    ghc: u32,
    ports: [Port; 3],
    interrupt: Rc<Cell<bool>>,
}

impl Ahci {
    pub fn new(
        base: Rc<Cell<u64>>,
        disk: Option<Storage>,
        cd: Option<Storage>,
        tools: Option<Storage>,
        interrupt: Rc<Cell<bool>>,
    ) -> Self {
        let mut ports = [Port::default(), Port::default(), Port::default()];
        ports[0].device = disk;
        ports[1].device = cd;
        ports[2].device = tools;
        for port in &mut ports {
            port.tfd = 0x50;
        }
        Self {
            base,
            ghc: 0x8000_0000,
            ports,
            interrupt,
        }
    }

    fn register(&self, offset: u64) -> u32 {
        match offset {
            0x00 => 0x8000_1f02,
            0x04 => self.ghc,
            0x08 => self
                .ports
                .iter()
                .enumerate()
                .fold(0, |v, (i, p)| v | (u32::from(p.is & p.ie != 0) << i)),
            0x0c => 7,
            0x10 => 0x0001_0300,
            0x100..=0x27f => {
                let index = ((offset - 0x100) / 0x80) as usize;
                let p = &self.ports[index];
                match (offset - 0x100) % 0x80 {
                    0x00 => p.clb as u32,
                    0x04 => (p.clb >> 32) as u32,
                    0x08 => p.fb as u32,
                    0x0c => (p.fb >> 32) as u32,
                    0x10 => p.is,
                    0x14 => p.ie,
                    0x18 => p.cmd | ((p.cmd & 1) << 15) | ((p.cmd & 0x10) << 10),
                    0x20 => p.tfd,
                    0x24 => match p.device.as_ref().map(Storage::kind) {
                        Some(Kind::Disk | Kind::ReadOnlyDisk) => 0x0000_0101,
                        Some(Kind::Optical) => 0xeb14_0101,
                        None => u32::MAX,
                    },
                    0x28 => {
                        if p.device.is_some() {
                            0x123
                        } else {
                            0
                        }
                    }
                    0x2c => p.sctl,
                    0x30 => p.serr,
                    0x38 => p.ci,
                    _ => 0,
                }
            }
            _ => 0,
        }
    }

    fn put(&mut self, offset: u64, value: u32, mem: Option<&mut dyn GuestMem>) {
        match offset {
            0x04 => {
                if value & 1 != 0 {
                    self.ghc = 0x8000_0000;
                    for p in &mut self.ports {
                        p.clb = 0;
                        p.fb = 0;
                        p.is = 0;
                        p.ie = 0;
                        p.cmd = 0;
                        p.tfd = 0x50;
                        p.ci = 0;
                    }
                } else {
                    self.ghc = value & 0x8000_0002;
                }
            }
            0x100..=0x27f => {
                let index = ((offset - 0x100) / 0x80) as usize;
                let p = &mut self.ports[index];
                match (offset - 0x100) % 0x80 {
                    0x00 => p.clb = (p.clb & !0xffff_ffff) | u64::from(value & !0x3ff),
                    0x04 => p.clb = (p.clb & 0xffff_ffff) | (u64::from(value) << 32),
                    0x08 => p.fb = (p.fb & !0xffff_ffff) | u64::from(value & !0xff),
                    0x0c => p.fb = (p.fb & 0xffff_ffff) | (u64::from(value) << 32),
                    0x10 => p.is &= !value,
                    0x14 => p.ie = value,
                    0x18 => p.cmd = value & !(0x3 << 14),
                    0x2c => p.sctl = value,
                    0x30 => p.serr &= !value,
                    0x38 => {
                        p.ci |= value;
                        if let Some(mem) = mem {
                            for slot in 0..32 {
                                if p.ci & (1 << slot) != 0 {
                                    Self::execute(p, slot, mem);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        self.interrupt
            .set(self.ghc & 2 != 0 && self.ports.iter().any(|port| port.is & port.ie != 0));
    }

    fn execute(port: &mut Port, slot: u32, mem: &mut dyn GuestMem) {
        let result = Self::command(port, slot, mem);
        if result.is_err() && crate::platform::trace() {
            eprintln!("ahci command failed port-is={:#x}", port.is);
        }
        port.ci &= !(1 << slot);
        port.tfd = if result.is_ok() { 0x50 } else { 0x451 };
        port.is |= if result.is_ok() { 1 } else { 0x4000_0001 };
        if port.cmd & 0x10 != 0 && port.fb != 0 {
            let mut fis = [0u8; 20];
            fis[0] = 0x34;
            fis[1] = 0x40;
            fis[2] = port.tfd as u8;
            fis[3] = (port.tfd >> 8) as u8;
            let _ = mem.write_guest(port.fb + 0x40, &fis);
        }
    }

    fn command(port: &mut Port, slot: u32, mem: &mut dyn GuestMem) -> Result<(), ()> {
        let device = port.device.as_mut().ok_or(())?;
        let header_address = port.clb.checked_add(u64::from(slot) * 32).ok_or(())?;
        let mut header = [0u8; 32];
        if !mem.read_guest(header_address, &mut header) {
            return Err(());
        }
        let flags = u16::from_le_bytes(header[0..2].try_into().unwrap());
        let count = u16::from_le_bytes(header[2..4].try_into().unwrap()) as usize;
        let table = u64::from_le_bytes(header[8..16].try_into().unwrap()) & !0x7f;
        if flags & 0x1f < 5 || count > 256 {
            return Err(());
        }
        let mut command = [0u8; 80];
        if !mem.read_guest(table, &mut command) || command[0] != 0x27 {
            return Err(());
        }
        let opcode = command[2];
        if crate::platform::trace() {
            eprintln!("ahci command {opcode:#x} packet {:#x}", command[0x40]);
        }
        let extended = matches!(opcode, 0x25 | 0x35);
        let mut lba =
            u64::from(command[4]) | (u64::from(command[5]) << 8) | (u64::from(command[6]) << 16);
        if extended {
            lba |= u64::from(command[8]) << 24
                | u64::from(command[9]) << 32
                | u64::from(command[10]) << 40;
        } else {
            lba |= u64::from(command[7] & 0x0f) << 24;
        }
        let sectors = if extended {
            u16::from_le_bytes([command[12], command[13]]) as usize
        } else {
            usize::from(command[12])
        };
        let sectors = if sectors == 0 {
            if extended { 65536 } else { 256 }
        } else {
            sectors
        };
        let mut data = match opcode {
            0xec if device.kind() == Kind::Disk => device.identify().to_vec(),
            0xa1 if device.kind() == Kind::Optical => device.identify().to_vec(),
            0xa0 if device.kind() == Kind::Optical => {
                let packet = &command[0x40..0x50];
                let response = device.packet(packet);
                if crate::platform::trace() {
                    match &response {
                        Ok(data) => {
                            eprintln!("ahci packet {:#x} response {} bytes", packet[0], data.len())
                        }
                        Err(error) => eprintln!("ahci packet {:#x} failed: {error:?}", packet[0]),
                    }
                }
                response.map_err(|_| ())?
            }
            0x25 | 0x35 | 0xc8 | 0xca => {
                let size = sectors
                    .checked_mul(512)
                    .filter(|n| *n <= MAX_TRANSFER)
                    .ok_or(())?;
                let mut bytes = vec![0; size];
                if matches!(opcode, 0x25 | 0xc8) {
                    device.read(lba, &mut bytes).map_err(|_| ())?;
                }
                bytes
            }
            0xe7 | 0xea => {
                device.flush().map_err(|_| ())?;
                Vec::new()
            }
            0xef => Vec::new(),
            _ => return Err(()),
        };
        let write = matches!(opcode, 0x35 | 0xca);
        if crate::platform::trace() && matches!(opcode, 0x25 | 0x35 | 0xc8 | 0xca) {
            eprintln!(
                "ahci {} lba={lba} sectors={sectors}",
                if write { "write" } else { "read" }
            );
        }
        if write != (flags & 0x40 != 0) && !data.is_empty() {
            return Err(());
        }
        let mut done = 0usize;
        for index in 0..count {
            if done == data.len() {
                break;
            }
            let mut prd = [0u8; 16];
            let address = table.checked_add(0x80 + (index * 16) as u64).ok_or(())?;
            if !mem.read_guest(address, &mut prd) {
                return Err(());
            }
            let target = u64::from_le_bytes(prd[0..8].try_into().unwrap()) & !1;
            let length =
                ((u32::from_le_bytes(prd[12..16].try_into().unwrap()) & 0x3f_ffff) + 1) as usize;
            let n = length.min(data.len() - done);
            let ok = if write {
                mem.read_guest(target, &mut data[done..done + n])
            } else {
                mem.write_guest(target, &data[done..done + n])
            };
            if !ok {
                return Err(());
            }
            done += n;
        }
        if done != data.len() {
            return Err(());
        }
        if write {
            device.write(lba, &data).map_err(|_| ())?;
        }
        if !mem.write_guest(header_address + 4, &(done as u32).to_le_bytes()) {
            return Err(());
        }
        Ok(())
    }
}

impl MmioDevice for Ahci {
    fn base(&self) -> u64 {
        self.base.get()
    }
    fn size(&self) -> u64 {
        if self.base.get() == 0 { 0 } else { BAR_SIZE }
    }
    fn read(&mut self, offset: u64, size: usize) -> u64 {
        if size != 4 || offset & 3 != 0 {
            return 0;
        }
        let value = self.register(offset);
        if crate::platform::trace() {
            eprintln!("ahci read {offset:#x} -> {value:#x}");
        }
        u64::from(value)
    }
    fn write(&mut self, offset: u64, value: u64, size: usize) {
        if size == 4 && offset & 3 == 0 {
            self.put(offset, value as u32, None);
        }
    }
    fn write_with_mem(&mut self, offset: u64, value: u64, size: usize, mem: &mut dyn GuestMem) {
        if size == 4 && offset & 3 == 0 {
            if crate::platform::trace() {
                eprintln!("ahci write {offset:#x} = {value:#x}");
            }
            self.put(offset, value as u32, Some(mem));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct Mem(Vec<u8>);
    impl GuestMem for Mem {
        fn read_guest(&self, addr: u64, buf: &mut [u8]) -> bool {
            let Some(src) = self.0.get(addr as usize..).and_then(|s| s.get(..buf.len())) else {
                return false;
            };
            buf.copy_from_slice(src);
            true
        }
        fn write_guest(&mut self, addr: u64, buf: &[u8]) -> bool {
            let Some(dst) = self
                .0
                .get_mut(addr as usize..)
                .and_then(|s| s.get_mut(..buf.len()))
            else {
                return false;
            };
            dst.copy_from_slice(buf);
            true
        }
    }

    #[test]
    fn dma_read_and_write_disk_sectors() {
        let path = std::env::temp_dir().join(format!(
            "serials-ahci-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.write_all(&[0x5a; 1024]).unwrap();
        drop(file);
        let disk = Storage::open(&path, Kind::Disk).unwrap();
        let interrupt = Rc::new(Cell::new(false));
        let mut ahci = Ahci::new(
            Rc::new(Cell::new(0x1000)),
            Some(disk),
            None,
            None,
            Rc::clone(&interrupt),
        );
        let mut mem = Mem(vec![0; 0x4000]);
        mem.0[0x1000..0x1002].copy_from_slice(&5u16.to_le_bytes());
        mem.0[0x1002..0x1004].copy_from_slice(&1u16.to_le_bytes());
        mem.0[0x1008..0x1010].copy_from_slice(&0x2000u64.to_le_bytes());
        mem.0[0x2000] = 0x27;
        mem.0[0x2001] = 0x80;
        mem.0[0x2002] = 0x25;
        mem.0[0x200c] = 1;
        mem.0[0x2080..0x2088].copy_from_slice(&0x3000u64.to_le_bytes());
        mem.0[0x208c..0x2090].copy_from_slice(&511u32.to_le_bytes());
        ahci.write(0x100, 0x1000, 4);
        ahci.write(0x04, 0x8000_0002, 4);
        ahci.write(0x114, 1, 4);
        ahci.write_with_mem(0x138, 1, 4, &mut mem);
        assert!(interrupt.get());
        ahci.write(0x110, 1, 4);
        assert!(!interrupt.get());
        assert_eq!(ahci.read(0x138, 4), 0);
        assert_eq!(ahci.read(0x120, 4), 0x50);
        assert_eq!(&mem.0[0x3000..0x3200], &[0x5a; 512]);
        assert_eq!(
            u32::from_le_bytes(mem.0[0x1004..0x1008].try_into().unwrap()),
            512
        );
        mem.0[0x1000..0x1002].copy_from_slice(&0x45u16.to_le_bytes());
        mem.0[0x2002] = 0x35;
        mem.0[0x2004] = 1;
        mem.0[0x3000..0x3200].fill(0x33);
        ahci.write_with_mem(0x138, 1, 4, &mut mem);
        assert_eq!(ahci.read(0x120, 4), 0x50);
        drop(ahci);
        let disk = Storage::open(&path, Kind::Disk).unwrap();
        let mut sector = [0; 512];
        disk.read(1, &mut sector).unwrap();
        assert_eq!(sector, [0x33; 512]);
    }
}
