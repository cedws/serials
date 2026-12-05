//! virtio-net (modern, virtio 1.x over PCI) backed by the userspace NAT in
//! `net::slirp`. The NAT runs on its own thread because its TCP connects and
//! DNS lookups block; frames cross to it over channels. The device state is
//! behind one lock: any vCPU serves its registers and transmits, and the NAT
//! thread moves received frames into guest RAM and sends the MSI-X message
//! itself, so receiving costs no VM exit.
//!
//! Queues: 0 = receive, 1 = transmit. Only `VIRTIO_F_VERSION_1`, `MAC` and
//! `STATUS` are offered, so there are no offloads, no control queue, no
//! multi-queue and no mergeable buffers: every frame is complete and every
//! packet carries the fixed 12-byte `virtio_net_hdr_v1`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::devices::msix::Msix;
use crate::net::slirp::{Slirp, SlirpConfig};
use crate::platform::{GuestMem, HostAccess, HostMem, MmioDevice, SharedMmio};

pub const BAR_SIZE: u64 = 0x1000;
const QUEUE_SIZE: u16 = 256;
const VERSION_1: u64 = 1 << 32;
const NET_F_MAC: u64 = 1 << 5;
const NET_F_STATUS: u64 = 1 << 16;
const FEATURES: u64 = VERSION_1 | NET_F_MAC | NET_F_STATUS;
const NET_HEADER: usize = 12;
const LINK_UP: u16 = 1;
/// Frames waiting for a receive buffer; older frames are dropped beyond this.
const MAX_PENDING_RX: usize = 2048;
const RX: usize = 0;
const TX: usize = 1;
const DESC_NEXT: u16 = 1;
const DESC_WRITE: u16 = 2;
const NO_VECTOR: u16 = 0xffff;
/// MSI-X: a vector each for configuration changes, receive and transmit;
/// table and pending bits in the BAR's upper half.
pub const VECTORS: usize = 3;
pub const MSIX_TABLE: u64 = 0x800;
pub const MSIX_PBA: u64 = 0xc00;

