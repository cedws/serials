//! virtio-balloon (PCI 1af4:1045): the guest hands pages back to the host.
//!
//! The host sets a target (`num_pages`, in 4 KiB units). The guest's balloon
//! driver allocates that many pages, lists their frame numbers on the inflate
//! queue, and reports its count in `actual`. Listing a page promises the guest
//! will not touch it until it is listed on the deflate queue.
//!
//! What the host does with a ballooned page is the point. Guest RAM is a
//! shared-memory mapping, and Apple's 16 KiB host pages are four guest pages:
//! a host page is advised away (`MADV_FREE_REUSABLE`, which drops it from
//! the process's footprint at once and lets the kernel reclaim it under
//! pressure) only when all four of its guest pages are ballooned, and is
//! reclaimed for the process again (`MADV_FREE_REUSE`) the moment any of them
//! is deflated, or the driver resets. The device offers the statistics queue
//! too, so the host can see how much memory the guest has left to give.
//!
//! The registers follow the other virtio devices here: one 4 KiB BAR holding
//! the common configuration at 0, notifications at 0x100 (four bytes per
//! queue), the ISR at 0x200 and the device configuration at 0x300. Interrupts
//! are INTx only.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex};

use crate::platform::{GuestMem, HostMem, MmioDevice, RAM_BASE};

pub const BAR_SIZE: u64 = 0x1000;
/// The device-configuration region (`num_pages`, `actual`).
pub const CONFIG_OFFSET: u64 = 0x300;
/// Bytes of notification region: one four-byte slot for each of 3 queues,
/// rounded up.
pub const NOTIFY_LENGTH: u32 = 0x10;
/// The interrupt line (SPI), matching the _PRT entry for device 8 in dsdt.asl.
pub const IRQ: u32 = 73;

const QUEUE_SIZE: u16 = 256;
const QUEUES: usize = 3;
const INFLATE: usize = 0;
const DEFLATE: usize = 1;
const STATS: usize = 2;
const F_VERSION_1: u64 = 1 << 32;
const F_STATS_VQ: u64 = 1 << 1;
const F_DEFLATE_ON_OOM: u64 = 1 << 2;
const FEATURES: u64 = F_VERSION_1 | F_STATS_VQ | F_DEFLATE_ON_OOM;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;
const STATUS_FAILED: u8 = 0x80;
/// A guest page, the unit of every balloon frame number.
const PAGE: u64 = 4096;
/// Most frame numbers read from one buffer chain; Linux sends 256.
const MAX_PFNS_PER_CHAIN: u64 = 1 << 16;
/// RAM the balloon never takes, whatever the target says.
const MIN_GUEST_BYTES: u64 = 1 << 30;

// Statistics tags (virtio_balloon_stat).
const STAT_MEMFREE: u16 = 4;
const STAT_MEMTOT: u16 = 5;
const STAT_AVAIL: u16 = 6;

/// What the guest last reported on the statistics queue, in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GuestStats {
    pub free: Option<u64>,
    pub total: Option<u64>,
    pub available: Option<u64>,
    /// Statistics reports seen so far.
    pub reports: u64,
}

/// State shared between the device (on vCPU 0's thread) and whatever sets
/// its target and reads its progress.
pub struct Shared {
    /// Where the host wants the balloon, in 4 KiB pages.
    target: AtomicU64,
    /// Pages the guest has handed over, as tracked by the device.
    inflated: AtomicU64,
    /// Host pages currently advised away.
    released: AtomicU64,
    /// The driver's own count (`actual`).
    actual: AtomicU64,
    driver_ok: AtomicBool,
    stats_wanted: AtomicBool,
    guest: Mutex<GuestStats>,
    /// Guest RAM in 4 KiB pages.
    ram_pages: u64,
    host_page: u64,
}

impl Shared {
    pub fn new(ram_bytes: u64, host_page: u64) -> Self {
        Self {
            target: AtomicU64::new(0),
            inflated: AtomicU64::new(0),
            released: AtomicU64::new(0),
            actual: AtomicU64::new(0),
            driver_ok: AtomicBool::new(false),
            stats_wanted: AtomicBool::new(false),
            guest: Mutex::new(GuestStats::default()),
            ram_pages: ram_bytes / PAGE,
            host_page,
        }
    }

    /// The most pages the balloon may hold: the guest keeps `MIN_GUEST_BYTES`.
    pub fn max_target_pages(&self) -> u64 {
        self.ram_pages.saturating_sub(MIN_GUEST_BYTES / PAGE)
    }

    /// Sets the target in pages, clamped to `max_target_pages`; returns it.
    pub fn set_target_pages(&self, pages: u64) -> u64 {
        let pages = pages.min(self.max_target_pages());
        self.target.store(pages, Ordering::Release);
        pages
    }

    pub fn set_target_mib(&self, mib: u64) -> u64 {
        self.set_target_pages(mib.saturating_mul(1 << 20) / PAGE)
    }

    pub fn target_pages(&self) -> u64 {
        self.target.load(Ordering::Acquire)
    }

    pub fn inflated_pages(&self) -> u64 {
        self.inflated.load(Ordering::Acquire)
    }

    /// Bytes of host memory currently advised away.
    pub fn released_bytes(&self) -> u64 {
        self.released.load(Ordering::Acquire) * self.host_page
    }

    pub fn driver_actual_pages(&self) -> u64 {
        self.actual.load(Ordering::Acquire)
    }

    /// Whether a guest driver has finished initialising the device.
    pub fn driver_ready(&self) -> bool {
        self.driver_ok.load(Ordering::Acquire)
    }

    pub fn ram_pages(&self) -> u64 {
        self.ram_pages
    }

    /// Asks the guest for fresh statistics at the device's next poll.
    pub fn request_stats(&self) {
        self.stats_wanted.store(true, Ordering::Release);
    }

