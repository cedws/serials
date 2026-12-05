use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;

use crate::platform::{GuestMem, MmioDevice};

pub const BAR_SIZE: u64 = 0x1000;
const QUEUE_SIZE: u16 = 256;
const VENDOR_ID: u32 = 0x1af4;
const FEATURES: u64 = 1 << 32; // VIRTIO_F_VERSION_1
/// Minimum gap between two reports (event groups ending in EV_SYN).
/// vioinput sends a HID report at EV_SYN only if Windows has a read request
/// pending, and then zeroes the relative axes either way: a report that
/// arrives before Windows has posted its next read loses its motion. Bursts
/// of reports made the guest pointer drift by whole reports (80-120 px).
/// A time gap alone is not enough on a slow guest (its DPC then handles
/// several reports at once), so the next report also waits until the driver
/// has handed back every buffer of the previous one, up to `REPORT_WAIT`.
const REPORT_GAP: std::time::Duration = std::time::Duration::from_millis(4);
const REPORT_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(Clone, Copy, Default)]
struct Queue {
    size: u16,
    enabled: bool,
    desc: u64,
    avail: u64,
    used: u64,
    last_avail: u16,
}

pub struct VirtioInput {
    base: Rc<Cell<u64>>,
    interrupt: Rc<Cell<bool>>,
    events: serials_display::InputQueue,
    pending: VecDeque<serials_display::InputEvent>,
    queues: [Queue; 2],
    status: u8,
    isr: u8,
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    queue_select: u16,
    config_select: u8,
    config_subselect: u8,
    /// Absolute pointer (tablet) instead of relative mouse motion.
    absolute: bool,
    /// When the last report (EV_SYN) was delivered; see `REPORT_GAP`.
    last_report: std::time::Instant,
    /// Part of a report has been delivered, its EV_SYN not yet.
    mid_report: bool,
    /// Most buffers the driver has had posted at once: when that many are
    /// posted again, it has processed everything delivered.
    posted_max: u16,
}

impl VirtioInput {
    pub fn new(
        base: Rc<Cell<u64>>,
        interrupt: Rc<Cell<bool>>,
        events: serials_display::InputQueue,
    ) -> Self {
        Self {
            base,
            interrupt,
            events,
            pending: VecDeque::new(),
            queues: [Queue::default(); 2],
            status: 0,
            isr: 0,
            device_feature_select: 0,
            driver_feature_select: 0,
            driver_features: 0,
            queue_select: 0,
            config_select: 0,
            config_subselect: 0,
            absolute: std::env::var_os("SERIALS_RELATIVE_MOUSE").is_none(),
            last_report: std::time::Instant::now()
                .checked_sub(REPORT_GAP)
                .unwrap_or_else(std::time::Instant::now),
            mid_report: false,
            posted_max: 0,
        }
    }

    fn queue(&self) -> Option<&Queue> {
        self.queues.get(self.queue_select as usize)
    }

    fn queue_mut(&mut self) -> Option<&mut Queue> {
        self.queues.get_mut(self.queue_select as usize)
    }

    fn config_data(&self) -> Vec<u8> {
        match (self.config_select, self.config_subselect) {
            (1, _) => b"Serials Keyboard and Mouse".to_vec(),
            (3, _) => [6u16, VENDOR_ID as u16, 0x1052, 1]
                .into_iter()
                .flat_map(u16::to_le_bytes)
                .collect(),
            (0x11, 0) if self.absolute => bit_field(&[0, 1, 2, 3]),
            (0x11, 0) => bit_field(&[0, 1, 2]),
            // The pointer is a relative mouse with BTN_LEFT/RIGHT/MIDDLE plus,
            // with absolute axes, a pen (BTN_TOUCH is its tip, BTN_STYLUS its
            // barrel; Windows only moves a pen's cursor while the tip is
            // down). vioinput's mouse class claims the mouse buttons and its
            // tablet class the pen ones. The host clicks with the pen until
            // the guest reports a hardware cursor position (serials-display).
            (0x11, 1) => {
                let mut keys: Vec<u16> = (0..128).collect();
                keys.extend([272, 273, 274]);
                if self.absolute {
                    keys.extend([330, 331]);
                }
                bit_field(&keys)
            }
            (0x11, 2) => bit_field(&[0, 1, 8]),
            // ABS_X and ABS_Y, each 0..=32767 (virtio_input_absinfo).
            (0x11, 3) if self.absolute => bit_field(&[0, 1]),
            (0x12, 0 | 1) if self.absolute => [0u32, 32767, 0, 0, 0]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect(),
            _ => Vec::new(),
        }
    }