/// The NIC's MSI-X capability, sending with `send(address, data)`.
pub fn msix(send: Box<dyn Fn(u64, u32) + Send + Sync>) -> Msix {
    Msix::new(VECTORS, MSIX_TABLE, MSIX_PBA, send)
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

struct Descriptor {
    address: u64,
    length: u32,
    flags: u16,
}

/// The device's register and queue state, behind `Shared`'s lock.
struct NetState {
    to_net: Sender<Vec<u8>>,
    from_net: Receiver<Vec<u8>>,
    mac: [u8; 6],
    pending_rx: VecDeque<Vec<u8>>,
    queues: [Queue; 2],
    status: u8,
    isr: u8,
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    queue_select: u16,
    /// Whether MSI-X vectors can be assigned (the function has MSI-X).
    msix: bool,
    config_vector: u16,
    queue_vectors: [u16; 2],
    /// Queues that completed buffers since the last interrupt decision.
    used: [bool; 2],
}

impl NetState {
    fn with_channels(
        mac: [u8; 6],
        to_net: Sender<Vec<u8>>,
        from_net: Receiver<Vec<u8>>,
        msix: bool,
    ) -> Self {
        Self {
            to_net,
            from_net,
            mac,
            pending_rx: VecDeque::new(),
            queues: [Queue::default(); 2],
            status: 0,
            isr: 0,
            device_feature_select: 0,
            driver_feature_select: 0,
            driver_features: 0,
            queue_select: 0,
            msix,
            config_vector: NO_VECTOR,
            queue_vectors: [NO_VECTOR; 2],
            used: [false; 2],
        }
    }

    fn queue(&self) -> Option<&Queue> {
        self.queues.get(self.queue_select as usize)
    }

    fn queue_mut(&mut self) -> Option<&mut Queue> {
        self.queues.get_mut(self.queue_select as usize)
    }

    fn config_read(&self, offset: u64) -> u64 {
        let mut config = [0u8; 8];
        config[..6].copy_from_slice(&self.mac);
        config[6..8].copy_from_slice(&LINK_UP.to_le_bytes());
        config
            .get((offset - 0x300) as usize)
            .copied()
            .map_or(0, u64::from)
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
            0x10 => u64::from(self.config_vector),
            0x12 => 2,
            0x14 => u64::from(self.status),
            0x15 => 0,
            0x16 => u64::from(self.queue_select),
            0x18 => queue.map_or(0, |q| {
                u64::from(if q.size == 0 { QUEUE_SIZE } else { q.size })
            }),
            0x1a => u64::from(
                self.queue_vectors
                    .get(self.queue_select as usize)
                    .copied()
                    .unwrap_or(NO_VECTOR),
            ),
            0x1c => queue.map_or(0, |q| u64::from(q.enabled)),
            0x1e => u64::from(self.queue_select),
            0x20 => queue.map_or(0, |q| q.desc as u32 as u64),
            0x24 => queue.map_or(0, |q| q.desc >> 32),
            0x28 => queue.map_or(0, |q| q.avail as u32 as u64),
            0x2c => queue.map_or(0, |q| q.avail >> 32),
            0x30 => queue.map_or(0, |q| q.used as u32 as u64),
            0x34 => queue.map_or(0, |q| q.used >> 32),
            _ => 0,
        };
        value & width_mask(size)
    }

    fn common_write(&mut self, offset: u64, value: u64) {
        match offset {
            0x00 => self.device_feature_select = value as u32,
            0x08 => self.driver_feature_select = value as u32,
            0x0c => {
                let shift = self.driver_feature_select.min(1) * 32;
                let mask = 0xffff_ffffu64 << shift;
                self.driver_features =
                    (self.driver_features & !mask) | ((value & 0xffff_ffff) << shift);
            }
            0x14 => {
                if trace() {
                    eprintln!("virtio-net: status <- {value:#x}");
                }
                self.status = value as u8;
                if self.status == 0 {
                    self.queues = [Queue::default(); 2];
                    self.driver_features = 0;
                    self.isr = 0;
                    self.pending_rx.clear();
                    self.config_vector = NO_VECTOR;
                    self.queue_vectors = [NO_VECTOR; 2];
                } else if self.status & 8 != 0 && self.driver_features & VERSION_1 == 0 {
                    // FEATURES_OK is refused without VIRTIO_F_VERSION_1.
                    self.status |= 0x80;
                }
            }
            0x10 if self.msix => {
                if trace() {
                    eprintln!("virtio-net: config vector {value}");
                }
                self.config_vector = value as u16;
            }
            0x16 => self.queue_select = value as u16,
            0x1a if self.msix => {
                if trace() {
                    eprintln!("virtio-net: queue {} vector {value}", self.queue_select);
                }
                if let Some(vector) = self.queue_vectors.get_mut(self.queue_select as usize) {
                    *vector = value as u16;
                }
            }
            0x18 => {
                if let Some(queue) = self.queue_mut() {
                    queue.size = (value as u16).min(QUEUE_SIZE);
                }
            }
            0x1c => {
                let selected = self.queue_select;
                if let Some(queue) = self.queue_mut() {
                    queue.enabled = value != 0 && queue.size != 0;
                    if trace() {
                        eprintln!(
                            "virtio-net: queue {selected} enable={} size={}",
                            queue.enabled, queue.size
                        );
                    }
                }
            }
            0x20 => {
                if let Some(queue) = self.queue_mut() {
                    queue.desc = (queue.desc & !0xffff_ffff) | value as u32 as u64;
                }
            }
            0x24 => {
                if let Some(queue) = self.queue_mut() {
                    queue.desc = (queue.desc & 0xffff_ffff) | (value << 32);
                }
            }
            0x28 => {
                if let Some(queue) = self.queue_mut() {
                    queue.avail = (queue.avail & !0xffff_ffff) | value as u32 as u64;
                }
            }
            0x2c => {
                if let Some(queue) = self.queue_mut() {
                    queue.avail = (queue.avail & 0xffff_ffff) | (value << 32);
                }
            }
            0x30 => {
                if let Some(queue) = self.queue_mut() {
                    queue.used = (queue.used & !0xffff_ffff) | value as u32 as u64;
                }
            }
            0x34 => {
                if let Some(queue) = self.queue_mut() {
                    queue.used = (queue.used & 0xffff_ffff) | (value << 32);
                }
            }
            _ => {}
        }
    }

    fn raise(&mut self, queue: usize) {
        self.isr |= 1;
        self.used[queue] = true;
    }

    /// Takes every buffer the guest posted on the transmit queue, hands the
    /// frames to the NAT and completes the buffers.
    fn process_tx(&mut self, mem: &mut dyn GuestMem) {
        let queue = self.queues[TX];
        if !queue.enabled || queue.size == 0 {
            return;
        }
        let Some(available) = read_u16(mem, queue.avail + 2) else {
            return;
        };
        // The driver fills ring entries and descriptors before it publishes
        // the index: read them only after it (this runs on any thread, not
        // just right after the driver's own exit).
        std::sync::atomic::fence(Ordering::Acquire);
        let mut last_avail = queue.last_avail;
        let mut completed = false;
        while last_avail != available {
            let slot = queue.avail + 4 + u64::from(last_avail % queue.size) * 2;
            let Some(head) = read_u16(mem, slot) else {
                break;
            };
            let Some(chain) = read_chain(mem, &queue, head) else {
                break;
            };
            let mut frame = Vec::new();
            for descriptor in chain.iter().filter(|d| d.flags & DESC_WRITE == 0) {
                if frame.len() + descriptor.length as usize > 65536 {
                    break;
                }
                let mut data = vec![0u8; descriptor.length as usize];
                if mem.read_guest(descriptor.address, &mut data) {
                    frame.extend_from_slice(&data);
                }
            }
            if frame.len() > NET_HEADER {
                if trace() {
                    eprintln!("virtio-net: tx {} bytes", frame.len() - NET_HEADER);
                }
                let _ = self.to_net.send(frame[NET_HEADER..].to_vec());
            }
            if !push_used(mem, &queue, head, 0) {
                break;
            }
            last_avail = last_avail.wrapping_add(1);
            completed = true;
        }
        self.queues[TX].last_avail = last_avail;
        if completed {
            self.raise(TX);
        }
    }

    /// Moves queued frames into the receive buffers the guest posted.
    fn process_rx(&mut self, mem: &mut dyn GuestMem) {
        let queue = self.queues[RX];
        if !queue.enabled || queue.size == 0 {
            return;
        }
        let Some(available) = read_u16(mem, queue.avail + 2) else {
            return;
        };
        // The driver fills ring entries and descriptors before it publishes
        // the index: read them only after it (this runs on any thread, not
        // just right after the driver's own exit).
        std::sync::atomic::fence(Ordering::Acquire);
        let mut last_avail = queue.last_avail;
        let mut delivered = false;
        while last_avail != available {
            let Some(frame) = self.pending_rx.front() else {
                break;
            };
            let slot = queue.avail + 4 + u64::from(last_avail % queue.size) * 2;
            let Some(head) = read_u16(mem, slot) else {
                break;
            };
            let Some(chain) = read_chain(mem, &queue, head) else {
                break;
            };
            let capacity: u64 = chain
                .iter()
                .filter(|d| d.flags & DESC_WRITE != 0)
                .map(|d| u64::from(d.length))
                .sum();
            let total = NET_HEADER + frame.len();
            if capacity < total as u64 {
                // Too big for this buffer, and every later one is the same
                // size: drop the frame rather than wedge the queue.
                if trace() {
                    eprintln!("virtio-net: dropped {total} byte frame, buffer holds {capacity}");
                }
                self.pending_rx.pop_front();
                continue;
            }
            let mut data = vec![0u8; NET_HEADER];
            data[10] = 1; // num_buffers
            data.extend_from_slice(frame);
            let mut written = 0usize;
            let mut ok = true;
            for descriptor in chain.iter().filter(|d| d.flags & DESC_WRITE != 0) {
                if written == data.len() {
                    break;
                }
                let take = (descriptor.length as usize).min(data.len() - written);
                if !mem.write_guest(descriptor.address, &data[written..written + take]) {
                    ok = false;
                    break;
                }
                written += take;
            }
            if !ok || !push_used(mem, &queue, head, total as u32) {
                break;
            }
            self.pending_rx.pop_front();
            last_avail = last_avail.wrapping_add(1);
            delivered = true;
        }
        self.queues[RX].last_avail = last_avail;
        if delivered {
            if trace() {
                eprintln!("virtio-net: rx delivered");
            }
            self.raise(RX);
        }
    }

    fn collect_from_net(&mut self) {
        while let Ok(frame) = self.from_net.try_recv() {
            if self.pending_rx.len() >= MAX_PENDING_RX {
                if trace() {
                    eprintln!("virtio-net: receive queue full, dropping oldest");
                }
                self.pending_rx.pop_front();
            }
            self.pending_rx.push_back(frame);
        }
    }
}

