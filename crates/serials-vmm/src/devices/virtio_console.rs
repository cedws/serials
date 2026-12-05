//! virtio-console (PCI 1af4:1043) with one named port, the channel the host
//! clipboard agent talks to the guest over.
//!
//! The guest sees a virtio serial controller with the multiport feature and a
//! single port, number 1, named `com.redhat.spice.0`. That is the name the
//! SPICE guest agent (`vdagent`, `vdservice` on Windows) opens, and the
//! layout QEMU uses: port 0 is only for a console, so an agent port is 1, and
//! the queues are receive/transmit for port 0, the control pair, then
//! receive/transmit for port 1.
//!
//! The host side of the port is a [`Link`]: two byte queues and the guest's
//! open state, shared with the thread that speaks the agent protocol. The
//! device moves bytes between the link and the guest's buffers when it is
//! polled or notified, and answers the control protocol itself (device
//! ready, port add, port name, port open).
//!
//! The registers follow the other virtio devices here: one 4 KiB BAR holding
//! the common configuration at 0, notifications at 0x100 (four bytes per
//! queue), the ISR at 0x200 and the device configuration at 0x300. Interrupts
//! are INTx only.

use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use crate::platform::{GuestMem, MmioDevice};

pub const BAR_SIZE: u64 = 0x1000;
/// Bytes of device configuration: columns, rows, `max_nr_ports`, `emerg_wr`.
pub const CONFIG_LENGTH: u32 = 12;
/// Six queues, four bytes of notify space each.
pub const NOTIFY_LENGTH: u32 = 0x18;
pub const IRQ: u32 = 72;
/// The name the guest agent looks for.
pub const PORT_NAME: &str = "com.redhat.spice.0";

const QUEUE_SIZE: u16 = 64;
const QUEUES: usize = 6;
/// Port 0 is reserved for a console, so the agent's port is 1.
const PORT: u32 = 1;
const MAX_PORTS: u32 = 2;
const CONTROL_RX: usize = 2;
const CONTROL_TX: usize = 3;
const PORT_RX: usize = 4;
const PORT_TX: usize = 5;

const F_VERSION_1: u64 = 1 << 32;
const F_MULTIPORT: u64 = 1 << 1;
const FEATURES: u64 = F_VERSION_1 | F_MULTIPORT;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;
const STATUS_FAILED: u8 = 0x80;

const EVENT_DEVICE_READY: u16 = 0;
const EVENT_PORT_ADD: u16 = 1;
const EVENT_PORT_READY: u16 = 3;
const EVENT_PORT_OPEN: u16 = 6;
const EVENT_PORT_NAME: u16 = 7;

fn trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SERIALS_TRACE_CLIPBOARD").is_some())
}

/// A buffer longer than this is ignored past this point: no legitimate
/// message from either side is anywhere near it.
const MAX_BUFFER: u32 = 1 << 20;
/// How much either direction of the link holds before pushing back.
const LINK_LIMIT: usize = 8 << 20;

/// The host's end of the port.
#[derive(Default)]
pub struct Link {
    state: Mutex<LinkState>,
    changed: Condvar,
}

#[derive(Default)]
struct LinkState {
    to_guest: VecDeque<u8>,
    from_guest: VecDeque<u8>,
    open: bool,
    /// Counts every open and close, so a reader notices a guest that went
    /// away and came back between two looks.
    epoch: u64,
}

impl Link {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn lock(&self) -> MutexGuard<'_, LinkState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queues bytes for the guest. Refused (false) while the guest has the
    /// port closed or the backlog is full.
    pub fn send(&self, bytes: &[u8]) -> bool {
        let mut state = self.lock();
        if !state.open || state.to_guest.len() + bytes.len() > LINK_LIMIT {
            return false;
        }
        state.to_guest.extend(bytes);
        true
    }

    /// Bytes the guest has written since the last call.
    pub fn take(&self) -> Vec<u8> {
        self.lock().from_guest.drain(..).collect()
    }