    fn config_read(&self, offset: u64) -> u64 {
        match offset {
            0x300 => u64::from(self.config_select),
            0x301 => u64::from(self.config_subselect),
            0x302 => self.config_data().len().min(128) as u64,
            0x308..=0x387 => self
                .config_data()
                .get((offset - 0x308) as usize)
                .copied()
                .map_or(0, u64::from),
            _ => 0,
        }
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
            0x12 => 2,
            0x14 => u64::from(self.status),
            0x16 => u64::from(self.queue_select),
            0x15 => 0,
            0x18 => queue.map_or(0, |q| {
                u64::from(if q.size == 0 { QUEUE_SIZE } else { q.size })
            }),
            0x1a => 0xffff,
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
                    eprintln!("virtio-input: status <- {value:#x}");
                }
                self.status = value as u8;
                if self.status == 0 {
                    self.queues = [Queue::default(); 2];
                    self.posted_max = 0;
                    self.mid_report = false;
                    self.driver_features = 0;
                    self.isr = 0;
                    self.interrupt.set(false);
                } else if self.status & 8 != 0 && self.driver_features & FEATURES != FEATURES {
                    // FEATURES_OK is refused without VIRTIO_F_VERSION_1.
                    self.status |= 0x80;
                }
            }
            0x16 => self.queue_select = value as u16,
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
                            "virtio-input: queue {selected} enable={} size={}",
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
            0x300 => self.config_select = value as u8,
            0x301 => self.config_subselect = value as u8,
            _ => {}
        }
    }

    fn process_events_queue(&mut self, mem: &mut dyn GuestMem) {
        let Some(queue) = self.queues.first().copied() else {
            return;
        };
        if !queue.enabled || queue.size == 0 {
            return;
        }
        let Some(available) = read_u16(mem, queue.avail + 2) else {
            return;
        };
        let mut delivered = false;
        let posted = available.wrapping_sub(queue.last_avail);
        self.posted_max = self.posted_max.max(posted);
        // At a report boundary, wait out the gap and for the guest to have
        // consumed the previous report before starting the next.
        if !self.mid_report {
            let since = self.last_report.elapsed();
            if since < REPORT_GAP || (posted < self.posted_max && since < REPORT_WAIT) {
                return;
            }
        }
        // Track the consumed index locally: `queue` is a copy, so reading
        // `queue.last_avail` inside the loop would reuse one buffer for every
        // pending event and flood the used ring.
        let mut last_avail = queue.last_avail;
        while !self.pending.is_empty() && last_avail != available {
            let index = last_avail % queue.size;
            let Some(head) = read_u16(mem, queue.avail + 4 + u64::from(index) * 2) else {
                break;
            };
            if head >= queue.size {
                break;
            }
            let descriptor = queue.desc + u64::from(head) * 16;
            let Some(address) = read_u64(mem, descriptor) else {
                break;
            };
            let Some(length) = read_u32(mem, descriptor + 8) else {
                break;
            };
            let flags = read_u16(mem, descriptor + 12).unwrap_or(0);
            if flags & 2 == 0 || length < 8 {
                break;
            }
            let Some(event) = self.pending.pop_front() else {
                break;
            };
            if trace() {
                eprintln!(
                    "virtio-input: [{}] event type={} code={} value={}",
                    millis(),
                    event.kind,
                    event.code,
                    event.value as i32
                );
            }
            let mut bytes = [0u8; 8];
            bytes[0..2].copy_from_slice(&event.kind.to_le_bytes());
            bytes[2..4].copy_from_slice(&event.code.to_le_bytes());
            bytes[4..8].copy_from_slice(&event.value.to_le_bytes());
            if !mem.write_guest(address, &bytes) {
                self.pending.push_front(event);
                break;
            }
            let used_index = read_u16(mem, queue.used + 2).unwrap_or(0);
            let used_element = queue.used + 4 + u64::from(used_index % queue.size) * 8;
            let mut used = [0u8; 8];
            used[0..4].copy_from_slice(&u32::from(head).to_le_bytes());
            used[4..8].copy_from_slice(&8u32.to_le_bytes());
            if !mem.write_guest(used_element, &used) {
                self.pending.push_front(event);
                break;
            }
            mem.write_guest(queue.used + 2, &used_index.wrapping_add(1).to_le_bytes());
            last_avail = last_avail.wrapping_add(1);
            self.queues[0].last_avail = last_avail;
            delivered = true;
            // One report per call: the next waits for `REPORT_GAP`.
            self.mid_report = event.kind != 0;
            if !self.mid_report {
                self.last_report = std::time::Instant::now();
                break;
            }
        }
        if trace() && (delivered || !self.pending.is_empty()) {
            eprintln!(
                "virtio-input: delivered={delivered} still_pending={} avail_idx={available} last_avail={}",
                self.pending.len(),
                self.queues[0].last_avail
            );
        }
        if delivered {
            self.isr |= 1;
            self.interrupt.set(true);
        }
    }

    fn process_status_queue(&mut self, mem: &mut dyn GuestMem) {
        let Some(queue) = self.queues.get(1).copied() else {
            return;
        };
        if !queue.enabled || queue.size == 0 {
            return;
        }
        let Some(available) = read_u16(mem, queue.avail + 2) else {
            return;
        };
        let mut current = queue;
        while current.last_avail != available {
            let index = current.last_avail % current.size;
            let Some(head) = read_u16(mem, current.avail + 4 + u64::from(index) * 2) else {
                break;
            };
            if head >= current.size {
                break;
            }
            let used_index = read_u16(mem, current.used + 2).unwrap_or(0);
            let used_element = current.used + 4 + u64::from(used_index % current.size) * 8;
            let mut used = [0; 8];
            used[0..4].copy_from_slice(&u32::from(head).to_le_bytes());
            if !mem.write_guest(used_element, &used)
                || !mem.write_guest(current.used + 2, &used_index.wrapping_add(1).to_le_bytes())
            {
                break;
            }
            current.last_avail = current.last_avail.wrapping_add(1);
        }
        self.queues[1] = current;
    }
}

