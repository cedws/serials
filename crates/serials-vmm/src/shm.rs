//! Anonymous shared memory for guest RAM.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// The App Sandbox only lets a process create POSIX shared memory whose name
/// starts with one of its application-group identifiers, so every object is
/// named under this one. It must match `com.apple.security.application-groups`
/// in `serials.entitlements`. macOS limits a whole name to 31 bytes.
pub const SHM_GROUP: &str = "group.serials";

/// A POSIX shm object, unlinked at once so only its descriptor keeps it
/// alive, mapped read-write here.
pub struct SharedMem {
    _fd: OwnedFd,
    host: *mut u8,
    len: usize,
}

fn shm_name(pid: u32, serial: u32) -> String {
    format!("{SHM_GROUP}/{pid}-{serial}")
}

impl SharedMem {
    pub fn new(len: usize) -> io::Result<Self> {
        // Unique per process and call: it is unlinked at once, but two
        // threads creating regions together must not collide.
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let serial = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = shm_name(std::process::id(), serial);
        let cname = std::ffi::CString::new(name).expect("no NUL in the name");
        // SAFETY: plain libc calls on a name we own; the object is unlinked
        // right after it is opened.
        let fd = unsafe {
            let fd = libc::shm_open(
                cname.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                0o600 as libc::c_uint,
            );
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            libc::shm_unlink(cname.as_ptr());
            OwnedFd::from_raw_fd(fd)
        };
        // SAFETY: fd is a fresh shm object.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: mapping the whole object shared; unmapped in Drop.
        let host = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if host == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            _fd: fd,
            host: host.cast(),
            len,
        })
    }

    pub fn host(&self) -> *mut u8 {
        self.host
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Maps it into the guest at `ipa` with `HV_MEMORY_*` permissions. It
    /// must stay alive (and mapped) for as long as the VM runs.
    pub fn map_into_guest(&self, ipa: u64, flags: u64) -> Result<(), String> {
        // SAFETY: the host range is our mapping and outlives the VM's use.
        let status = unsafe { applevisor_sys::hv_vm_map(self.host.cast(), ipa, self.len, flags) };
        if status != 0 {
            return Err(format!("hv_vm_map {ipa:#x}: {status:#x}"));
        }
        Ok(())
    }
}

impl Drop for SharedMem {
    fn drop(&mut self) {
        // SAFETY: our own mapping.
        unsafe { libc::munmap(self.host.cast(), self.len) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_stay_within_the_shm_limit() {
        // macOS process ids stop at 99999; a VM makes a handful of regions.
        assert!(shm_name(99_999, 99_999).len() <= 31);
    }
}
