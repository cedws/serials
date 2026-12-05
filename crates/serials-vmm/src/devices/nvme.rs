//! NVMe controller. Registers, doorbells and admin commands run on the
//! thread of whichever vCPU touched them (all state is behind one lock);
//! I/O commands run on worker threads that read and write guest RAM
//! directly, so a large transfer neither stops a vCPU nor waits behind
//! another transfer. Interrupts are MSI-X when the GIC has an MSI frame,
//! INTx otherwise.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

pub use crate::devices::msix::Msix;
use crate::platform::{GuestMem, HostAccess, HostMem, MmioDevice, SharedMmio};
use crate::storage::{IoVec, Kind, Storage};

pub const BAR_SIZE: u64 = 0x4000;
const PAGE: usize = 4096;
/// The admin queue and up to eight I/O queues (one per vCPU).
const MAX_QUEUE: usize = 9;
const DOORBELLS: u64 = 0x1000 + MAX_QUEUE as u64 * 8;
const MAX_TRANSFER: usize = 16 * 1024 * 1024;
/// Threads per controller running I/O commands: the commands that can be
/// in flight at once.
const WORKERS: usize = 4;
/// Largest command the vCPU that rings a submission doorbell serves itself
/// instead of waking a worker (D1). A 4K read then costs no context switch;
/// larger transfers stay on the workers so a vCPU is never parked for long.
const INLINE_BYTES: usize = 64 * 1024;

/// Guest flush commands and FUA writes since boot, for the durability
/// experiments: printed when the VM stops so a run log says whether Windows
/// relies on the controller's write cache at all.
static FLUSH_COMMANDS: AtomicU64 = AtomicU64::new(0);
static FUA_WRITES: AtomicU64 = AtomicU64::new(0);

pub fn command_totals() -> (u64, u64) {
    (
        FLUSH_COMMANDS.load(Ordering::Relaxed),
        FUA_WRITES.load(Ordering::Relaxed),
    )
}

#[derive(Clone, Copy, Default)]
struct Submission {
    address: u64,
    size: u16,
    head: u16,
    tail: u16,
    cq: u16,
    /// Changes whenever the queue is created, so a worker can tell its
    /// command's queue was deleted (or the controller reset) meanwhile.
    serial: u64,
}

#[derive(Clone, Copy, Default)]
struct Completion {
    address: u64,
    size: u16,
    tail: u16,
    head: u16,
    phase: bool,
    interrupt: bool,
    /// Its MSI-X vector.
    vector: u16,
    /// Entries promised to commands in flight.
    reserved: u16,
}

/// Queue state, shared by the bus thread and the workers.
#[derive(Default)]
struct Queues {
    sq: [Submission; MAX_QUEUE],
    cq: [Completion; MAX_QUEUE],
    csts: u32,
    interrupt_mask: u32,
    next_serial: u64,
    /// Where the next search for work starts, so queues take turns.
    next_queue: usize,
    stop: bool,
    control: Control,
}

impl Queues {
    fn serial(&mut self) -> u64 {
        self.next_serial += 1;
        self.next_serial
    }

    fn interrupt_level(&self) -> bool {
        self.interrupt_mask & 1 == 0
            && self
                .cq
                .iter()
                .any(|cq| cq.size != 0 && cq.interrupt && cq.head != cq.tail)
    }

    /// Bytes a command transfers, for the read/write opcodes. Everything
    /// else (flush, write zeroes, dataset management) is metadata-sized.
    fn command_bytes(command: &[u8; 64]) -> usize {
        if command[0] != 0x01 && command[0] != 0x02 {
            return 0;
        }
        (u16::from_le_bytes(command[48..50].try_into().unwrap()) as usize + 1) * 512
    }

    /// Takes the next I/O command whose completion queue has room,
    /// reserving its completion entry: (queue, its serial, command).
    ///
    /// `max_bytes` keeps a caller that must not block (the vCPU serving a
    /// doorbell inline) to small commands; larger ones are left for a
    /// worker.
    fn take(
        &mut self,
        mem: &dyn HostMem,
        max_bytes: Option<usize>,
    ) -> Option<(usize, u64, [u8; 64])> {
        for step in 0..MAX_QUEUE - 1 {
            let qid = 1 + (self.next_queue + step) % (MAX_QUEUE - 1);
            let sq = self.sq[qid];
            if sq.size == 0 || sq.head == sq.tail {
                continue;
            }
            let cq = self.cq[sq.cq as usize];
            if cq.size == 0 {
                self.csts |= 2;
                continue;
            }
            let used = (cq.tail + cq.size - cq.head) % cq.size + cq.reserved;
            if used + 1 >= cq.size {
                continue;
            }
            let mut command = [0u8; 64];
            if !mem.read_host(sq.address + u64::from(sq.head) * 64, &mut command) {
                self.csts |= 2;
                self.sq[qid].head = sq.tail;
                continue;
            }
            if max_bytes.is_some_and(|limit| Self::command_bytes(&command) > limit) {
                continue;
            }
            self.sq[qid].head = (sq.head + 1) % sq.size;
            self.cq[sq.cq as usize].reserved += 1;
            self.next_queue = qid % (MAX_QUEUE - 1);
            return Some((qid, sq.serial, command));
        }
        None
    }

    /// Writes the completion of `cid` from submission queue `qid` with
    /// `write` (guest memory). The caller has checked there is room.
    fn post(
        &mut self,
        qid: usize,
        cid: u16,
        result: Result<u32, u16>,
        mut write: impl FnMut(u64, &[u8]) -> bool,
    ) -> bool {
        let sq = self.sq[qid];
        let cq_id = sq.cq as usize;
        let cq = self.cq[cq_id];
        let (value, status) = match result {
            Ok(v) => (v, 0u16),
            Err(s) => (0, s),
        };
        let mut entry = [0u8; 16];
        entry[0..4].copy_from_slice(&value.to_le_bytes());
        entry[8..10].copy_from_slice(&sq.head.to_le_bytes());
        entry[10..12].copy_from_slice(&(qid as u16).to_le_bytes());
        entry[12..14].copy_from_slice(&cid.to_le_bytes());
        entry[14..16].copy_from_slice(&((status << 1) | u16::from(cq.phase)).to_le_bytes());
        // The half with the phase bit goes last: once the guest sees the
        // new phase, the rest of the entry must already be there.
        let at = cq.address + u64::from(cq.tail) * 16;
        if !write(at, &entry[..8]) {
            self.csts |= 2;
            return false;
        }
        std::sync::atomic::fence(Ordering::Release);
        if !write(at + 8, &entry[8..]) {
            self.csts |= 2;
            return false;
        }
        let next = (cq.tail + 1) % cq.size;
        self.cq[cq_id].tail = next;
        if next == 0 {
            self.cq[cq_id].phase = !cq.phase;
        }
        true
    }
}