impl MmioDevice for VirtioInput {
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
            // select, subsel, size, reserved, then 128 bytes of data: a key
            // bitmap reaches BTN_LEFT (272) only at byte 34.
            0x300..=0x387 => self.config_read(offset),
            _ => 0,
        };
        value & width_mask(size)
    }

    fn write(&mut self, offset: u64, value: u64, _size: usize) {
        if offset < 0x100 {
            self.common_write(offset, value);
        } else if offset == 0x200 {
            self.isr &= !(value as u8);
            self.interrupt.set(self.isr != 0);
        } else if offset == 0x300 || offset == 0x301 {
            self.common_write(offset, value);
        }
    }

    fn write_with_mem(&mut self, offset: u64, value: u64, size: usize, mem: &mut dyn GuestMem) {
        if (0x100..0x108).contains(&offset) {
            if trace() {
                eprintln!("virtio-input: notify queue {}", (offset - 0x100) / 4);
            }
            match ((offset - 0x100) / 4) as usize {
                0 => self.process_events_queue(mem),
                1 => self.process_status_queue(mem),
                _ => {}
            }
        } else {
            self.write(offset, value, size);
        }
    }

    fn poll(&mut self, mem: &mut dyn GuestMem) {
        if let Ok(mut events) = self.events.lock() {
            self.pending.extend(events.drain(..));
        }
        // vioinput overwrites (does not add) an axis within a report, so a
        // report already partly delivered must not be merged into.
        if !self.mid_report {
            coalesce_motion(&mut self.pending);
        }
        self.process_events_queue(mem);
    }
}

fn millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() % 1_000_000)
}

fn trace() -> bool {
    crate::platform::trace() || crate::env_flag!("SERIALS_TRACE_INPUT")
}

