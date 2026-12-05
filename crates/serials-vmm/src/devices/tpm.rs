use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use crate::platform::MmioDevice;

pub const BASE: u64 = 0x0904_0000;
const SIZE: usize = 0x1000;
const BUFFER: usize = 0x80;
const BUFFER_SIZE: usize = SIZE - BUFFER;

pub struct Tpm {
    stream: UnixStream,
    /// The software TPM this device started and owns, if any.
    process: Option<Child>,
    buffer: [u8; BUFFER_SIZE],
    assigned: bool,
    idle: bool,
    error: bool,
}

impl Tpm {
    pub fn connect(path: &Path) -> Result<Self, String> {
        let stream = UnixStream::connect(path)
            .map_err(|e| format!("connect TPM {}: {e}", path.display()))?;
        Self::connected(stream)
    }

    /// Starts `swtpm` as a child that keeps its state in `state` and talks
    /// over an inherited socketpair, so no socket path exists for another
    /// process to connect to. The child inherits this process's sandbox, and
    /// it exits when this end closes.
    pub fn spawn(swtpm: &Path, state: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(state)
            .map_err(|e| format!("create TPM state {}: {e}", state.display()))?;
        let (ours, theirs) = UnixStream::pair().map_err(|e| format!("TPM socketpair: {e}"))?;
        let fd = theirs.as_raw_fd();
        let mut command = Command::new(swtpm);
        command
            .args(["socket", "--tpm2", "--tpmstate"])
            .arg(format!("dir={},mode=0600", state.display()))
            .args(["--fd", &fd.to_string(), "--flags", "startup-clear"])
            .arg("--terminate");
        // SAFETY: only an async-signal-safe fcntl between fork and exec.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command
            .spawn()
            .map_err(|e| format!("start {}: {e}", swtpm.display()))?;
        drop(theirs);
        let mut tpm = Self::connected(ours)?;
        tpm.process = Some(child);
        Ok(tpm)
    }

    fn connected(stream: UnixStream) -> Result<Self, String> {
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .and_then(|_| stream.set_write_timeout(Some(Duration::from_secs(30))))
            .map_err(|e| format!("configure TPM connection: {e}"))?;
        Ok(Self::new(stream))
    }

    fn new(stream: UnixStream) -> Self {
        Self {
            stream,
            process: None,
            buffer: [0; BUFFER_SIZE],
            assigned: false,
            idle: true,
            error: false,
        }
    }

    fn execute(&mut self) -> std::io::Result<()> {
        let len = u32::from_be_bytes(self.buffer[2..6].try_into().unwrap()) as usize;
        if !(10..=BUFFER_SIZE).contains(&len) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid TPM command length",
            ));
        }
        if crate::platform::trace() {
            let code = u32::from_be_bytes(self.buffer[6..10].try_into().unwrap());
            eprintln!("TPM command {code:#x} length {len}");
        }
        self.stream.write_all(&self.buffer[..len])?;
        let mut header = [0u8; 10];
        self.stream.read_exact(&mut header)?;
        let len = u32::from_be_bytes(header[2..6].try_into().unwrap()) as usize;
        if !(10..=BUFFER_SIZE).contains(&len) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid TPM response length",
            ));
        }
        self.buffer.fill(0);
        self.buffer[..10].copy_from_slice(&header);
        self.stream.read_exact(&mut self.buffer[10..len])?;
        Ok(())
    }

    fn register(&self, offset: usize) -> u32 {
        match offset {
            0x00 => 0x81 | (u32::from(self.assigned) << 1),
            0x0c => u32::from(self.assigned),
            0x30 => 0x11 | (3 << 11) | (1 << 14) | (1 << 17),
            0x34 => 0x1014,
            0x44 => u32::from(self.error) | (u32::from(self.idle) << 1),
            0x58 | 0x64 => BUFFER_SIZE as u32,
            0x5c | 0x68 => (BASE + BUFFER as u64) as u32,
            _ => 0,
        }
    }
}