    /// (is the guest's end open, how many times that has changed).
    pub fn status(&self) -> (bool, u64) {
        let state = self.lock();
        (state.open, state.epoch)
    }

    /// Waits until the guest writes, opens or closes the port, or the
    /// timeout passes.
    pub fn wait(&self, timeout: Duration, epoch: u64) {
        let state = self.lock();
        if !state.from_guest.is_empty() || state.epoch != epoch {
            return;
        }
        drop(
            self.changed
                .wait_timeout(state, timeout)
                .unwrap_or_else(|e| e.into_inner()),
        );
    }

    fn set_open(&self, open: bool) {
        let mut state = self.lock();
        if state.open != open {
            state.open = open;
            state.epoch += 1;
            if !open {
                state.to_guest.clear();
            }
        }
        drop(state);
        self.changed.notify_all();
    }

    fn pending(&self) -> usize {
        self.lock().to_guest.len()
    }

    fn room(&self) -> bool {
        self.lock().from_guest.len() < LINK_LIMIT
    }

    fn push_from_guest(&self, bytes: &[u8]) {
        self.lock().from_guest.extend(bytes);
        self.changed.notify_all();
    }

    fn pop_to_guest(&self, max: usize) -> Vec<u8> {
        let mut state = self.lock();
        let count = max.min(state.to_guest.len());
        state.to_guest.drain(..count).collect()
    }

    fn reset(&self) {
        self.lock().from_guest.clear();
        self.set_open(false);
    }

    #[cfg(test)]
    pub fn test_open(&self, open: bool) {
        self.set_open(open);
    }

    #[cfg(test)]
    pub fn test_from_guest(&self, bytes: &[u8]) {
        self.push_from_guest(bytes);
    }

    #[cfg(test)]
    pub fn test_to_guest(&self) -> Vec<u8> {
        self.pop_to_guest(usize::MAX)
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

/// One descriptor of a chain.
struct Buffer {
    address: u64,
    length: u32,
    /// Device-writable (the guest posted it to be filled).
    write: bool,
}

impl Queue {
    fn usable(&self) -> bool {
        self.enabled && self.size != 0
    }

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

    /// The buffers of the chain at `head`. A broken chain yields what was
    /// valid before the break; indirect descriptors are not offered.
    fn chain(&self, mem: &dyn GuestMem, head: u16) -> Vec<Buffer> {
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
            if flags & 4 == 0 {
                buffers.push(Buffer {
                    address,
                    length: length.min(MAX_BUFFER),
                    write: flags & 2 != 0,
                });
            }
            if flags & 1 == 0 {
                break;
            }
            index = next;
        }
        buffers
    }

    fn complete(&mut self, mem: &mut dyn GuestMem, head: u16, written: u32) -> bool {
        let Some(index) = read_u16(mem, self.used + 2) else {
            return false;
        };
        let element = self.used + 4 + u64::from(index % self.size) * 8;
        let mut used = [0u8; 8];
        used[0..4].copy_from_slice(&u32::from(head).to_le_bytes());
        used[4..8].copy_from_slice(&written.to_le_bytes());
        if !mem.write_guest(element, &used) {
            return false;
        }
        fence(Ordering::Release);
        mem.write_guest(self.used + 2, &index.wrapping_add(1).to_le_bytes())
    }
}

pub struct VirtioConsole {
    base: Rc<Cell<u64>>,
    interrupt: Rc<Cell<bool>>,
    link: Arc<Link>,
    queues: [Queue; QUEUES],
    status: u8,
    isr: u8,
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    queue_select: u16,
    /// Control messages waiting for a buffer on the control receive queue.
    control_out: VecDeque<Vec<u8>>,
}

impl VirtioConsole {
    pub fn new(base: Rc<Cell<u64>>, interrupt: Rc<Cell<bool>>, link: Arc<Link>) -> Self {
        Self {
            base,
            interrupt,
            link,
            queues: [Queue::default(); QUEUES],
            status: 0,
            isr: 0,
            device_feature_select: 0,
            driver_feature_select: 0,
            driver_features: 0,
            queue_select: 0,
            control_out: VecDeque::new(),
        }
    }