impl NetState {
    fn read(&mut self, offset: u64, size: usize) -> u64 {
        let value = match offset {
            0x000..=0x0ff => self.common_read(offset, size),
            0x200 => {
                let value = self.isr;
                self.isr = 0;
                u64::from(value)
            }
            0x300..=0x307 => self.config_read(offset),
            _ => 0,
        };
        value & width_mask(size)
    }

    fn write(&mut self, offset: u64, value: u64, mem: &mut dyn GuestMem) {
        if (0x100..0x108).contains(&offset) {
            match ((offset - 0x100) / 4) as usize {
                RX => {
                    self.collect_from_net();
                    self.process_rx(mem);
                }
                TX => self.process_tx(mem),
                _ => {}
            }
        } else if offset < 0x100 {
            self.common_write(offset, value);
        } else if offset == 0x200 {
            self.isr &= !(value as u8);
        }
    }

    fn poll(&mut self, mem: &mut dyn GuestMem) {
        self.collect_from_net();
        self.process_rx(mem);
    }
}

/// How often vCPU 0 drains frames the NAT thread queued; compared against
/// frames per second it shows the delivery latency.
static POLLS: AtomicU64 = AtomicU64::new(0);

/// The device as every thread sees it: vCPUs access its registers, the
/// NAT thread delivers received frames, and interrupts go out from
/// whichever of them completed buffers.
struct Shared {
    base: Arc<AtomicU64>,
    state: Mutex<NetState>,
    mem: Arc<dyn HostMem>,
    /// The INTx line's level, mirrored into the SPI by vCPU 0.
    level: Arc<AtomicBool>,
    /// Wakes vCPU 0 to raise the INTx line.
    wake: Box<dyn Fn() + Send + Sync>,
    msix: Option<Arc<Msix>>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, NetState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn update_level(&self, state: &NetState) {
        let msix = self.msix.as_ref().is_some_and(|m| m.enabled());
        self.level.store(state.isr != 0 && !msix, Ordering::SeqCst);
    }