    pub fn guest_stats(&self) -> GuestStats {
        self.guest.lock().map(|g| *g).unwrap_or_default()
    }
}

/// How the host side of a page is given up and taken back, so the bookkeeping
/// can be tested without a mapping. `block` counts host pages from the start
/// of guest RAM.
pub trait HostReclaim {
    fn release(&self, block: usize);
    fn reuse(&self, block: usize);
}

/// Reclaims through `madvise` on the host mapping of guest RAM.
pub struct RamReclaim {
    mem: Arc<dyn HostMem>,
    host_page: usize,
}

impl RamReclaim {
    pub fn new(mem: Arc<dyn HostMem>, host_page: usize) -> Self {
        Self { mem, host_page }
    }

    fn advise(&self, block: usize, advice: libc::c_int) {
        let addr = RAM_BASE + (block * self.host_page) as u64;
        let Some(host) = self.mem.host(addr, self.host_page) else {
            return;
        };
        // SAFETY: `host` vouches for `host_page` bytes of the guest RAM
        // mapping at a host-page-aligned address. The advice only changes
        // how the kernel accounts and reclaims those pages; the mapping
        // stays valid and zero-fills if the kernel did take them.
        let status = unsafe { libc::madvise(host.cast(), self.host_page, advice) };
        if status != 0 {
            eprintln!(
                "balloon: madvise({advice}) block {block}: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

impl HostReclaim for RamReclaim {
    fn release(&self, block: usize) {
        self.advise(block, libc::MADV_FREE_REUSABLE);
    }

    fn reuse(&self, block: usize) {
        self.advise(block, libc::MADV_FREE_REUSE);
    }
}

/// The host's page size.
pub fn host_page_size() -> usize {
    // SAFETY: sysconf has no preconditions.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    usize::try_from(size)
        .ok()
        .filter(|s| *s >= 4096)
        .unwrap_or(16384)
}

/// Which guest pages are ballooned, and which host pages that frees whole.
pub struct Tracker<R> {
    reclaim: R,
    /// Guest pages in RAM.
    pages: u64,
    /// Guest pages in a host page.
    per_block: u8,
    /// One bit per guest page: ballooned.
    bits: Vec<u64>,
    /// Ballooned guest pages in each whole host page.
    counts: Vec<u8>,
    inflated: u64,
    released: u64,
    /// Frame numbers outside RAM, listed twice, or deflated without being
    /// inflated: a guest bug, counted rather than trusted.
    pub rejected: u64,
}

impl<R: HostReclaim> Tracker<R> {
    pub fn new(reclaim: R, ram_bytes: u64, host_page: usize) -> Self {
        let pages = ram_bytes / PAGE;
        let per_block = (host_page as u64 / PAGE).clamp(1, 255) as u8;
        Self {
            reclaim,
            pages,
            per_block,
            bits: vec![0; pages.div_ceil(64) as usize],
            counts: vec![0; (pages / u64::from(per_block)) as usize],
            inflated: 0,
            released: 0,
            rejected: 0,
        }
    }

    pub fn inflated(&self) -> u64 {
        self.inflated
    }

    pub fn released(&self) -> u64 {
        self.released
    }

    fn index(&self, pfn: u64) -> Option<u64> {
        pfn.checked_sub(RAM_BASE / PAGE).filter(|i| *i < self.pages)
    }

    /// The guest gives page `pfn` to the host. False if it is not RAM or is
    /// already ballooned.
    pub fn inflate(&mut self, pfn: u64) -> bool {
        let Some(index) = self.index(pfn) else {
            self.rejected += 1;
            return false;
        };
        let (word, bit) = ((index / 64) as usize, index % 64);
        if self.bits[word] >> bit & 1 != 0 {
            self.rejected += 1;
            return false;
        }
        self.bits[word] |= 1 << bit;
        self.inflated += 1;
        let block = (index / u64::from(self.per_block)) as usize;
        if let Some(count) = self.counts.get_mut(block) {
            *count += 1;
            if *count == self.per_block {
                self.released += 1;
                self.reclaim.release(block);
            }
        }
        true
    }

    /// The guest takes page `pfn` back. False if it was not ballooned.
    pub fn deflate(&mut self, pfn: u64) -> bool {
        let Some(index) = self.index(pfn) else {
            self.rejected += 1;
            return false;
        };
        let (word, bit) = ((index / 64) as usize, index % 64);
        if self.bits[word] >> bit & 1 == 0 {
            self.rejected += 1;
            return false;
        }
        self.bits[word] &= !(1 << bit);
        self.inflated -= 1;
        let block = (index / u64::from(self.per_block)) as usize;
        if let Some(count) = self.counts.get_mut(block) {
            if *count == self.per_block {
                // The guest may touch the page now: have the whole host page
                // counted and backed again.
                self.released -= 1;
                self.reclaim.reuse(block);
            }
            *count -= 1;
        }
        true
    }

    /// The driver is gone: every page is the guest's again.
    pub fn reset(&mut self) {
        for (block, count) in self.counts.iter_mut().enumerate() {
            if *count == self.per_block {
                self.reclaim.reuse(block);
            }
            *count = 0;
        }
        self.bits.fill(0);
        self.inflated = 0;
        self.released = 0;
    }
}

#[derive(Clone, Copy, Default)]
struct Queue {
    size: u16,
    enabled: bool,
    desc: u64,
    avail: u64,
    used: u64,
    last_avail: u16,
}

impl Queue {
    fn usable(&self) -> bool {
        self.enabled && self.size != 0
    }

    /// The head of the next available chain, if any.
    fn pop(&mut self, mem: &dyn GuestMem) -> Option<u16> {
        if !self.usable() {
            return None;
        }
        let available = read_u16(mem, self.avail + 2)?;
        if available == self.last_avail {
            return None;
        }
        fence(Ordering::Acquire);
        let slot = self.avail + 4 + u64::from(self.last_avail % self.size) * 2;
        let head = read_u16(mem, slot)?;
        self.last_avail = self.last_avail.wrapping_add(1);
        Some(head)
    }

    /// The device-readable buffers of the chain at `head` as (address,
    /// length). A broken chain yields what was valid before the break.
    fn chain(&self, mem: &dyn GuestMem, head: u16) -> Vec<(u64, u32)> {
        let mut buffers = Vec::new();
        let mut index = head;
        for _ in 0..self.size {
            if index >= self.size {
                break;
            }
            let at = self.desc + u64::from(index) * 16;
            let (Some(address), Some(length), Some(flags), Some(next)) = (
                read_u64(mem, at),
                read_u32(mem, at + 8),
                read_u16(mem, at + 12),
                read_u16(mem, at + 14),
            ) else {
                break;
            };
            // Neither VIRTIO_RING_F_INDIRECT_DESC nor device-writable buffers
            // belong on these queues.
            if flags & 6 == 0 {
                buffers.push((address, length));
            }
            if flags & 1 == 0 {
                break;
            }
            index = next;
        }
        buffers
    }

    fn complete(&mut self, mem: &mut dyn GuestMem, head: u16) -> bool {
        let Some(index) = read_u16(mem, self.used + 2) else {
            return false;
        };
        let element = self.used + 4 + u64::from(index % self.size) * 8;
        let mut used = [0u8; 8];
        used[0..4].copy_from_slice(&u32::from(head).to_le_bytes());
        if !mem.write_guest(element, &used) {
            return false;
        }
        fence(Ordering::Release);
        mem.write_guest(self.used + 2, &index.wrapping_add(1).to_le_bytes())
    }
}

pub struct VirtioBalloon<R> {
    base: Rc<Cell<u64>>,
    interrupt: Rc<Cell<bool>>,
    shared: Arc<Shared>,
    tracker: Tracker<R>,
    queues: [Queue; QUEUES],
    status: u8,
    isr: u8,
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    queue_select: u16,
    /// The target last shown to the guest in `num_pages`.
    config_target: u32,
    config_generation: u8,
    /// The `actual` register the driver writes.
    actual: u32,
    /// A statistics buffer the guest has handed over and the host holds
    /// until it wants fresh numbers.
    stats_head: Option<u16>,
}

impl<R: HostReclaim> VirtioBalloon<R> {
    pub fn new(
        base: Rc<Cell<u64>>,
        interrupt: Rc<Cell<bool>>,
        shared: Arc<Shared>,
        reclaim: R,
    ) -> Self {
        let tracker = Tracker::new(reclaim, shared.ram_pages * PAGE, shared.host_page as usize);
        Self {
            base,
            interrupt,
            shared,
            tracker,
            queues: [Queue::default(); QUEUES],
            status: 0,
            isr: 0,
            device_feature_select: 0,
            driver_feature_select: 0,
            driver_features: 0,
            queue_select: 0,
            config_target: 0,
            config_generation: 0,
            actual: 0,
            stats_head: None,
        }
    }

    fn queue(&self) -> Option<&Queue> {
        self.queues.get(self.queue_select as usize)
    }

    fn queue_mut(&mut self) -> Option<&mut Queue> {
        self.queues.get_mut(self.queue_select as usize)
    }

    fn raise(&mut self, bits: u8) {
        self.isr |= bits;
        self.interrupt.set(true);
    }

    fn reset(&mut self) {
        self.queues = [Queue::default(); QUEUES];
        self.driver_features = 0;
        self.isr = 0;
        self.actual = 0;
        self.stats_head = None;
        self.interrupt.set(false);
        self.tracker.reset();
        self.publish();
        self.shared.driver_ok.store(false, Ordering::Release);
        self.shared.actual.store(0, Ordering::Release);
    }

    fn publish(&self) {
        self.shared
            .inflated
            .store(self.tracker.inflated(), Ordering::Release);
        self.shared
            .released
            .store(self.tracker.released(), Ordering::Release);
    }

    fn common_read(&self, offset: u64, size: usize) -> u64 {
        let queue = self.queue();
        let value = match offset {
            0x00 => u64::from(self.device_feature_select),
            0x04 => match self.device_feature_select {
                0 => FEATURES & 0xffff_ffff,
                1 => FEATURES >> 32,
                _ => 0,
            },
            0x08 => u64::from(self.driver_feature_select),
            0x0c => {
                (self.driver_features >> (self.driver_feature_select.min(1) * 32)) & 0xffff_ffff
            }
            0x10 => 0xffff,
            0x12 => QUEUES as u64,
            0x14 => u64::from(self.status),
            0x15 => u64::from(self.config_generation),
            0x16 => u64::from(self.queue_select),
            0x18 => queue.map_or(0, |q| {
                u64::from(if q.size == 0 { QUEUE_SIZE } else { q.size })
            }),
            0x1a => 0xffff,
            0x1c => queue.map_or(0, |q| u64::from(q.enabled)),
            0x1e => u64::from(self.queue_select),
            0x20 => queue.map_or(0, |q| q.desc & 0xffff_ffff),
            0x24 => queue.map_or(0, |q| q.desc >> 32),
            0x28 => queue.map_or(0, |q| q.avail & 0xffff_ffff),
            0x2c => queue.map_or(0, |q| q.avail >> 32),
            0x30 => queue.map_or(0, |q| q.used & 0xffff_ffff),
            0x34 => queue.map_or(0, |q| q.used >> 32),
            _ => 0,
        };
        value & width_mask(size)
    }

    fn common_write(&mut self, offset: u64, value: u64, size: usize) {
        match offset {
            0x00 => self.device_feature_select = value as u32,
            0x08 => self.driver_feature_select = value as u32,
            0x0c => {
                let shift = self.driver_feature_select.min(1) * 32;
                let mask = 0xffff_ffffu64 << shift;
                self.driver_features =
                    (self.driver_features & !mask) | ((value & 0xffff_ffff) << shift);
            }
            0x14 => self.write_status(value as u8),
            0x16 => self.queue_select = value as u16,
            0x18 => {
                if let Some(queue) = self.queue_mut() {
                    queue.size = (value as u16).min(QUEUE_SIZE);
                }
            }
            0x1c => {
                if let Some(queue) = self.queue_mut() {
                    queue.enabled = value != 0 && queue.size != 0;
                }
            }
            0x20 | 0x28 | 0x30 => {
                if let Some(queue) = self.queue_mut() {
                    let field = match offset {
                        0x20 => &mut queue.desc,
                        0x28 => &mut queue.avail,
                        _ => &mut queue.used,
                    };
                    *field = if size >= 8 {
                        value
                    } else {
                        (*field & !0xffff_ffff) | (value & 0xffff_ffff)
                    };
                }
            }
            0x24 | 0x2c | 0x34 => {
                if let Some(queue) = self.queue_mut() {
                    let field = match offset {
                        0x24 => &mut queue.desc,
                        0x2c => &mut queue.avail,
                        _ => &mut queue.used,
                    };
                    *field = (*field & 0xffff_ffff) | ((value & 0xffff_ffff) << 32);
                }
            }
            _ => {}
        }
    }

    fn write_status(&mut self, value: u8) {
        self.status = value;
        if value == 0 {
            self.reset();
            return;
        }
        if value & STATUS_FEATURES_OK != 0
            && (self.driver_features & F_VERSION_1 == 0 || self.driver_features & !FEATURES != 0)
        {
            // FEATURES_OK is refused without VIRTIO_F_VERSION_1, or with a
            // feature the device did not offer.
            self.status |= STATUS_FAILED;
        }
        let ready = self.status & STATUS_DRIVER_OK != 0 && self.status & STATUS_FAILED == 0;
        self.shared.driver_ok.store(ready, Ordering::Release);
    }

    fn config_bytes(&self) -> [u8; 8] {
        let mut bytes = [0u8; 8];
        bytes[0..4].copy_from_slice(&self.config_target.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.actual.to_le_bytes());
        bytes
    }

    fn config_read(&self, offset: u64, size: usize) -> u64 {
        let bytes = self.config_bytes();
        let start = (offset - CONFIG_OFFSET) as usize;
        (0..size.min(8)).fold(0, |value, i| {
            value | u64::from(bytes.get(start + i).copied().unwrap_or(0)) << (i * 8)
        })
    }

    fn config_write(&mut self, offset: u64, value: u64, size: usize) {
        // Only `actual` (bytes 4..8) is writable.
        let start = (offset - CONFIG_OFFSET) as usize;
        let mut bytes = self.actual.to_le_bytes();
        for i in 0..size.min(8) {
            if let Some(byte) = (start + i).checked_sub(4).and_then(|j| bytes.get_mut(j)) {
                *byte = (value >> (i * 8)) as u8;
            }
        }
        self.actual = u32::from_le_bytes(bytes);
        self.shared
            .actual
            .store(u64::from(self.actual), Ordering::Release);
    }

    /// Consumes every buffer on the inflate or deflate queue.
    fn process_pages(&mut self, which: usize, mem: &mut dyn GuestMem) {
        let mut done = false;
        while let Some(head) = self.queues[which].pop(mem) {
            let chain = self.queues[which].chain(mem, head);
            let mut remaining = MAX_PFNS_PER_CHAIN;
            for (address, length) in chain {
                let count = (u64::from(length) / 4).min(remaining);
                remaining -= count;
                let mut bytes = vec![0u8; (count * 4) as usize];
                if !mem.read_guest(address, &mut bytes) {
                    self.tracker.rejected += 1;
                    continue;
                }
                for pfn in bytes.as_chunks::<4>().0 {
                    let pfn = u64::from(u32::from_le_bytes(*pfn));
                    if which == INFLATE {
                        self.tracker.inflate(pfn);
                    } else {
                        self.tracker.deflate(pfn);
                    }
                }
            }
            done |= self.queues[which].complete(mem, head);
        }
        if done {
            self.publish();
            self.raise(1);
        }
    }

    /// Takes the guest's latest statistics from the buffer on the stats
    /// queue, and holds the buffer until the host wants new ones.
    fn process_stats(&mut self, mem: &mut dyn GuestMem) {
        let Some(head) = self.queues[STATS].pop(mem) else {
            return;
        };
        let mut bytes = Vec::new();
        for (address, length) in self.queues[STATS].chain(mem, head) {
            let mut part = vec![0u8; length.min(4096) as usize];
            if mem.read_guest(address, &mut part) {
                bytes.extend(part);
            }
        }
        if let Ok(mut guest) = self.shared.guest.lock() {
            *guest = parse_stats(&bytes, guest.reports + 1);
        }
        self.stats_head = Some(head);
    }

    /// Returns the held statistics buffer, which makes the driver refresh
    /// the numbers and post it again.
    fn request_stats(&mut self, mem: &mut dyn GuestMem) {
        if let Some(head) = self.stats_head.take()
            && self.queues[STATS].complete(mem, head)
        {
            self.raise(1);
        }
    }

    fn sync_target(&mut self) {
        let target = self.shared.target_pages().min(u64::from(u32::MAX)) as u32;
        if target != self.config_target {
            self.config_target = target;
            self.config_generation = self.config_generation.wrapping_add(1);
            self.raise(2);
        }
    }

    fn notify(&mut self, queue: usize, mem: &mut dyn GuestMem) {
        match queue {
            INFLATE | DEFLATE => self.process_pages(queue, mem),
            STATS => self.process_stats(mem),
            _ => {}
        }
    }
}

impl<R: HostReclaim> MmioDevice for VirtioBalloon<R> {
    fn base(&self) -> u64 {
        self.base.get()
    }

    fn size(&self) -> u64 {
        if self.base.get() == 0 { 0 } else { BAR_SIZE }
    }

    fn read(&mut self, offset: u64, size: usize) -> u64 {
        let value = match offset {
            0x000..=0x0ff => self.common_read(offset, size),
            0x200 => {
                let value = self.isr;
                self.isr = 0;
                self.interrupt.set(false);
                u64::from(value)
            }
            0x300..=0x307 => self.config_read(offset, size),
            _ => 0,
        };
        value & width_mask(size)
    }

    fn write(&mut self, offset: u64, value: u64, size: usize) {
        match offset {
            0x000..=0x0ff => self.common_write(offset, value, size),
            0x200 => {
                self.isr &= !(value as u8);
                self.interrupt.set(self.isr != 0);
            }
            0x300..=0x307 => self.config_write(offset, value, size),
            _ => {}
        }
    }

    fn write_with_mem(&mut self, offset: u64, value: u64, size: usize, mem: &mut dyn GuestMem) {
        if (0x100..0x100 + NOTIFY_LENGTH as u64).contains(&offset) {
            self.notify(((offset - 0x100) / 4) as usize, mem);
        } else {
            self.write(offset, value, size);
        }
    }

    fn poll(&mut self, mem: &mut dyn GuestMem) {
        self.sync_target();
        for which in [INFLATE, DEFLATE] {
            self.process_pages(which, mem);
        }
        self.process_stats(mem);
        if self.shared.stats_wanted.swap(false, Ordering::AcqRel) {
            self.request_stats(mem);
        }
    }
}

/// Reads (tag: u16, value: u64) pairs, packed.
fn parse_stats(bytes: &[u8], reports: u64) -> GuestStats {
    let mut stats = GuestStats {
        reports,
        ..GuestStats::default()
    };
    for entry in bytes.as_chunks::<10>().0 {
        let tag = u16::from_le_bytes([entry[0], entry[1]]);
        let value = u64::from_le_bytes(entry[2..10].try_into().expect("eight bytes"));
        match tag {
            STAT_MEMFREE => stats.free = Some(value),
            STAT_MEMTOT => stats.total = Some(value),
            STAT_AVAIL => stats.available = Some(value),
            _ => {}
        }
    }
    stats
}

fn width_mask(size: usize) -> u64 {
    if size >= 8 {
        u64::MAX
    } else {
        (1u64 << (size * 8)) - 1
    }
}

fn read_u16(mem: &dyn GuestMem, address: u64) -> Option<u16> {
    let mut bytes = [0; 2];
    mem.read_guest(address, &mut bytes)
        .then(|| u16::from_le_bytes(bytes))
}

fn read_u32(mem: &dyn GuestMem, address: u64) -> Option<u32> {
    let mut bytes = [0; 4];
    mem.read_guest(address, &mut bytes)
        .then(|| u32::from_le_bytes(bytes))
}

fn read_u64(mem: &dyn GuestMem, address: u64) -> Option<u64> {
    let mut bytes = [0; 8];
    mem.read_guest(address, &mut bytes)
        .then(|| u64::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const MIB: u64 = 1 << 20;

    /// Records what the device asked the host to do with its pages.
    #[derive(Clone, Default)]
    struct Log(Rc<RefCell<Vec<(&'static str, usize)>>>);

    impl HostReclaim for Log {
        fn release(&self, block: usize) {
            self.0.borrow_mut().push(("release", block));
        }
        fn reuse(&self, block: usize) {
            self.0.borrow_mut().push(("reuse", block));
        }
    }

    const FIRST_PFN: u64 = RAM_BASE / PAGE;

    #[test]
    fn a_host_page_is_released_when_all_its_guest_pages_are_ballooned() {
        let log = Log::default();
        let mut tracker = Tracker::new(log.clone(), 4 * MIB, 16384);
        for pfn in FIRST_PFN..FIRST_PFN + 3 {
            assert!(tracker.inflate(pfn));
        }
        assert!(log.0.borrow().is_empty(), "three of four is not enough");
        assert!(tracker.inflate(FIRST_PFN + 3));
        assert_eq!(*log.0.borrow(), [("release", 0)]);
        assert_eq!((tracker.inflated(), tracker.released()), (4, 1));
    }

    #[test]
    fn deflating_any_page_of_a_released_host_page_reuses_it_once() {
        let log = Log::default();
        let mut tracker = Tracker::new(log.clone(), 4 * MIB, 16384);
        for pfn in FIRST_PFN + 4..FIRST_PFN + 8 {
            tracker.inflate(pfn);
        }
        assert!(tracker.deflate(FIRST_PFN + 5));
        assert!(tracker.deflate(FIRST_PFN + 6));
        assert_eq!(*log.0.borrow(), [("release", 1), ("reuse", 1)]);
        assert_eq!((tracker.inflated(), tracker.released()), (2, 0));
        // Inflating the pages again releases the host page again.
        tracker.inflate(FIRST_PFN + 5);
        tracker.inflate(FIRST_PFN + 6);
        assert_eq!(log.0.borrow().last(), Some(&("release", 1)));
    }

    #[test]
    fn bad_frame_numbers_are_rejected_without_changing_state() {
        let log = Log::default();
        let mut tracker = Tracker::new(log.clone(), 4 * MIB, 16384);
        assert!(!tracker.inflate(0), "below RAM");
        assert!(!tracker.inflate(FIRST_PFN + 1024), "past the end of RAM");
        assert!(!tracker.deflate(FIRST_PFN), "never inflated");
        assert!(tracker.inflate(FIRST_PFN));
        assert!(!tracker.inflate(FIRST_PFN), "already inflated");
        assert_eq!(tracker.inflated(), 1);
        assert_eq!(tracker.rejected, 4);
        assert!(log.0.borrow().is_empty());
    }

    #[test]
    fn a_trailing_partial_host_page_is_counted_but_never_released() {
        let log = Log::default();
        // 20 KiB: one whole 16 KiB host page and one guest page left over.
        let mut tracker = Tracker::new(log.clone(), 20 * 1024, 16384);
        assert!(tracker.inflate(FIRST_PFN + 4));
        assert_eq!(tracker.inflated(), 1);
        assert!(log.0.borrow().is_empty());
        assert!(tracker.deflate(FIRST_PFN + 4));
        assert!(log.0.borrow().is_empty());
    }

    #[test]
    fn reset_gives_released_pages_back() {
        let log = Log::default();
        let mut tracker = Tracker::new(log.clone(), 4 * MIB, 16384);
        for pfn in FIRST_PFN..FIRST_PFN + 8 {
            tracker.inflate(pfn);
        }
        tracker.inflate(FIRST_PFN + 8);
        log.0.borrow_mut().clear();
        tracker.reset();
        assert_eq!(*log.0.borrow(), [("reuse", 0), ("reuse", 1)]);
        assert_eq!((tracker.inflated(), tracker.released()), (0, 0));
        assert!(tracker.inflate(FIRST_PFN), "pages can be ballooned again");
    }

    /// Guest memory for queue tests: a flat buffer at `RAM_BASE`.
    struct Memory(Vec<u8>);

    impl Memory {
        fn at(&self, addr: u64) -> usize {
            (addr - RAM_BASE) as usize
        }
        fn put(&mut self, addr: u64, bytes: &[u8]) {
            let at = self.at(addr);
            self.0[at..at + bytes.len()].copy_from_slice(bytes);
        }
        fn get16(&self, addr: u64) -> u16 {
            let at = self.at(addr);
            u16::from_le_bytes([self.0[at], self.0[at + 1]])
        }
    }

    impl GuestMem for Memory {
        fn read_guest(&self, addr: u64, buf: &mut [u8]) -> bool {
            let Some(at) = addr.checked_sub(RAM_BASE).map(|a| a as usize) else {
                return false;
            };
            let Some(src) = self.0.get(at..at + buf.len()) else {
                return false;
            };
            buf.copy_from_slice(src);
            true
        }
        fn write_guest(&mut self, addr: u64, buf: &[u8]) -> bool {
            let Some(at) = addr.checked_sub(RAM_BASE).map(|a| a as usize) else {
                return false;
            };
            let Some(dst) = self.0.get_mut(at..at + buf.len()) else {
                return false;
            };
            dst.copy_from_slice(buf);
            true
        }
    }

    // Ring layout in the test memory, per queue: descriptors, avail, used.
    const RING_BASE: u64 = RAM_BASE + 0x10_0000;
    const BUFFERS: u64 = RAM_BASE + 0x18_0000;

    fn ring(queue: u64) -> (u64, u64, u64) {
        let base = RING_BASE + queue * 0x4000;
        (base, base + 0x1000, base + 0x2000)
    }

    struct Rig {
        device: VirtioBalloon<Log>,
        log: Log,
        shared: Arc<Shared>,
        memory: Memory,
        interrupt: Rc<Cell<bool>>,
        next_buffer: u64,
    }

    impl Rig {
        fn new() -> Self {
            let log = Log::default();
            let shared = Arc::new(Shared::new(4 * MIB * 1024, 16384));
            let interrupt = Rc::new(Cell::new(false));
            let device = VirtioBalloon::new(
                Rc::new(Cell::new(0x3f00_0000)),
                Rc::clone(&interrupt),
                Arc::clone(&shared),
                log.clone(),
            );
            let mut rig = Self {
                device,
                log,
                shared,
                memory: Memory(vec![0; 0x20_0000]),
                interrupt,
                next_buffer: BUFFERS,
            };
            rig.initialise(F_VERSION_1 | F_STATS_VQ);
            rig
        }

        fn write(&mut self, offset: u64, value: u64, size: usize) {
            self.device
                .write_with_mem(offset, value, size, &mut self.memory);
        }

        /// What a driver does: negotiate, set up the three queues, DRIVER_OK.
        fn initialise(&mut self, features: u64) {
            self.write(0x14, 0, 1);
            self.write(0x14, 3, 1);
            for select in 0..2u64 {
                self.write(0x08, select, 4);
                self.write(0x0c, (features >> (select * 32)) & 0xffff_ffff, 4);
            }
            self.write(0x14, 0xb, 1);
            for queue in 0..QUEUES as u64 {
                let (desc, avail, used) = ring(queue);
                self.write(0x16, queue, 2);
                self.write(0x18, 16, 2);
                self.write(0x20, desc, 8);
                self.write(0x28, avail, 8);
                self.write(0x30, used, 8);
                self.write(0x1c, 1, 2);
            }
            self.write(0x14, 0xf, 1);
        }

        /// Posts `bytes` as one device-readable buffer on `queue` and
        /// notifies the device.
        fn post(&mut self, queue: usize, index: u16, bytes: &[u8]) {
            let (desc, avail, _) = ring(queue as u64);
            let buffer = self.next_buffer;
            self.next_buffer += 0x1000;
            self.memory.put(buffer, bytes);
            let mut descriptor = [0u8; 16];
            descriptor[0..8].copy_from_slice(&buffer.to_le_bytes());
            descriptor[8..12].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
            self.memory.put(desc + u64::from(index) * 16, &descriptor);
            self.memory
                .put(avail + 4 + u64::from(index) * 2, &index.to_le_bytes());
            self.memory.put(avail + 2, &(index + 1).to_le_bytes());
            self.write(0x100 + queue as u64 * 4, queue as u64, 2);
        }

        fn used(&self, queue: usize) -> u16 {
            self.memory.get16(ring(queue as u64).2 + 2)
        }

        fn pfns(list: impl IntoIterator<Item = u64>) -> Vec<u8> {
            list.into_iter()
                .flat_map(|pfn| (pfn as u32).to_le_bytes())
                .collect()
        }
    }

    #[test]
    fn offers_version_1_and_the_balloon_features_and_refuses_unknown_ones() {
        let mut rig = Rig::new();
        rig.write(0x00, 0, 4);
        assert_eq!(rig.device.read(0x04, 4), FEATURES & 0xffff_ffff);
        rig.write(0x00, 1, 4);
        assert_eq!(rig.device.read(0x04, 4), 1);
        assert_eq!(rig.device.read(0x12, 2), 3);
        assert_ne!(rig.device.read(0x14, 1) & 4, 0, "DRIVER_OK stuck");
        assert!(rig.shared.driver_ready());

        // Without VERSION_1, FEATURES_OK is refused.
        rig.initialise(F_STATS_VQ);
        assert_ne!(rig.device.read(0x14, 1) & 0x80, 0);
        assert!(!rig.shared.driver_ready());
        // So is a feature the device never offered (free page hinting).
        rig.initialise(F_VERSION_1 | 1 << 3);
        assert_ne!(rig.device.read(0x14, 1) & 0x80, 0);
    }

    #[test]
    fn a_target_change_reaches_the_guest_as_a_config_interrupt() {
        let mut rig = Rig::new();
        assert_eq!(rig.device.read(CONFIG_OFFSET, 4), 0);
        let generation = rig.device.read(0x15, 1);
        rig.shared.set_target_mib(256);
        rig.device.poll(&mut rig.memory);
        assert!(rig.interrupt.get());
        assert_eq!(rig.device.read(CONFIG_OFFSET, 4), 256 * MIB / PAGE);
        assert_eq!(rig.device.read(0x15, 1), (generation + 1) & 0xff);
        assert_eq!(rig.device.read(0x200, 1), 2, "config-change bit only");
        assert!(!rig.interrupt.get(), "reading the ISR lowers the line");
        // No change, no interrupt.
        rig.device.poll(&mut rig.memory);
        assert!(!rig.interrupt.get());
    }

    #[test]
    fn config_survives_the_byte_wise_access_linux_and_windows_use() {
        // virtio-pci's config accessors move one byte per MMIO access.
        let mut rig = Rig::new();
        rig.shared.set_target_mib(1536);
        rig.device.poll(&mut rig.memory);
        let pages = 1536 * MIB / PAGE;
        let read: u64 = (0..4)
            .map(|i| rig.device.read(CONFIG_OFFSET + i, 1) << (i * 8))
            .sum();
        assert_eq!(read, pages);
        // `actual` written a byte at a time, as the driver reports progress.
        for i in 0..4u64 {
            rig.write(CONFIG_OFFSET + 4 + i, (pages >> (i * 8)) & 0xff, 1);
        }
        assert_eq!(rig.device.read(CONFIG_OFFSET + 4, 4), pages);
        assert_eq!(rig.shared.driver_actual_pages(), pages);
        // Two-byte accesses too, and a write across the read-only half.
        rig.write(CONFIG_OFFSET + 2, 0xffff, 2);
        assert_eq!(rig.device.read(CONFIG_OFFSET, 4), pages, "target unchanged");
    }

    #[test]
    fn the_target_leaves_the_guest_a_gigabyte() {
        let shared = Shared::new(4 * 1024 * MIB, 16384);
        assert_eq!(shared.set_target_mib(100_000), 3 * 1024 * MIB / PAGE);
        let small = Shared::new(512 * MIB, 16384);
        assert_eq!(small.set_target_mib(256), 0);
    }

    #[test]
    fn actual_is_writable_and_the_target_is_not() {
        let mut rig = Rig::new();
        rig.shared.set_target_mib(8);
        rig.device.poll(&mut rig.memory);
        rig.write(CONFIG_OFFSET, 0xdead, 4);
        assert_eq!(rig.device.read(CONFIG_OFFSET, 4), 8 * MIB / PAGE);
        rig.write(CONFIG_OFFSET + 4, 0x1234_5678, 4);
        assert_eq!(rig.device.read(CONFIG_OFFSET + 4, 4), 0x1234_5678);
        assert_eq!(rig.device.read(CONFIG_OFFSET + 5, 1), 0x56);
        assert_eq!(rig.shared.driver_actual_pages(), 0x1234_5678);
    }

    #[test]
    fn inflate_and_deflate_buffers_move_pages_and_complete() {
        let mut rig = Rig::new();
        // Pages 16..20 are one whole host page (block 4).
        rig.post(INFLATE, 0, &Rig::pfns((16..20).map(|i| FIRST_PFN + i)));
        assert_eq!(rig.used(INFLATE), 1, "buffer returned to the driver");
        assert_eq!(*rig.log.0.borrow(), [("release", 4)]);
        assert_eq!(rig.shared.inflated_pages(), 4);
        assert_eq!(rig.shared.released_bytes(), 16384);
        assert!(rig.interrupt.get());
        assert_eq!(rig.device.read(0x200, 1), 1);

        rig.post(DEFLATE, 0, &Rig::pfns([FIRST_PFN + 17]));
        assert_eq!(rig.used(DEFLATE), 1);
        assert_eq!(rig.log.0.borrow().last(), Some(&("reuse", 4)));
        assert_eq!(rig.shared.inflated_pages(), 3);
        assert_eq!(rig.shared.released_bytes(), 0);
    }

    #[test]
    fn a_driver_posting_garbage_wedges_nothing() {
        let mut rig = Rig::new();
        // Frame numbers outside RAM, and a length that is not a multiple of
        // four.
        rig.post(INFLATE, 0, &Rig::pfns([0, 1, u32::MAX as u64]));
        rig.post(INFLATE, 1, &[1, 2, 3]);
        assert_eq!(rig.used(INFLATE), 2);
        assert_eq!(rig.shared.inflated_pages(), 0);
        // A well-formed one still works.
        rig.post(INFLATE, 2, &Rig::pfns([FIRST_PFN]));
        assert_eq!(rig.shared.inflated_pages(), 1);
    }

    #[test]
    fn device_reset_gives_everything_back() {
        let mut rig = Rig::new();
        rig.post(INFLATE, 0, &Rig::pfns((0..4).map(|i| FIRST_PFN + i)));
        rig.write(CONFIG_OFFSET + 4, 4, 4);
        rig.write(0x14, 0, 1);
        assert_eq!(rig.log.0.borrow().last(), Some(&("reuse", 0)));
        assert_eq!(rig.shared.inflated_pages(), 0);
        assert_eq!(rig.shared.released_bytes(), 0);
        assert_eq!(rig.shared.driver_actual_pages(), 0);
        assert!(!rig.shared.driver_ready());
        assert_eq!(rig.device.read(0x20, 4), 0, "queues are cleared");
    }

    fn stats_buffer(entries: &[(u16, u64)]) -> Vec<u8> {
        entries
            .iter()
            .flat_map(|(tag, value)| {
                let mut entry = tag.to_le_bytes().to_vec();
                entry.extend(value.to_le_bytes());
                entry
            })
            .collect()
    }

    #[test]
    fn statistics_are_read_and_the_buffer_is_held_until_requested() {
        let mut rig = Rig::new();
        rig.post(
            STATS,
            0,
            &stats_buffer(&[
                (STAT_MEMFREE, 100 * MIB),
                (STAT_MEMTOT, 4096 * MIB),
                (STAT_AVAIL, 900 * MIB),
                (0, 7),
            ]),
        );
        let guest = rig.shared.guest_stats();
        assert_eq!(guest.free, Some(100 * MIB));
        assert_eq!(guest.total, Some(4096 * MIB));
        assert_eq!(guest.available, Some(900 * MIB));
        assert_eq!(guest.reports, 1);
        assert_eq!(rig.used(STATS), 0, "the host keeps the buffer");
        assert!(!rig.interrupt.get());

        rig.shared.request_stats();
        rig.device.poll(&mut rig.memory);
        assert_eq!(rig.used(STATS), 1, "returned: the driver must refresh");
        assert!(rig.interrupt.get());
        // Asking again before the driver reposts does nothing.
        rig.device.read(0x200, 1);
        rig.shared.request_stats();
        rig.device.poll(&mut rig.memory);
        assert_eq!(rig.used(STATS), 1);
        assert!(!rig.interrupt.get());
    }

    #[test]
    fn a_polled_device_finds_buffers_whose_notification_was_missed() {
        let mut rig = Rig::new();
        let (desc, avail, _) = ring(INFLATE as u64);
        let buffer = BUFFERS + 0x8000;
        rig.memory.put(buffer, &Rig::pfns([FIRST_PFN + 8]));
        let mut descriptor = [0u8; 16];
        descriptor[0..8].copy_from_slice(&buffer.to_le_bytes());
        descriptor[8..12].copy_from_slice(&4u32.to_le_bytes());
        rig.memory.put(desc, &descriptor);
        rig.memory.put(avail + 2, &1u16.to_le_bytes());
        rig.device.poll(&mut rig.memory);
        assert_eq!(rig.shared.inflated_pages(), 1);
    }

    #[test]
    fn the_device_hides_its_registers_until_the_bar_is_mapped() {
        let rig = Rig::new();
        rig.device.base.set(0);
        assert_eq!(rig.device.size(), 0);
        rig.device.base.set(0x3f00_0000);
        assert_eq!(rig.device.size(), BAR_SIZE);
    }

    /// A HostMem over a real shared-memory mapping.
    struct Mapping(crate::shm::SharedMem);

    // SAFETY: the mapping is only advised and touched by one test thread.
    unsafe impl Send for Mapping {}
    unsafe impl Sync for Mapping {}

    impl HostMem for Mapping {
        fn host(&self, addr: u64, len: usize) -> Option<*mut u8> {
            let offset = addr.checked_sub(RAM_BASE)? as usize;
            (offset.checked_add(len)? <= self.0.len()).then(|| self.0.host().wrapping_add(offset))
        }
    }

    fn footprint() -> u64 {
        // SAFETY: the buffer is a rusage_info_v4, the flavour asked for.
        unsafe {
            let mut info: libc::rusage_info_v4 = std::mem::zeroed();
            libc::proc_pid_rusage(
                libc::getpid(),
                libc::RUSAGE_INFO_V4,
                (&mut info as *mut libc::rusage_info_v4).cast(),
            );
            info.ri_phys_footprint
        }
    }

    #[test]
    fn ballooned_pages_leave_the_process_footprint_and_come_back() {
        let len = 256 * MIB as usize;
        let host_page = host_page_size();
        let memory = crate::shm::SharedMem::new(len).expect("shared memory");
        // SAFETY: the mapping is `len` bytes, ours, and writable.
        unsafe { std::ptr::write_bytes(memory.host(), 0xa5, len) };
        let mapping = Arc::new(Mapping(memory));
        let mut tracker = Tracker::new(
            RamReclaim::new(mapping.clone(), host_page),
            len as u64,
            host_page,
        );
        let before = footprint();

        let half = (len as u64 / 2) / PAGE;
        for pfn in FIRST_PFN..FIRST_PFN + half {
            assert!(tracker.inflate(pfn));
        }
        let ballooned = footprint();
        assert!(
            before.saturating_sub(ballooned) >= 100 * MIB,
            "128 MiB ballooned should drop the footprint: {before} -> {ballooned}"
        );

        for pfn in FIRST_PFN..FIRST_PFN + half {
            assert!(tracker.deflate(pfn));
        }
        let restored = footprint();
        assert!(
            restored.saturating_sub(ballooned) >= 100 * MIB,
            "deflating should count the pages again: {ballooned} -> {restored}"
        );
        // The guest can use its pages again.
        // SAFETY: inside the mapping.
        unsafe { mapping.0.host().write(0x42) };
        assert_eq!(unsafe { mapping.0.host().read() }, 0x42);
    }
}
