//! The host end of the guest's display: frames from virtio-gpu (or, before
//! the driver has one, the firmware's ramfb) go to the window, the guest's
//! cursor sprite becomes the Mac pointer, and the guest's display follows the
//! window's size.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use serials_display::{CursorShape, DisplayPublisher};

use crate::devices::virtio_gpu::{self, Cursor, Damage, Frame, ScanoutFrame};
use crate::ram::Ram;
use crate::status::OverlayStatus;

/// How often cursor, ramfb and window-size changes are looked at.
const UPDATE_EVERY: Duration = Duration::from_millis(4);
/// How long the window must keep its size before the guest is asked to match.
const RESIZE_SETTLE: Duration = Duration::from_millis(400);
/// The smallest window the guest is resized to.
const MIN_SIZE: (u32, u32) = (640, 480);

/// The shared state of one virtio-gpu, as the display consumes it.
pub struct GpuHandles {
    pub frame: Frame,
    pub cursor: Cursor,
    pub generation: Rc<Cell<u64>>,
    pub cursor_generation: Rc<Cell<u64>>,
    pub damage: Damage,
    pub resize: Rc<Cell<Option<(u32, u32)>>>,
}

pub struct Bridge {
    publisher: DisplayPublisher,
    gpu: Option<GpuHandles>,
    /// The ramfb configuration the firmware's driver wrote through fw_cfg.
    framebuffer: Option<Rc<RefCell<Vec<u8>>>>,
    /// `SERIALS_GPU_SIZE` fixes the guest's size instead of following the window.
    fixed_size: bool,
    /// Whether the driver's cursor position is the image's top-left corner
    /// rather than its hot spot (`SERIALS_CURSOR_POS_CORNER`).
    cursor_pos_is_corner: bool,
    overlay: OverlayStatus,
    last_update: Instant,
    published: u64,
    cursor_published: u64,
    cursor_shape: Option<u64>,
    seen_view: (u32, u32),
    view_changed: Instant,
    requested_view: (u32, u32),
    scratch: Vec<u8>,
    previous: Vec<u8>,
}

impl Bridge {
    pub fn new(
        publisher: DisplayPublisher,
        gpu: Option<GpuHandles>,
        framebuffer: Option<Rc<RefCell<Vec<u8>>>>,
        fixed_size: bool,
    ) -> Self {
        Self {
            publisher,
            gpu,
            framebuffer,
            fixed_size,
            cursor_pos_is_corner: std::env::var_os("SERIALS_CURSOR_POS_CORNER").is_some(),
            overlay: OverlayStatus::default(),
            last_update: Instant::now(),
            published: u64::MAX,
            cursor_published: u64::MAX,
            cursor_shape: None,
            seen_view: (0, 0),
            view_changed: Instant::now(),
            requested_view: (0, 0),
            scratch: Vec::new(),
            previous: Vec::new(),
        }
    }

    /// Called by vCPU 0 on every exit.
    pub fn service(&mut self, ram: &Ram) {
        self.overlay.update(&self.publisher);
        if self.last_update.elapsed() >= UPDATE_EVERY {
            self.publish_cursor();
            if self.gpu_frame_missing()
                && let Some(config) = &self.framebuffer
            {
                publish_framebuffer(
                    &self.publisher,
                    &config.borrow(),
                    ram,
                    &mut self.scratch,
                    &mut self.previous,
                );
            }
            self.last_update = Instant::now();
            self.follow_window();
        }
        self.publish_gpu_frame();
    }

    fn gpu_frame_missing(&self) -> bool {
        self.gpu
            .as_ref()
            .is_none_or(|gpu| gpu.frame.borrow().is_none())
    }

    /// The hardware cursor is drawn by macOS as the Mac pointer; frames go
    /// out without it.
    fn publish_cursor(&mut self) {
        let Some(gpu) = &self.gpu else { return };
        if gpu.cursor_generation.get() == self.cursor_published {
            return;
        }
        self.cursor_published = gpu.cursor_generation.get();
        let sprite = gpu.cursor.borrow();
        let serial = sprite.as_ref().map(|sprite| sprite.serial);
        if serial != self.cursor_shape {
            self.cursor_shape = serial;
            self.publisher
                .publish_cursor(sprite.as_ref().map(|sprite| CursorShape {
                    width: sprite.width,
                    height: sprite.height,
                    hot: sprite.hot,
                    pixels: sprite.pixels.clone(),
                }));
        }
        if let Some(sprite) = sprite.as_ref() {
            let (x, y) = if self.cursor_pos_is_corner {
                (sprite.pos.0 + sprite.hot.0, sprite.pos.1 + sprite.hot.1)
            } else {
                sprite.pos
            };
            self.publisher.report_pointer(x, y);
        }
    }