    /// Interrupts for buffers completed while `state` was held: one MSI-X
    /// message per queue, or the INTx line, which vCPU 0 raises. The
    /// driver's NO_INTERRUPT hint is ignored, as it always was (it is only
    /// a hint; a spurious interrupt costs the guest nothing).
    fn signal(&self, state: &mut NetState) {
        let used = std::mem::take(&mut state.used);
        if let Some(msix) = self.msix.as_ref().filter(|m| m.enabled()) {
            for queue in [RX, TX] {
                if used[queue] {
                    msix.notify(usize::from(state.queue_vectors[queue]));
                    if trace() {
                        eprintln!(
                            "virtio-net: q{queue} used, vector {}",
                            state.queue_vectors[queue]
                        );
                    }
                }
            }
            self.update_level(state);
            return;
        }
        self.update_level(state);
        if used.iter().any(|u| *u) {
            (self.wake)();
        }
    }

    /// Moves frames from the NAT into the guest's receive buffers.
    fn poll(&self) {
        POLLS.fetch_add(1, Ordering::Relaxed);
        let mut state = self.lock();
        state.poll(&mut HostAccess(&*self.mem));

        self.signal(&mut state);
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
        let mut state = self.lock();
        let value = state.read(offset, size);
        self.update_level(&state);
        value
    }

    fn write(&self, offset: u64, value: u64, size: usize) {
        if self
            .msix
            .as_ref()
            .is_some_and(|m| m.write(offset, value, size))
        {
            return;
        }
        let mut state = self.lock();
        state.write(offset, value, &mut HostAccess(&*self.mem));
        self.signal(&mut state);
    }
}

pub struct VirtioNet {
    shared: Arc<Shared>,
}

impl VirtioNet {
    /// A NIC wired to a NAT running on its own thread, which delivers
    /// received frames into guest RAM itself. `wake` gets vCPU 0 to raise
    /// the INTx line; `msix`, when given, is used instead once the guest
    /// enables it.
    pub fn new(
        base: Arc<AtomicU64>,
        mem: Arc<dyn HostMem>,
        wake: Box<dyn Fn() + Send + Sync>,
        msix: Option<Arc<Msix>>,
    ) -> Self {
        let config = SlirpConfig::default();
        let (to_net, net_input) = mpsc::channel::<Vec<u8>>();
        let (net_output, from_net) = mpsc::channel::<Vec<u8>>();
        let state = NetState::with_channels(config.guest_mac, to_net, from_net, msix.is_some());
        let shared = Arc::new(Shared {
            base,
            state: Mutex::new(state),
            mem,
            level: Arc::new(AtomicBool::new(false)),
            wake,
            msix,
        });
        let nat = Arc::downgrade(&shared);
        std::thread::Builder::new()
            .name("slirp".into())
            .spawn(move || {
                run_nat(
                    Slirp::new(config),
                    net_input,
                    net_output,
                    Box::new(move || {
                        if let Some(shared) = nat.upgrade() {
                            shared.poll();
                        }
                    }),
                )
            })
            .expect("start the network thread");
        Self { shared }
    }

