use crate::platform::{FLASH_VARS_BASE, FLASH_VARS_SIZE, MmioDevice};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

const BLOCK_SIZE: usize = 256 * 1024;
const READY: u8 = 0x80;

enum Mode {
    Array,
    Status,
    Identifier,
    Query,
    Program(usize),
    Erase(usize),
    Lock(usize),
    BufferCount(usize),
    BufferData(usize, usize, Vec<(usize, u32)>),
    BufferConfirm(usize, Vec<(usize, u32)>),
}

pub struct CfiFlash {
    data: Vec<u8>,
    locked: Vec<bool>,
    mode: Mode,
    status: u8,
    store: Option<File>,
}

impl CfiFlash {
    pub fn new(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > FLASH_VARS_SIZE {
            return Err("varstore exceeds flash bank size".into());
        }
        let mut data = vec![0xff; FLASH_VARS_SIZE];
        data[..bytes.len()].copy_from_slice(bytes);
        Ok(Self {
            data,
            locked: vec![true; FLASH_VARS_SIZE / BLOCK_SIZE],
            mode: Mode::Array,
            status: READY,
            store: None,
        })
    }

    pub fn with_store(bytes: &[u8], path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let (file, new) = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(file) => (file, true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(path)
                    .map_err(|e| format!("open variable store: {e}"))?,
                false,
            ),
            Err(e) => return Err(format!("create variable store: {e}")),
        };
        file.try_lock()
            .map_err(|e| format!("firmware variables are in use: {e}"))?;
        let mut flash = if new {
            Self::new(bytes)?
        } else {
            let metadata = file.metadata().map_err(|e| e.to_string())?;
            if !metadata.is_file() || metadata.len() != FLASH_VARS_SIZE as u64 {
                return Err("invalid variable store size or type".into());
            }
            let mut data = vec![0; FLASH_VARS_SIZE];
            file.read_exact_at(&mut data, 0)
                .map_err(|e| format!("read variable store: {e}"))?;
            Self::new(&data)?
        };
        if new {
            file.write_all_at(&flash.data, 0)
                .and_then(|_| file.sync_data())
                .map_err(|e| format!("initialise variable store: {e}"))?;
        }
        flash.store = Some(file);
        Ok(flash)
    }

    fn persist(&self, offset: usize, data: &[u8]) -> bool {
        let Some(file) = &self.store else {
            return true;
        };
        match file
            .write_all_at(data, offset as u64)
            .and_then(|_| file.sync_data())
        {
            Ok(()) => true,
            Err(e) => {
                eprintln!("variable store write failed: {e}");
                false
            }
        }
    }

    fn query(&self, index: usize) -> u8 {
        match index {
            0x10 => b'Q',
            0x11 => b'R',
            0x12 => b'Y',
            0x13 => 1,
            0x15 => 0x31,
            0x1b => 0x27,
            0x1c => 0x36,
            0x1f => 7,
            0x20 => 7,
            0x21 => 10,
            0x23..=0x25 => 4,
            0x27 => 25,
            0x28 => 2,
            0x2a => 6,
            0x2c => 1,
            0x2d => 255,
            0x30 => 2,
            0x31 => b'P',
            0x32 => b'R',
            0x33 => b'I',
            0x34 | 0x35 => b'1',
            _ => 0,
        }
    }

    fn program(&mut self, offset: usize, value: u32) {
        if self.locked[offset / BLOCK_SIZE] {
            self.status |= 0x12;
            return;
        }
        let mut updated = [0; 4];
        for (index, new) in value.to_le_bytes().into_iter().enumerate() {
            let old = self.data[offset + index];
            if old & new != new {
                self.status |= 0x10;
            }
            updated[index] = old & new;
        }
        if self.persist(offset, &updated) {
            self.data[offset..offset + 4].copy_from_slice(&updated);
        } else {
            self.status |= 0x10;
        }
    }

    fn write_word(&mut self, offset: usize, value: u32) {
        let command = value as u8;
        let mode = std::mem::replace(&mut self.mode, Mode::Status);
        match mode {
            Mode::Program(address) => {
                if offset == address {
                    self.program(offset, value);
                } else {
                    self.status |= 0x10;
                }
            }
            Mode::Erase(block) => {
                if command != 0xd0 || offset / BLOCK_SIZE != block {
                    self.status |= 0x30;
                } else if self.locked[block] {
                    self.status |= 0x22;
                } else {
                    let erased = vec![0xff; BLOCK_SIZE];
                    let offset = block * BLOCK_SIZE;
                    if self.persist(offset, &erased) {
                        self.data[offset..offset + BLOCK_SIZE].fill(0xff);
                    } else {
                        self.status |= 0x20;
                    }
                }
            }
            Mode::Lock(block) => {
                if offset / BLOCK_SIZE != block {
                    self.status |= 0x30;
                } else {
                    match command {
                        0x01 => self.locked[block] = true,
                        0xd0 => self.locked[block] = false,
                        _ => self.status |= 0x30,
                    }
                }
            }
            Mode::BufferCount(block) => {
                let count = (value & 0xffff) as usize + 1;
                if offset / BLOCK_SIZE == block && count <= 32 {
                    self.mode = Mode::BufferData(block, count, Vec::new());
                } else {
                    self.status |= 0x10;
                }
            }
            Mode::BufferData(block, count, mut words) => {
                if offset / BLOCK_SIZE != block
                    || words.first().is_some_and(|(start, _)| {
                        offset != start + words.len() * 4 || offset / 128 != start / 128
                    })
                {
                    self.status |= 0x10;
                    return;
                }
                words.push((offset, value));
                self.mode = if words.len() == count {
                    Mode::BufferConfirm(block, words)
                } else {
                    Mode::BufferData(block, count, words)
                };
            }
            Mode::BufferConfirm(block, words) => {
                if command == 0xd0 && offset / BLOCK_SIZE == block {
                    for (address, word) in words {
                        self.program(address, word);
                    }
                } else {
                    self.status |= 0x10;
                }
            }
            _ => match command {
                0xff | 0xf0 => self.mode = Mode::Array,
                0x70 => {}
                0x50 => self.status = READY,
                0x90 => self.mode = Mode::Identifier,
                0x98 => self.mode = Mode::Query,
                0x10 | 0x40 => self.mode = Mode::Program(offset),
                0x20 => self.mode = Mode::Erase(offset / BLOCK_SIZE),
                0x60 => self.mode = Mode::Lock(offset / BLOCK_SIZE),
                0xe8 => self.mode = Mode::BufferCount(offset / BLOCK_SIZE),
                _ => self.status |= 0x30,
            },
        }
    }
}