/// The controller's INTx line as vCPU 0's run loop sees it. Completions
/// raise the interrupt from the thread that posts them (no exit needed).
#[derive(Default)]
pub struct Signal {
    level: AtomicBool,
    raised: AtomicU64,
    /// The guest disabled the line (PCI command register), mirrored by
    /// vCPU 0 so workers know not to raise it.
    disabled: AtomicBool,
}

impl Signal {
    /// The line's level and how many edges were raised for it.
    pub fn take(&self) -> (bool, u64) {
        (
            self.level.load(Ordering::SeqCst),
            self.raised.load(Ordering::SeqCst),
        )
    }

    pub fn set_disabled(&self, disabled: bool) {
        self.disabled.store(disabled, Ordering::Relaxed);
    }
}

/// MSI-X vectors: one per queue (the admin queue and eight I/O queues).
pub const VECTORS: usize = MAX_QUEUE;
/// Where the MSI-X table and pending bits live in the BAR.
pub const MSIX_TABLE: u64 = 0x2000;
pub const MSIX_PBA: u64 = 0x3000;

/// The controller's MSI-X capability, sending with `send(address, data)`.
pub fn msix(send: Box<dyn Fn(u64, u32) + Send + Sync>) -> Msix {
    Msix::new(VECTORS, MSIX_TABLE, MSIX_PBA, send)
}

/// Controller registers that change only through register writes.
#[derive(Default)]
struct Control {
    cc: u32,
    aqa: u32,
    asq: u64,
    acq: u64,
    async_event: Option<u16>,
}