    /// The INTx line's level (false while MSI-X is in use).
    pub fn level(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shared.level)
    }

    /// The registers, for vCPU threads that serve them without the bus.
    pub fn registers(&self) -> Arc<dyn SharedMmio> {
        Arc::<Shared>::clone(&self.shared)
    }
}

impl MmioDevice for VirtioNet {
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
        SharedMmio::write(&*self.shared, offset, value, size);
    }

    fn poll(&mut self, _mem: &mut dyn GuestMem) {
        self.shared.poll();
    }
}

fn run_nat(
    mut slirp: Slirp,
    input: Receiver<Vec<u8>>,
    output: Sender<Vec<u8>>,
    wake: Box<dyn Fn() + Send>,
) {
    let stats = trace_stats();
    let (mut in_frames, mut in_bytes) = (0u64, 0u64);
    let (mut out_frames, mut out_bytes) = (0u64, 0u64);
    let mut since = std::time::Instant::now();
    loop {
        // The timeout is the worst-case delay before an arriving host
        // socket is noticed, so it also sets the round-trip floor: every
        // TCP exchange costs one poll interval. 5 ms held downloads to
        // ~220 MB/s and ping to ~6 ms; 1 ms gives ~350 MB/s and ~1 ms.
        // With no open connection there is nothing to poll, so the thread
        // goes back to a slow tick and idle costs nothing.
        let timeout = if slirp.active_flows() == 0 {
            Duration::from_millis(10)
        } else {
            Duration::from_millis(1)
        };
        let mut frames = match input.recv_timeout(timeout) {
            Ok(frame) => {
                in_frames += 1;
                in_bytes += frame.len() as u64;
                slirp.handle_frame(&frame)
            }
            Err(RecvTimeoutError::Timeout) => Vec::new(),
            Err(RecvTimeoutError::Disconnected) => return,
        };
        frames.extend(slirp.poll());
        out_frames += frames.len() as u64;
        out_bytes += frames.iter().map(|f| f.len() as u64).sum::<u64>();
        if stats && since.elapsed() >= Duration::from_secs(1) {
            let polls = POLLS.swap(0, Ordering::Relaxed);
            eprintln!(
                "net/s: guest->host {in_frames} frames {in_bytes} B (avg {}), host->guest \
                 {out_frames} frames {out_bytes} B (avg {}), flows {}, polls {polls}",
                in_bytes.checked_div(in_frames).unwrap_or(0),
                out_bytes.checked_div(out_frames).unwrap_or(0),
                slirp.active_flows()
            );
            (in_frames, in_bytes, out_frames, out_bytes) = (0, 0, 0, 0);
            since = std::time::Instant::now();
        }
        if frames.is_empty() {
            continue;
        }
        for frame in frames {
            if output.send(frame).is_err() {
                return;
            }
        }
        wake();
    }
}

fn trace_stats() -> bool {
    crate::env_flag!("SERIALS_TRACE_NET_STATS")
}

/// Follows a descriptor chain, giving up on loops and bad addresses.
fn read_chain(mem: &dyn GuestMem, queue: &Queue, head: u16) -> Option<Vec<Descriptor>> {
    let mut chain = Vec::new();
    let mut index = head;
    for _ in 0..queue.size {
        if index >= queue.size {
            return None;
        }
        let at = queue.desc + u64::from(index) * 16;
        let address = read_u64(mem, at)?;
        let length = read_u32(mem, at + 8)?;
        let flags = read_u16(mem, at + 12)?;
        let next = read_u16(mem, at + 14)?;
        chain.push(Descriptor {
            address,
            length,
            flags,
        });
        if flags & DESC_NEXT == 0 {
            return Some(chain);
        }
        index = next;
    }
    None
}

fn push_used(mem: &mut dyn GuestMem, queue: &Queue, head: u16, length: u32) -> bool {
    let Some(used_index) = read_u16(mem, queue.used + 2) else {
        return false;
    };
    let element = queue.used + 4 + u64::from(used_index % queue.size) * 8;
    let mut used = [0u8; 8];
    used[0..4].copy_from_slice(&u32::from(head).to_le_bytes());
    used[4..8].copy_from_slice(&length.to_le_bytes());
    if !mem.write_guest(element, &used) {
        return false;
    }
    // The element (and the buffer's data) before the index the driver polls.
    std::sync::atomic::fence(Ordering::Release);
    mem.write_guest(queue.used + 2, &used_index.wrapping_add(1).to_le_bytes())
}