impl MmioDevice for CfiFlash {
    fn base(&self) -> u64 {
        FLASH_VARS_BASE
    }

    fn size(&self) -> u64 {
        FLASH_VARS_SIZE as u64
    }

    fn read(&mut self, offset: u64, size: usize) -> u64 {
        let offset = offset as usize;
        if !matches!(size, 1 | 2 | 4 | 8)
            || offset
                .checked_add(size)
                .is_none_or(|end| end > self.data.len())
        {
            return 0;
        }
        let mut result = 0;
        for i in 0..size {
            let address = offset + i;
            let byte = match self.mode {
                Mode::Array => self.data[address],
                _ if address & 1 != 0 => 0,
                Mode::Query => self.query(address / 4),
                Mode::Identifier => match address / 4 {
                    0 => 0x89,
                    1 => 0x18,
                    index if index % (BLOCK_SIZE / 4) == 2 => {
                        u8::from(self.locked[address / BLOCK_SIZE])
                    }
                    _ => 0,
                },
                _ => self.status,
            };
            result |= u64::from(byte) << (i * 8);
        }
        result
    }

    fn write(&mut self, offset: u64, value: u64, size: usize) {
        let offset = offset as usize;
        if size != 4 || !offset.is_multiple_of(4) || offset > self.data.len() - 4 {
            self.status |= 0x10;
            return;
        }
        self.write_word(offset, value as u32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variable_store_survives_reopen() {
        let path = std::env::temp_dir().join(format!(
            "serials-cfi-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut flash = CfiFlash::with_store(&[], &path).unwrap();
        assert!(CfiFlash::with_store(&[], &path).is_err());
        unlock(&mut flash);
        command(&mut flash, 0, 0x40);
        flash.write(0, 0x1234_5678, 4);
        drop(flash);
        let mut flash = CfiFlash::with_store(&[], &path).unwrap();
        assert_eq!(flash.read(0, 4), 0x1234_5678);
        unlock(&mut flash);
        command(&mut flash, 0, 0x20);
        command(&mut flash, 0, 0xd0);
        drop(flash);
        let mut flash = CfiFlash::with_store(&[], &path).unwrap();
        assert_eq!(flash.read(0, 4), u32::MAX as u64);
    }

    fn command(flash: &mut CfiFlash, offset: u64, value: u32) {
        flash.write(offset, u64::from(value | value << 16), 4);
    }

    fn unlock(flash: &mut CfiFlash) {
        command(flash, 0, 0x60);
        command(flash, 0, 0xd0);
    }

    #[test]
    fn status_and_query_do_not_modify_array() {
        let mut flash = CfiFlash::new(b"vars").unwrap();
        command(&mut flash, 0, 0x70);
        assert_eq!(flash.read(0, 4), 0x0080_0080);
        command(&mut flash, 0x55 * 4, 0x98);
        assert_eq!(flash.read(0x10 * 4, 4), 0x0051_0051);
        command(&mut flash, 0, 0xff);
        assert_eq!(flash.read(0, 4), u32::from_le_bytes(*b"vars") as u64);
    }

    #[test]
    fn programming_requires_unlock_and_erase_to_set_bits() {
        let mut flash = CfiFlash::new(&[]).unwrap();
        command(&mut flash, 0, 0x40);
        flash.write(0, 0, 4);
        assert_eq!(flash.read(0, 4), 0x0092_0092);
        command(&mut flash, 0, 0x50);
        unlock(&mut flash);
        command(&mut flash, 0, 0x40);
        flash.write(0, 0, 4);
        command(&mut flash, 0, 0x40);
        flash.write(0, u32::MAX as u64, 4);
        assert_eq!(flash.read(0, 4), 0x0090_0090);
        command(&mut flash, 0, 0xff);
        assert_eq!(flash.read(0, 4), 0);
        command(&mut flash, 0, 0x50);
        command(&mut flash, 0, 0x20);
        command(&mut flash, 0, 0xd0);
        command(&mut flash, 0, 0xff);
        assert_eq!(flash.read(0, 4), u32::MAX as u64);
    }

    #[test]
    fn buffered_programming_commits_only_after_confirmation() {
        let mut flash = CfiFlash::new(&[]).unwrap();
        unlock(&mut flash);
        command(&mut flash, 0, 0xe8);
        command(&mut flash, 0, 1);
        flash.write(0x100, 0x1234_5678, 4);
        flash.write(0x104, 0x90ab_cdef, 4);
        assert_eq!(&flash.data[0x100..0x108], &[0xff; 8]);
        command(&mut flash, 0, 0xd0);
        command(&mut flash, 0, 0xff);
        assert_eq!(flash.read(0x100, 8), 0x90ab_cdef_1234_5678);
    }

    #[test]
    fn buffered_programming_rejects_crossing_buffer_boundary() {
        let mut flash = CfiFlash::new(&[]).unwrap();
        unlock(&mut flash);
        command(&mut flash, 0, 0xe8);
        command(&mut flash, 0, 1);
        flash.write(124, 0, 4);
        flash.write(128, 0, 4);
        assert_eq!(flash.read(0, 4), 0x0090_0090);
        command(&mut flash, 0, 0xff);
        assert_eq!(flash.read(124, 8), u64::MAX);
    }

    #[test]
    fn erase_does_not_modify_neighbouring_blocks() {
        let mut flash = CfiFlash::new(&vec![0; BLOCK_SIZE + 4]).unwrap();
        unlock(&mut flash);
        command(&mut flash, 0, 0x20);
        command(&mut flash, 0, 0xd0);
        command(&mut flash, 0, 0xff);
        assert_eq!(flash.read(BLOCK_SIZE as u64 - 4, 8), 0xffff_ffff);
    }
}
