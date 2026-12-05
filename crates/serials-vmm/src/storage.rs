use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// The allocation block size of the filesystem holding `file`.
fn fs_block_size(file: &File) -> Option<u64> {
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: fstatfs fills the struct on success.
    let rc = unsafe { libc::fstatfs(file.as_raw_fd(), fs.as_mut_ptr()) };
    // SAFETY: rc == 0 means it was filled.
    (rc == 0)
        .then(|| u64::from(unsafe { fs.assume_init() }.f_bsize))
        .filter(|b| *b >= 512)
}

/// One guest buffer for `read_vectored`/`write_vectored`.
pub use libc::iovec as IoVec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Disk,
    ReadOnlyDisk,
    Optical,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Io,
    Invalid,
    ReadOnly,
    Unsupported,
}

pub struct Storage {
    file: File,
    kind: Kind,
    len: u64,
    /// The host filesystem's allocation block: holes are punched in whole
    /// blocks only.
    block: u64,
    /// Writes completed and host syncs completed. A sync that starts after
    /// `writes` was sampled covers everything up to that value, so a flush
    /// can skip a redundant `fsync` and a periodic flusher can tell whether
    /// anything is still volatile.
    writes: AtomicU64,
    synced: AtomicU64,
}

impl Storage {
    pub fn open(path: &Path, kind: Kind) -> std::io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(kind == Kind::Disk)
            .open(path)?;
        if kind == Kind::Disk {
            file.try_lock().map_err(|error| {
                std::io::Error::other(format!(
                    "storage is already in use ({}): {error}",
                    path.display()
                ))
            })?;
        }
        let len = file.metadata()?.len();
        let sector = match kind {
            Kind::Disk | Kind::ReadOnlyDisk => 512,
            Kind::Optical => 2048,
        };
        if len == 0 || len % sector != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "storage image size must be a nonzero whole number of sectors",
            ));
        }
        let block = fs_block_size(&file).unwrap_or(4096);
        if crate::env_flag!("SERIALS_NO_HOST_CACHE") {
            // M5: skip the host page cache for the image, so guest I/O is
            // measured against APFS rather than a second cache.
            // SAFETY: `file` is an open descriptor.
            unsafe {
                libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1);
            }
        }
        Ok(Self {
            file,
            kind,
            len,
            block,
            writes: AtomicU64::new(0),
            synced: AtomicU64::new(0),
        })
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    pub fn sectors(&self) -> u64 {
        self.len / self.sector_size()
    }

    fn sector_size(&self) -> u64 {
        match self.kind {
            Kind::Disk | Kind::ReadOnlyDisk => 512,
            Kind::Optical => 2048,
        }
    }

    fn range(&self, lba: u64, size: usize) -> Result<u64, Error> {
        let offset = lba.checked_mul(self.sector_size()).ok_or(Error::Invalid)?;
        let end = offset.checked_add(size as u64).ok_or(Error::Invalid)?;
        if end > self.len || !(size as u64).is_multiple_of(self.sector_size()) {
            return Err(Error::Invalid);
        }
        Ok(offset)
    }

    pub fn read(&self, lba: u64, data: &mut [u8]) -> Result<(), Error> {
        let offset = self.range(lba, data.len())?;
        self.file.read_exact_at(data, offset).map_err(|_| Error::Io)
    }

    pub fn write(&self, lba: u64, data: &[u8]) -> Result<(), Error> {
        if self.kind != Kind::Disk {
            return Err(Error::ReadOnly);
        }
        let offset = self.range(lba, data.len())?;
        self.file
            .write_all_at(data, offset)
            .map_err(|_| Error::Io)?;
        self.writes.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Reads the sectors at `lba` straight into `iov` (guest RAM, for
    /// NVMe), with as few system calls as IOV_MAX allows.
    ///
    /// # Safety
    /// Every buffer in `iov` must be writable for its length until this
    /// returns.
    pub unsafe fn read_vectored(&self, lba: u64, iov: &[IoVec]) -> Result<(), Error> {
        unsafe { self.vectored(lba, iov, false) }
    }

    /// Writes `iov` (guest RAM) to the sectors at `lba`.
    ///
    /// # Safety
    /// Every buffer in `iov` must be readable for its length until this
    /// returns.
    pub unsafe fn write_vectored(&self, lba: u64, iov: &[IoVec]) -> Result<(), Error> {
        if self.kind != Kind::Disk {
            return Err(Error::ReadOnly);
        }
        unsafe { self.vectored(lba, iov, true) }
    }

    unsafe fn vectored(&self, lba: u64, iov: &[IoVec], write: bool) -> Result<(), Error> {
        let total = iov.iter().map(|v| v.iov_len).sum();
        let mut offset = self.range(lba, total)?;
        let mut iov = iov.to_vec();
        let mut start = 0;
        while start < iov.len() {
            let count = (iov.len() - start).min(libc::IOV_MAX as usize) as i32;
            let fd = self.file.as_raw_fd();
            let at = iov[start..].as_ptr();
            // SAFETY: the caller guarantees the buffers; the range check
            // keeps the transfer inside the file.
            let n = unsafe {
                if write {
                    libc::pwritev(fd, at, count, offset as i64)
                } else {
                    libc::preadv(fd, at, count, offset as i64)
                }
            };
            if n < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(Error::Io);
            }
            if n == 0 {
                return Err(Error::Io);
            }
            let mut n = n as usize;
            offset += n as u64;
            // Drop what was transferred; a short transfer resumes mid-buffer.
            while n > 0 {
                let v = &mut iov[start];
                if n >= v.iov_len {
                    n -= v.iov_len;
                    start += 1;
                } else {
                    v.iov_base = v.iov_base.wrapping_byte_add(n);
                    v.iov_len -= n;
                    n = 0;
                }
            }
        }
        if write {
            self.writes.fetch_add(1, Ordering::Release);
        }
        Ok(())
    }

    /// TRIM: the guest no longer needs the sectors at `lba`. Host blocks
    /// wholly inside the range are freed (the image is sparse afterwards);
    /// the partial blocks at its edges keep their data, so the sectors read
    /// back as either zeroes or what was there.
    pub fn deallocate(&self, lba: u64, sectors: u64) -> Result<(), Error> {
        let (start, end) = self.byte_range(lba, sectors)?;
        let (hole_start, hole_end) = (
            start.next_multiple_of(self.block),
            end / self.block * self.block,
        );
        if hole_start < hole_end {
            // A filesystem without holes keeps the data: TRIM is advisory.
            let _ = self.punch(hole_start, hole_end - hole_start);
        }
        Ok(())
    }

    /// Makes the sectors at `lba` read as zeroes: whole host blocks become
    /// holes, partial ones (or all of it, without hole support) are
    /// overwritten.
    pub fn write_zeroes(&self, lba: u64, sectors: u64) -> Result<(), Error> {
        let (start, end) = self.byte_range(lba, sectors)?;
        let (hole_start, hole_end) = (
            start.next_multiple_of(self.block),
            end / self.block * self.block,
        );
        if hole_start < hole_end && self.punch(hole_start, hole_end - hole_start).is_ok() {
            self.zero(start, hole_start)?;
            self.zero(hole_end, end)?;
        } else {
            self.zero(start, end)?;
        }
        self.writes.fetch_add(1, Ordering::Release);
        Ok(())
    }

    fn byte_range(&self, lba: u64, sectors: u64) -> Result<(u64, u64), Error> {
        if self.kind != Kind::Disk {
            return Err(Error::ReadOnly);
        }
        let start = lba.checked_mul(self.sector_size()).ok_or(Error::Invalid)?;
        let len = sectors
            .checked_mul(self.sector_size())
            .ok_or(Error::Invalid)?;
        let end = start
            .checked_add(len)
            .filter(|end| *end <= self.len)
            .ok_or(Error::Invalid)?;
        Ok((start, end))
    }

    fn punch(&self, offset: u64, len: u64) -> Result<(), Error> {
        let hole = libc::fpunchhole_t {
            fp_flags: 0,
            reserved: 0,
            fp_offset: offset as libc::off_t,
            fp_length: len as libc::off_t,
        };
        // SAFETY: F_PUNCHHOLE reads one fpunchhole_t.
        let rc = unsafe { libc::fcntl(self.file.as_raw_fd(), libc::F_PUNCHHOLE, &hole) };
        if rc == 0 {
            Ok(())
        } else {
            Err(Error::Unsupported)
        }
    }

    fn zero(&self, mut start: u64, end: u64) -> Result<(), Error> {
        const CHUNK: usize = 1 << 20;
        let zeroes = vec![0u8; CHUNK.min((end - start) as usize)];
        while start < end {
            let n = ((end - start) as usize).min(zeroes.len());
            self.file
                .write_all_at(&zeroes[..n], start)
                .map_err(|_| Error::Io)?;
            start += n as u64;
        }
        Ok(())
    }

    /// Makes every completed write durable. Cheap when a previous flush
    /// already covered them, which also lets concurrent flushes (and the
    /// periodic flusher) collapse into fewer host syncs.
    pub fn flush(&self) -> Result<(), Error> {
        let need = self.writes.load(Ordering::Acquire);
        if self.synced.load(Ordering::Acquire) >= need {
            return Ok(());
        }
        self.file.sync_data().map_err(|_| Error::Io)?;
        self.synced.store(need, Ordering::Release);
        Ok(())
    }

    /// Whether completed writes are still only in the host page cache.
    pub fn dirty(&self) -> bool {
        self.writes.load(Ordering::Acquire) > self.synced.load(Ordering::Acquire)
    }

    pub fn identify(&self) -> [u8; 512] {
        let mut data = [0u8; 512];
        let mut word = |index: usize, value: u16| {
            data[index * 2..index * 2 + 2].copy_from_slice(&value.to_le_bytes());
        };
        if self.kind == Kind::Optical {
            word(0, 0x8580);
            word(49, 0x0200);
            word(63, 7);
            word(80, 0x007e);
            word(88, 0x003f);
        } else {
            word(0, 0x0040);
            word(49, 0x0300);
            word(53, 7);
            let sectors = self.sectors();
            let legacy = sectors.min(0x0fff_ffff) as u32;
            word(60, legacy as u16);
            word(61, (legacy >> 16) as u16);
            word(63, 7);
            word(80, 0x007e);
            word(83, 0x4400);
            word(86, 0x4400);
            word(88, 0x003f);
            for index in 0..4 {
                word(100 + index, (sectors >> (index * 16)) as u16);
            }
        }
        let name = match self.kind {
            Kind::Disk | Kind::ReadOnlyDisk => "Serials Virtual Disk",
            Kind::Optical => "Serials Virtual DVD",
        };
        let mut model = [b' '; 40];
        model[..name.len()].copy_from_slice(name.as_bytes());
        // ATA strings swap the bytes of each 16-bit word.
        for (dst, src) in data[54..94]
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(model.as_chunks::<2>().0)
        {
            *dst = [src[1], src[0]];
        }
        data
    }

    pub fn packet(&mut self, command: &[u8]) -> Result<Vec<u8>, Error> {
        if self.kind != Kind::Optical || command.len() < 12 {
            return Err(Error::Invalid);
        }
        match command[0] {
            0x00 | 0x1b | 0x1e => Ok(Vec::new()),
            0x03 => {
                let mut sense = vec![0u8; 18];
                sense[0] = 0x70;
                sense[7] = 10;
                sense.truncate(usize::from(command[4]));
                Ok(sense)
            }
            0x12 => {
                let mut inquiry = vec![0u8; 36];
                inquiry[0] = 5;
                inquiry[1] = 0x80;
                inquiry[2] = 5;
                inquiry[3] = 2;
                inquiry[4] = 31;
                inquiry[8..16].copy_from_slice(b"SERIALS ");
                inquiry[16..32].copy_from_slice(b"VIRTUAL DVD     ");
                inquiry[32..36].copy_from_slice(b"1.0 ");
                inquiry.truncate(usize::from(command[4]));
                Ok(inquiry)
            }
            0x25 => {
                let last = self.sectors().saturating_sub(1).min(u32::MAX as u64);
                let mut capacity = vec![0; 8];
                capacity[..4].copy_from_slice(&(last as u32).to_be_bytes());
                capacity[4..].copy_from_slice(&2048u32.to_be_bytes());
                Ok(capacity)
            }
            0x43 => {
                let format = command[2] & 0x0f;
                if format > 1 {
                    return Err(Error::Unsupported);
                }
                let mut toc = if format == 0 {
                    vec![0u8; 20]
                } else {
                    vec![0u8; 12]
                };
                let length = (toc.len() - 2) as u16;
                toc[..2].copy_from_slice(&length.to_be_bytes());
                toc[2] = 1;
                toc[3] = 1;
                toc[5] = 0x14;
                toc[6] = 1;
                if format == 0 {
                    toc[13] = 0x14;
                    toc[14] = 0xaa;
                    let end = self.sectors().min(u32::MAX as u64) as u32;
                    if command[1] & 2 != 0 {
                        let msf = |lba: u32| {
                            let n = lba.saturating_add(150);
                            [0, (n / 4500) as u8, ((n / 75) % 60) as u8, (n % 75) as u8]
                        };
                        toc[8..12].copy_from_slice(&msf(0));
                        toc[16..20].copy_from_slice(&msf(end));
                    } else {
                        toc[16..20].copy_from_slice(&end.to_be_bytes());
                    }
                }
                let max = u16::from_be_bytes([command[7], command[8]]) as usize;
                toc.truncate(max);
                Ok(toc)
            }
            0x46 => {
                let mut config = vec![0u8; 8];
                config[..4].copy_from_slice(&4u32.to_be_bytes());
                config[6..8].copy_from_slice(&0x0010u16.to_be_bytes());
                let max = u16::from_be_bytes([command[7], command[8]]) as usize;
                config.truncate(max);
                Ok(config)
            }
            0x4a => {
                if command[1] & 1 == 0 {
                    return Err(Error::Unsupported);
                }
                let mut event = vec![0, 6, 4, 0x10, 0, 2, 0, 0];
                let max = u16::from_be_bytes([command[7], command[8]]) as usize;
                event.truncate(max);
                Ok(event)
            }
            0x51 => {
                let mut info = vec![0u8; 34];
                info[..2].copy_from_slice(&32u16.to_be_bytes());
                info[2] = 0x0e;
                info[3] = 1;
                info[4] = 1;
                info[5] = 1;
                info[6] = 1;
                let max = u16::from_be_bytes([command[7], command[8]]) as usize;
                info.truncate(max);
                Ok(info)
            }
            0x28 | 0xa8 => {
                let lba = u32::from_be_bytes(command[2..6].try_into().unwrap());
                let count = if command[0] == 0x28 {
                    u16::from_be_bytes(command[7..9].try_into().unwrap()) as u32
                } else {
                    u32::from_be_bytes(command[6..10].try_into().unwrap())
                };
                let size = (count as usize).checked_mul(2048).ok_or(Error::Invalid)?;
                if size > 16 * 1024 * 1024 {
                    return Err(Error::Invalid);
                }
                let mut data = vec![0; size];
                self.read(u64::from(lba), &mut data)?;
                Ok(data)
            }
            _ => Err(Error::Unsupported),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn disk_and_optical_io_preserve_sector_boundaries() {
        let path = std::env::temp_dir().join(format!(
            "serials-storage-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.write_all(&vec![0x5a; 4096]).unwrap();
        drop(file);
        let disk = Storage::open(&path, Kind::Disk).unwrap();
        assert!(Storage::open(&path, Kind::Disk).is_err());
        assert_eq!(disk.sectors(), 8);
        disk.write(1, &[0x12; 512]).unwrap();
        disk.flush().unwrap();
        let mut sector = [0; 512];
        disk.read(1, &mut sector).unwrap();
        assert_eq!(sector, [0x12; 512]);
        assert_eq!(disk.read(8, &mut sector), Err(Error::Invalid));
        assert_eq!(disk.read(u64::MAX, &mut sector), Err(Error::Invalid));
        let mut optical = Storage::open(&path, Kind::Optical).unwrap();
        assert_eq!(optical.sectors(), 2);
        assert_eq!(optical.write(0, &[0; 2048]), Err(Error::ReadOnly));
        let mut cmd = [0u8; 12];
        cmd[0] = 0x25;
        assert_eq!(optical.packet(&cmd).unwrap(), [0, 0, 0, 1, 0, 0, 8, 0]);
        cmd[0] = 0x28;
        cmd[8] = 1;
        let data = optical.packet(&cmd).unwrap();
        assert_eq!(data.len(), 2048);
        assert_eq!(&data[512..1024], &[0x12; 512]);
        assert_eq!(optical.packet(&[0; 4]), Err(Error::Invalid));
        cmd = [0; 12];
        cmd[0] = 0x43;
        cmd[8] = 20;
        let toc = optical.packet(&cmd).unwrap();
        assert_eq!(&toc[..4], &[0, 18, 1, 1]);
        assert_eq!(toc[6], 1);
        assert_eq!(toc[14], 0xaa);
        assert_eq!(&toc[16..20], &2u32.to_be_bytes());
        cmd[0] = 0x46;
        cmd[8] = 8;
        assert_eq!(optical.packet(&cmd).unwrap(), [0, 0, 0, 4, 0, 0, 0, 0x10]);
        cmd[0] = 0x4a;
        cmd[1] = 1;
        assert_eq!(optical.packet(&cmd).unwrap(), [0, 6, 4, 0x10, 0, 2, 0, 0]);
    }

    #[test]
    fn flush_covers_completed_writes_once() {
        let path = std::env::temp_dir().join(format!(
            "serials-flush-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, vec![0u8; 4096]).unwrap();
        let disk = Storage::open(&path, Kind::Disk).unwrap();
        assert!(!disk.dirty());
        // A flush with nothing written is already covered.
        disk.flush().unwrap();
        assert!(!disk.dirty());
        disk.write(0, &[0x11; 512]).unwrap();
        assert!(disk.dirty());
        disk.flush().unwrap();
        assert!(!disk.dirty());
        // The next write is not covered by the previous sync.
        disk.write(1, &[0x22; 512]).unwrap();
        assert!(disk.dirty());
        disk.flush().unwrap();
        assert!(!disk.dirty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn trim_frees_whole_blocks_and_write_zeroes_zeroes_exactly() {
        use std::os::unix::fs::MetadataExt;
        let path = std::env::temp_dir().join(format!("serials-trim-{}", std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        file.write_all(&vec![0xa5; 1 << 20]).unwrap();
        file.sync_all().unwrap();
        drop(file);
        let disk = Storage::open(&path, Kind::Disk).unwrap();
        let allocated = || std::fs::metadata(&path).unwrap().blocks() * 512;
        let before = allocated();
        // Deallocate all but the first and last sector: the edge blocks keep
        // their data, everything between becomes a hole.
        disk.deallocate(1, 2046).unwrap();
        disk.flush().unwrap();
        assert!(
            allocated() <= before - 512 * 1024,
            "{} -> {}",
            before,
            allocated()
        );
        let mut sector = [0; 512];
        disk.read(0, &mut sector).unwrap();
        assert_eq!(sector, [0xa5; 512]);
        disk.read(1024, &mut sector).unwrap();
        assert_eq!(sector, [0; 512]);
        // Write Zeroes over an unaligned range: exactly those sectors.
        disk.write(0, &[0x11; 4096 * 2]).unwrap();
        disk.write_zeroes(3, 7).unwrap();
        let mut data = vec![0u8; 4096 * 2];
        disk.read(0, &mut data).unwrap();
        assert_eq!(&data[..3 * 512], &[0x11; 3 * 512][..]);
        assert_eq!(&data[3 * 512..10 * 512], &[0; 7 * 512][..]);
        assert_eq!(&data[10 * 512..], &[0x11; 6 * 512][..]);
        assert_eq!(disk.deallocate(2047, 2), Err(Error::Invalid));
        let _ = std::fs::remove_file(&path);
        let optical = Storage::open(&path, Kind::Optical);
        assert!(optical.is_err());
    }
}