    fn queue(&self) -> Option<&Queue> {
        self.queues.get(self.queue_select as usize)
    }

    fn queue_mut(&mut self) -> Option<&mut Queue> {
        self.queues.get_mut(self.queue_select as usize)
    }

    fn raise(&mut self) {
        self.isr |= 1;
        self.interrupt.set(true);
    }

    fn reset(&mut self) {
        self.queues = [Queue::default(); QUEUES];
        self.driver_features = 0;
        self.isr = 0;
        self.control_out.clear();
        self.interrupt.set(false);
        self.link.reset();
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
            0x15 => 0,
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
            0x14 => {
                if trace() {
                    eprintln!("console: status {value:#x}");
                }
                self.write_status(value as u8)
            }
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
            self.status |= STATUS_FAILED;
        }
    }

    fn driver_ready(&self) -> bool {
        self.status & STATUS_DRIVER_OK != 0 && self.status & STATUS_FAILED == 0
    }

    fn config_bytes() -> [u8; CONFIG_LENGTH as usize] {
        let mut bytes = [0u8; CONFIG_LENGTH as usize];
        bytes[4..8].copy_from_slice(&MAX_PORTS.to_le_bytes());
        bytes
    }

    fn config_read(offset: u64, size: usize) -> u64 {
        let bytes = Self::config_bytes();
        let start = (offset - 0x300) as usize;
        (0..size.min(8)).fold(0, |value, i| {
            value | u64::from(bytes.get(start + i).copied().unwrap_or(0)) << (i * 8)
        })
    }

    fn control_message(id: u32, event: u16, value: u16, extra: &[u8]) -> Vec<u8> {
        let mut message = Vec::with_capacity(8 + extra.len());
        message.extend(id.to_le_bytes());
        message.extend(event.to_le_bytes());
        message.extend(value.to_le_bytes());
        message.extend(extra);
        message
    }

    /// Reads the device-readable part of a chain, up to a sane size.
    fn gather(queue: &Queue, mem: &dyn GuestMem, head: u16) -> Vec<u8> {
        let mut bytes = Vec::new();
        for buffer in queue.chain(mem, head) {
            if buffer.write || bytes.len() + buffer.length as usize > MAX_BUFFER as usize {
                continue;
            }
            let mut part = vec![0u8; buffer.length as usize];
            if mem.read_guest(buffer.address, &mut part) {
                bytes.extend(part);
            }
        }
        bytes
    }

    /// Answers the guest's control messages.
    fn process_control(&mut self, mem: &mut dyn GuestMem) -> bool {
        let mut done = false;
        while let Some(head) = self.queues[CONTROL_TX].pop(mem) {
            let bytes = Self::gather(&self.queues[CONTROL_TX], mem, head);
            if trace() {
                eprintln!("console: control from guest {bytes:02x?}");
            }
            if bytes.len() >= 8 {
                let id = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                let event = u16::from_le_bytes([bytes[4], bytes[5]]);
                let value = u16::from_le_bytes([bytes[6], bytes[7]]);
                match event {
                    EVENT_DEVICE_READY if value == 1 => {
                        self.control_out.push_back(Self::control_message(
                            PORT,
                            EVENT_PORT_ADD,
                            1,
                            &[],
                        ));
                    }
                    EVENT_PORT_READY if id == PORT && value == 1 => {
                        // The name includes its terminator, as QEMU's does.
                        let mut name = PORT_NAME.as_bytes().to_vec();
                        name.push(0);
                        self.control_out.push_back(Self::control_message(
                            PORT,
                            EVENT_PORT_NAME,
                            1,
                            &name,
                        ));
                        // The host end is always connected.
                        self.control_out.push_back(Self::control_message(
                            PORT,
                            EVENT_PORT_OPEN,
                            1,
                            &[],
                        ));
                    }
                    EVENT_PORT_OPEN if id == PORT => self.link.set_open(value != 0),
                    _ => {}
                }
            }
            done |= self.queues[CONTROL_TX].complete(mem, head, 0);
        }
        done
    }