impl Drop for Tpm {
    fn drop(&mut self) {
        let Some(mut child) = self.process.take() else {
            return;
        };
        // Closing the data channel makes swtpm exit by itself once it has
        // written its state; kill it only if it does not.
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        let deadline = Instant::now() + Duration::from_secs(3);
        while child.try_wait().is_ok_and(|status| status.is_none()) {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// The `swtpm` to run: `SERIALS_SWTPM`, else the copy bundled beside the
/// executable (the sandbox cannot reach one in the Nix store), else `PATH`.
pub fn swtpm_path() -> PathBuf {
    if let Some(path) = std::env::var_os("SERIALS_SWTPM") {
        return path.into();
    }
    std::env::current_exe()
        .ok()
        .as_deref()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map(|contents| contents.join("Helpers/swtpm/bin/swtpm"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| "swtpm".into())
}

impl MmioDevice for Tpm {
    fn base(&self) -> u64 {
        BASE
    }

    fn size(&self) -> u64 {
        SIZE as u64
    }

    fn read(&mut self, offset: u64, size: usize) -> u64 {
        let offset = offset as usize;
        if !matches!(size, 1 | 2 | 4 | 8) || offset.checked_add(size).is_none_or(|end| end > SIZE) {
            return 0;
        }
        let mut value = 0;
        for i in 0..size {
            let pos = offset + i;
            let byte = if pos >= BUFFER {
                self.buffer[pos - BUFFER]
            } else {
                (self.register(pos & !3) >> ((pos & 3) * 8)) as u8
            };
            value |= u64::from(byte) << (i * 8);
        }
        value
    }

    fn write(&mut self, offset: u64, value: u64, size: usize) {
        let offset = offset as usize;
        if !matches!(size, 1 | 2 | 4 | 8) || offset.checked_add(size).is_none_or(|end| end > SIZE) {
            return;
        }
        if offset >= BUFFER {
            for i in 0..size {
                self.buffer[offset - BUFFER + i] = (value >> (i * 8)) as u8;
            }
            return;
        }
        match offset {
            0x08 if value & 1 != 0 => self.assigned = true,
            0x08 if value & 2 != 0 => self.assigned = false,
            0x40 if value & 1 != 0 => self.idle = false,
            0x40 if value & 2 != 0 => self.idle = true,
            0x4c if value & 1 != 0 && self.assigned && !self.idle => {
                if let Err(e) = self.execute() {
                    eprintln!("TPM command failed: {e}");
                    self.error = true;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawned_swtpm_answers_over_its_socketpair() {
        let Ok(output) = Command::new(swtpm_path()).arg("--version").output() else {
            eprintln!("skipped: no swtpm");
            return;
        };
        if !output.status.success() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("serials-tpm-{}", std::process::id()));
        let mut tpm = Tpm::spawn(&swtpm_path(), &dir).unwrap();
        // TPM2_GetRandom(8).
        let command: [u8; 12] = [0x80, 1, 0, 0, 0, 12, 0, 0, 1, 0x7b, 0, 8];
        for (i, byte) in command.into_iter().enumerate() {
            tpm.write((BUFFER + i) as u64, u64::from(byte), 1);
        }
        tpm.write(8, 1, 4);
        tpm.write(0x40, 1, 4);
        tpm.write(0x4c, 1, 4);
        assert_eq!(tpm.read(0x44, 4), 0);
        assert_eq!(&tpm.buffer[6..10], &[0, 0, 0, 0]);
        let mut child = tpm.process.take().unwrap();
        drop(tpm);
        // Dropping the device closes the channel, which stops swtpm.
        assert!(child.wait().unwrap().success());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn software_tpm_reports_capabilities() {
        let Some(path) = std::env::var_os("SERIALS_TEST_TPM_SOCKET") else {
            return;
        };
        let mut tpm = Tpm::connect(Path::new(&path)).unwrap();
        let command: [u8; 22] = [
            0x80, 1, 0, 0, 0, 22, 0, 0, 1, 0x7a, 0, 0, 0, 6, 0, 0, 1, 0, 0, 0, 0, 1,
        ];
        for (i, byte) in command.into_iter().enumerate() {
            tpm.write((BUFFER + i) as u64, u64::from(byte), 1);
        }
        tpm.write(8, 1, 4);
        tpm.write(0x40, 1, 4);
        tpm.write(0x4c, 1, 4);
        assert_eq!(tpm.read(0x44, 4), 0);
        assert_eq!(&tpm.buffer[6..10], &[0, 0, 0, 0]);
        assert!(u32::from_be_bytes(tpm.buffer[2..6].try_into().unwrap()) > 10);
    }

    #[test]
    fn command_roundtrip_uses_tpm_lengths() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let worker = std::thread::spawn(move || {
            let mut command = [0u8; 10];
            server.read_exact(&mut command).unwrap();
            assert_eq!(command, [0x80, 1, 0, 0, 0, 10, 0, 0, 1, 0x7a]);
            server
                .write_all(&[0x80, 1, 0, 0, 0, 10, 0, 0, 0, 0])
                .unwrap();
        });
        let mut tpm = Tpm::new(client);
        let command: [u8; 10] = [0x80, 1, 0, 0, 0, 10, 0, 0, 1, 0x7a];
        for (i, byte) in command.into_iter().enumerate() {
            tpm.write((BUFFER + i) as u64, u64::from(byte), 1);
        }
        tpm.write(8, 1, 4);
        tpm.write(0x40, 1, 4);
        tpm.write(0x4c, 1, 4);
        assert_eq!(tpm.read(0x44, 4), 0);
        assert_eq!(tpm.read((BUFFER + 8) as u64, 2), 0);
        worker.join().unwrap();
    }
}