/// Merges runs of complete motion-only reports (REL_X/REL_Y then EV_SYN)
/// into as few reports as the guest's one-byte axes allow, so paced delivery
/// does not fall behind the host pointer.
fn coalesce_motion(pending: &mut VecDeque<serials_display::InputEvent>) {
    let mut out: VecDeque<serials_display::InputEvent> = VecDeque::with_capacity(pending.len());
    // Motion of the last report in `out` if it is a motion-only report.
    let mut open: Option<(i32, i32)> = None;
    let mut group: Vec<serials_display::InputEvent> = Vec::new();
    let flush = |out: &mut VecDeque<serials_display::InputEvent>, dx: i32, dy: i32| {
        for (code, value) in [(0u16, dx), (1, dy)] {
            if value != 0 {
                out.push_back(serials_display::InputEvent {
                    kind: 2,
                    code,
                    value: value as u32,
                });
            }
        }
        out.push_back(serials_display::InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        });
    };
    for event in pending.drain(..) {
        group.push(event);
        if event.kind != 0 {
            continue;
        }
        let motion = group[..group.len() - 1]
            .iter()
            .all(|e| e.kind == 2 && e.code <= 1);
        if motion && group.len() > 1 {
            let (mut dx, mut dy) = (0i32, 0i32);
            for e in &group[..group.len() - 1] {
                if e.code == 0 {
                    dx += e.value as i32
                } else {
                    dy += e.value as i32
                }
            }
            match open {
                Some((ox, oy)) if (ox + dx).abs() <= 127 && (oy + dy).abs() <= 127 => {
                    open = Some((ox + dx, oy + dy));
                }
                _ => {
                    if let Some((ox, oy)) = open {
                        flush(&mut out, ox, oy);
                    }
                    open = Some((dx, dy));
                }
            }
        } else {
            if let Some((ox, oy)) = open.take() {
                flush(&mut out, ox, oy);
            }
            out.extend(group.iter().copied());
        }
        group.clear();
    }
    if let Some((ox, oy)) = open {
        flush(&mut out, ox, oy);
    }
    out.extend(group);
    *pending = out;
}