    /// Delivers queued control messages into the guest's buffers.
    fn deliver_control(&mut self, mem: &mut dyn GuestMem) -> bool {
        let mut done = false;
        while !self.control_out.is_empty() {
            let Some(head) = self.queues[CONTROL_RX].pop(mem) else {
                break;
            };
            let message = self.control_out.pop_front().unwrap_or_default();
            let written = Self::scatter(&self.queues[CONTROL_RX], mem, head, &message);
            done |= self.queues[CONTROL_RX].complete(mem, head, written);
        }
        done
    }

    /// Writes as much of `bytes` as the chain's writable buffers hold.
    fn scatter(queue: &Queue, mem: &mut dyn GuestMem, head: u16, bytes: &[u8]) -> u32 {
        let mut written = 0usize;
        for buffer in queue.chain(mem, head) {
            if !buffer.write || written >= bytes.len() {
                continue;
            }
            let count = (buffer.length as usize).min(bytes.len() - written);
            if mem.write_guest(buffer.address, &bytes[written..written + count]) {
                written += count;
            }
        }
        written as u32
    }

    /// Moves what the guest wrote to the port into the link.
    fn process_port_tx(&mut self, mem: &mut dyn GuestMem) -> bool {
        let mut done = false;
        while self.link.room() {
            let Some(head) = self.queues[PORT_TX].pop(mem) else {
                break;
            };
            let bytes = Self::gather(&self.queues[PORT_TX], mem, head);
            if trace() {
                eprintln!(
                    "console: {} bytes from guest {:02x?}",
                    bytes.len(),
                    &bytes[..bytes.len().min(48)]
                );
            }
            self.link.push_from_guest(&bytes);
            done |= self.queues[PORT_TX].complete(mem, head, 0);
        }
        done
    }

    /// Fills the guest's receive buffers from the link.
    fn deliver_port_rx(&mut self, mem: &mut dyn GuestMem) -> bool {
        let mut done = false;
        while self.link.pending() > 0 {
            let Some(head) = self.queues[PORT_RX].pop(mem) else {
                break;
            };
            let capacity: usize = self.queues[PORT_RX]
                .chain(mem, head)
                .iter()
                .filter(|b| b.write)
                .map(|b| b.length as usize)
                .sum();
            let bytes = self.link.pop_to_guest(capacity);
            let written = Self::scatter(&self.queues[PORT_RX], mem, head, &bytes);
            if trace() {
                eprintln!(
                    "console: {written} of {} bytes to guest (buffer {capacity})",
                    bytes.len()
                );
            }
            done |= self.queues[PORT_RX].complete(mem, head, written);
        }
        done
    }

    fn service(&mut self, mem: &mut dyn GuestMem) {
        if !self.driver_ready() {
            return;
        }
        let mut done = self.process_control(mem);
        done |= self.deliver_control(mem);
        done |= self.process_port_tx(mem);
        done |= self.deliver_port_rx(mem);
        if done {
            self.raise();
        }
    }
}

