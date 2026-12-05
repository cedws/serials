use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use crate::platform::{GuestMem, MmioDevice};

pub const BAR_SIZE: u64 = 0x1000;
const QUEUE_SIZE: u16 = 256;
const MAX_RESOURCE_SIZE: usize = 256 * 1024 * 1024;
/// VIRTIO_F_VERSION_1 plus VIRTIO_GPU_F_EDID.
const FEATURES: u64 = (1 << 32) | (1 << 1);
const REQUIRED_FEATURES: u64 = 1 << 32;
/// Scanout flushes after which the driver is taken to be fully up (desktop
/// presenting), so a display-change event cannot race its initialisation.
const READY_FLUSHES: u32 = 120;

#[derive(Clone, Copy, Default)]
struct Queue {
    size: u16,
    enabled: bool,
    desc: u64,
    avail: u64,
    used: u64,
    last_avail: u16,
    vector: u16,
}

impl Queue {
    /// A queue as offered to a driver that asked for MSI-X vectors. One that
    /// reads size 0 treats the queue as absent and fails the device.
    #[allow(dead_code)]
    fn offered() -> Self {
        Self {
            size: QUEUE_SIZE,
            vector: 0xffff,
            ..Self::default()
        }
    }
}

#[derive(Default)]
struct Resource {
    width: u32,
    height: u32,
    format: u32,
    /// Shared with the host display, which copies frames straight out of it.
    bytes: Rc<RefCell<Vec<u8>>>,
    backing: Vec<(u64, u32)>,
}

fn trace_enabled() -> bool {
    crate::env_flag!("SERIALS_TRACE_GPU")
}

/// The scanout as the host shows it: a window into the scanout resource's
/// pixels (BGRA rows `stride` bytes apart, starting at `offset`), shared
/// rather than copied on every flush.
pub struct ScanoutFrame {
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub offset: usize,
    pub pixels: Rc<RefCell<Vec<u8>>>,
}

impl ScanoutFrame {
    /// Runs `f` on the visible pixels (`stride * height` bytes from the
    /// first row), if the resource still holds them.
    pub fn with_pixels<R>(&self, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        let pixels = self.pixels.borrow();
        let end = self.offset + self.stride * self.height.saturating_sub(1) + self.width * 4;
        (end <= pixels.len()).then(|| f(&pixels[self.offset..end]))
    }
}

pub type Frame = Rc<RefCell<Option<ScanoutFrame>>>;

/// A changed region of the scanout resource, (x0, y0, x1, y1) in resource
/// pixels; `None` when nothing changed.
pub type Damage = Rc<Cell<Option<[u32; 4]>>>;

pub const FULL_DAMAGE: [u32; 4] = [0, 0, u32::MAX, u32::MAX];

pub fn add_damage(damage: &Damage, rect: [u32; 4]) {
    if rect[0] >= rect[2] || rect[1] >= rect[3] {
        return;
    }
    damage.set(Some(match damage.get() {
        Some(d) => [
            d[0].min(rect[0]),
            d[1].min(rect[1]),
            d[2].max(rect[2]),
            d[3].max(rect[3]),
        ],
        None => rect,
    }));
}

/// The hardware cursor: a BGRA sprite whose top-left corner is at (x, y).
/// `pos` is the position the driver reported (see `refresh_cursor`) and
/// `serial` changes only when the image or hot spot does.
pub struct Sprite {
    pub x: i32,
    pub y: i32,
    pub hot: (i32, i32),
    pub pos: (i32, i32),
    pub serial: u64,
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
}

pub type Cursor = Rc<RefCell<Option<Sprite>>>;

pub struct VirtioGpu {
    base: Rc<Cell<u64>>,
    interrupt: Rc<Cell<bool>>,
    frame: Frame,
    queues: [Queue; 2],
    status: u8,
    /// Echoed back so a driver that insists on MSI-X vectors proceeds; the
    /// device still raises its single interrupt line.
    config_vector: u16,
    isr: u8,
    /// VIRTIO_GPU_EVENT_DISPLAY (bit 0) until the driver clears it.
    events: u32,
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    queue_select: u16,
    resources: HashMap<u32, Resource>,
    scanout: u32,
    scanout_rect: [u32; 4],
    preferred: (u32, u32),
    /// A new size asked for by the host window; applied (and announced to
    /// the driver as a display event) by `poll` once the driver is ready.
    resize: Rc<Cell<Option<(u32, u32)>>>,
    /// Flushes of the scanout resource since the last reset.
    flushes: u32,
    /// Bumped whenever the frame changes.
    generation: Rc<Cell<u64>>,
    /// Bumped whenever the cursor moves or changes.
    cursor_generation: Rc<Cell<u64>>,
    damage: Damage,
    cursor_serial: u64,
    cursor: Cursor,
    cursor_resource: u32,
    cursor_hot: (i32, i32),
    cursor_pos: (i32, i32),
    dump_frames: u32,
}

