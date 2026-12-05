use applevisor::prelude::*;

use crate::platform::{GuestMem, HostMem, RAM_BASE};
use crate::shm::SharedMem;

/// Guest RAM: shared memory (an unlinked POSIX shm object), so a helper
/// process could be handed the descriptor to map the guest's pages too.
pub struct Ram {
    memory: SharedMem,
    len: u64,
}

impl Ram {
    pub fn new<Gic>(
        _vm: &VirtualMachineInstance<Gic>,
        ram_len: usize,
    ) -> std::result::Result<Self, String> {
        let memory = SharedMem::new(ram_len).map_err(|e| format!("RAM: {e}"))?;
        memory.map_into_guest(
            RAM_BASE,
            applevisor_sys::HV_MEMORY_READ
                | applevisor_sys::HV_MEMORY_WRITE
                | applevisor_sys::HV_MEMORY_EXEC,
        )?;
        Ok(Self {
            memory,
            len: ram_len as u64,
        })
    }

    fn contains_range(&self, addr: u64, len: usize) -> bool {
        addr.checked_sub(RAM_BASE)
            .and_then(|offset| offset.checked_add(len as u64))
            .is_some_and(|end| end <= self.len)
    }

    pub fn read(&self, addr: u64, buf: &mut [u8]) -> bool {
        self.view().read_guest(addr, buf)
    }

    pub fn write(&mut self, addr: u64, buf: &[u8]) -> bool {
        if !self.contains_range(addr, buf.len()) {
            return false;
        }
        // SAFETY: inside the mapping, which lives as long as this `Ram`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                buf.as_ptr(),
                self.memory.host().add((addr - RAM_BASE) as usize),
                buf.len(),
            )
        };
        true
    }
}

impl Ram {
    /// A read-only view of guest RAM for other threads (secondary vCPUs
    /// decoding instructions). Valid while this `Ram` is alive, which is
    /// the whole life of the VM.
    pub fn view(&self) -> RamView {
        RamView {
            host: self.memory.host() as usize,
            len: self.len,
        }
    }
}

#[derive(Clone, Copy)]
pub struct RamView {
    host: usize,
    len: u64,
}

impl HostMem for RamView {
    fn host(&self, addr: u64, len: usize) -> Option<*mut u8> {
        let offset = addr.checked_sub(RAM_BASE)?;
        if offset.checked_add(len as u64)? > self.len {
            return None;
        }
        Some((self.host as *mut u8).wrapping_add(offset as usize))
    }
}

impl GuestMem for RamView {
    fn read_guest(&self, addr: u64, buf: &mut [u8]) -> bool {
        let Some(offset) = addr.checked_sub(RAM_BASE) else {
            return false;
        };
        if offset
            .checked_add(buf.len() as u64)
            .is_none_or(|end| end > self.len)
        {
            return false;
        }
        // SAFETY: the range is inside the mapped guest RAM, which outlives
        // every vCPU thread; guest RAM may change underneath, as it does for
        // the guest itself.
        unsafe {
            std::ptr::copy_nonoverlapping(
                (self.host as *const u8).add(offset as usize),
                buf.as_mut_ptr(),
                buf.len(),
            );
        }
        true
    }

    fn write_guest(&mut self, _addr: u64, _buf: &[u8]) -> bool {
        false
    }
}

impl GuestMem for Ram {
    fn read_guest(&self, addr: u64, buf: &mut [u8]) -> bool {
        self.read(addr, buf)
    }

    fn write_guest(&mut self, addr: u64, buf: &[u8]) -> bool {
        self.write(addr, buf)
    }
}