fn bit_field(codes: &[u16]) -> Vec<u8> {
    let mut bits = vec![0; codes.iter().copied().max().unwrap_or(0) as usize / 8 + 1];
    for code in codes {
        bits[*code as usize / 8] |= 1 << (*code % 8);
    }
    bits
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

    fn device() -> VirtioInput {
        VirtioInput::new(
            Rc::new(Cell::new(0)),
            Rc::new(Cell::new(false)),
            Default::default(),
        )
    }

    #[test]
    fn offers_version_1_and_refuses_features_ok_without_it() {
        let mut input = device();
        input.common_write(0x00, 1);
        assert_eq!(input.common_read(0x04, 4), 1);
        input.common_write(0x14, 0x0b);
        assert_ne!(input.common_read(0x14, 1) & 0x80, 0);
        input.common_write(0x14, 0);
        input.common_write(0x08, 1);
        input.common_write(0x0c, 1);
        input.common_write(0x14, 0x0b);
        assert_eq!(input.common_read(0x14, 1) & 0x80, 0);
    }

    #[test]
    fn reports_queue_size_and_notify_offsets() {
        let mut input = device();
        input.common_write(0x16, 1);
        assert_eq!(input.common_read(0x18, 2), u64::from(QUEUE_SIZE));
        assert_eq!(input.common_read(0x1e, 2), 1);
    }

    struct Ram(Vec<u8>);

    impl GuestMem for Ram {
        fn read_guest(&self, addr: u64, buf: &mut [u8]) -> bool {
            let start = addr as usize;
            buf.copy_from_slice(&self.0[start..start + buf.len()]);
            true
        }

        fn write_guest(&mut self, addr: u64, buf: &[u8]) -> bool {
            let start = addr as usize;
            self.0[start..start + buf.len()].copy_from_slice(buf);
            true
        }
    }

    #[test]
    fn delivers_at_most_one_event_per_posted_buffer() {
        let mut ram = Ram(vec![0; 0x10000]);
        let mut input = device();
        input.queues[0] = Queue {
            size: 4,
            enabled: true,
            desc: 0x1000,
            avail: 0x2000,
            used: 0x3000,
            last_avail: 0,
        };
        // Two buffers posted: descriptors 0 and 1, device-writable, 8 bytes.
        for (i, buffer) in [0x4000u64, 0x4100].into_iter().enumerate() {
            let d = 0x1000 + i * 16;
            ram.0[d..d + 8].copy_from_slice(&buffer.to_le_bytes());
            ram.0[d + 8..d + 12].copy_from_slice(&8u32.to_le_bytes());
            ram.0[d + 12..d + 14].copy_from_slice(&2u16.to_le_bytes());
            ram.0[0x2004 + i * 2..0x2006 + i * 2].copy_from_slice(&(i as u16).to_le_bytes());
        }
        ram.0[0x2002..0x2004].copy_from_slice(&2u16.to_le_bytes());
        for value in 1..=5 {
            input.pending.push_back(serials_display::InputEvent {
                kind: 1,
                code: value,
                value: 1,
            });
        }
        input.process_events_queue(&mut ram);
        assert_eq!(u16::from_le_bytes([ram.0[0x3002], ram.0[0x3003]]), 2);
        assert_eq!(input.queues[0].last_avail, 2);
        assert_eq!(input.pending.len(), 3);
        // Each buffer got a different event.
        assert_eq!(&ram.0[0x4002..0x4004], &1u16.to_le_bytes());
        assert_eq!(&ram.0[0x4102..0x4104], &2u16.to_le_bytes());
        // Once the driver reposts, the next event is delivered.
        ram.0[0x2002..0x2004].copy_from_slice(&3u16.to_le_bytes());
        ram.0[0x2008..0x200a].copy_from_slice(&0u16.to_le_bytes());
        input.process_events_queue(&mut ram);
        assert_eq!(input.pending.len(), 2);
        assert_eq!(input.queues[0].last_avail, 3);
    }

    #[test]
    fn coalesces_motion_reports_but_not_across_buttons() {
        let ev = |kind, code, value: i32| serials_display::InputEvent {
            kind,
            code,
            value: value as u32,
        };
        let mut pending: VecDeque<_> = [
            ev(2, 0, 100),
            ev(2, 1, -5),
            ev(0, 0, 0),
            ev(2, 0, 20),
            ev(0, 0, 0),
            ev(2, 0, 50),
            ev(0, 0, 0),
            ev(1, 272, 1),
            ev(0, 0, 0),
            ev(2, 1, 3),
            ev(0, 0, 0),
        ]
        .into_iter()
        .collect();
        coalesce_motion(&mut pending);
        let got: Vec<(u16, u16, i32)> = pending
            .iter()
            .map(|e| (e.kind, e.code, e.value as i32))
            .collect();
        assert_eq!(
            got,
            vec![
                (2, 0, 120),
                (2, 1, -5),
                (0, 0, 0),
                (2, 0, 50),
                (0, 0, 0),
                (1, 272, 1),
                (0, 0, 0),
                (2, 1, 3),
                (0, 0, 0),
            ]
        );
    }

    #[test]
    fn mouse_buttons_are_readable_through_the_config_window() {
        let mut input = device();
        input.write(0x300, 0x11, 1);
        input.write(0x301, 1, 1);
        let size = input.read(0x302, 1) as usize;
        let bitmap: Vec<u8> = (0..size)
            .map(|i| input.read(0x308 + i as u64, 1) as u8)
            .collect();
        for code in [272usize, 273, 274] {
            assert_ne!(bitmap[code / 8] & (1 << (code % 8)), 0, "button {code}");
        }
    }

    #[test]
    fn advertises_key_and_relative_event_types() {
        let mut input = device();
        input.config_select = 0x11;
        input.config_subselect = 0;
        input.absolute = false;
        assert_eq!(input.config_data(), vec![0b111]);
        input.absolute = true;
        assert_eq!(input.config_data(), vec![0b1111]);
        input.config_subselect = 3;
        assert_eq!(input.config_data(), vec![0b11]);
        input.config_select = 0x12;
        input.config_subselect = 0;
        let info = input.config_data();
        assert_eq!(u32::from_le_bytes(info[4..8].try_into().unwrap()), 32767);
    }
}