impl VirtioGpu {
    pub fn new(base: Rc<Cell<u64>>, interrupt: Rc<Cell<bool>>) -> Self {
        Self {
            base,
            interrupt,
            frame: Rc::new(RefCell::new(None)),
            queues: [Queue::default(), Queue::default()],
            status: 0,
            config_vector: 0xffff,
            isr: 0,
            events: 0,
            device_feature_select: 0,
            driver_feature_select: 0,
            driver_features: 0,
            queue_select: 0,
            resources: HashMap::new(),
            scanout: 0,
            scanout_rect: [0, 0, 1280, 800],
            preferred: (1280, 800),
            resize: Rc::new(Cell::new(None)),
            flushes: 0,
            generation: Rc::new(Cell::new(0)),
            cursor_generation: Rc::new(Cell::new(0)),
            damage: Rc::new(Cell::new(None)),
            cursor_serial: 0,
            cursor: Rc::new(RefCell::new(None)),
            cursor_resource: 0,
            cursor_hot: (0, 0),
            cursor_pos: (0, 0),
            dump_frames: 0,
        }
    }

    pub fn resize_request(&self) -> Rc<Cell<Option<(u32, u32)>>> {
        Rc::clone(&self.resize)
    }

    pub fn generation(&self) -> Rc<Cell<u64>> {
        Rc::clone(&self.generation)
    }

    pub fn cursor(&self) -> Cursor {
        Rc::clone(&self.cursor)
    }

    /// What changed in the scanout resource since the host last took it.
    pub fn damage(&self) -> Damage {
        Rc::clone(&self.damage)
    }

    pub fn cursor_generation(&self) -> Rc<Cell<u64>> {
        Rc::clone(&self.cursor_generation)
    }

    /// Rebuilds the shared sprite from the cursor resource and position.
    /// `shape` is set when the image or hot spot may have changed. The
    /// position is placed as QEMU does (the hot spot is at `pos`).
    fn refresh_cursor(&mut self, shape: bool) {
        if shape {
            self.cursor_serial += 1;
        }
        let mut current = self.cursor.borrow_mut();
        let reuse = !shape
            && current
                .as_ref()
                .is_some_and(|sprite| sprite.serial == self.cursor_serial);
        if reuse {
            let sprite = current.as_mut().unwrap();
            sprite.pos = self.cursor_pos;
            sprite.x = self.cursor_pos.0 - sprite.hot.0;
            sprite.y = self.cursor_pos.1 - sprite.hot.1;
        } else {
            *current = self.resources.get(&self.cursor_resource).and_then(|r| {
                (r.bytes.borrow().len() == r.width as usize * r.height as usize * 4).then(|| {
                    Sprite {
                        x: self.cursor_pos.0 - self.cursor_hot.0,
                        y: self.cursor_pos.1 - self.cursor_hot.1,
                        hot: self.cursor_hot,
                        pos: self.cursor_pos,
                        serial: self.cursor_serial,
                        width: r.width as usize,
                        height: r.height as usize,
                        pixels: r.bytes.borrow().clone(),
                    }
                })
            });
        }
        drop(current);
        self.cursor_generation.set(self.cursor_generation.get() + 1);
    }

    pub fn frame(&self) -> Frame {
        Rc::clone(&self.frame)
    }

    fn queue(&self) -> Option<&Queue> {
        self.queues.get(self.queue_select as usize)
    }

    fn queue_mut(&mut self) -> Option<&mut Queue> {
        self.queues.get_mut(self.queue_select as usize)
    }