struct Shared {
    base: Arc<AtomicU64>,
    queues: Mutex<Queues>,
    work: Condvar,
    disk: Storage,
    mem: Arc<dyn HostMem>,
    signal: Arc<Signal>,
    raise: Box<dyn Fn() + Send + Sync>,
    msix: Option<Arc<Msix>>,
    trace: bool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queues> {
        self.queues.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn msix_enabled(&self) -> bool {
        self.msix.as_ref().is_some_and(|m| m.enabled())
    }

    fn update_level(&self, q: &Queues) {
        self.signal.level.store(
            q.interrupt_level() && !self.msix_enabled(),
            Ordering::SeqCst,
        );
    }

    /// Interrupts for a completion just posted on `cq_id`. With MSI-X a
    /// message goes out when the queue stops being empty, or when the
    /// guest moves its head and entries remain (see the CQ doorbell), so
    /// a burst of completions costs one interrupt. Otherwise the INTx
    /// line is pulsed.
    fn completed(&self, q: &Queues, cq_id: usize, was_empty: bool) {
        self.update_level(q);
        let cq = q.cq[cq_id];
        match &self.msix {
            Some(msix) if msix.enabled() => {
                if was_empty && cq.interrupt {
                    msix.notify(cq.vector as usize);
                }
            }
            _ => {
                if q.interrupt_level() && !self.signal.disabled.load(Ordering::Relaxed) {
                    (self.raise)();
                    self.signal.raised.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
    }

    fn worker(&self) {
        crate::vcpu::interactive_qos();
        let mut q = self.lock();
        loop {
            if q.stop {
                return;
            }
            let Some((qid, serial, command)) = q.take(&*self.mem, None) else {
                q = self.work.wait(q).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            drop(q);
            self.execute(qid, serial, &command);
            q = self.lock();
        }
    }

    /// Runs one taken command and posts its completion. The caller has
    /// already dropped the queue lock and reserved the completion entry.
    fn execute(&self, qid: usize, serial: u64, command: &[u8; 64]) {
        let cid = u16::from_le_bytes(command[2..4].try_into().unwrap());
        if self.trace {
            let d10 = u32::from_le_bytes(command[40..44].try_into().unwrap());
            eprintln!(
                "nvme q{qid} opcode {:#x} cid {cid} cdw10 {d10:#x}",
                command[0]
            );
        }
        let result = self.io(command);
        if let (true, Err(status)) = (self.trace, result) {
            eprintln!("nvme q{qid} cid {cid} status {status:#x}");
        }
        let mut q = self.lock();
        let cq_id = q.sq[qid].cq as usize;
        q.cq[cq_id].reserved = q.cq[cq_id].reserved.saturating_sub(1);
        if q.sq[qid].serial != serial || q.sq[qid].size == 0 {
            eprintln!("[serials] nvme: dropped completion of cid {cid} (queue {qid} deleted)");
            return;
        }
        let was_empty = q.cq[cq_id].head == q.cq[cq_id].tail;
        if q.post(qid, cid, result, |addr, entry| {
            self.mem.write_host(addr, entry)
        }) {
            self.completed(&q, cq_id, was_empty);
        }
    }

    fn io(&self, cmd: &[u8; 64]) -> Result<u32, u16> {
        if u32::from_le_bytes(cmd[4..8].try_into().unwrap()) != 1 {
            return Err(0x0b);
        }
        match cmd[0] {
            0x00 => {
                FLUSH_COMMANDS.fetch_add(1, Ordering::Relaxed);
                self.disk.flush().map_err(|_| 4u16)?;
                return Ok(0);
            }
            0x08 => return self.write_zeroes(cmd),
            0x09 => return self.dataset_management(cmd),
            0x01 | 0x02 => {}
            _ => return Err(1),
        }
        let lba = u64::from_le_bytes(cmd[40..48].try_into().unwrap());
        let count = u16::from_le_bytes(cmd[48..50].try_into().unwrap()) as usize + 1;
        let len = count
            .checked_mul(512)
            .filter(|n| *n <= MAX_TRANSFER)
            .ok_or(2u16)?;
        let segments = prp_segments(cmd, len, |addr, buf| self.mem.read_host(addr, buf))?;
        let mut iov: Vec<IoVec> = Vec::with_capacity(segments.len());
        for (addr, n) in segments {
            let base = self.mem.host(addr, n).ok_or(4u16)?;
            match iov.last_mut() {
                Some(last) if last.iov_base.wrapping_byte_add(last.iov_len) == base.cast() => {
                    last.iov_len += n
                }
                _ => iov.push(IoVec {
                    iov_base: base.cast(),
                    iov_len: n,
                }),
            }
        }
        // SAFETY: every buffer is guest RAM, mapped for the VM's lifetime,
        // which outlives the workers (Nvme joins them when dropped).
        let done = unsafe {
            if cmd[0] == 1 {
                self.disk.write_vectored(lba, &iov)
            } else {
                self.disk.read_vectored(lba, &iov)
            }
        };
        done.map_err(|_| 4u16)?;
        // FUA (CDW12 bit 20): the guest wants this write durable before the
        // completion, whatever the controller's write-cache bit says.
        if cmd[0] == 1 && u32::from_le_bytes(cmd[48..52].try_into().unwrap()) & (1 << 20) != 0 {
            FUA_WRITES.fetch_add(1, Ordering::Relaxed);
            self.disk.flush().map_err(|_| 4u16)?;
        }
        Ok(0)
    }

    /// Write Zeroes: SLBA in CDW10-11, NLB (0's based) in CDW12 15:0.
    fn write_zeroes(&self, cmd: &[u8; 64]) -> Result<u32, u16> {
        let lba = u64::from_le_bytes(cmd[40..48].try_into().unwrap());
        let count = u64::from(u16::from_le_bytes(cmd[48..50].try_into().unwrap())) + 1;
        self.disk.write_zeroes(lba, count).map_err(storage_status)?;
        Ok(0)
    }

    /// Dataset Management: with Attribute Deallocate (CDW11 bit 2), each
    /// of the NR+1 16-byte ranges (CDW10 7:0) is trimmed on the host.
    /// Without it the ranges are only hints, and ignored.
    fn dataset_management(&self, cmd: &[u8; 64]) -> Result<u32, u16> {
        let d10 = u32::from_le_bytes(cmd[40..44].try_into().unwrap());
        let d11 = u32::from_le_bytes(cmd[44..48].try_into().unwrap());
        if d11 & 4 == 0 {
            return Ok(0);
        }
        let mut ranges = vec![0u8; ((d10 & 0xff) as usize + 1) * 16];
        let mut done = 0;
        for (addr, n) in prp_segments(cmd, ranges.len(), |addr, buf| self.mem.read_host(addr, buf))?
        {
            if !self.mem.read_host(addr, &mut ranges[done..done + n]) {
                return Err(4);
            }
            done += n;
        }
        for range in ranges.as_chunks::<16>().0 {
            let len = u64::from(u32::from_le_bytes(range[4..8].try_into().unwrap()));
            let lba = u64::from_le_bytes(range[8..16].try_into().unwrap());
            if len != 0 {
                self.disk.deallocate(lba, len).map_err(storage_status)?;
            }
        }
        Ok(0)
    }

    fn register(&self, offset: u64) -> u64 {
        const CAP: u64 = 0x03ff | (1 << 16) | (1 << 24) | (1 << 37);
        let q = self.lock();
        let c = &q.control;
        match offset {
            0x00 => CAP,
            0x04 => CAP >> 32,
            0x08 => 0x0001_0300,
            0x0c | 0x10 => u64::from(q.interrupt_mask),
            0x14 => u64::from(c.cc),
            0x1c => u64::from(q.csts),
            0x24 => u64::from(c.aqa),
            0x28 => c.asq,
            0x2c => c.asq >> 32,
            0x30 => c.acq,
            0x34 => c.acq >> 32,
            _ => 0,
        }
    }

    fn reset(q: &mut Queues) {
        q.sq = [Submission::default(); MAX_QUEUE];
        q.cq = [Completion::default(); MAX_QUEUE];
        q.csts = 0;
        q.interrupt_mask = 0;
        q.control.async_event = None;
    }

    fn enable(q: &mut Queues) {
        let c = &q.control;
        let sq_size = ((c.aqa & 0xfff) + 1) as u16;
        let cq_size = (((c.aqa >> 16) & 0xfff) + 1) as u16;
        if c.asq & 0xfff != 0
            || c.acq & 0xfff != 0
            || c.asq == 0
            || c.acq == 0
            || !(2..=1024).contains(&sq_size)
            || !(2..=1024).contains(&cq_size)
            || (c.cc >> 7) & 0xf != 0
        {
            q.csts = 2;
            return;
        }
        let (asq, acq) = (c.asq, c.acq);
        q.sq[0] = Submission {
            address: asq,
            size: sq_size,
            serial: q.serial(),
            ..Submission::default()
        };
        q.cq[0] = Completion {
            address: acq,
            size: cq_size,
            phase: true,
            interrupt: true,
            ..Completion::default()
        };
        q.csts = 1;
    }

    /// A register or doorbell write, from any vCPU's thread.
    fn put(&self, offset: u64, value: u64, size: usize) {
        if self.trace {
            eprintln!("nvme write {offset:#x} = {value:#x} size {size}");
        }
        if let Some(msix) = &self.msix
            && msix.write(offset, value, size)
        {
            return;
        }
        let mut q = self.lock();
        let disabled = q.control.cc & 1 == 0;
        // A command taken here is run after the lock is released, on the
        // vCPU's thread.
        let mut inline = None;
        match (offset, size) {
            (0x0c, 4) => q.interrupt_mask |= value as u32,
            (0x10, 4) => q.interrupt_mask &= !(value as u32),
            (0x14, 4) => {
                let old = q.control.cc;
                q.control.cc = value as u32;
                let cc = q.control.cc;
                if old & 1 == 0 && cc & 1 != 0 {
                    Self::enable(&mut q);
                }
                if old & 1 != 0 && cc & 1 == 0 {
                    let busy: u16 = q.cq.iter().map(|cq| cq.reserved).sum();
                    eprintln!(
                        "[serials] nvme {:#x}: controller reset ({busy} commands in flight)",
                        self.base.load(Ordering::Relaxed)
                    );
                    Self::reset(&mut q);
                }
                if cc & (3 << 14) != 0 {
                    q.csts = (q.csts & !0xc) | 8;
                }
            }
            (0x24, 4) if disabled => q.control.aqa = value as u32,
            (0x28, 8) if disabled => q.control.asq = value,
            (0x28, 4) if disabled => q.control.asq = (q.control.asq & !0xffff_ffff) | value,
            (0x2c, 4) if disabled => q.control.asq = (q.control.asq & 0xffff_ffff) | (value << 32),
            (0x30, 8) if disabled => q.control.acq = value,
            (0x30, 4) if disabled => q.control.acq = (q.control.acq & !0xffff_ffff) | value,
            (0x34, 4) if disabled => q.control.acq = (q.control.acq & 0xffff_ffff) | (value << 32),
            (0x1000..DOORBELLS, 4) if q.csts & 1 != 0 => {
                let doorbell = (offset - 0x1000) / 4;
                let qid = (doorbell / 2) as usize;
                if doorbell & 1 == 1 {
                    if value < u64::from(q.cq[qid].size) {
                        q.cq[qid].head = value as u16;
                        let cq = q.cq[qid];
                        // Entries the guest has not consumed yet get a new
                        // message (they arrived while it was handling the
                        // last one).
                        if cq.head != cq.tail
                            && cq.interrupt
                            && let Some(msix) = self.msix.as_ref().filter(|m| m.enabled())
                        {
                            msix.notify(cq.vector as usize);
                        }
                        if qid == 0 {
                            let tail = q.sq[0].tail;
                            self.process_admin(&mut q, tail);
                        } else {
                            self.work.notify_all();
                        }
                    }
                } else if qid == 0 {
                    q.sq[0].tail = value as u16;
                    self.process_admin(&mut q, value as u16);
                } else if q.sq[qid].size != 0 && value < u64::from(q.sq[qid].size) {
                    q.sq[qid].tail = value as u16;
                    self.work.notify_all();
                    // D1: the guest just submitted work and is waiting for
                    // the completion interrupt. Serving the first small
                    // command here removes the worker wake-up from the
                    // latency path; a worker still picks up the rest.
                    inline = q.take(&*self.mem, Some(INLINE_BYTES));
                } else {
                    q.csts |= 2;
                }
            }
            _ => {}
        }
        self.update_level(&q);
        drop(q);
        if let Some((qid, serial, command)) = inline {
            self.execute(qid, serial, &command);
        }
    }

    fn process_admin(&self, q: &mut Queues, tail: u16) {
        let sq = q.sq[0];
        if sq.size == 0 || tail >= sq.size {
            q.csts |= 2;
            return;
        }
        let mut mem = HostAccess(&*self.mem);
        let was_empty = q.cq[0].head == q.cq[0].tail;
        let mut steps = 0;
        let mut posted = false;
        while q.sq[0].head != tail && steps < sq.size {
            let sq = q.sq[0];
            let cq = q.cq[0];
            if (cq.tail + 1) % cq.size == cq.head {
                break;
            }
            let mut command = [0u8; 64];
            if !mem.read_guest(sq.address + u64::from(sq.head) * 64, &mut command) {
                q.csts |= 2;
                break;
            }
            let cid = u16::from_le_bytes(command[2..4].try_into().unwrap());
            if self.trace {
                let d10 = u32::from_le_bytes(command[40..44].try_into().unwrap());
                let d11 = u32::from_le_bytes(command[44..48].try_into().unwrap());
                eprintln!(
                    "nvme {:#x} q0 opcode {:#x} cid {cid} cdw10 {d10:#x} cdw11 {d11:#x}",
                    self.base.load(Ordering::Relaxed),
                    command[0]
                );
            }
            q.sq[0].head = (sq.head + 1) % sq.size;
            steps += 1;
            if command[0] == 0x0c && q.control.async_event.is_none() {
                q.control.async_event = Some(cid);
                continue;
            }
            let result = self.admin(q, &command, &mut mem);
            if self.trace
                && let Err(status) = result
            {
                eprintln!(
                    "nvme {:#x} q0 cid {cid} status {status:#x}",
                    self.base.load(Ordering::Relaxed)
                );
            }
            if !q.post(0, cid, result, |addr, entry| mem.write_guest(addr, entry)) {
                break;
            }
            posted = true;
        }
        if posted {
            self.completed(q, 0, was_empty);
        }
    }

    fn admin(&self, q: &mut Queues, cmd: &[u8; 64], mem: &mut dyn GuestMem) -> Result<u32, u16> {
        let d10 = u32::from_le_bytes(cmd[40..44].try_into().unwrap());
        let d11 = u32::from_le_bytes(cmd[44..48].try_into().unwrap());
        let prp = u64::from_le_bytes(cmd[24..32].try_into().unwrap());
        let disk = &self.disk;
        match cmd[0] {
            0x02 => {
                let log = (d10 & 0xff) as u8;
                if !matches!(log, 1..=3) {
                    return Err(2);
                }
                let count = u64::from(d10 >> 16) | (u64::from(d11 & 0xffff) << 16);
                let size = count
                    .checked_add(1)
                    .and_then(|n| n.checked_mul(4))
                    .filter(|n| *n <= 512 * 1024)
                    .ok_or(2u16)? as usize;
                let mut data = vec![0u8; size];
                if log == 2 && size >= 6 {
                    data[1..3].copy_from_slice(&300u16.to_le_bytes());
                    data[3] = 100;
                    data[4] = 10;
                }
                if log == 3 && size != 0 {
                    data[0] = 1;
                }
                transfer(cmd, &mut data, false, mem)?;
                Ok(0)
            }
            0x06 => {
                let mut data = [0u8; PAGE];
                match d10 & 0xff {
                    0 => {
                        let nsid = u32::from_le_bytes(cmd[4..8].try_into().unwrap());
                        if nsid != 1 {
                            return Err(0x0b);
                        }
                        let n = disk.sectors();
                        data[0..8].copy_from_slice(&n.to_le_bytes());
                        data[8..16].copy_from_slice(&n.to_le_bytes());
                        data[16..24].copy_from_slice(&n.to_le_bytes());
                        data[130] = 9;
                        if disk.kind() == Kind::Disk {
                            // NSFEAT.THINP: trimmed blocks are given back to
                            // the host (the image file becomes sparse).
                            data[24] = 1;
                        }
                    }
                    1 => {
                        data[0..2].copy_from_slice(&0x1b36u16.to_le_bytes());
                        data[2..4].copy_from_slice(&0x1b36u16.to_le_bytes());
                        let serial = if disk.kind() == Kind::ReadOnlyDisk {
                            b"SERIALS0000000000002"
                        } else {
                            b"SERIALS0000000000001"
                        };
                        data[4..24].copy_from_slice(serial);
                        data[24..64].copy_from_slice(b"Serials NVME                            ");
                        data[64..72].copy_from_slice(b"1.0     ");
                        data[77] = 7;
                        if disk.kind() == Kind::Disk {
                            // ONCS: Dataset Management (TRIM), Write Zeroes.
                            data[520] = 0x0c;
                            // VWC: the image is a host file, and writes are
                            // only fsynced on an explicit flush (or FUA), so
                            // the guest must be told there is a volatile
                            // write cache. Without this it assumes a write is
                            // durable when the completion arrives and skips
                            // the flushes that would make it so.
                            data[525] = 1;
                        }
                        data[512] = 0x66;
                        data[513] = 0x44;
                        data[516..520].copy_from_slice(&1u32.to_le_bytes());
                    }
                    2 => data[0..4].copy_from_slice(&1u32.to_le_bytes()),
                    _ => return Err(2),
                }
                transfer(cmd, &mut data, false, mem)?;
                Ok(0)
            }
            0x05 => {
                let id = (d10 & 0xffff) as usize;
                let size = ((d10 >> 16) + 1) as u16;
                if id == 0
                    || id >= MAX_QUEUE
                    || !(2..=1024).contains(&size)
                    || prp == 0
                    || prp & 0xfff != 0
                    || d11 & 1 == 0
                    || q.cq[id].size != 0
                {
                    return Err(2);
                }
                q.cq[id] = Completion {
                    address: prp,
                    size,
                    phase: true,
                    interrupt: d11 & 2 != 0,
                    vector: (d11 >> 16) as u16,
                    ..Completion::default()
                };
                Ok(0)
            }
            0x01 => {
                let id = (d10 & 0xffff) as usize;
                let size = ((d10 >> 16) + 1) as u16;
                let cq = (d11 >> 16) as usize;
                if id == 0
                    || id >= MAX_QUEUE
                    || cq == 0
                    || cq >= MAX_QUEUE
                    || q.cq[cq].size == 0
                    || !(2..=1024).contains(&size)
                    || prp == 0
                    || prp & 0xfff != 0
                    || d11 & 1 == 0
                    || q.sq[id].size != 0
                {
                    return Err(2);
                }
                q.sq[id] = Submission {
                    address: prp,
                    size,
                    cq: cq as u16,
                    serial: q.serial(),
                    ..Submission::default()
                };
                Ok(0)
            }
            0x00 => {
                let id = (d10 & 0xffff) as usize;
                if id == 0 || id >= MAX_QUEUE {
                    return Err(2);
                }
                q.sq[id] = Submission::default();
                Ok(0)
            }
            0x04 => {
                let id = (d10 & 0xffff) as usize;
                if id == 0 || id >= MAX_QUEUE {
                    return Err(2);
                }
                q.cq[id] = Completion::default();
                Ok(0)
            }
            0x09 | 0x0a => match d10 & 0xff {
                7 => {
                    let queues = (MAX_QUEUE - 2) as u32;
                    Ok((queues << 16) | queues)
                }
                6 | 8 | 0xb => Ok(0),
                _ => Err(2),
            },
            0x0c => Err(0x105),
            _ => Err(1),
        }
    }
}

impl SharedMmio for Shared {
    fn base(&self) -> u64 {
        self.base.load(Ordering::Acquire)
    }
    fn size(&self) -> u64 {
        if self.base() == 0 { 0 } else { BAR_SIZE }
    }
    fn read(&self, offset: u64, size: usize) -> u64 {
        if let Some(value) = self.msix.as_ref().and_then(|m| m.read(offset, size)) {
            return value;
        }
        if !matches!(size, 4 | 8) || !offset.is_multiple_of(size as u64) {
            return 0;
        }
        let value = self.register(offset);
        if size == 4 {
            value & 0xffff_ffff
        } else {
            value
        }
    }
    fn write(&self, offset: u64, value: u64, size: usize) {
        self.put(offset, value, size);
    }
}

pub struct Nvme {
    shared: Arc<Shared>,
    workers: Vec<std::thread::JoinHandle<()>>,
    /// Set to stop the periodic flusher in `Drop`.
    stopping: Arc<AtomicBool>,
    flusher: Option<std::thread::JoinHandle<()>>,
}

impl Nvme {
    /// `raise` pulses the controller's INTx line; `msix`, when given, is
    /// offered to the guest instead (see `Pcie::add_nvme`). Either is used
    /// from whichever thread posts a completion.
    pub fn new(
        base: Arc<AtomicU64>,
        disk: Storage,
        mem: Arc<dyn HostMem>,
        raise: Box<dyn Fn() + Send + Sync>,
        msix: Option<Arc<Msix>>,
    ) -> Self {
        let shared = Arc::new(Shared {
            base,
            queues: Mutex::new(Queues::default()),
            work: Condvar::new(),
            disk,
            mem,
            signal: Arc::new(Signal::default()),
            raise,
            msix,
            trace: crate::platform::trace(),
        });
        let workers = (0..WORKERS)
            .map(|index| {
                let shared = Arc::clone(&shared);
                std::thread::Builder::new()
                    .name(format!("nvme-io-{index}"))
                    .spawn(move || shared.worker())
                    .expect("spawn NVMe worker")
            })
            .collect();
        // The guest is told there is a volatile write cache (VWC=1) and is
        // responsible for flushing. Bounding the exposure anyway costs one
        // host sync a second while writes are pending; a lost host loses at
        // most about a second of guest writes instead of everything since
        // the guest's last flush.
        let stopping = Arc::new(AtomicBool::new(false));
        let flusher = {
            let shared = Arc::clone(&shared);
            let stopping = Arc::clone(&stopping);
            std::thread::Builder::new()
                .name("nvme-flush".into())
                .spawn(move || {
                    let mut ticks = 0;
                    while !stopping.load(Ordering::Acquire) {
                        std::thread::sleep(std::time::Duration::from_millis(200));
                        ticks += 1;
                        if ticks == 5 {
                            ticks = 0;
                            if shared.disk.dirty() {
                                let _ = shared.disk.flush();
                            }
                        }
                    }
                })
                .expect("spawn NVMe flusher")
        };
        Self {
            shared,
            workers,
            stopping,
            flusher: Some(flusher),
        }
    }

    pub fn signal(&self) -> Arc<Signal> {
        Arc::clone(&self.shared.signal)
    }

    /// The registers, for vCPU threads that serve them without the bus.
    pub fn registers(&self) -> Arc<dyn SharedMmio> {
        Arc::<Shared>::clone(&self.shared)
    }
}

impl Drop for Nvme {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        if let Some(flusher) = self.flusher.take() {
            let _ = flusher.join();
        }
        self.shared.lock().stop = true;
        self.shared.work.notify_all();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

/// The NVMe status for a failed storage operation: LBA Out of Range (80h),
/// Attempted Write to Read Only Range (command specific 82h), or Data
/// Transfer Error.
fn storage_status(error: crate::storage::Error) -> u16 {
    match error {
        crate::storage::Error::Invalid => 0x80,
        crate::storage::Error::ReadOnly => 0x182,
        _ => 4,
    }
}

/// The guest pages (address, length) of a `len`-byte PRP transfer, reading
/// PRP lists with `read`.
fn prp_segments(
    cmd: &[u8; 64],
    len: usize,
    read: impl Fn(u64, &mut [u8]) -> bool,
) -> Result<Vec<(u64, usize)>, u16> {
    if cmd[1] & 0xc0 != 0 {
        return Err(2);
    }
    let prp1 = u64::from_le_bytes(cmd[24..32].try_into().unwrap());
    let prp2 = u64::from_le_bytes(cmd[32..40].try_into().unwrap());
    if prp1 == 0 {
        return Err(2);
    }
    let first = (PAGE - (prp1 as usize & (PAGE - 1))).min(len);
    let mut segments = vec![(prp1, first)];
    let mut done = first;
    if done == len {
        return Ok(segments);
    }
    if prp2 == 0 || prp2 & 0xfff != 0 {
        return Err(2);
    }
    if len - done <= PAGE {
        segments.push((prp2, len - done));
        return Ok(segments);
    }
    let mut list = prp2;
    let mut index = 0usize;
    while done < len {
        if index == 511 && len - done > PAGE {
            let mut next = [0u8; 8];
            if !read(list + 511 * 8, &mut next) {
                return Err(4);
            }
            list = u64::from_le_bytes(next);
            if list == 0 || list & 0xfff != 0 {
                return Err(2);
            }
            index = 0;
        }
        let mut raw = [0u8; 8];
        if !read(list + (index * 8) as u64, &mut raw) {
            return Err(4);
        }
        let address = u64::from_le_bytes(raw);
        if address == 0 || address & 0xfff != 0 {
            return Err(2);
        }
        let n = (len - done).min(PAGE);
        segments.push((address, n));
        done += n;
        index += 1;
    }
    Ok(segments)
}

/// Copies an admin command's data between `data` and guest memory.
fn transfer(
    cmd: &[u8; 64],
    data: &mut [u8],
    from_guest: bool,
    mem: &mut dyn GuestMem,
) -> Result<(), u16> {
    let segments = prp_segments(cmd, data.len(), |addr, buf| mem.read_guest(addr, buf))?;
    let mut done = 0;
    for (addr, n) in segments {
        let buf = &mut data[done..done + n];
        let copied = if from_guest {
            mem.read_guest(addr, buf)
        } else {
            mem.write_guest(addr, buf)
        };
        if !copied {
            return Err(4);
        }
        done += n;
    }
    Ok(())
}

impl MmioDevice for Nvme {
    fn base(&self) -> u64 {
        SharedMmio::base(&*self.shared)
    }
    fn size(&self) -> u64 {
        SharedMmio::size(&*self.shared)
    }
    fn read(&mut self, offset: u64, size: usize) -> u64 {
        SharedMmio::read(&*self.shared, offset, size)
    }
    fn write(&mut self, offset: u64, value: u64, size: usize) {
        self.shared.put(offset, value, size);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{Duration, Instant};

    /// Guest memory at address 0, usable as both GuestMem and HostMem.
    struct Mem {
        ptr: *mut u8,
        len: usize,
    }
    unsafe impl Send for Mem {}
    unsafe impl Sync for Mem {}
    impl Mem {
        fn new(len: usize) -> Arc<Self> {
            let ptr = Box::leak(vec![0u8; len].into_boxed_slice()).as_mut_ptr();
            Arc::new(Self { ptr, len })
        }
        /// A byte the workers may be writing (a completion's phase).
        fn byte(&self, at: usize) -> u8 {
            assert!(at < self.len);
            // SAFETY: in bounds; volatile so a polling loop rereads it.
            unsafe { self.ptr.add(at).read_volatile() }
        }
        #[allow(clippy::mut_from_ref)]
        fn bytes(&self) -> &mut [u8] {
            // SAFETY: test-only; the workers write disjoint regions.
            unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
        }
    }
    impl HostMem for Mem {
        fn host(&self, addr: u64, len: usize) -> Option<*mut u8> {
            (addr as usize + len <= self.len).then(|| self.ptr.wrapping_add(addr as usize))
        }
    }
    struct Guest(Arc<Mem>);
    impl GuestMem for Guest {
        fn read_guest(&self, addr: u64, buf: &mut [u8]) -> bool {
            self.0.read_host(addr, buf)
        }
        fn write_guest(&mut self, addr: u64, buf: &[u8]) -> bool {
            self.0.write_host(addr, buf)
        }
    }

    fn disk(fill: &[u8]) -> Storage {
        let path = std::env::temp_dir().join(format!(
            "serials-nvme-{}-{}",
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
        file.write_all(fill).unwrap();
        drop(file);
        let disk = Storage::open(&path, Kind::Disk).unwrap();
        let _ = std::fs::remove_file(&path);
        disk
    }

    fn controller(fill: &[u8], mem: &Arc<Mem>) -> Nvme {
        let host: Arc<dyn HostMem> = Arc::<Mem>::clone(mem);
        Nvme::new(
            Arc::new(AtomicU64::new(0x1000)),
            disk(fill),
            host,
            Box::new(|| {}),
            None,
        )
    }

    fn wait_for(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Admin queues at 0x1000/0x2000 (4 entries), then CQ 1 at 0x4000 with
    /// `cq_size` entries and SQ 1 at 0x5000 with 16.
    fn bring_up(nvme: &mut Nvme, guest: &mut Guest, cq_size: u32) {
        let mem = Arc::clone(&guest.0);
        let m = mem.bytes();
        nvme.write(0x24, 0x0003_0003, 4);
        nvme.write(0x28, 0x1000, 8);
        nvme.write(0x30, 0x2000, 8);
        nvme.write(0x14, 0x0046_0001, 4);
        assert_eq!(nvme.read(0x1c, 4), 1);
        m[0x1000] = 0x05;
        m[0x1018..0x1020].copy_from_slice(&0x4000u64.to_le_bytes());
        m[0x1028..0x102c].copy_from_slice(&(((cq_size - 1) << 16) | 1).to_le_bytes());
        m[0x102c..0x1030].copy_from_slice(&3u32.to_le_bytes());
        m[0x1040] = 0x01;
        m[0x1058..0x1060].copy_from_slice(&0x5000u64.to_le_bytes());
        m[0x1068..0x106c].copy_from_slice(&0x000f_0001u32.to_le_bytes());
        m[0x106c..0x1070].copy_from_slice(&0x0001_0001u32.to_le_bytes());
        nvme.write_with_mem(0x1000, 2, 4, guest);
        assert_eq!(m[0x200e] & 0xfe, 0);
        assert_eq!(m[0x201e] & 0xfe, 0);
        nvme.write_with_mem(0x1004, 2, 4, guest);
    }

    #[test]
    fn firmware_queues_identify_and_read_media() {
        let mem = Mem::new(0x10000);
        let mut guest = Guest(Arc::clone(&mem));
        let mut nvme = controller(&[0xa5; 4096], &mem);
        let signal = nvme.signal();
        let m = mem.bytes();
        nvme.write(0x24, 0x0003_0003, 4);
        nvme.write(0x28, 0x1000, 8);
        nvme.write(0x30, 0x2000, 8);
        nvme.write(0x14, 0x0046_0001, 4);
        assert_eq!(nvme.read(0x1c, 4), 1);
        m[0x1000] = 0x06;
        m[0x1002..0x1004].copy_from_slice(&17u16.to_le_bytes());
        m[0x1018..0x1020].copy_from_slice(&0x3000u64.to_le_bytes());
        m[0x1028] = 1;
        nvme.write_with_mem(0x1000, 1, 4, &mut guest);
        assert_eq!(signal.take(), (true, 1));
        nvme.write_with_mem(0x1004, 1, 4, &mut guest);
        assert!(!signal.take().0);
        assert_eq!(&m[0x3004..0x3018], b"SERIALS0000000000001");
        assert_eq!(
            u16::from_le_bytes(m[0x200c..0x200e].try_into().unwrap()),
            17
        );
        assert_eq!(u16::from_le_bytes(m[0x200e..0x2010].try_into().unwrap()), 1);
        m[0x1040] = 0x05;
        m[0x1058..0x1060].copy_from_slice(&0x4000u64.to_le_bytes());
        m[0x1068..0x106c].copy_from_slice(&0x0003_0001u32.to_le_bytes());
        m[0x106c..0x1070].copy_from_slice(&1u32.to_le_bytes());
        nvme.write_with_mem(0x1000, 2, 4, &mut guest);
        m[0x1080] = 0x01;
        m[0x1098..0x10a0].copy_from_slice(&0x5000u64.to_le_bytes());
        m[0x10a8..0x10ac].copy_from_slice(&0x0003_0001u32.to_le_bytes());
        m[0x10ac..0x10b0].copy_from_slice(&0x0001_0001u32.to_le_bytes());
        nvme.write_with_mem(0x1000, 3, 4, &mut guest);
        m[0x5000] = 2;
        m[0x5004..0x5008].copy_from_slice(&1u32.to_le_bytes());
        m[0x5018..0x5020].copy_from_slice(&0x6000u64.to_le_bytes());
        nvme.write_with_mem(0x1008, 1, 4, &mut guest);
        wait_for("the read's completion", || mem.byte(0x400e) & 1 == 1);
        assert_eq!(&m[0x6000..0x6200], &[0xa5; 512]);
        assert_eq!(u16::from_le_bytes(m[0x400e..0x4010].try_into().unwrap()), 1);
        m[0x10c0] = 0x0c;
        m[0x10c2..0x10c4].copy_from_slice(&42u16.to_le_bytes());
        let tail = nvme.shared.lock().cq[0].tail;
        nvme.write_with_mem(0x1000, 0, 4, &mut guest);
        assert_eq!(nvme.shared.lock().control.async_event, Some(42));
        assert_eq!(nvme.shared.lock().cq[0].tail, tail);
    }

    #[test]
    fn io_never_overruns_a_small_completion_queue() {
        // Eight 4 KiB reads of distinct sectors through a 3-entry CQ: at
        // most two completions fit, the rest wait for the guest's head.
        let mut fill = vec![0u8; 8 * 4096];
        for (i, chunk) in fill.chunks_mut(4096).enumerate() {
            chunk.fill(i as u8 + 1);
        }
        let mem = Mem::new(0x40000);
        let mut guest = Guest(Arc::clone(&mem));
        let mut nvme = controller(&fill, &mem);
        bring_up(&mut nvme, &mut guest, 3);
        let m = mem.bytes();
        for i in 0..8usize {
            let c = 0x5000 + i * 64;
            m[c] = 2;
            m[c + 2..c + 4].copy_from_slice(&(i as u16).to_le_bytes());
            m[c + 4..c + 8].copy_from_slice(&1u32.to_le_bytes());
            m[c + 24..c + 32].copy_from_slice(&(0x10000 + i as u64 * 0x1000).to_le_bytes());
            m[c + 40..c + 48].copy_from_slice(&(i as u64 * 8).to_le_bytes());
            m[c + 48..c + 50].copy_from_slice(&7u16.to_le_bytes());
        }
        nvme.write_with_mem(0x1008, 8, 4, &mut guest);
        let (mut head, mut phase, mut seen) = (0usize, 1u8, Vec::new());
        while seen.len() < 8 {
            let entry = 0x4000 + head * 16;
            wait_for("a completion", || mem.byte(entry + 14) & 1 == phase);
            let status = u16::from_le_bytes(m[entry + 14..entry + 16].try_into().unwrap()) >> 1;
            assert_eq!(status, 0);
            seen.push(u16::from_le_bytes(
                m[entry + 12..entry + 14].try_into().unwrap(),
            ));
            head = (head + 1) % 3;
            if head == 0 {
                phase ^= 1;
            }
            // Nothing beyond the free entries may have been written.
            let q = nvme.shared.lock();
            assert!((q.cq[1].tail + 3 - q.cq[1].head) % 3 + q.cq[1].reserved < 3);
            drop(q);
            nvme.write_with_mem(0x100c, head as u64, 4, &mut guest);
        }
        seen.sort_unstable();
        assert_eq!(seen, (0..8).collect::<Vec<_>>());
        for i in 0..8usize {
            let at = 0x10000 + i * 0x1000;
            assert!(m[at..at + 4096].iter().all(|b| *b == i as u8 + 1));
        }
    }

    #[test]
    fn writes_land_on_disk_from_scattered_pages() {
        let mem = Mem::new(0x40000);
        let mut guest = Guest(Arc::clone(&mem));
        let mut nvme = controller(&[0; 3 * 4096], &mem);
        bring_up(&mut nvme, &mut guest, 4);
        let m = mem.bytes();
        // 12 KiB from pages 0x20000, 0x21000 (contiguous) and 0x30000.
        m[0x3000..0x3008].copy_from_slice(&0x21000u64.to_le_bytes());
        m[0x3008..0x3010].copy_from_slice(&0x30000u64.to_le_bytes());
        m[0x20000..0x21000].fill(1);
        m[0x21000..0x22000].fill(2);
        m[0x30000..0x31000].fill(3);
        let c = 0x5000;
        m[c] = 1;
        m[c + 4..c + 8].copy_from_slice(&1u32.to_le_bytes());
        m[c + 24..c + 32].copy_from_slice(&0x20000u64.to_le_bytes());
        m[c + 32..c + 40].copy_from_slice(&0x3000u64.to_le_bytes());
        m[c + 48..c + 50].copy_from_slice(&23u16.to_le_bytes());
        nvme.write_with_mem(0x1008, 1, 4, &mut guest);
        wait_for("the write's completion", || mem.byte(0x400e) & 1 == 1);
        assert_eq!(
            u16::from_le_bytes(m[0x400e..0x4010].try_into().unwrap()) >> 1,
            0
        );
        let mut back = vec![0u8; 3 * 4096];
        nvme.shared.disk.read(0, &mut back).unwrap();
        assert!(back[..4096].iter().all(|b| *b == 1));
        assert!(back[4096..8192].iter().all(|b| *b == 2));
        assert!(back[8192..].iter().all(|b| *b == 3));
    }

    #[test]
    fn prp_list_copies_across_guest_pages() {
        let mem = Mem::new(0x8000);
        let mut guest = Guest(Arc::clone(&mem));
        let m = mem.bytes();
        let mut cmd = [0; 64];
        cmd[24..32].copy_from_slice(&0x1ff0u64.to_le_bytes());
        cmd[32..40].copy_from_slice(&0x3000u64.to_le_bytes());
        m[0x3000..0x3008].copy_from_slice(&0x4000u64.to_le_bytes());
        m[0x3008..0x3010].copy_from_slice(&0x6000u64.to_le_bytes());
        let mut bytes = vec![0x7d; 5000];
        transfer(&cmd, &mut bytes, false, &mut guest).unwrap();
        assert_eq!(&m[0x1ff0..0x2000], &[0x7d; 16]);
        assert_eq!(&m[0x4000..0x5000], &[0x7d; PAGE]);
        assert_eq!(&m[0x6000..0x6378], &[0x7d; 888]);
    }

    #[test]
    fn msix_sends_one_message_per_burst() {
        let mem = Mem::new(0x10000);
        let mut guest = Guest(Arc::clone(&mem));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&sent);
        let msix = Arc::new(msix(Box::new(move |address, data| {
            log.lock().unwrap().push((address, data))
        })));
        let host: Arc<dyn HostMem> = Arc::<Mem>::clone(&mem);
        let mut nvme = Nvme::new(
            Arc::new(AtomicU64::new(0x1000)),
            disk(&[0x5a; 4096]),
            host,
            Box::new(|| panic!("INTx raised with MSI-X on")),
            Some(Arc::clone(&msix)),
        );
        let signal = nvme.signal();
        // Vector 0 masked until the guest programs it.
        nvme.write(MSIX_TABLE + 12, 1, 4);
        msix.set_control(crate::devices::msix::ENABLE);
        bring_up(&mut nvme, &mut guest, 16);
        assert!(sent.lock().unwrap().is_empty());
        assert_eq!(nvme.read(MSIX_PBA, 4), 1);
        nvme.write(MSIX_TABLE, 0x0b00_0040, 8);
        nvme.write(MSIX_TABLE + 8, 96, 4);
        nvme.write(MSIX_TABLE + 12, 0, 4);
        // Unmasking delivers the admin completions' message.
        assert_eq!(*sent.lock().unwrap(), [(0x0b00_0040, 96)]);
        assert_eq!(nvme.read(MSIX_PBA, 4), 0);
        assert_eq!(nvme.read(MSIX_TABLE + 8, 4), 96);
        sent.lock().unwrap().clear();
        let m = mem.bytes();
        for i in 0..3u16 {
            let at = 0x5000 + usize::from(i) * 64;
            m[at] = 2;
            m[at + 2..at + 4].copy_from_slice(&i.to_le_bytes());
            m[at + 4..at + 8].copy_from_slice(&1u32.to_le_bytes());
            m[at + 24..at + 32].copy_from_slice(&(0x6000u64 + u64::from(i) * 0x200).to_le_bytes());
        }
        nvme.write(0x1008, 3, 4);
        wait_for("three completions", || {
            (0..3).all(|i| mem.byte(0x400e + i * 16) & 1 == 1)
        });
        let first = sent.lock().unwrap().len();
        assert!((1..=3).contains(&first));
        // Taking one entry leaves two: one more message for them.
        nvme.write(0x100c, 1, 4);
        assert_eq!(sent.lock().unwrap().len(), first + 1);
        nvme.write(0x100c, 3, 4);
        assert_eq!(sent.lock().unwrap().len(), first + 1);
        assert!(!signal.take().0);
    }

    #[test]
    fn dataset_management_and_write_zeroes_reach_the_disk() {
        let mem = Mem::new(0x10000);
        let mut guest = Guest(Arc::clone(&mem));
        let mut nvme = controller(&[0x3c; 64 * 1024], &mem);
        bring_up(&mut nvme, &mut guest, 16);
        let m = mem.bytes();
        // Write Zeroes: LBAs 3..=9.
        m[0x5000] = 0x08;
        m[0x5004..0x5008].copy_from_slice(&1u32.to_le_bytes());
        m[0x5028..0x5030].copy_from_slice(&3u64.to_le_bytes());
        m[0x5030..0x5032].copy_from_slice(&6u16.to_le_bytes());
        // Dataset Management, deallocate, two ranges listed at 0x7000.
        m[0x5040] = 0x09;
        m[0x5042] = 1;
        m[0x5044..0x5048].copy_from_slice(&1u32.to_le_bytes());
        m[0x5058..0x5060].copy_from_slice(&0x7000u64.to_le_bytes());
        m[0x5068] = 1;
        m[0x506c] = 4;
        m[0x7004..0x7008].copy_from_slice(&16u32.to_le_bytes());
        m[0x7008..0x7010].copy_from_slice(&16u64.to_le_bytes());
        m[0x7014..0x7018].copy_from_slice(&8u32.to_le_bytes());
        m[0x7018..0x7020].copy_from_slice(&64u64.to_le_bytes());
        nvme.write(0x1008, 2, 4);
        wait_for("both completions", || {
            mem.byte(0x400e) & 1 == 1 && mem.byte(0x401e) & 1 == 1
        });
        assert_eq!(m[0x400e] >> 1 | m[0x400f] << 7, 0, "write zeroes status");
        assert_eq!(m[0x401e] >> 1 | m[0x401f] << 7, 0, "deallocate status");
        let mut data = vec![0u8; 512 * 11];
        nvme.shared.disk.read(0, &mut data).unwrap();
        assert_eq!(&data[..3 * 512], &[0x3c; 3 * 512][..]);
        assert_eq!(&data[3 * 512..10 * 512], &[0; 7 * 512][..]);
        assert_eq!(&data[10 * 512..], &[0x3c; 512][..]);
        // Out of range: LBA Out of Range.
        m[0x5080] = 0x08;
        m[0x5084..0x5088].copy_from_slice(&1u32.to_le_bytes());
        m[0x50a8..0x50b0].copy_from_slice(&127u64.to_le_bytes());
        m[0x50b0..0x50b2].copy_from_slice(&1u16.to_le_bytes());
        nvme.write(0x1008, 3, 4);
        wait_for("the failed completion", || mem.byte(0x402e) & 1 == 1);
        let status = u16::from_le_bytes([m[0x402e], m[0x402f]]) >> 1;
        assert_eq!(status, 0x80);
    }
}
