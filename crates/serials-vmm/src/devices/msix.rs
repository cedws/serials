//! A PCI function's MSI-X capability: the control word lives in config
//! space (devices::pcie), the table and pending bits in one of the device's
//! BARs. Messages go out with `send(address, data)` from whichever thread
//! signals a vector.

use std::sync::{Mutex, MutexGuard};

pub const ENABLE: u16 = 1 << 15;
pub const MASK: u16 = 1 << 14;

struct State {
    /// Message control's enable and function-mask bits.
    control: u16,
    /// Per vector: address low, address high, data, vector control.
    table: Vec<[u32; 4]>,
    pending: u64,
}

pub struct Msix {
    vectors: usize,
    table: u64,
    pba: u64,
    state: Mutex<State>,
    send: Box<dyn Fn(u64, u32) + Send + Sync>,
}

impl Msix {
    /// `vectors` (at most 64) with the table at BAR offset `table` and the
    /// pending bits at `pba`.
    pub fn new(
        vectors: usize,
        table: u64,
        pba: u64,
        send: Box<dyn Fn(u64, u32) + Send + Sync>,
    ) -> Self {
        assert!((1..=64).contains(&vectors));
        Self {
            vectors,
            table,
            pba,
            state: Mutex::new(State {
                control: 0,
                // Every vector starts masked, as the PCI spec requires.
                table: vec![[0, 0, 0, 1]; vectors],
                pending: 0,
            }),
            send,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn table_offset(&self) -> u64 {
        self.table
    }

    pub fn pba_offset(&self) -> u64 {
        self.pba
    }

    /// Message control as the guest reads it (table size N-1 in the low bits).
    pub fn control(&self) -> u16 {
        self.lock().control | (self.vectors as u16 - 1)
    }

    pub fn set_control(&self, value: u16) {
        let mut s = self.lock();
        s.control = value & (ENABLE | MASK);
        self.deliver_pending(&mut s);
    }

    pub fn enabled(&self) -> bool {
        self.lock().control & ENABLE != 0
    }

    /// Signals `vector`, or leaves it pending while it is masked. Vectors
    /// out of range (virtio's NO_VECTOR) are ignored.
    pub fn notify(&self, vector: usize) {
        if vector >= self.vectors {
            return;
        }
        let mut s = self.lock();
        if s.control & ENABLE == 0 {
            return;
        }
        s.pending |= 1 << vector;
        self.deliver_pending(&mut s);
    }

    fn deliver_pending(&self, s: &mut State) {
        if s.control & (ENABLE | MASK) != ENABLE {
            return;
        }
        for vector in 0..self.vectors {
            let entry = s.table[vector];
            if s.pending & (1 << vector) != 0 && entry[3] & 1 == 0 {
                s.pending &= !(1 << vector);
                // What the device wrote to guest RAM (completions, used
                // rings) must be visible to the vCPU the message wakes.
                std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                (self.send)(u64::from(entry[0]) | (u64::from(entry[1]) << 32), entry[2]);
            }
        }
    }

    fn in_table(&self, offset: u64) -> Option<usize> {
        (self.table..self.table + self.vectors as u64 * 16)
            .contains(&offset)
            .then(|| ((offset - self.table) / 4) as usize)
    }

    fn mine(&self, offset: u64) -> bool {
        self.in_table(offset).is_some() || (self.pba..self.pba + 8).contains(&offset)
    }

    /// A BAR read inside the table or the pending bits.
    pub fn read(&self, offset: u64, size: usize) -> Option<u64> {
        if !self.mine(offset) {
            return None;
        }
        let s = self.lock();
        let word = |offset: u64| -> u32 {
            if let Some(at) = self.in_table(offset) {
                s.table[at / 4][at % 4]
            } else if offset == self.pba {
                s.pending as u32
            } else if offset == self.pba + 4 {
                (s.pending >> 32) as u32
            } else {
                0
            }
        };
        Some(match size {
            4 => u64::from(word(offset)),
            8 => u64::from(word(offset)) | (u64::from(word(offset + 4)) << 32),
            _ => 0,
        })
    }

    /// A BAR write inside the table; false if `offset` is not the table's
    /// or the pending bits'.
    pub fn write(&self, offset: u64, value: u64, size: usize) -> bool {
        if !self.mine(offset) {
            return false;
        }
        let mut s = self.lock();
        let mut put = |offset: u64, value: u32| {
            if let Some(at) = self.in_table(offset) {
                s.table[at / 4][at % 4] = value;
            }
        };
        match size {
            4 => put(offset, value as u32),
            8 => {
                put(offset, value as u32);
                put(offset + 4, (value >> 32) as u32);
            }
            _ => {}
        }
        // Unmasking a vector delivers what is pending on it.
        self.deliver_pending(&mut s);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn masked_vectors_stay_pending_until_unmasked() {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&sent);
        let msix = Msix::new(
            3,
            0x800,
            0xc00,
            Box::new(move |a, d| log.lock().unwrap().push((a, d))),
        );
        assert_eq!(msix.control(), 2);
        msix.notify(1);
        assert_eq!(msix.read(0xc00, 4), Some(0), "disabled: nothing pending");
        msix.set_control(ENABLE | MASK);
        msix.write(0x810, 0x0b00_0040, 8);
        msix.write(0x818, 97, 4);
        msix.write(0x81c, 0, 4);
        msix.notify(1);
        assert_eq!(msix.read(0xc00, 4), Some(2), "function masked");
        msix.set_control(ENABLE);
        assert_eq!(*sent.lock().unwrap(), [(0x0b00_0040, 97)]);
        msix.notify(0);
        assert_eq!(msix.read(0xc00, 4), Some(1), "vector 0 still masked");
        msix.notify(0xffff);
        assert_eq!(sent.lock().unwrap().len(), 1);
        assert_eq!(msix.read(0x818, 4), Some(97));
        assert_eq!(msix.read(0x700, 4), None);
    }
}