    fn common_read(&self, offset: u64, size: usize) -> u64 {
        let queue = self.queue();
        let value = match offset {
            0x00 => self.device_feature_select as u64,
            0x04 => match self.device_feature_select {
                0 => FEATURES & 0xffff_ffff,
                1 => FEATURES >> 32,
                _ => 0,
            },
            0x08 => self.driver_feature_select as u64,
            0x0c => {
                (self.driver_features >> (self.driver_feature_select.min(1) * 32)) & 0xffff_ffff
            }
            0x10 => u64::from(self.config_vector),
            0x12 => 2,
            0x14 => u64::from(self.status),
            0x15 => 0,
            0x16 => u64::from(self.queue_select),
            0x18 => queue.map_or(0, |q| u64::from(q.size)),
            0x1a => queue.map_or(0xffff, |q| u64::from(q.vector)),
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

    fn common_write(&mut self, offset: u64, value: u64, size: usize) {
        match offset {
            0x00 if size == 4 => self.device_feature_select = value as u32,
            0x08 if size == 4 => self.driver_feature_select = value as u32,
            0x0c if size == 4 => {
                let shift = self.driver_feature_select.min(1) * 32;
                let mask = 0xffff_ffffu64 << shift;
                self.driver_features =
                    (self.driver_features & !mask) | ((value & 0xffff_ffff) << shift);
            }
            0x14 if size == 1 => {
                let status = value as u8;
                if status == 0 {
                    self.reset();
                } else {
                    self.status = status;
                    if status & 8 != 0
                        && self.driver_features & REQUIRED_FEATURES != REQUIRED_FEATURES
                    {
                        self.status |= 0x80;
                    }
                }
            }
            0x10 if size == 2 => {
                self.config_vector = value as u16;
                // The Windows driver writes a config vector before it sizes
                // its queues; the firmware's driver never does. Offering the
                // queues only then keeps AAVMF's VirtioGpuDxe from attaching
                // and replacing the framebuffer Windows boots on.
                if value as u16 != 0xffff {
                    for queue in &mut self.queues {
                        if queue.size == 0 {
                            queue.size = QUEUE_SIZE;
                        }
                    }
                }
            }
            0x1a if size == 2 => {
                if let Some(queue) = self.queue_mut() {
                    queue.vector = value as u16;
                }
            }
            0x16 if size == 2 => self.queue_select = value as u16,
            0x18 if size == 2 => {
                if let Some(queue) = self.queue_mut() {
                    queue.size = (value as u16).min(QUEUE_SIZE);
                }
            }
            0x1c if size == 2 => {
                if let Some(queue) = self.queue_mut() {
                    queue.enabled = value as u16 == 1 && queue.size != 0;
                }
            }
            0x20..=0x34 if size == 4 => {
                let Some(queue) = self.queue_mut() else {
                    return;
                };
                let field = ((offset - 0x20) / 8) as usize;
                let high = offset & 4 != 0;
                let address = match field {
                    0 => &mut queue.desc,
                    1 => &mut queue.avail,
                    2 => &mut queue.used,
                    _ => return,
                };
                if high {
                    *address = (*address & 0xffff_ffff) | (value << 32);
                } else {
                    *address = (*address & !0xffff_ffff) | value as u32 as u64;
                }
            }
            _ => {}
        }
    }

    fn reset(&mut self) {
        if trace_enabled() {
            eprintln!(
                "virtio-gpu: reset (driver features were {:#x})",
                self.driver_features
            );
        }
        self.status = 0;
        self.config_vector = 0xffff;
        self.isr = 0;
        self.events = 0;
        self.driver_features = 0;
        self.queue_select = 0;
        self.queues = [Queue::default(), Queue::default()];
        self.resources.clear();
        self.flushes = 0;
        self.cursor_resource = 0;
        *self.cursor.borrow_mut() = None;
        *self.frame.borrow_mut() = None;
        self.interrupt.set(false);
    }

    fn process(&mut self, index: usize, mem: &mut dyn GuestMem) {
        let Some(queue) = self.queues.get(index) else {
            return;
        };
        if !queue.enabled || queue.size == 0 || queue.desc == 0 {
            return;
        }
        let avail_index = read_u16(mem, queue.avail + 2);
        let mut processed = 0u16;
        while self.queues[index].last_avail != avail_index && processed < self.queues[index].size {
            let queue = self.queues[index];
            let slot = self.queues[index].last_avail % queue.size;
            let head = read_u16(mem, queue.avail + 4 + u64::from(slot) * 2);
            let Some((request, writable, chain_ok)) = read_chain(mem, &queue, head) else {
                break;
            };
            let response = if chain_ok {
                self.command(index, &request, mem)
            } else {
                response(0x1200)
            };
            if trace_enabled() {
                eprintln!(
                    "virtio-gpu: queue {index} cmd {:#06x} len {} -> {:#06x}",
                    request.get(0..4).map_or(0, |b| get_u32(b, 0)),
                    request.len(),
                    response.get(0..4).map_or(0, |b| get_u32(b, 0)),
                );
            }
            let used_len = write_chain(mem, &writable, &response);
            let used_slot = read_u16(mem, queue.used + 2) % queue.size;
            let mut used = [0u8; 8];
            used[0..4].copy_from_slice(&u32::from(head).to_le_bytes());
            used[4..8].copy_from_slice(&(used_len as u32).to_le_bytes());
            if !mem.write_guest(queue.used + 4 + u64::from(used_slot) * 8, &used) {
                break;
            }
            let next = read_u16(mem, queue.used + 2).wrapping_add(1);
            if !mem.write_guest(queue.used + 2, &next.to_le_bytes()) {
                break;
            }
            self.queues[index].last_avail = self.queues[index].last_avail.wrapping_add(1);
            processed += 1;
        }
        if processed != 0 {
            self.isr |= 1;
            self.interrupt.set(true);
        }
    }

    fn command(&mut self, queue: usize, request: &[u8], mem: &mut dyn GuestMem) -> Vec<u8> {
        if request.len() < 24 {
            return response(0x1200);
        }
        let kind = get_u32(request, 0);
        if queue == 1 {
            // UPDATE_CURSOR (0x0300) and MOVE_CURSOR (0x0301): scanout, x, y,
            // padding at 24; resource, hot_x, hot_y at 40.
            if matches!(kind, 0x0300 | 0x0301) && request.len() >= 56 {
                let pos = (get_u32(request, 28) as i32, get_u32(request, 32) as i32);
                // viogpudo sends a new shape at (0, 0) and the real position
                // with the next move: keep the last one meanwhile.
                if kind == 0x0301 || pos != (0, 0) {
                    self.cursor_pos = pos;
                }
                if kind == 0x0300 {
                    self.cursor_resource = get_u32(request, 40);
                    self.cursor_hot = (get_u32(request, 44) as i32, get_u32(request, 48) as i32);
                }
                if trace_enabled() {
                    eprintln!(
                        "virtio-gpu: cursor {} res {} pos {},{} hot {},{}",
                        if kind == 0x0300 { "update" } else { "move" },
                        self.cursor_resource,
                        self.cursor_pos.0,
                        self.cursor_pos.1,
                        self.cursor_hot.0,
                        self.cursor_hot.1
                    );
                }
                self.refresh_cursor(kind == 0x0300);
            }
            return response(0x1100);
        }
        match kind {
            0x0100 => self.display_info(),
            0x0101 if request.len() >= 40 => {
                let id = get_u32(request, 24);
                let format = get_u32(request, 28);
                let width = get_u32(request, 32);
                let height = get_u32(request, 36);
                let size = (width as usize)
                    .checked_mul(height as usize)
                    .and_then(|n| n.checked_mul(4));
                if id == 0
                    || width == 0
                    || height == 0
                    || width > 8192
                    || height > 8192
                    || !matches!(format, 1..=3)
                    || size.is_none_or(|n| n > MAX_RESOURCE_SIZE)
                {
                    return response(0x1205);
                }
                self.resources.insert(
                    id,
                    Resource {
                        width,
                        height,
                        format,
                        bytes: Rc::new(RefCell::new(vec![0; size.unwrap()])),
                        backing: Vec::new(),
                    },
                );
                response(0x1100)
            }
            0x0102 if request.len() >= 32 => {
                self.resources.remove(&get_u32(request, 24));
                response(0x1100)
            }
            0x0103 if request.len() >= 48 => {
                let scanout = get_u32(request, 40);
                let resource = get_u32(request, 44);
                if scanout != 0 || (resource != 0 && !self.resources.contains_key(&resource)) {
                    return response(0x1205);
                }
                self.scanout = resource;
                self.scanout_rect = [
                    get_u32(request, 24),
                    get_u32(request, 28),
                    get_u32(request, 32),
                    get_u32(request, 36),
                ];
                self.update_frame(mem);
                response(0x1100)
            }
            // RESOURCE_FLUSH: show the (dirty part of the) resource if it is on
            // the scanout. The rectangle is only a dirty region; it must not
            // change the scanout geometry.
            0x0104 if request.len() >= 48 => {
                let id = get_u32(request, 40);
                if !self.resources.contains_key(&id) {
                    return response(0x1203);
                }
                if trace_enabled() {
                    self.dump_frames += 1;
                    if self.dump_frames % 10 == 1
                        && let Some(resource) = self.resources.get(&id)
                    {
                        let mut ppm = format!("P6\n{} {}\n255\n", resource.width, resource.height)
                            .into_bytes();
                        for px in resource.bytes.borrow().as_chunks::<4>().0 {
                            ppm.extend_from_slice(&[px[2], px[1], px[0]]);
                        }
                        let _ = std::fs::write("vm/logs/gpu-frame.ppm", ppm);
                    }
                }
                if id == self.scanout {
                    self.flushes = self.flushes.saturating_add(1);
                    // The flush rectangle is only a hint: what changed is
                    // tracked from the transfers (`damage`).
                    self.show_scanout();
                }
                response(0x1100)
            }
            // TRANSFER_TO_HOST_2D: copy the rectangle from guest memory.
            0x0105 if request.len() >= 56 => {
                let id = get_u32(request, 48);
                let Some(resource) = self.resources.get_mut(&id) else {
                    return response(0x1203);
                };
                let rect = [
                    get_u32(request, 24),
                    get_u32(request, 28),
                    get_u32(request, 32),
                    get_u32(request, 36),
                ];
                let offset = u64::from_le_bytes(request[40..48].try_into().unwrap());
                transfer_rect(resource, mem, rect, offset);
                if id == self.scanout {
                    add_damage(
                        &self.damage,
                        [
                            rect[0],
                            rect[1],
                            rect[0].saturating_add(rect[2]),
                            rect[1].saturating_add(rect[3]),
                        ],
                    );
                }
                if id == self.cursor_resource {
                    self.refresh_cursor(true);
                }
                if trace_enabled() {
                    eprintln!(
                        "virtio-gpu: transfer res {id} rect {},{} {}x{} offset {offset}",
                        rect[0], rect[1], rect[2], rect[3]
                    );
                }
                response(0x1100)
            }
            0x0106 if request.len() >= 32 => {
                let id = get_u32(request, 24);
                let count = get_u32(request, 28) as usize;
                if count > 4096 || request.len() < 32 + count * 16 {
                    return response(0x1205);
                }
                let Some(resource) = self.resources.get_mut(&id) else {
                    return response(0x1203);
                };
                resource.backing.clear();
                for entry in request[32..32 + count * 16].as_chunks::<16>().0 {
                    let address = u64::from_le_bytes(entry[0..8].try_into().unwrap());
                    let length = u32::from_le_bytes(entry[8..12].try_into().unwrap());
                    resource.backing.push((address, length));
                }
                load_backing(resource, mem);
                self.update_frame(mem);
                response(0x1100)
            }
            0x0107 if request.len() >= 32 => {
                if let Some(resource) = self.resources.get_mut(&get_u32(request, 24)) {
                    resource.backing.clear();
                }
                response(0x1100)
            }
            0x0108 => self.display_info(),
            0x010a => self.edid(),
            0x0109 | 0x010b | 0x010c => response(0x1100),
            _ => response(0x1200),
        }
    }

    fn display_info(&self) -> Vec<u8> {
        let mut out = response(0x1101);
        out.resize(24 + 16 * 24, 0);
        let (width, height) = self.preferred;
        out[32..36].copy_from_slice(&width.to_le_bytes());
        out[36..40].copy_from_slice(&height.to_le_bytes());
        out[40..44].copy_from_slice(&1u32.to_le_bytes());
        out
    }

    /// The size the host window prefers; reported through display info and EDID.
    pub fn set_preferred_size(&mut self, width: u32, height: u32) {
        self.preferred = (width.clamp(640, 4095), height.clamp(480, 4095));
    }

    fn edid(&self) -> Vec<u8> {
        let mut out = response(0x1104);
        out.resize(24 + 8 + 1024, 0);
        out[24..28].copy_from_slice(&128u32.to_le_bytes());
        out[32..160].copy_from_slice(&edid_block(self.preferred.0, self.preferred.1));
        out
    }

    fn update_frame(&mut self, mem: &mut dyn GuestMem) {
        if let Some(resource) = self.resources.get_mut(&self.scanout) {
            load_backing(resource, mem);
        }
        add_damage(&self.damage, FULL_DAMAGE);
        self.show_scanout();
    }

    /// Points the host's frame at the scanout resource and bumps the
    /// generation; the host copies the damaged pixels when it publishes.
    fn show_scanout(&mut self) {
        self.generation.set(self.generation.get() + 1);
        let Some(resource) = self.resources.get(&self.scanout) else {
            return;
        };
        let stride = resource.width as usize * 4;
        let x = (self.scanout_rect[0] as usize).min(resource.width as usize);
        let y = (self.scanout_rect[1] as usize).min(resource.height as usize);
        let width = (self.scanout_rect[2] as usize).min(resource.width as usize - x);
        let height = (self.scanout_rect[3] as usize).min(resource.height as usize - y);
        let mut frame = self.frame.borrow_mut();
        let same = frame.as_ref().is_some_and(|f| {
            Rc::ptr_eq(&f.pixels, &resource.bytes) && (f.width, f.height) == (width, height)
        });
        if !same {
            add_damage(&self.damage, FULL_DAMAGE);
            *frame = (width > 0 && height > 0).then(|| ScanoutFrame {
                width,
                height,
                stride,
                offset: y * stride + x * 4,
                pixels: Rc::clone(&resource.bytes),
            });
        }
    }
}

impl MmioDevice for VirtioGpu {
    /// Announces a pending host window size as a display event. viogpudo
    /// recognises a config change only when the ISR reads exactly 3 (as QEMU
    /// raises it), handles it on a worker thread that races its own mode-list
    /// setup, and skips queue completions in that interrupt. So deliver it
    /// only after DRIVER_OK and once the desktop is presenting, with no other
    /// interrupt or display event outstanding. Raising it at the first ISR
    /// read after boot made the guest bugcheck 0x7E in a loop.
    fn poll(&mut self, _mem: &mut dyn GuestMem) {
        if self.status & 4 == 0 || self.flushes < READY_FLUSHES || self.isr != 0 || self.events != 0
        {
            return;
        }
        let Some((width, height)) = self.resize.take() else {
            return;
        };
        let old = self.preferred;
        self.set_preferred_size(width, height);
        if self.preferred == old {
            return;
        }
        if trace_enabled() {
            eprintln!(
                "virtio-gpu: display event {}x{} -> {}x{}",
                old.0, old.1, self.preferred.0, self.preferred.1
            );
        }
        self.events |= 1;
        self.isr = 3;
        self.interrupt.set(true);
    }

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
            // Device config: events_read, events_clear, num_scanouts, num_capsets.
            0x300 => u64::from(self.events),
            0x304 => 0,
            0x308 => 1,
            0x30c => 0,
            _ => 0,
        };
        if trace_enabled() && offset != 0x200 {
            eprintln!(
                "virtio-gpu: read  {offset:#05x} size {size} -> {:#x}",
                value & width_mask(size)
            );
        }
        value & width_mask(size)
    }