    /// Makes the guest's display follow the window once it has stopped being
    /// resized.
    fn follow_window(&mut self) {
        let view = self.publisher.view_size();
        if view != self.seen_view {
            self.seen_view = view;
            self.view_changed = Instant::now();
        } else if !self.fixed_size
            && view != self.requested_view
            && view.0 >= MIN_SIZE.0
            && view.1 >= MIN_SIZE.1
            && self.view_changed.elapsed() >= RESIZE_SETTLE
            && let Some(gpu) = &self.gpu
        {
            self.requested_view = view;
            gpu.resize.set(Some(view));
        }
    }

    /// A flushed frame goes out at once (its changed part only); the display
    /// wakes its main thread to show it.
    fn publish_gpu_frame(&mut self) {
        let Some(gpu) = &self.gpu else { return };
        let frame = gpu.frame.borrow();
        let Some(frame) = frame.as_ref() else { return };
        let generation = gpu.generation.get();
        if generation == self.published {
            return;
        }
        let damage = gpu.damage.take();
        let shown = damage.map_or(Some(true), |damage| {
            frame.with_pixels(|pixels| {
                self.publisher.publish_damage(
                    frame.width,
                    frame.height,
                    frame.stride,
                    pixels,
                    frame_damage(frame, damage),
                )
            })
        });
        if shown == Some(false) {
            // Every surface still in use: retry on the next exit.
            if let Some(damage) = damage {
                virtio_gpu::add_damage(&gpu.damage, damage);
            }
        } else {
            self.published = generation;
        }
    }
}

/// The ramfb picture, when the guest changed it since the last one.
fn publish_framebuffer(
    display: &DisplayPublisher,
    config: &[u8],
    ram: &Ram,
    scratch: &mut Vec<u8>,
    previous: &mut Vec<u8>,
) {
    if config.len() < 28 {
        return;
    }
    let address = u64::from_be_bytes(config[0..8].try_into().unwrap());
    let word = |offset| u32::from_be_bytes(config[offset..offset + 4].try_into().unwrap());
    let width = word(16) as usize;
    let height = word(20) as usize;
    let stride = match word(24) as usize {
        0 => width.saturating_mul(4),
        stride => stride,
    };
    if word(8) != u32::from_le_bytes(*b"XR24")
        || width == 0
        || height == 0
        || width > 8192
        || height > 8192
        || stride < width.saturating_mul(4)
    {
        return;
    }
    let Some(length) = stride.checked_mul(height) else {
        return;
    };
    if length > 256 * 1024 * 1024 {
        return;
    }
    scratch.resize(length, 0);
    // Only hand a frame to the display when the guest actually changed it.
    if ram.read(address, scratch)
        && *scratch != *previous
        && display.publish(width, height, stride, scratch)
    {
        std::mem::swap(scratch, previous);
    }
}

/// `damage` (resource pixels, x0 y0 x1 y1) as a rectangle of `frame`
/// (x, y, width, height); `None` for the whole frame.
fn frame_damage(frame: &ScanoutFrame, damage: [u32; 4]) -> Option<[usize; 4]> {
    if damage == virtio_gpu::FULL_DAMAGE {
        return None;
    }
    let fx = (frame.offset % frame.stride) / 4;
    let fy = frame.offset / frame.stride;
    let x0 = (damage[0] as usize).saturating_sub(fx).min(frame.width);
    let y0 = (damage[1] as usize).saturating_sub(fy).min(frame.height);
    let x1 = (damage[2] as usize).saturating_sub(fx).min(frame.width);
    let y1 = (damage[3] as usize).saturating_sub(fy).min(frame.height);
    Some([x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0)])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(offset: usize) -> ScanoutFrame {
        ScanoutFrame {
            width: 100,
            height: 50,
            stride: 1000,
            offset,
            pixels: Rc::new(RefCell::new(Vec::new())),
        }
    }

    #[test]
    fn full_damage_means_the_whole_frame() {
        assert_eq!(frame_damage(&frame(0), virtio_gpu::FULL_DAMAGE), None);
    }

    #[test]
    fn damage_is_clipped_to_the_visible_window_of_the_resource() {
        // The frame starts 10 pixels and 2 rows into the resource.
        let frame = frame(2 * 1000 + 40);
        assert_eq!(frame_damage(&frame, [10, 2, 30, 12]), Some([0, 0, 20, 10]));
        assert_eq!(frame_damage(&frame, [0, 0, 5, 5]), Some([0, 0, 0, 3]));
        assert_eq!(
            frame_damage(&frame, [90, 40, 500, 500]),
            Some([80, 38, 20, 12])
        );
    }
}