fn trace() -> bool {
    crate::env_flag!("SERIALS_TRACE_NET")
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

    struct Ram(Vec<u8>);

    impl GuestMem for Ram {
        fn read_guest(&self, addr: u64, buf: &mut [u8]) -> bool {
            let start = addr as usize;
            match self.0.get(start..start + buf.len()) {
                Some(src) => {
                    buf.copy_from_slice(src);
                    true
                }
                None => false,
            }
        }

        fn write_guest(&mut self, addr: u64, buf: &[u8]) -> bool {
            let start = addr as usize;
            match self.0.get_mut(start..start + buf.len()) {
                Some(dst) => {
                    dst.copy_from_slice(buf);
                    true
                }
                None => false,
            }
        }
    }

    const DESC: usize = 0x1000;
    const AVAIL: usize = 0x2000;
    const USED: usize = 0x3000;

    struct Harness {
        nic: NetState,
        ram: Ram,
        guest_to_net: Receiver<Vec<u8>>,
        net_to_guest: Sender<Vec<u8>>,
    }

    fn harness() -> Harness {
        let (to_net, guest_to_net) = mpsc::channel();
        let (net_to_guest, from_net) = mpsc::channel();
        let nic = NetState::with_channels([2, 0, 0, 0, 0, 1], to_net, from_net, false);
        Harness {
            nic,
            ram: Ram(vec![0; 0x20000]),
            guest_to_net,
            net_to_guest,
        }
    }

    fn set_queue(h: &mut Harness, index: usize) {
        h.nic.queues[index] = Queue {
            size: 8,
            enabled: true,
            desc: DESC as u64,
            avail: AVAIL as u64,
            used: USED as u64,
            last_avail: 0,
        };
    }

    fn put_descriptor(
        h: &mut Harness,
        index: usize,
        address: u64,
        length: u32,
        flags: u16,
        next: u16,
    ) {
        let at = DESC + index * 16;
        h.ram.0[at..at + 8].copy_from_slice(&address.to_le_bytes());
        h.ram.0[at + 8..at + 12].copy_from_slice(&length.to_le_bytes());
        h.ram.0[at + 12..at + 14].copy_from_slice(&flags.to_le_bytes());
        h.ram.0[at + 14..at + 16].copy_from_slice(&next.to_le_bytes());
    }

    fn post(h: &mut Harness, slot: usize, head: u16) {
        h.ram.0[AVAIL + 4 + slot * 2..AVAIL + 6 + slot * 2].copy_from_slice(&head.to_le_bytes());
        h.ram.0[AVAIL + 2..AVAIL + 4].copy_from_slice(&((slot + 1) as u16).to_le_bytes());
    }

    #[test]
    fn offers_version_1_mac_and_status_and_refuses_features_ok_without_it() {
        let mut h = harness();
        h.nic.common_write(0x00, 0);
        assert_eq!(h.nic.common_read(0x04, 4), (FEATURES & 0xffff_ffff));
        h.nic.common_write(0x00, 1);
        assert_eq!(h.nic.common_read(0x04, 4), 1);
        h.nic.common_write(0x14, 0x0b);
        assert_ne!(h.nic.common_read(0x14, 1) & 0x80, 0);
        h.nic.common_write(0x14, 0);
        h.nic.common_write(0x08, 1);
        h.nic.common_write(0x0c, 1);
        h.nic.common_write(0x14, 0x0b);
        assert_eq!(h.nic.common_read(0x14, 1) & 0x80, 0);
    }

    #[test]
    fn config_space_reports_the_mac_and_link_up() {
        let mut h = harness();
        let mac: Vec<u64> = (0x300..0x306).map(|o| h.nic.read(o, 1)).collect();
        assert_eq!(mac, vec![2, 0, 0, 0, 0, 1]);
        assert_eq!(h.nic.read(0x306, 2), 1);
    }

    #[test]
    fn transmit_strips_the_header_across_descriptors_and_completes() {
        let mut h = harness();
        set_queue(&mut h, TX);
        // Header in the first descriptor, payload in the second.
        put_descriptor(&mut h, 0, 0x4000, 12, DESC_NEXT, 1);
        put_descriptor(&mut h, 1, 0x4100, 4, 0, 0);
        h.ram.0[0x4100..0x4104].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        post(&mut h, 0, 0);
        h.nic.process_tx(&mut h.ram);
        assert_eq!(
            h.guest_to_net.try_recv().unwrap(),
            vec![0xde, 0xad, 0xbe, 0xef]
        );
        assert_eq!(
            u16::from_le_bytes([h.ram.0[USED + 2], h.ram.0[USED + 3]]),
            1
        );
        assert_eq!(h.nic.queues[TX].last_avail, 1);
        assert!(h.nic.used[TX]);
        assert_eq!(h.nic.read(0x200, 1), 1);
        assert_eq!(h.nic.isr, 0);
    }

    #[test]
    fn receive_prepends_the_header_and_reports_the_length() {
        let mut h = harness();
        set_queue(&mut h, RX);
        put_descriptor(&mut h, 0, 0x5000, 2048, DESC_WRITE, 0);
        post(&mut h, 0, 0);
        h.net_to_guest.send(vec![1, 2, 3, 4, 5]).unwrap();
        h.nic.poll(&mut h.ram);
        assert_eq!(
            &h.ram.0[0x5000..0x500c],
            &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0]
        );
        assert_eq!(&h.ram.0[0x500c..0x5011], &[1, 2, 3, 4, 5]);
        let length = u32::from_le_bytes(h.ram.0[USED + 8..USED + 12].try_into().unwrap());
        assert_eq!(length, 17);
        assert!(h.nic.used[RX]);
        assert_eq!(h.nic.isr, 1);
        assert!(h.nic.pending_rx.is_empty());
    }

    #[test]
    fn receive_waits_for_a_buffer_and_drops_frames_that_cannot_fit() {
        let mut h = harness();
        set_queue(&mut h, RX);
        h.net_to_guest.send(vec![9; 3000]).unwrap();
        h.net_to_guest.send(vec![7; 10]).unwrap();
        h.nic.poll(&mut h.ram);
        // No buffer posted yet: nothing delivered, both frames kept.
        assert_eq!(h.nic.pending_rx.len(), 2);
        put_descriptor(&mut h, 0, 0x5000, 256, DESC_WRITE, 0);
        post(&mut h, 0, 0);
        h.nic.poll(&mut h.ram);
        // The oversized frame is dropped, the small one delivered.
        assert!(h.nic.pending_rx.is_empty());
        assert_eq!(&h.ram.0[0x500c..0x5016], &[7; 10]);
    }

    #[test]
    fn answers_an_arp_request_through_the_real_nat() {
        let (to_net, net_input) = mpsc::channel::<Vec<u8>>();
        let (net_output, from_net) = mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            run_nat(
                Slirp::new(SlirpConfig::default()),
                net_input,
                net_output,
                Box::new(|| {}),
            )
        });
        let mut nic =
            NetState::with_channels(SlirpConfig::default().guest_mac, to_net, from_net, false);
        let mut ram = Ram(vec![0; 0x20000]);
        nic.queues[RX] = Queue {
            size: 8,
            enabled: true,
            desc: 0x1000,
            avail: 0x2000,
            used: 0x3000,
            last_avail: 0,
        };
        nic.queues[TX] = Queue {
            size: 8,
            enabled: true,
            desc: 0x6000,
            avail: 0x7000,
            used: 0x8000,
            last_avail: 0,
        };
        // RX buffer: descriptor 0 at 0x5000, 2048 bytes writable.
        ram.0[0x1000..0x1008].copy_from_slice(&0x5000u64.to_le_bytes());
        ram.0[0x1008..0x100c].copy_from_slice(&2048u32.to_le_bytes());
        ram.0[0x100c..0x100e].copy_from_slice(&DESC_WRITE.to_le_bytes());
        ram.0[0x2004..0x2006].copy_from_slice(&0u16.to_le_bytes());
        ram.0[0x2002..0x2004].copy_from_slice(&1u16.to_le_bytes());
        // TX buffer: header + ARP "who has 10.0.2.2" from 10.0.2.15.
        let mut frame = vec![0u8; NET_HEADER];
        frame.extend_from_slice(&[0xff; 6]);
        frame.extend_from_slice(&SlirpConfig::default().guest_mac);
        frame.extend_from_slice(&[0x08, 0x06, 0, 1, 8, 0, 6, 4, 0, 1]);
        frame.extend_from_slice(&SlirpConfig::default().guest_mac);
        frame.extend_from_slice(&[10, 0, 2, 15]);
        frame.extend_from_slice(&[0; 6]);
        frame.extend_from_slice(&[10, 0, 2, 2]);
        ram.0[0x4000..0x4000 + frame.len()].copy_from_slice(&frame);
        ram.0[0x6000..0x6008].copy_from_slice(&0x4000u64.to_le_bytes());
        ram.0[0x6008..0x600c].copy_from_slice(&(frame.len() as u32).to_le_bytes());
        ram.0[0x6000 + 12..0x6000 + 14].copy_from_slice(&0u16.to_le_bytes());
        ram.0[0x7004..0x7006].copy_from_slice(&0u16.to_le_bytes());
        ram.0[0x7002..0x7004].copy_from_slice(&1u16.to_le_bytes());
        nic.process_tx(&mut ram);
        let mut reply = None;
        for _ in 0..200 {
            nic.poll(&mut ram);
            let used = u16::from_le_bytes([ram.0[0x3002], ram.0[0x3003]]);
            if used == 1 {
                reply = Some(ram.0[0x500c..0x500c + 42].to_vec());
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let reply = reply.expect("ARP reply from the NAT");
        assert_eq!(&reply[12..14], &[0x08, 0x06]);
        assert_eq!(&reply[20..22], &[0, 2], "ARP opcode is a reply");
        assert_eq!(&reply[28..32], &[10, 0, 2, 2], "sender is the gateway");
    }

    /// Guest memory at address 0 through a host pointer.
    struct Host(*mut u8, usize);
    unsafe impl Send for Host {}
    unsafe impl Sync for Host {}
    impl HostMem for Host {
        fn host(&self, addr: u64, len: usize) -> Option<*mut u8> {
            (addr as usize + len <= self.1).then(|| self.0.wrapping_add(addr as usize))
        }
    }

    #[test]
    fn transmit_completions_send_the_queue_vector() {
        let ram = Box::leak(vec![0u8; 0x20000].into_boxed_slice());
        let host = Arc::new(Host(ram.as_mut_ptr(), ram.len()));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&sent);
        let (to_net, guest_to_net) = mpsc::channel();
        let (_net_to_guest, from_net) = mpsc::channel();
        let shared = Shared {
            base: Arc::new(AtomicU64::new(0x1000)),
            state: Mutex::new(NetState::with_channels(
                [2, 0, 0, 0, 0, 1],
                to_net,
                from_net,
                true,
            )),
            mem: Arc::clone(&host) as Arc<dyn HostMem>,
            level: Arc::new(AtomicBool::new(false)),
            wake: Box::new(|| panic!("INTx path used with MSI-X on")),
            msix: Some(Arc::new(msix(Box::new(move |a, d| {
                log.lock().unwrap().push((a, d))
            })))),
        };
        let msix = shared.msix.as_ref().unwrap();
        msix.set_control(crate::devices::msix::ENABLE);
        SharedMmio::write(&shared, MSIX_TABLE + 2 * 16, 0x0b00_0040, 8);
        SharedMmio::write(&shared, MSIX_TABLE + 2 * 16 + 8, 101, 4);
        SharedMmio::write(&shared, MSIX_TABLE + 2 * 16 + 12, 0, 4);
        // Driver: transmit queue on vector 2.
        SharedMmio::write(&shared, 0x16, TX as u64, 2);
        SharedMmio::write(&shared, 0x1a, 2, 2);
        assert_eq!(SharedMmio::read(&shared, 0x1a, 2), 2);
        shared.lock().queues[TX] = Queue {
            size: 8,
            enabled: true,
            desc: DESC as u64,
            avail: AVAIL as u64,
            used: USED as u64,
            last_avail: 0,
        };
        let mem = |at: usize, bytes: &[u8]| ram_write(&host, at, bytes);
        let descriptor = |slot: usize, address: u64| {
            let at = DESC + slot * 16;
            mem(at, &address.to_le_bytes());
            mem(at + 8, &16u32.to_le_bytes());
        };
        descriptor(0, 0x4000);
        descriptor(1, 0x4100);
        mem(AVAIL + 4, &0u16.to_le_bytes());
        mem(AVAIL + 2, &1u16.to_le_bytes());
        SharedMmio::write(&shared, 0x104, 0, 2);
        assert_eq!(guest_to_net.try_recv().unwrap().len(), 4);
        assert_eq!(*sent.lock().unwrap(), [(0x0b00_0040, 101)]);
        assert!(!shared.level.load(Ordering::SeqCst));
        // Even with VIRTQ_AVAIL_F_NO_INTERRUPT set, a message goes out.
        mem(AVAIL, &1u16.to_le_bytes());
        mem(AVAIL + 6, &1u16.to_le_bytes());
        mem(AVAIL + 2, &2u16.to_le_bytes());
        SharedMmio::write(&shared, 0x104, 0, 2);
        assert!(guest_to_net.try_recv().is_ok());
        assert_eq!(sent.lock().unwrap().len(), 2);
    }

    fn ram_write(host: &Host, at: usize, bytes: &[u8]) {
        assert!(host.write_host(at as u64, bytes));
    }
}