impl MmioDevice for VirtioConsole {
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
            0x300..=0x30b => Self::config_read(offset, size),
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
            _ => {}
        }
    }

    fn write_with_mem(&mut self, offset: u64, value: u64, size: usize, mem: &mut dyn GuestMem) {
        if (0x100..0x100 + u64::from(NOTIFY_LENGTH)).contains(&offset) {
            self.service(mem);
        } else {
            self.write(offset, value, size);
            // DRIVER_OK may be what makes queued messages deliverable.
            if offset == 0x14 {
                self.service(mem);
            }
        }
    }

    fn poll(&mut self, mem: &mut dyn GuestMem) {
        self.service(mem);
    }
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
    use crate::platform::RAM_BASE;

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
        fn get(&self, addr: u64, length: usize) -> Vec<u8> {
            let at = self.at(addr);
            self.0[at..at + length].to_vec()
        }
        fn get16(&self, addr: u64) -> u16 {
            let at = self.at(addr);
            u16::from_le_bytes([self.0[at], self.0[at + 1]])
        }
        fn get32(&self, addr: u64) -> u32 {
            let at = self.at(addr);
            u32::from_le_bytes(self.0[at..at + 4].try_into().unwrap())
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

    const RING_BASE: u64 = RAM_BASE + 0x10_0000;
    const BUFFERS: u64 = RAM_BASE + 0x18_0000;
    const RING_SIZE: u16 = 16;

    fn ring(queue: u64) -> (u64, u64, u64) {
        let base = RING_BASE + queue * 0x4000;
        (base, base + 0x1000, base + 0x2000)
    }

    struct Rig {
        device: VirtioConsole,
        link: Arc<Link>,
        memory: Memory,
        interrupt: Rc<Cell<bool>>,
        next_buffer: u64,
        posted: [u16; QUEUES],
    }

    impl Rig {
        fn new() -> Self {
            let link = Link::new();
            let interrupt = Rc::new(Cell::new(false));
            let device = VirtioConsole::new(
                Rc::new(Cell::new(0x3f00_0000)),
                Rc::clone(&interrupt),
                Arc::clone(&link),
            );
            let mut rig = Self {
                device,
                link,
                memory: Memory(vec![0; 0x20_0000]),
                interrupt,
                next_buffer: BUFFERS,
                posted: [0; QUEUES],
            };
            rig.initialise(F_VERSION_1 | F_MULTIPORT);
            rig
        }

        fn write(&mut self, offset: u64, value: u64, size: usize) {
            self.device
                .write_with_mem(offset, value, size, &mut self.memory);
        }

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
                self.write(0x18, u64::from(RING_SIZE), 2);
                self.write(0x20, desc, 8);
                self.write(0x28, avail, 8);
                self.write(0x30, used, 8);
                self.write(0x1c, 1, 2);
            }
            self.write(0x14, 0xf, 1);
        }

        /// Posts one buffer: device-readable with `bytes`, or device-writable
        /// of `length`. Returns its address. No notify.
        fn post(&mut self, queue: usize, bytes: &[u8], writable: Option<u32>) -> u64 {
            let (desc, avail, _) = ring(queue as u64);
            let index = self.posted[queue];
            self.posted[queue] += 1;
            let buffer = self.next_buffer;
            self.next_buffer += 0x1000;
            let length = writable.unwrap_or(bytes.len() as u32);
            if writable.is_none() {
                self.memory.put(buffer, bytes);
            }
            let mut descriptor = [0u8; 16];
            descriptor[0..8].copy_from_slice(&buffer.to_le_bytes());
            descriptor[8..12].copy_from_slice(&length.to_le_bytes());
            descriptor[12..14]
                .copy_from_slice(&(if writable.is_some() { 2u16 } else { 0 }).to_le_bytes());
            let slot = index % RING_SIZE;
            self.memory.put(desc + u64::from(slot) * 16, &descriptor);
            self.memory
                .put(avail + 4 + u64::from(slot) * 2, &slot.to_le_bytes());
            self.memory.put(avail + 2, &(index + 1).to_le_bytes());
            buffer
        }

        fn notify(&mut self, queue: usize) {
            self.write(0x100 + queue as u64 * 4, queue as u64, 2);
        }

        fn used(&self, queue: usize) -> u16 {
            self.memory.get16(ring(queue as u64).2 + 2)
        }

        /// (address, length) of used element `n` of `queue`.
        fn used_len(&self, queue: usize, n: u16) -> u32 {
            self.memory
                .get32(ring(queue as u64).2 + 4 + u64::from(n % RING_SIZE) * 8 + 4)
        }

        fn control(&mut self, id: u32, event: u16, value: u16) {
            let message = VirtioConsole::control_message(id, event, value, &[]);
            self.post(CONTROL_TX, &message, None);
            self.notify(CONTROL_TX);
        }

        /// The next control message the device sends (a buffer must already
        /// be posted on the control receive queue).
        fn next_control(&mut self, buffer: u64, n: u16) -> (u32, u16, u16, Vec<u8>) {
            assert!(self.used(CONTROL_RX) > n, "no control message delivered");
            let length = self.used_len(CONTROL_RX, n) as usize;
            let bytes = self.memory.get(buffer, length);
            (
                u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
                u16::from_le_bytes(bytes[4..6].try_into().unwrap()),
                u16::from_le_bytes(bytes[6..8].try_into().unwrap()),
                bytes[8..].to_vec(),
            )
        }
    }

    #[test]
    fn offers_version_1_and_multiport_and_refuses_unknown_features() {
        let mut rig = Rig::new();
        rig.write(0x00, 0, 4);
        assert_eq!(rig.device.read(0x04, 4), FEATURES & 0xffff_ffff);
        rig.write(0x00, 1, 4);
        assert_eq!(rig.device.read(0x04, 4), 1);
        assert_eq!(rig.device.read(0x12, 2), QUEUES as u64);
        rig.initialise(F_VERSION_1 | F_MULTIPORT | (1 << 7));
        assert_ne!(rig.device.read(0x14, 1) & u64::from(STATUS_FAILED), 0);
        rig.initialise(F_MULTIPORT);
        assert_ne!(rig.device.read(0x14, 1) & u64::from(STATUS_FAILED), 0);
    }

    #[test]
    fn config_has_two_ports_and_reads_bytewise() {
        let mut rig = Rig::new();
        assert_eq!(rig.device.read(0x304, 4), 2);
        assert_eq!(rig.device.read(0x304, 1), 2);
        assert_eq!(rig.device.read(0x305, 1), 0);
        assert_eq!(rig.device.read(0x300, 4), 0);
    }

    #[test]
    fn the_control_handshake_adds_names_and_opens_the_port() {
        let mut rig = Rig::new();
        let first = rig.post(CONTROL_RX, &[], Some(256));
        let second = rig.post(CONTROL_RX, &[], Some(256));
        let third = rig.post(CONTROL_RX, &[], Some(256));
        rig.notify(CONTROL_RX);
        assert_eq!(rig.used(CONTROL_RX), 0, "nothing is sent unprompted");

        rig.control(0, EVENT_DEVICE_READY, 1);
        assert_eq!(
            rig.next_control(first, 0),
            (PORT, EVENT_PORT_ADD, 1, Vec::new())
        );

        rig.control(PORT, EVENT_PORT_READY, 1);
        let (id, event, value, name) = rig.next_control(second, 1);
        assert_eq!((id, event, value), (PORT, EVENT_PORT_NAME, 1));
        assert_eq!(name, b"com.redhat.spice.0\0");
        assert_eq!(
            rig.next_control(third, 2),
            (PORT, EVENT_PORT_OPEN, 1, Vec::new())
        );
        assert!(rig.interrupt.get());
    }

    #[test]
    fn control_messages_wait_for_a_buffer() {
        let mut rig = Rig::new();
        rig.control(0, EVENT_DEVICE_READY, 1);
        assert_eq!(rig.used(CONTROL_RX), 0);
        let buffer = rig.post(CONTROL_RX, &[], Some(64));
        rig.notify(CONTROL_RX);
        assert_eq!(rig.next_control(buffer, 0).1, EVENT_PORT_ADD);
    }

    #[test]
    fn the_guest_opening_the_port_opens_the_link() {
        let mut rig = Rig::new();
        assert_eq!(rig.link.status(), (false, 0));
        assert!(!rig.link.send(b"too early"));
        rig.control(PORT, EVENT_PORT_OPEN, 1);
        assert_eq!(rig.link.status(), (true, 1));
        rig.control(PORT, EVENT_PORT_OPEN, 0);
        assert_eq!(rig.link.status(), (false, 2));
        // Some other port's open means nothing here.
        rig.control(0, EVENT_PORT_OPEN, 1);
        assert_eq!(rig.link.status(), (false, 2));
    }

    #[test]
    fn what_the_guest_writes_reaches_the_link() {
        let mut rig = Rig::new();
        rig.post(PORT_TX, b"hello ", None);
        rig.post(PORT_TX, b"agent", None);
        rig.notify(PORT_TX);
        assert_eq!(rig.link.take(), b"hello agent");
        assert_eq!(rig.used(PORT_TX), 2);
        assert!(rig.link.take().is_empty());
    }

    #[test]
    fn what_the_host_sends_fills_the_guests_buffers() {
        let mut rig = Rig::new();
        rig.control(PORT, EVENT_PORT_OPEN, 1);
        let small = rig.post(PORT_RX, &[], Some(4));
        let large = rig.post(PORT_RX, &[], Some(64));
        assert!(rig.link.send(b"0123456789"));
        rig.notify(PORT_RX);
        assert_eq!(rig.used(PORT_RX), 2);
        assert_eq!(rig.used_len(PORT_RX, 0), 4);
        assert_eq!(rig.memory.get(small, 4), b"0123");
        assert_eq!(rig.used_len(PORT_RX, 1), 6);
        assert_eq!(rig.memory.get(large, 6), b"456789");
    }

    #[test]
    fn host_bytes_wait_for_a_buffer_and_arrive_on_poll() {
        let mut rig = Rig::new();
        rig.control(PORT, EVENT_PORT_OPEN, 1);
        assert!(rig.link.send(b"queued"));
        rig.device.poll(&mut rig.memory);
        assert_eq!(rig.used(PORT_RX), 0);
        let buffer = rig.post(PORT_RX, &[], Some(64));
        rig.device.poll(&mut rig.memory);
        assert_eq!(rig.used(PORT_RX), 1);
        assert_eq!(rig.memory.get(buffer, 6), b"queued");
    }

    #[test]
    fn closing_the_port_drops_what_was_queued_for_it() {
        let mut rig = Rig::new();
        rig.control(PORT, EVENT_PORT_OPEN, 1);
        assert!(rig.link.send(b"stale"));
        rig.control(PORT, EVENT_PORT_OPEN, 0);
        rig.control(PORT, EVENT_PORT_OPEN, 1);
        let buffer = rig.post(PORT_RX, &[], Some(16));
        rig.notify(PORT_RX);
        assert_eq!(rig.used(PORT_RX), 0, "stale bytes are not delivered");
        assert_eq!(rig.memory.get(buffer, 5), [0; 5]);
    }

    #[test]
    fn a_driver_reset_closes_the_port() {
        let mut rig = Rig::new();
        rig.control(PORT, EVENT_PORT_OPEN, 1);
        rig.write(0x14, 0, 1);
        assert_eq!(rig.link.status(), (false, 2));
    }

    #[test]
    fn a_driver_posting_garbage_wedges_nothing() {
        let mut rig = Rig::new();
        // A descriptor that points outside guest memory, and a chain index
        // beyond the queue.
        let (desc, avail, _) = ring(PORT_TX as u64);
        let mut descriptor = [0u8; 16];
        descriptor[0..8].copy_from_slice(&0xdead_0000_0000u64.to_le_bytes());
        descriptor[8..12].copy_from_slice(&64u32.to_le_bytes());
        rig.memory.put(desc, &descriptor);
        rig.memory.put(avail + 4, &0u16.to_le_bytes());
        rig.memory.put(avail + 6, &(RING_SIZE + 5).to_le_bytes());
        rig.memory.put(avail + 2, &2u16.to_le_bytes());
        rig.notify(PORT_TX);
        assert_eq!(rig.used(PORT_TX), 2);
        assert!(rig.link.take().is_empty());
    }
}