    fn write(&mut self, offset: u64, value: u64, size: usize) {
        if trace_enabled() {
            eprintln!("virtio-gpu: write {offset:#05x} size {size} <- {value:#x}");
        }
        if offset < 0x100 {
            self.common_write(offset, value, size);
        } else if offset == 0x304 {
            self.events &= !(value as u32);
        }
    }

    fn write_with_mem(&mut self, offset: u64, value: u64, size: usize, mem: &mut dyn GuestMem) {
        if trace_enabled() {
            eprintln!("virtio-gpu: write {offset:#05x} size {size} <- {value:#x}");
        }
        if offset < 0x100 {
            self.common_write(offset, value, size);
        } else if offset == 0x304 {
            self.events &= !(value as u32);
        } else if (0x100..0x108).contains(&offset) {
            let queue = ((offset - 0x100) / 4) as usize;
            if queue < self.queues.len() {
                self.process(queue, mem);
            }
        }
    }
}

/// A 128-byte EDID 1.4 block whose only mode is `width` x `height` at 60 Hz.
fn edid_block(width: u32, height: u32) -> [u8; 128] {
    let mut e = [0u8; 128];
    e[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
    // Manufacturer "RHT", product 0x1234.
    e[8..10].copy_from_slice(&(((18u16) << 10) | (8 << 5) | 20).to_be_bytes());
    e[10..12].copy_from_slice(&0x1234u16.to_le_bytes());
    e[16] = 1;
    e[17] = 35;
    e[18] = 1;
    e[19] = 4;
    e[20] = 0x80;
    let (hmm, vmm) = (width * 254 / 960, height * 254 / 960);
    e[21] = (hmm / 10).clamp(1, 255) as u8;
    e[22] = (vmm / 10).clamp(1, 255) as u8;
    e[23] = 0x78;
    e[24] = 0x06;
    e[25..35].copy_from_slice(&[0xee, 0x91, 0xa3, 0x54, 0x4c, 0x99, 0x26, 0x0f, 0x50, 0x54]);
    for pair in e[38..54].chunks_mut(2) {
        pair.copy_from_slice(&[1, 1]);
    }
    let (hblank, vblank) = (160u32, 30u32);
    let clock = ((width + hblank) * (height + vblank) * 60 / 10_000).min(0xffff) as u16;
    let d = &mut e[54..72];
    d[0..2].copy_from_slice(&clock.to_le_bytes());
    d[2] = width as u8;
    d[3] = hblank as u8;
    d[4] = ((width >> 8) << 4) as u8 | (hblank >> 8) as u8;
    d[5] = height as u8;
    d[6] = vblank as u8;
    d[7] = ((height >> 8) << 4) as u8 | (vblank >> 8) as u8;
    d[8] = 48;
    d[9] = 32;
    d[10] = (3 << 4) | 5;
    d[12] = hmm as u8;
    d[13] = vmm as u8;
    d[14] = (((hmm >> 8) << 4) | (vmm >> 8)) as u8;
    d[17] = 0x1e;
    e[72..77].copy_from_slice(&[0, 0, 0, 0xfc, 0]);
    e[77..90].copy_from_slice(b"SERIALS Disp\n");
    e[93] = 0x10;
    e[111] = 0x10;
    e[127] = 0u8.wrapping_sub(e[..127].iter().fold(0u8, |a, b| a.wrapping_add(*b)));
    e
}

fn width_mask(size: usize) -> u64 {
    if size >= 8 {
        u64::MAX
    } else {
        (1u64 << (size * 8)) - 1
    }
}

fn get_u32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn response(kind: u32) -> Vec<u8> {
    let mut response = vec![0; 24];
    response[0..4].copy_from_slice(&kind.to_le_bytes());
    response
}

fn read_u16(mem: &dyn GuestMem, address: u64) -> u16 {
    let mut bytes = [0; 2];
    if mem.read_guest(address, &mut bytes) {
        u16::from_le_bytes(bytes)
    } else {
        0
    }
}

fn read_u64(mem: &dyn GuestMem, address: u64) -> Option<u64> {
    let mut bytes = [0; 8];
    mem.read_guest(address, &mut bytes)
        .then(|| u64::from_le_bytes(bytes))
}

fn read_u32(mem: &dyn GuestMem, address: u64) -> Option<u32> {
    let mut bytes = [0; 4];
    mem.read_guest(address, &mut bytes)
        .then(|| u32::from_le_bytes(bytes))
}

/// A descriptor chain: the bytes the device reads, the buffers it may write
/// (address, length), and whether the chain was well formed.
type Chain = (Vec<u8>, Vec<(u64, u32)>, bool);

fn read_chain(mem: &dyn GuestMem, queue: &Queue, head: u16) -> Option<Chain> {
    if head >= queue.size {
        return None;
    }
    let mut request = Vec::new();
    let mut writable = Vec::new();
    let mut index = head;
    let mut valid = true;
    for _ in 0..queue.size {
        let address = queue.desc.checked_add(u64::from(index) * 16)?;
        let descriptor_address = read_u64(mem, address)?;
        let length = read_u32(mem, address + 8)?;
        let flags = read_u16(mem, address + 12);
        let next = read_u16(mem, address + 14);
        if length as usize > MAX_RESOURCE_SIZE {
            return None;
        }
        if flags & 2 != 0 {
            writable.push((descriptor_address, length));
        } else {
            let old_len = request.len();
            let new_len = old_len.checked_add(length as usize)?;
            if new_len > MAX_RESOURCE_SIZE {
                return None;
            }
            request.resize(new_len, 0);
            if !mem.read_guest(descriptor_address, &mut request[old_len..]) {
                valid = false;
            }
        }
        if flags & 1 == 0 {
            return Some((request, writable, valid));
        }
        if next >= queue.size || next == head {
            return None;
        }
        index = next;
    }
    None
}

fn write_chain(mem: &mut dyn GuestMem, writable: &[(u64, u32)], response: &[u8]) -> usize {
    let mut done = 0;
    for (address, length) in writable {
        if done == response.len() {
            break;
        }
        let size = (*length as usize).min(response.len() - done);
        if !mem.write_guest(*address, &response[done..done + size]) {
            break;
        }
        done += size;
    }
    done
}

/// Reads `out.len()` bytes at `offset` from a resource's backing store,
/// which is a list of guest memory segments laid end to end.
fn read_backing(
    backing: &[(u64, u32)],
    mem: &dyn GuestMem,
    mut offset: u64,
    out: &mut [u8],
) -> bool {
    let mut done = 0usize;
    for (address, length) in backing {
        let length = u64::from(*length);
        if offset >= length {
            offset -= length;
            continue;
        }
        let take = ((length - offset) as usize).min(out.len() - done);
        if !mem.read_guest(address + offset, &mut out[done..done + take]) {
            return false;
        }
        done += take;
        offset = 0;
        if done == out.len() {
            return true;
        }
    }
    done == out.len()
}

fn transfer_rect(resource: &mut Resource, mem: &dyn GuestMem, rect: [u32; 4], offset: u64) {
    let [x, y, w, h] = rect.map(|v| v as usize);
    let stride = resource.width as usize * 4;
    if x >= resource.width as usize || y >= resource.height as usize {
        return;
    }
    let w = w.min(resource.width as usize - x);
    let h = h.min(resource.height as usize - y);
    let mut bytes = resource.bytes.borrow_mut();
    // Whole rows are one contiguous run: copy them in one go.
    if x == 0 && w * 4 == stride {
        let at = y * stride;
        if let Some(out) = bytes.get_mut(at..at + h * stride) {
            read_backing(&resource.backing, mem, offset, out);
        }
        return;
    }
    for row in 0..h {
        let at = (y + row) * stride + x * 4;
        let logical = offset + (row * stride) as u64;
        let Some(out) = bytes.get_mut(at..at + w * 4) else {
            break;
        };
        if !read_backing(&resource.backing, mem, logical, out) {
            break;
        }
    }
}

fn load_backing(resource: &mut Resource, mem: &dyn GuestMem) {
    let mut offset = 0usize;
    let mut bytes = resource.bytes.borrow_mut();
    for (address, length) in &resource.backing {
        if offset >= bytes.len() {
            break;
        }
        let size = (*length as usize).min(bytes.len() - offset);
        if !mem.read_guest(*address, &mut bytes[offset..offset + size]) {
            break;
        }
        offset += size;
    }
    let _ = resource.format;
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

    fn command(kind: u32, fields: &[u32]) -> Vec<u8> {
        let mut out = vec![0u8; 24];
        out[0..4].copy_from_slice(&kind.to_le_bytes());
        for field in fields {
            out.extend_from_slice(&field.to_le_bytes());
        }
        out
    }

    fn gpu() -> VirtioGpu {
        VirtioGpu::new(Rc::new(Cell::new(0x1000)), Rc::new(Cell::new(false)))
    }

    #[test]
    fn edid_checksums_and_describes_the_preferred_mode() {
        let mut gpu = gpu();
        gpu.set_preferred_size(1512, 982);
        let reply = gpu.edid();
        assert_eq!(get_u32(&reply, 0), 0x1104);
        let edid = &reply[32..160];
        assert_eq!(edid.iter().fold(0u8, |a, b| a.wrapping_add(*b)), 0);
        let d = &edid[54..72];
        assert_eq!(d[2] as u32 | (((d[4] >> 4) as u32) << 8), 1512);
        assert_eq!(d[5] as u32 | (((d[7] >> 4) as u32) << 8), 982);
    }

    #[test]
    fn flush_of_a_small_rectangle_keeps_the_whole_frame() {
        let mut gpu = gpu();
        let mut ram = Ram(vec![0; 64 * 1024]);
        // 4x4 resource, backing split in two segments at 0x100 and 0x400.
        gpu.command(0, &command(0x0101, &[1, 2, 4, 4]), &mut ram);
        let mut attach = command(0x0106, &[1, 2]);
        for (address, length) in [(0x100u64, 32u32), (0x400, 32)] {
            attach.extend_from_slice(&address.to_le_bytes());
            attach.extend_from_slice(&length.to_le_bytes());
            attach.extend_from_slice(&0u32.to_le_bytes());
        }
        gpu.command(0, &attach, &mut ram);
        gpu.command(0, &command(0x0103, &[0, 0, 4, 4, 0, 1]), &mut ram);
        for (i, byte) in ram.0[0x100..0x120].iter_mut().enumerate() {
            *byte = 0x10 + i as u8;
        }
        for byte in &mut ram.0[0x400..0x420] {
            *byte = 0xee;
        }
        // Transfer everything (offset 0), then flush only pixel (1,1).
        let mut transfer = command(0x0105, &[0, 0, 4, 4]);
        transfer.extend_from_slice(&0u64.to_le_bytes());
        transfer.extend_from_slice(&1u32.to_le_bytes());
        transfer.extend_from_slice(&0u32.to_le_bytes());
        gpu.command(0, &transfer, &mut ram);
        gpu.command(0, &command(0x0104, &[1, 1, 1, 1, 1, 0]), &mut ram);
        let shared = gpu.frame();
        {
            let frame = shared.borrow();
            let frame = frame.as_ref().unwrap();
            assert_eq!(
                (frame.width, frame.height),
                (4, 4),
                "flush must not resize the scanout"
            );
            frame.with_pixels(|pixels| {
                // Rows come from the segments laid end to end.
                assert_eq!(pixels[(4 + 1) * 4], 0x10 + 20);
                assert_eq!(pixels[0], 0x10, "the whole resource is shown on flush");
                // Rows 2 and 3 come from the second segment.
                assert_eq!(pixels[2 * 16], 0xee);
            });
        }
    }

    #[test]
    fn display_event_waits_for_a_running_driver() {
        let mut gpu = gpu();
        let mut ram = Ram(vec![0; 4096]);
        gpu.resize_request().set(Some((1600, 1000)));
        gpu.poll(&mut ram);
        assert_eq!(
            gpu.isr, 0,
            "no event before DRIVER_OK and a presenting desktop"
        );
        gpu.status = 0xf;
        gpu.command(0, &command(0x0101, &[1, 2, 4, 4]), &mut ram);
        gpu.command(0, &command(0x0103, &[0, 0, 4, 4, 0, 1]), &mut ram);
        for _ in 0..READY_FLUSHES {
            gpu.command(0, &command(0x0104, &[0, 0, 4, 4, 1, 0]), &mut ram);
        }
        gpu.isr = 1;
        gpu.poll(&mut ram);
        assert_eq!(gpu.isr, 1, "not while a completion is unread");
        assert_eq!(gpu.read(0x200, 1), 1);
        gpu.poll(&mut ram);
        assert_eq!(gpu.read(0x200, 1), 3, "viogpudo only accepts 3");
        assert_eq!(gpu.read(0x300, 4), 1);
        assert_eq!(gpu.preferred, (1600, 1000));
    }
}
