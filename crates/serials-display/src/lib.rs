//! The guest display window: frames from IOSurfaces on a layer-backed view,
//! and the Mac's keyboard and pointer turned into guest input events.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2::{
    AllocAnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSCursor, NSEvent,
    NSEventMask, NSEventModifierFlags, NSEventType, NSImage, NSResponder, NSScreen, NSTrackingArea,
    NSTrackingAreaOptions, NSView, NSWindow, NSWindowStyleMask,
};
use objc2_core_foundation::{CFData, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_graphics::{
    CGBitmapInfo, CGColor, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage,
};
use objc2_foundation::{
    NSDate, NSDefaultRunLoopMode, NSObject, NSPoint, NSRect, NSRunLoop, NSRunLoopCommonModes,
    NSSize, NSString,
};
use objc2_io_surface::{
    IOSurfaceLockOptions, IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceHeight,
    kIOSurfacePixelFormat, kIOSurfaceWidth,
};
use objc2_quartz_core::{CADisplayLink, CAFrameRateRange, CATransaction, kCAGravityResizeAspect};

mod overlay;
mod pacing;
pub mod pasteboard;
mod shortcuts;

pub use pacing::FrameClock;

static DISPLAY_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn request_display(_: libc::c_int) {
    DISPLAY_REQUESTED.store(true, Ordering::Relaxed);
}

/// Whether the environment variable `$name` is set, read once per use site.
macro_rules! env_flag {
    ($name:literal) => {{
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os($name).is_some())
    }};
}

/// An IOSurface the guest's frames are copied into and the layer shows
/// directly (no CGImage, no upload: WindowServer composites it as is).
struct Surface {
    surface: SurfaceRef,
    /// The region (x0, y0, x1, y1) that changed since this surface was last
    /// written, so a surface only needs the dirty part copied.
    damage: Option<[usize; 4]>,
}

struct SurfaceRef(CFRetained<IOSurfaceRef>);

// SAFETY: IOSurfaces are thread-safe; access to the pixels is serialised by
// the SharedFrame mutex and IOSurfaceLock.
unsafe impl Send for SurfaceRef {}

#[derive(Default)]
struct FrameStats {
    since: Option<Instant>,
    published: u32,
    presented: u32,
    copied: usize,
    wait_total: Duration,
    wait_max: Duration,
    busy: u32,
    last_presented: Option<Instant>,
    intervals: Vec<Duration>,
    copy_total: Duration,
    copy_max: Duration,
}

/// Three surfaces: one on screen, one handed to the main thread, one to
/// write; WindowServer can still hold the previous one for a frame.
const SURFACES: usize = 3;

#[derive(Default)]
struct SharedFrame {
    surfaces: Vec<Surface>,
    surface_size: (usize, usize),
    /// The surface the layer shows, and the newest one written for it.
    displayed: Option<usize>,
    pending: Option<usize>,
    /// When `pending` was first published, and statistics for
    /// SERIALS_TRACE_FRAMES.
    pending_at: Option<Instant>,
    stats: FrameStats,
    /// Size of the latest published frame, kept after the frame is taken for
    /// presentation so pointer coordinates can still be mapped.
    size: (usize, usize),
    /// Size of the image view in guest pixels (points times the scale).
    view: (u32, u32),
    /// The main screen's size in points when the window opened.
    screen: Option<(u32, u32)>,
    /// The guest's hardware cursor image (`None`: hidden), bumped serial.
    cursor: Option<CursorShape>,
    cursor_serial: u64,
    /// Where the guest says its pointer's hot spot is, in guest pixels.
    pointer: Option<(i32, i32)>,
    pointer_serial: u64,
    /// Rolling timing for the debug overlay, and its status lines by label.
    overlay: overlay::Stats,
    status: BTreeMap<String, String>,
}

/// A hardware cursor image: BGRA with straight alpha, `hot` in pixels.
#[derive(Clone)]
pub struct CursorShape {
    pub width: usize,
    pub height: usize,
    pub hot: (i32, i32),
    pub pixels: Vec<u8>,
}

thread_local! {
    /// The NSCursor shown over the view; `None` for a blank one.
    static CURSOR: RefCell<Option<Retained<NSCursor>>> = const { RefCell::new(None) };
    static BLANK: RefCell<Option<Retained<NSCursor>>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy)]
pub struct InputEvent {
    pub kind: u16,
    pub code: u16,
    pub value: u32,
}

pub type InputQueue = Arc<Mutex<VecDeque<InputEvent>>>;

/// Wakes the thread that kicks vCPU 0 when a host-side producer (input,
/// the network, the serial console) has data for a device.
#[derive(Default)]
pub struct Waker {
    pending: AtomicBool,
    /// vCPU 0 was kicked and has not polled its devices since: later data
    /// will be seen by that poll, so no further kick is needed.
    kicked: AtomicBool,
    thread: Mutex<Option<std::thread::Thread>>,
}

impl Waker {
    pub fn wake(&self) {
        self.pending.store(true, Ordering::Release);
        if let Ok(thread) = self.thread.lock()
            && let Some(thread) = thread.as_ref()
        {
            thread.unpark();
        }
    }

    /// Makes `wake` unpark the calling thread.
    pub fn register(&self) {
        if let Ok(mut thread) = self.thread.lock() {
            *thread = Some(std::thread::current());
        }
    }

    /// Whether vCPU 0 needs a kick: `wake` was called since the last check
    /// and no kick is still waiting for vCPU 0 to poll.
    pub fn kick_due(&self) -> bool {
        self.pending.swap(false, Ordering::AcqRel) && !self.kicked.swap(true, Ordering::AcqRel)
    }

    /// vCPU 0 is about to poll its devices: data arriving from now on needs
    /// a new kick.
    pub fn polled(&self) {
        self.kicked.store(false, Ordering::Release);
    }
}

/// NSApp, for posting the event that wakes the main thread for a new frame
/// from the VMM thread.
#[derive(Clone, Copy)]
struct AppRef(*const AnyObject);

// SAFETY: only used for -[NSApplication postEvent:atStart:], which Apple
// documents as callable from any thread; NSApp lives as long as the process.
unsafe impl Send for AppRef {}
unsafe impl Sync for AppRef {}

impl Default for AppRef {
    fn default() -> Self {
        Self(std::ptr::null())
    }
}

impl AppRef {
    /// Posts an application-defined event so the main thread's pump returns
    /// and presents the frame now rather than at its next timeout.
    fn post_wake_event(self) {
        if self.0.is_null() {
            return;
        }
        autoreleasepool(|_| {
            let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
                NSEventType::ApplicationDefined,
                NSPoint::ZERO,
                NSEventModifierFlags::empty(),
                0.0,
                0,
                None,
                0,
                0,
                0,
            );
            if let Some(event) = event {
                // SAFETY: see AppRef; the event is a valid NSEvent.
                unsafe {
                    let app = &*self.0;
                    let _: () = msg_send![app, postEvent: &*event, atStart: false];
                }
            }
        });
    }
}

#[derive(Clone, Default)]
pub struct DisplayPublisher {
    shared: Arc<Mutex<SharedFrame>>,
    input: InputQueue,
    pointer: InputQueue,
    wake: Arc<Waker>,
    app: AppRef,
    /// A wake-up event is in the main thread's queue.
    frame_posted: Arc<AtomicBool>,
    clock: Arc<FrameClock>,
    overlay: Arc<AtomicBool>,
}

struct ViewState {
    clock: Arc<FrameClock>,
    wake: Arc<Waker>,
}

define_class!(
    /// The window's content view: takes keyboard focus and shows the guest's
    /// cursor (or a blank one) over its whole area.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "SERIALSInputView"]
    #[ivars = ViewState]
    struct InputView;

    impl InputView {
        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(displayTick:))]
        fn display_tick(&self, _link: &CADisplayLink) {
            if self.ivars().clock.tick() {
                self.ivars().wake.wake();
            }
        }

        #[unsafe(method(resetCursorRects))]
        fn reset_cursor_rects(&self) {
            self.addCursorRect_cursor(self.bounds(), &current_cursor());
        }
    }
);

impl InputView {
    fn new(mtm: MainThreadMarker, frame: NSRect, state: ViewState) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(state);
        // SAFETY: NSView's designated initialiser.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }
}

pub struct NativeDisplay {
    shared: Arc<Mutex<SharedFrame>>,
    app: Retained<NSApplication>,
    window: Retained<NSWindow>,
    view: Retained<InputView>,
    display_link: Retained<CADisplayLink>,
    frame_posted: Arc<AtomicBool>,
    input: InputQueue,
    /// Pointer events for the USB tablet (absolute position, buttons, wheel).
    pointer: InputQueue,
    /// Fractional wheel steps from precise (trackpad) scrolling.
    scroll: f64,
    wake: Arc<Waker>,
    /// Set when a key is pressed while Command is held, so a lone Command
    /// tap (which becomes the Windows key) can be told from a shortcut.
    cmd_used: bool,
    /// Mac shortcuts rewritten for the guest and still held: (Mac key, its
    /// rewrite, what to undo on release).
    rewritten: Vec<(u16, shortcuts::Rewrite, shortcuts::Undo)>,
    /// Where the guest's pointer is believed to be, in guest pixels, when the
    /// guest has a relative mouse; `None` until it has been homed.
    guest_pos: Option<(i32, i32)>,
    /// The guest has a hardware cursor: macOS draws it, and its reported
    /// position keeps `guest_pos` honest so clicks can be mouse buttons.
    hw_cursor: bool,
    cursor_serial: u64,
    pointer_serial: u64,
    /// The last pointer position sent (0..=32767) and when.
    target: Option<(u32, u32)>,
    last_move: Instant,
    /// The guest's latest reported position, when it last changed, and
    /// whether it has been compared with `guest_pos` yet.
    reported: Option<(i32, i32)>,
    reported_at: Instant,
    reported_checked: bool,
    /// The debug overlay, whether it shows, when its text was last
    /// refreshed, and whether the toggle key is down (its release is
    /// swallowed too).
    overlay: Option<overlay::Layer>,
    overlay_visible: Arc<AtomicBool>,
    overlay_refreshed: Instant,
    overlay_key: bool,
}

impl Drop for NativeDisplay {
    fn drop(&mut self) {
        self.display_link.invalidate();
    }
}

impl DisplayPublisher {
    pub fn refresh_clock(&self) -> Arc<FrameClock> {
        Arc::clone(&self.clock)
    }

    pub fn frame_requested(&self) -> bool {
        self.clock.request().is_some()
    }

    /// Publishes a whole frame (rows `stride` bytes apart; the last row
    /// may end after `width * 4` bytes). False if no surface was free.
    pub fn publish(&self, width: usize, height: usize, stride: usize, pixels: &[u8]) -> bool {
        self.publish_damage(width, height, stride, pixels, None)
    }

    /// Publishes a frame of which only `damage` (x, y, width, height; `None`
    /// for all of it) changed since the last call. Only the changed part is
    /// copied, into a surface the compositor shows without another copy.
    /// False if every surface is still in use: call again (the damage is
    /// remembered).
    pub fn publish_damage(
        &self,
        width: usize,
        height: usize,
        stride: usize,
        pixels: &[u8],
        damage: Option<[usize; 4]>,
    ) -> bool {
        let Some(length) = frame_length(width, height, stride) else {
            return true;
        };
        if length > pixels.len() || width == 0 || width > 8192 || height > 8192 {
            return true;
        }
        self.publish_with(width, height, damage, false, |surface, damage| {
            let mut copied = 0;
            if let Some([x0, y0, x1, y1]) = damage {
                copied = (x1 - x0) * (y1 - y0) * 4;
                // SAFETY: the surface is width x height BGRA, locked while
                // written, and the rows read lie inside `pixels` (checked above).
                unsafe {
                    let s = surface;
                    s.lock(IOSurfaceLockOptions::empty(), std::ptr::null_mut());
                    let base = s.base_address().as_ptr().cast::<u8>();
                    let row = s.bytes_per_row();
                    for y in y0..y1 {
                        let src = pixels.as_ptr().add(y * stride + x0 * 4).cast::<u32>();
                        let dst = base.add(y * row + x0 * 4).cast::<u32>();
                        // The guest leaves the X byte undefined; the surface is
                        // BGRA, so make every pixel opaque.
                        for i in 0..x1 - x0 {
                            dst.add(i).write(src.add(i).read_unaligned() | 0xff00_0000);
                        }
                    }
                    s.unlock(IOSurfaceLockOptions::empty(), std::ptr::null_mut());
                }
            }
            Ok(copied)
        })
        .unwrap_or(true)
    }

    fn publish_with(
        &self,
        width: usize,
        height: usize,
        damage: Option<[usize; 4]>,
        immediate: bool,
        copy: impl FnOnce(&IOSurfaceRef, Option<[usize; 4]>) -> Result<usize, String>,
    ) -> Result<bool, String> {
        let Ok(mut shared) = self.shared.lock() else {
            return Ok(true);
        };
        if shared.surface_size != (width, height) || shared.surfaces.is_empty() {
            let mut surfaces = Vec::new();
            for _ in 0..SURFACES {
                let Some(surface) = create_surface(width, height) else {
                    return Ok(true);
                };
                // New surfaces hold nothing yet: all of them needs copying.
                surfaces.push(Surface {
                    surface: SurfaceRef(surface),
                    damage: Some([0, 0, width, height]),
                });
            }
            shared.surfaces = surfaces;
            shared.surface_size = (width, height);
            shared.displayed = None;
            shared.pending = None;
        }
        let rect = match damage {
            Some([x, y, w, h]) => {
                let x0 = x.min(width);
                let y0 = y.min(height);
                [
                    x0,
                    y0,
                    x.saturating_add(w).min(width),
                    y.saturating_add(h).min(height),
                ]
            }
            None => [0, 0, width, height],
        };
        if rect[0] < rect[2] && rect[1] < rect[3] {
            for surface in &mut shared.surfaces {
                surface.damage = Some(match surface.damage {
                    Some(d) => [
                        d[0].min(rect[0]),
                        d[1].min(rect[1]),
                        d[2].max(rect[2]),
                        d[3].max(rect[3]),
                    ],
                    None => rect,
                });
            }
        }
        let Some(request) = self
            .clock
            .request()
            .or_else(|| immediate.then(|| self.clock.refresh_count()))
        else {
            return Ok(false);
        };
        // A frame not yet taken by the main thread can simply be updated;
        // otherwise any surface off screen that WindowServer has let go of.
        let target = shared.pending.or_else(|| {
            (0..shared.surfaces.len())
                .find(|&i| Some(i) != shared.displayed && !shared.surfaces[i].surface.0.is_in_use())
        });
        let Some(target) = target else {
            shared.stats.busy += 1;
            shared.overlay.busy(Instant::now());
            self.clock.wait();
            return Ok(false);
        };
        let copy_started = Instant::now();
        let surface = &mut shared.surfaces[target];
        let damage = surface.damage.take();
        let copied = match copy(&surface.surface.0, damage) {
            Ok(copied) => copied,
            Err(error) => {
                surface.damage = damage;
                return Err(error);
            }
        };
        shared.pending = Some(target);
        shared.pending_at = Some(Instant::now());
        shared.stats.published += 1;
        shared.stats.copied += copied;
        let elapsed = copy_started.elapsed();
        shared.stats.copy_total += elapsed;
        shared.stats.copy_max = shared.stats.copy_max.max(elapsed);
        shared.overlay.publish(Instant::now(), elapsed, copied);
        shared.size = (width, height);
        self.clock.publish(request);
        drop(shared);
        if !self.frame_posted.swap(true, Ordering::AcqRel) {
            self.app.post_wake_event();
        }
        Ok(true)
    }

    /// Replaces the guest's hardware cursor image (`None` hides it).
    pub fn publish_cursor(&self, shape: Option<CursorShape>) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.cursor = shape;
            shared.cursor_serial = shared.cursor_serial.wrapping_add(1);
        }
    }

    /// Records where the guest's pointer hot spot is, in guest pixels.
    pub fn report_pointer(&self, x: i32, y: i32) {
        if let Ok(mut shared) = self.shared.lock()
            && shared.pointer != Some((x, y))
        {
            shared.pointer = Some((x, y));
            shared.pointer_serial = shared.pointer_serial.wrapping_add(1);
        }
    }

    /// The size the guest should have to fill the window: the view's size in
    /// points, times the backing scale when `SERIALS_RETINA` is set.
    pub fn view_size(&self) -> (u32, u32) {
        self.shared.lock().map_or((0, 0), |shared| shared.view)
    }

    /// The main screen's size in points, as it was when the window opened.
    pub fn screen_size(&self) -> Option<(u32, u32)> {
        self.shared.lock().ok().and_then(|shared| shared.screen)
    }

    pub fn input_queue(&self) -> InputQueue {
        Arc::clone(&self.input)
    }

    /// Pointer events for the USB tablet (see `tablet_pointer`).
    pub fn pointer_queue(&self) -> InputQueue {
        Arc::clone(&self.pointer)
    }

    /// The last second of presented-frame statistics as one line (the
    /// overlay's `present` and `publish` rows), for benchmark logs.
    pub fn present_stats_line(&self) -> String {
        let Ok(mut shared) = self.shared.lock() else {
            return String::new();
        };
        let s = shared.overlay.summary(Instant::now());
        format!(
            "present {:5.1} fps  {:6.2} ms avg  p95 {:6.2}  max {:6.2}  \
             publish {}/s copy {:5.2} avg  busy {}",
            s.fps, s.interval_avg, s.interval_p95, s.interval_max, s.publishes, s.copy_avg, s.busy
        )
    }

    /// Whether the debug overlay is showing, so status producers can skip
    /// work while it is hidden.
    pub fn overlay_visible(&self) -> bool {
        self.overlay.load(Ordering::Relaxed)
    }

    /// Sets the overlay line labelled `label` (empty text removes it).
    pub fn set_status(&self, label: &str, text: String) {
        if let Ok(mut shared) = self.shared.lock() {
            if text.is_empty() {
                shared.status.remove(label);
            } else {
                shared.status.insert(label.to_owned(), text);
            }
        }
    }

    pub fn wake_flag(&self) -> Arc<Waker> {
        Arc::clone(&self.wake)
    }
}

/// Titled, closable, miniaturizable and resizable.
fn window_style() -> NSWindowStyleMask {
    NSWindowStyleMask::Titled
        | NSWindowStyleMask::Closable
        | NSWindowStyleMask::Miniaturizable
        | NSWindowStyleMask::Resizable
}

/// The window's content rect filling the main screen's visible frame, and
/// the matching view bounds; 1024x768 without a screen.
fn initial_window(mtm: MainThreadMarker) -> (NSRect, NSRect) {
    let fallback = NSRect::new(NSPoint::ZERO, NSSize::new(1024.0, 768.0));
    let Some(screen) = NSScreen::mainScreen(mtm) else {
        return (fallback, fallback);
    };
    let rect =
        NSWindow::contentRectForFrameRect_styleMask(screen.visibleFrame(), window_style(), mtm);
    if rect.size.width < 640.0 || rect.size.height < 480.0 {
        return (fallback, fallback);
    }
    (rect, NSRect::new(NSPoint::ZERO, rect.size))
}

impl NativeDisplay {
    /// Opens the window. Must be called on the main thread, which then
    /// calls `pump` in a loop.
    pub fn open() -> Result<(Self, DisplayPublisher), String> {
        let mtm = MainThreadMarker::new().ok_or("the display must be opened on the main thread")?;
        unsafe {
            libc::signal(
                libc::SIGWINCH,
                request_display as *const () as libc::sighandler_t,
            );
        }
        autoreleasepool(|_| {
            let app = NSApplication::sharedApplication(mtm);
            app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
            app.finishLaunching();
            // Fill the screen's usable area (below the menu bar, beside the
            // Dock), so the guest starts at the size it will be shown at.
            let (frame, bounds) = initial_window(mtm);
            // SAFETY: a fresh window; it is never closed by us, and AppKit
            // must not release it on close since we hold it.
            let window = unsafe {
                let window = NSWindow::initWithContentRect_styleMask_backing_defer(
                    mtm.alloc(),
                    frame,
                    window_style(),
                    NSBackingStoreType::Buffered,
                    false,
                );
                window.setReleasedWhenClosed(false);
                window
            };
            let title = std::env::var("SERIALS_VM_NAME")
                .map(|name| format!("Serials Guest Display — {name}"))
                .unwrap_or_else(|_| "Serials Guest Display".into());
            window.setTitle(&NSString::from_str(&title));
            let wake = Arc::new(Waker::default());
            let clock = Arc::new(FrameClock::default());
            let view = InputView::new(
                mtm,
                bounds,
                ViewState {
                    clock: Arc::clone(&clock),
                    wake: Arc::clone(&wake),
                },
            );
            let display_link =
                unsafe { view.displayLinkWithTarget_selector(&view, sel!(displayTick:)) };
            unsafe {
                display_link.setPreferredFrameRateRange(CAFrameRateRange {
                    minimum: 60.0,
                    maximum: 60.0,
                    preferred: 60.0,
                });
                display_link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes);
            }
            // Layer-backed view: frames are IOSurfaces set as the layer's
            // contents, scaled (aspect-fit, black bars) by the compositor.
            view.setWantsLayer(true);
            if let Some(layer) = view.layer() {
                // SAFETY: a QuartzCore constant.
                layer.setContentsGravity(unsafe { kCAGravityResizeAspect });
                layer.setOpaque(true);
                layer.setBackgroundColor(Some(&CGColor::new_generic_gray(0.0, 1.0)));
            }
            let overlay = view
                .layer()
                .map(|layer| overlay::Layer::new(&layer, retina_scale(&window)));
            window.setContentView(Some(&view));
            window.setAcceptsMouseMovedEvents(true);
            window.makeFirstResponder(Some(&view));
            // Pointer moves only reach the key window of the active app unless a
            // tracking area asks for them; without this the guest cursor
            // follows clicks but not plain movement while another app is active.
            // SAFETY: the owner is the view, which outlives the area.
            let tracking = unsafe {
                NSTrackingArea::initWithRect_options_owner_userInfo(
                    NSTrackingArea::alloc(),
                    bounds,
                    NSTrackingAreaOptions::MouseMoved
                        | NSTrackingAreaOptions::ActiveAlways
                        | NSTrackingAreaOptions::InVisibleRect,
                    Some(&view),
                    None,
                )
            };
            view.addTrackingArea(&tracking);
            window.makeKeyAndOrderFront(None);
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
            let scale = retina_scale(&window);
            let screen = NSScreen::mainScreen(mtm).map(|screen| {
                let frame = screen.frame();
                (frame.size.width as u32, frame.size.height as u32)
            });
            let shared = Arc::new(Mutex::new(SharedFrame {
                view: (
                    (bounds.size.width * scale) as u32,
                    (bounds.size.height * scale) as u32,
                ),
                screen,
                ..SharedFrame::default()
            }));
            let input = Arc::new(Mutex::new(VecDeque::new()));
            let pointer = Arc::new(Mutex::new(VecDeque::new()));
            let frame_posted = Arc::new(AtomicBool::new(false));
            let overlay_visible = Arc::new(AtomicBool::new(env_flag!("SERIALS_OVERLAY")));
            if let Some(layer) = &overlay {
                layer.set_visible(overlay_visible.load(Ordering::Relaxed));
            }
            let publisher = DisplayPublisher {
                overlay: Arc::clone(&overlay_visible),
                shared: Arc::clone(&shared),
                input: Arc::clone(&input),
                pointer: Arc::clone(&pointer),
                wake: Arc::clone(&wake),
                app: AppRef(Retained::as_ptr(&app).cast()),
                frame_posted: Arc::clone(&frame_posted),
                clock,
            };
            Ok((
                Self {
                    shared,
                    app,
                    window,
                    view,
                    display_link,
                    frame_posted,
                    input,
                    pointer,
                    scroll: 0.0,
                    wake,
                    cmd_used: false,
                    rewritten: Vec::new(),
                    guest_pos: None,
                    hw_cursor: false,
                    cursor_serial: 0,
                    pointer_serial: 0,
                    target: None,
                    last_move: Instant::now(),
                    reported: None,
                    reported_at: Instant::now(),
                    reported_checked: true,
                    overlay,
                    overlay_visible,
                    overlay_refreshed: Instant::now() - Duration::from_secs(1),
                    overlay_key: false,
                },
                publisher,
            ))
        })
    }

    /// Handles window events and shows the newest frame. Waits up to 8 ms
    /// for an event; a published frame posts one, so it is shown at once.
    pub fn pump(&mut self) {
        autoreleasepool(|_| {
            if DISPLAY_REQUESTED.swap(false, Ordering::Relaxed) {
                self.window.deminiaturize(None);
                self.window.makeKeyAndOrderFront(None);
                self.app.activate();
            }
            // SAFETY: a Foundation constant.
            let mode = unsafe { NSDefaultRunLoopMode };
            let mut until = NSDate::dateWithTimeIntervalSinceNow(0.008);
            while let Some(event) = self.app.nextEventMatchingMask_untilDate_inMode_dequeue(
                NSEventMask::Any,
                Some(&until),
                mode,
                true,
            ) {
                // Drain whatever else is queued without waiting again.
                until = NSDate::distantPast();
                if event.r#type() == NSEventType::ApplicationDefined {
                    self.frame_posted.store(false, Ordering::Release);
                    continue;
                }
                // Key events belong to the guest: AppKit would only beep.
                if !self.capture_input(&event) {
                    self.app.sendEvent(&event);
                }
            }
            self.app.updateWindows();
            let bounds = self.view.bounds();
            let scale = retina_scale(&self.window);
            if let Ok(mut shared) = self.shared.lock() {
                shared.view = (
                    (bounds.size.width * scale) as u32,
                    (bounds.size.height * scale) as u32,
                );
            }
            self.update_cursor();
            self.correct_pointer();
            self.present();
            self.refresh_overlay();
        });
    }

    /// Redraws the overlay text four times a second while it shows.
    fn refresh_overlay(&mut self) {
        let Some(layer) = &self.overlay else {
            return;
        };
        if !self.overlay_visible.load(Ordering::Relaxed)
            || self.overlay_refreshed.elapsed() < Duration::from_millis(250)
        {
            return;
        }
        self.overlay_refreshed = Instant::now();
        let scale = retina_scale(&self.window);
        let text = {
            let Ok(mut shared) = self.shared.lock() else {
                return;
            };
            let summary = shared.overlay.summary(Instant::now());
            overlay::text(
                &summary,
                &overlay::Context {
                    guest: shared.size,
                    view: shared.view,
                    scale,
                    status: &shared.status,
                },
            )
        };
        layer.update(&text, self.view.bounds(), scale);
    }

    /// The overlay toggle (Control+Option+Command+I): consumes the key
    /// press and its release so the guest sees neither.
    fn overlay_toggle(&mut self, kind: usize, key: u16, flags: usize) -> bool {
        if key != overlay::TOGGLE_KEY {
            return false;
        }
        if kind == 10 && flags & overlay::TOGGLE_MODIFIERS == overlay::TOGGLE_MODIFIERS {
            self.overlay_key = true;
            let visible = !self.overlay_visible.load(Ordering::Relaxed);
            self.overlay_visible.store(visible, Ordering::Relaxed);
            if let Some(layer) = &self.overlay {
                layer.set_visible(visible);
            }
            // Draw the text at once rather than at the next refresh.
            self.overlay_refreshed = Instant::now() - Duration::from_secs(1);
            return true;
        }
        if kind == 11 && self.overlay_key {
            self.overlay_key = false;
            return true;
        }
        false
    }

    /// Puts the newest published surface on the layer. Done under the lock
    /// so the publisher never writes a surface between being chosen here and
    /// reaching the screen.
    fn present(&self) {
        let Ok(mut shared) = self.shared.lock() else {
            return;
        };
        let Some(index) = shared.pending.take() else {
            return;
        };
        if let Some(layer) = self.view.layer() {
            let surface: &CFType = &shared.surfaces[index].surface.0;
            CATransaction::begin();
            CATransaction::setDisableActions(true);
            // SAFETY: an IOSurface is valid layer contents.
            unsafe { layer.setContents(Some(surface.as_ref())) };
            CATransaction::commit();
            CATransaction::flush();
        }
        shared.displayed = Some(index);
        shared.overlay.present(Instant::now());
        if trace_frames() {
            let now = Instant::now();
            let wait = shared
                .pending_at
                .take()
                .map_or(Duration::ZERO, |at| now - at);
            let stats = &mut shared.stats;
            if let Some(previous) = stats.last_presented.replace(now) {
                stats.intervals.push(now - previous);
            }
            stats.presented += 1;
            stats.wait_total += wait;
            stats.wait_max = stats.wait_max.max(wait);
            let since = *stats.since.get_or_insert(now);
            if now - since >= Duration::from_secs(1) {
                stats.intervals.sort_unstable();
                let interval = |percent: usize| {
                    let index = (stats.intervals.len() * percent)
                        .div_ceil(100)
                        .saturating_sub(1);
                    stats
                        .intervals
                        .get(index)
                        .copied()
                        .unwrap_or_default()
                        .as_secs_f64()
                        * 1000.0
                };
                eprintln!(
                    "display: {} published, {} submitted, wait avg {:.2} ms \
                     max {:.2} ms, copied {:.1} MB, busy {}, copy avg {:.2} \
                     max {:.2} ms, interval p50 {:.2} p95 {:.2} max {:.2} ms",
                    stats.published,
                    stats.presented,
                    stats.wait_total.as_secs_f64() * 1000.0 / f64::from(stats.presented),
                    stats.wait_max.as_secs_f64() * 1000.0,
                    stats.copied as f64 / 1e6,
                    stats.busy,
                    stats.copy_total.as_secs_f64() * 1000.0 / f64::from(stats.published),
                    stats.copy_max.as_secs_f64() * 1000.0,
                    interval(50),
                    interval(95),
                    interval(100),
                );
                *stats = FrameStats {
                    since: Some(now),
                    last_presented: Some(now),
                    ..FrameStats::default()
                };
            }
        } else {
            shared.pending_at = None;
        }
    }

    /// Sends a mouse event to the USB tablet: the absolute position with
    /// every move and click, so the guest pointer cannot drift. Presses
    /// outside the image are ignored; releases always go through so no
    /// button stays down.
    fn tablet_event(&mut self, event: &NSEvent, kind: usize) {
        let position = self.absolute_position(event);
        let down = matches!(kind, 1 | 3 | 25);
        if position.is_none() && (down || matches!(kind, 5..=7 | 22 | 27)) {
            return;
        }
        if let Some((x, y)) = position {
            self.push_pointer(3, 0, x);
            self.push_pointer(3, 1, y);
        }
        match kind {
            1..=4 | 25 | 26 => {
                let code = match event.buttonNumber() {
                    0 => 272,
                    1 => 273,
                    2 => 274,
                    3 => 275,
                    4 => 276,
                    _ => return self.push_pointer(0, 0, 0),
                };
                self.push_pointer(1, code, u32::from(down));
            }
            22 => {
                let delta = event.scrollingDeltaY();
                // Trackpads report pixels, wheels report lines (detents).
                let steps = if event.hasPreciseScrollingDeltas() {
                    self.scroll += delta / 12.0;
                    let whole = self.scroll.trunc();
                    self.scroll -= whole;
                    whole
                } else {
                    delta.round()
                };
                if steps != 0.0 {
                    self.push_pointer(2, 8, steps as i32 as u32);
                }
            }
            _ => {}
        }
        self.push_pointer(0, 0, 0);
    }

    fn push_pointer(&self, kind: u16, code: u16, value: u32) {
        if trace_input() {
            eprintln!(
                "display: pointer type={kind} code={code} value={}",
                value as i32
            );
        }
        if let Ok(mut pointer) = self.pointer.lock()
            && pointer.len() < 4096
        {
            pointer.push_back(InputEvent { kind, code, value });
            self.wake.wake();
        }
    }

    /// Shows a new guest cursor image as the Mac pointer over the view.
    fn update_cursor(&mut self) {
        let update = self.shared.lock().ok().and_then(|shared| {
            (shared.cursor_serial != self.cursor_serial)
                .then(|| (shared.cursor_serial, shared.cursor.clone(), shared.size))
        });
        let Some((serial, shape, frame)) = update else {
            return;
        };
        self.cursor_serial = serial;
        self.hw_cursor = true;
        let bounds = self.view.bounds();
        // Points per guest pixel, as the layer's aspect-fit scaling draws it.
        let scale = if frame.0 > 0 && frame.1 > 0 {
            (bounds.size.width / frame.0 as f64).min(bounds.size.height / frame.1 as f64)
        } else {
            1.0
        };
        let cursor = shape.and_then(|shape| ns_cursor(&shape, scale));
        CURSOR.with(|current| *current.borrow_mut() = cursor);
        self.window.invalidateCursorRectsForView(&self.view);
        // Cursor rects only apply on the next move; show it now if the
        // pointer is over the view.
        let point = self.window.mouseLocationOutsideOfEventStream();
        if point.x >= 0.0
            && point.y >= 0.0
            && point.x <= bounds.size.width
            && point.y <= bounds.size.height
        {
            current_cursor().set();
        }
    }

    /// Re-aims the guest's relative mouse when its reported position drifted
    /// from where the host believes it is (lost or clamped motion). The guest
    /// can take well over 100 ms to apply motion, so only a report that has
    /// stopped changing, with no host motion since, is trusted: correcting to
    /// a stale one adds the motion still in flight as new drift.
    fn correct_pointer(&mut self) {
        let report = self
            .shared
            .lock()
            .ok()
            .map(|shared| (shared.pointer_serial, shared.pointer, shared.size));
        let Some((serial, pointer, size)) = report else {
            return;
        };
        if serial != self.pointer_serial {
            self.pointer_serial = serial;
            self.reported = pointer;
            self.reported_at = Instant::now();
            self.reported_checked = false;
            return;
        }
        let settle = Duration::from_millis(300);
        if self.reported_checked
            || self.reported_at.elapsed() < settle
            || self.last_move.elapsed() < settle
        {
            return;
        }
        self.reported_checked = true;
        let (Some(reported), Some(believed), Some(target)) =
            (self.reported, self.guest_pos, self.target)
        else {
            return;
        };
        if reported.0 < 0
            || reported.1 < 0
            || reported.0 >= size.0 as i32
            || reported.1 >= size.1 as i32
        {
            return;
        }
        if (reported.0 - believed.0).abs() > 1 || (reported.1 - believed.1).abs() > 1 {
            if trace_input() {
                eprintln!(
                    "display: pointer drifted: guest at {reported:?}, host believed {believed:?}"
                );
            }
            self.guest_pos = Some(reported);
            self.move_guest_to(target);
        }
    }

    /// Clicks are mouse buttons once the guest's reported position keeps the
    /// relative pointer honest; otherwise (or with `SERIALS_PEN_CLICKS`) a pen
    /// tap at the exact position.
    fn mouse_clicks(&self) -> bool {
        self.hw_cursor && !env_flag!("SERIALS_PEN_CLICKS")
    }

    /// Returns true when the event was a keyboard event and is consumed.
    fn capture_input(&mut self, event: &NSEvent) -> bool {
        let kind = event.r#type().0;
        if kind == 10 || kind == 11 {
            let key = event.keyCode();
            // Windows repeats held keys itself.
            if kind == 10 && event.isARepeat() {
                return true;
            }
            self.cmd_used = true;
            let flags = event.modifierFlags().0;
            if self.overlay_toggle(kind, key, flags) {
                return true;
            }
            // Mac editing shortcuts (Command+Left is Home, ...) are rewritten.
            if kind == 10 {
                if let Some(rewrite) = shortcuts::rewrite(key, flags, cmd_is_win()) {
                    let (events, undo) = shortcuts::press(rewrite, flags, cmd_is_win());
                    for (code, down) in events {
                        self.push_key(code, down);
                    }
                    self.rewritten.retain(|held| held.0 != key);
                    self.rewritten.push((key, rewrite, undo));
                    return true;
                }
            } else if let Some(at) = self.rewritten.iter().position(|held| held.0 == key) {
                let (_, rewrite, undo) = self.rewritten.remove(at);
                for (code, down) in shortcuts::release(rewrite, &undo, flags, cmd_is_win()) {
                    self.push_key(code, down);
                }
                return true;
            }
            // Control+Option+Delete sends Ctrl+Alt+Del (both already held).
            let mapped = if key == 51 && flags & 0x1 != 0 && flags & 0x20 != 0 {
                Some(111)
            } else {
                mac_key(key)
            };
            if let Some(code) = mapped {
                self.push_input(InputEvent {
                    kind: 1,
                    code,
                    value: u32::from(kind == 10),
                });
                self.push_input(InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0,
                });
            }
            return true;
        }
        if kind == 12 {
            // flagsChanged: modifier keys arrive as state, not key down/up.
            let key = event.keyCode();
            let flags = event.modifierFlags().0;
            let (Some(code), mask) = (
                mac_key(key),
                match key {
                    56 => 0x2,
                    60 => 0x4,
                    59 => 0x1,
                    62 => 0x2000,
                    58 => 0x20,
                    61 => 0x40,
                    55 => 0x8,
                    54 => 0x10,
                    57 => 0x1_0000,
                    _ => 0,
                },
            ) else {
                return true;
            };
            if mask == 0 {
                return true;
            }
            let down = flags & mask != 0;
            if matches!(key, 54 | 55) && !cmd_is_win() {
                // Command is Control for shortcuts; tapped alone it is the
                // Windows key (Start menu).
                if down {
                    self.cmd_used = false;
                }
                self.push_key(code, down);
                if !down && !self.cmd_used {
                    self.push_key(125, true);
                    self.push_key(125, false);
                }
                return true;
            }
            // Caps Lock reports its latched state; tap it on every change.
            let presses: &[u32] = if key == 57 {
                &[1, 0]
            } else if down {
                &[1]
            } else {
                &[0]
            };
            for value in presses {
                self.push_input(InputEvent {
                    kind: 1,
                    code,
                    value: *value,
                });
                self.push_input(InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0,
                });
            }
            return true;
        }
        if tablet_pointer() && matches!(kind, 1..=7 | 22 | 25..=27) {
            self.tablet_event(event, kind);
            return false;
        }
        let absolute = !env_flag!("SERIALS_RELATIVE_MOUSE");
        if absolute && self.mouse_clicks() && matches!(kind, 1 | 2 | 3 | 4 | 25 | 26) {
            // A real button press where the (corrected) relative pointer is.
            let position = self.absolute_position(event);
            if position.is_none() && matches!(kind, 1 | 3 | 25) {
                return false;
            }
            if let Some(position) = position {
                self.move_guest_to(position);
            }
            let code = match event.buttonNumber() {
                0 => 272,
                1 => 273,
                2 => 274,
                _ => return false,
            };
            self.push_key(code, matches!(kind, 1 | 3 | 25));
            return false;
        }
        if absolute && matches!(kind, 1 | 2 | 3 | 4 | 25 | 26) {
            // The guest sees a relative mouse for hover and a pen for clicks:
            // a click is the pen touching down at the pointer's position.
            // Clicks on the title bar or outside the image never reach the
            // guest, but a release always goes through, or a drag that ends
            // outside the view would leave the pen down.
            let position = self.absolute_position(event);
            if position.is_none() && matches!(kind, 1 | 3 | 25) {
                return false;
            }
            if let Some(position) = position {
                self.push_absolute(position);
                self.note_guest_position(position);
            }
            let down = matches!(kind, 1 | 3 | 25);
            let codes: &[u16] = match event.buttonNumber() {
                0 => &[330],
                1 => &[331, 330],
                _ => return false,
            };
            if down {
                for code in codes {
                    self.push_key(*code, true);
                }
            } else {
                for code in codes.iter().rev() {
                    self.push_key(*code, false);
                }
            }
            return false;
        }
        if !absolute
            && matches!(kind, 1 | 3 | 25)
            && let Some(position) = self.absolute_position(event)
        {
            self.move_guest_to(position);
        }
        if matches!(kind, 1 | 2 | 3 | 4 | 25 | 26) {
            let button = event.buttonNumber();
            let code = match button {
                0 => 272,
                1 => 273,
                2 => 274,
                _ => return false,
            };
            self.push_key(code, matches!(kind, 1 | 3 | 25));
            return false;
        }
        if kind == 8 {
            // The pointer re-entered the view: forget where the guest's is.
            self.guest_pos = None;
        }
        if matches!(kind, 5 | 6 | 7 | 27) {
            if let Some(position) = self.absolute_position(event) {
                self.move_guest_to(position);
            }
            return false;
        }
        if kind == 22 {
            let delta = event.scrollingDeltaY() as i32;
            if delta != 0 {
                self.push_input(InputEvent {
                    kind: 2,
                    code: 8,
                    value: delta as u32,
                });
                self.push_input(InputEvent {
                    kind: 0,
                    code: 0,
                    value: 0,
                });
            }
        }
        false
    }

    /// Maps the pointer position of a mouse event to the guest's 0..=32767
    /// absolute axes, undoing the view's proportional letterboxing. Returns
    /// `None` when the pointer is outside the image view.
    fn absolute_position(&self, event: &NSEvent) -> Option<(u32, u32)> {
        let point = event.locationInWindow();
        let bounds = self.view.bounds();
        let (view_w, view_h) = (bounds.size.width, bounds.size.height);
        if view_w <= 0.0 || view_h <= 0.0 {
            return None;
        }
        if point.x < 0.0 || point.x > view_w || point.y < 0.0 || point.y > view_h {
            return None;
        }
        let (guest_w, guest_h) = self
            .shared
            .lock()
            .ok()
            .map(|shared| (shared.size.0 as f64, shared.size.1 as f64))
            .filter(|(w, h)| *w > 0.0 && *h > 0.0)
            .unwrap_or((view_w, view_h));
        let scale = (view_w / guest_w).min(view_h / guest_h);
        let (margin_x, margin_y) = (
            (view_w - guest_w * scale) / 2.0,
            (view_h - guest_h * scale) / 2.0,
        );
        // AppKit's y axis points up; the guest's points down.
        let x = ((point.x - margin_x) / scale / guest_w).clamp(0.0, 1.0);
        let y = ((view_h - point.y - margin_y) / scale / guest_h).clamp(0.0, 1.0);
        Some(((x * 32767.0) as u32, (y * 32767.0) as u32))
    }

    /// Moves a relative-mouse guest's pointer to `position` (0..=32767 on
    /// each axis) with relative reports. Needs pointer acceleration off in
    /// the guest. After a re-entry the pointer is first slammed into the
    /// top-left corner so the guess is exact.
    /// Records where an absolute (pen) report put the guest's pointer.
    fn note_guest_position(&mut self, position: (u32, u32)) {
        let (width, height) = self.shared.lock().map_or((0, 0), |shared| {
            (shared.size.0 as i32, shared.size.1 as i32)
        });
        if width > 0 && height > 0 {
            self.guest_pos = Some((
                (f64::from(position.0) / 32767.0 * f64::from(width - 1)).round() as i32,
                (f64::from(position.1) / 32767.0 * f64::from(height - 1)).round() as i32,
            ));
        }
    }

    fn move_guest_to(&mut self, position: (u32, u32)) {
        let (width, height) = self.shared.lock().map_or((0, 0), |shared| {
            (shared.size.0 as i32, shared.size.1 as i32)
        });
        if width <= 0 || height <= 0 {
            return;
        }
        let target = (
            (f64::from(position.0) / 32767.0 * f64::from(width - 1)).round() as i32,
            (f64::from(position.1) / 32767.0 * f64::from(height - 1)).round() as i32,
        );
        self.target = Some(position);
        self.last_move = Instant::now();
        let mut current = match self.guest_pos {
            Some(current) => current,
            None => {
                self.move_relative(-width - 200, -height - 200);
                (0, 0)
            }
        };
        self.move_relative(target.0 - current.0, target.1 - current.1);
        current = target;
        self.guest_pos = Some(current);
    }

    /// Sends a relative motion in chunks the guest's report size can hold.
    fn move_relative(&self, mut dx: i32, mut dy: i32) {
        while dx != 0 || dy != 0 {
            let (sx, sy) = (dx.clamp(-120, 120), dy.clamp(-120, 120));
            for (code, value) in [(0u16, sx), (1, sy)] {
                if value != 0 {
                    self.push_input(InputEvent {
                        kind: 2,
                        code,
                        value: value as u32,
                    });
                }
            }
            self.push_input(InputEvent {
                kind: 0,
                code: 0,
                value: 0,
            });
            dx -= sx;
            dy -= sy;
        }
    }

    fn push_key(&self, code: u16, down: bool) {
        self.push_input(InputEvent {
            kind: 1,
            code,
            value: u32::from(down),
        });
        self.push_input(InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        });
    }

    fn push_absolute(&self, position: (u32, u32)) {
        self.push_input(InputEvent {
            kind: 3,
            code: 0,
            value: position.0,
        });
        self.push_input(InputEvent {
            kind: 3,
            code: 1,
            value: position.1,
        });
        self.push_input(InputEvent {
            kind: 0,
            code: 0,
            value: 0,
        });
    }

    fn push_input(&self, event: InputEvent) {
        if trace_input() {
            let millis = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() % 1_000_000);
            eprintln!(
                "display: [{millis}] input event type={} code={} value={}",
                event.kind, event.code, event.value as i32
            );
        }
        if let Ok(mut input) = self.input.lock()
            && input.len() < 4096
        {
            input.push_back(event);
            self.wake.wake();
        }
    }
}

fn mac_key(code: u16) -> Option<u16> {
    Some(match code {
        0 => 30,
        1 => 31,
        2 => 32,
        3 => 33,
        4 => 35,
        5 => 34,
        6 => 44,
        7 => 45,
        8 => 46,
        9 => 47,
        11 => 48,
        12 => 16,
        13 => 17,
        14 => 18,
        15 => 19,
        16 => 21,
        17 => 20,
        18 => 2,
        19 => 3,
        20 => 4,
        21 => 5,
        22 => 7,
        23 => 6,
        24 => 13,
        25 => 10,
        26 => 8,
        27 => 12,
        28 => 9,
        29 => 11,
        30 => 27,
        31 => 24,
        32 => 22,
        33 => 26,
        34 => 23,
        35 => 25,
        36 => 28,
        37 => 38,
        38 => 36,
        39 => 40,
        40 => 37,
        41 => 39,
        42 => 43,
        50 => 41,
        10 => 86,
        43 => 51,
        44 => 53,
        45 => 49,
        46 => 50,
        47 => 52,
        48 => 15,
        49 => 57,
        51 => 14,
        53 => 1,
        54 => {
            if cmd_is_win() {
                126
            } else {
                97
            }
        }
        55 => {
            if cmd_is_win() {
                125
            } else {
                29
            }
        }
        56 => 42,
        57 => 58,
        58 => 56,
        59 => 29,
        60 => 54,
        61 => 100,
        62 => 97,
        // Function row, editing block and keypad.
        122 => 59,
        120 => 60,
        99 => 61,
        118 => 62,
        96 => 63,
        97 => 64,
        98 => 65,
        100 => 66,
        101 => 67,
        109 => 68,
        103 => 87,
        111 => 88,
        114 => 110,
        115 => 102,
        116 => 104,
        117 => 111,
        119 => 107,
        121 => 109,
        65 => 83,
        67 => 55,
        69 => 78,
        71 => 69,
        75 => 98,
        76 => 96,
        78 => 74,
        81 => 117,
        82 => 82,
        83 => 79,
        84 => 80,
        85 => 81,
        86 => 75,
        87 => 76,
        88 => 77,
        89 => 71,
        91 => 72,
        92 => 73,
        123 => 105,
        124 => 106,
        125 => 108,
        126 => 103,
        _ => return None,
    })
}

/// Backing pixels per point when `SERIALS_RETINA` is set, else 1.
fn retina_scale(window: &NSWindow) -> f64 {
    if env_flag!("SERIALS_RETINA") {
        window.backingScaleFactor()
    } else {
        1.0
    }
}

/// The pointer is the USB tablet unless `SERIALS_VIRTIO_MOUSE` (or the older
/// `SERIALS_RELATIVE_MOUSE`) asks for the virtio-input mouse.
fn tablet_pointer() -> bool {
    !env_flag!("SERIALS_VIRTIO_MOUSE") && !env_flag!("SERIALS_RELATIVE_MOUSE")
}

fn trace_input() -> bool {
    env_flag!("SERIALS_TRACE") || env_flag!("SERIALS_TRACE_INPUT")
}

fn trace_frames() -> bool {
    env_flag!("SERIALS_TRACE_FRAMES")
}

/// Command acts as Control (so Cmd+C copies in Windows) unless
/// `SERIALS_CMD_AS_WIN` is set, which makes it the Windows key.
fn cmd_is_win() -> bool {
    env_flag!("SERIALS_CMD_AS_WIN")
}

/// The cursor to show over the view: the guest's, or a blank one while the
/// guest draws its own pointer or has hidden it.
fn current_cursor() -> Retained<NSCursor> {
    if let Some(cursor) = CURSOR.with(|cursor| cursor.borrow().clone()) {
        return cursor;
    }
    BLANK.with(|blank| {
        blank
            .borrow_mut()
            .get_or_insert_with(|| {
                let image = NSImage::initWithSize(NSImage::alloc(), NSSize::new(1.0, 1.0));
                NSCursor::initWithImage_hotSpot(NSCursor::alloc(), &image, NSPoint::ZERO)
            })
            .clone()
    })
}

/// An NSCursor from a guest cursor, drawn `scale` points per guest pixel
/// (so it matches the guest's size on screen).
fn ns_cursor(shape: &CursorShape, scale: f64) -> Option<Retained<NSCursor>> {
    let len = shape.width * shape.height * 4;
    if shape.width == 0 || shape.height == 0 || shape.pixels.len() < len {
        return None;
    }
    // Premultiply: CoreGraphics draws premultiplied BGRA.
    let mut pixels = shape.pixels[..len].to_vec();
    for px in pixels.as_chunks_mut::<4>().0 {
        let alpha = u32::from(px[3]);
        for c in &mut px[..3] {
            *c = (u32::from(*c) * alpha / 255) as u8;
        }
    }
    let data = CFData::from_bytes(&pixels);
    let provider = CGDataProvider::with_cf_data(Some(&data))?;
    let space = CGColorSpace::new_device_rgb()?;
    // kCGBitmapByteOrder32Little | kCGImageAlphaPremultipliedFirst
    // SAFETY: `decode` is null; the provider holds width * height pixels.
    let image = unsafe {
        CGImage::new(
            shape.width,
            shape.height,
            8,
            32,
            shape.width * 4,
            Some(&space),
            CGBitmapInfo(0x2002),
            Some(&provider),
            std::ptr::null(),
            false,
            CGColorRenderingIntent::RenderingIntentDefault,
        )
    }?;
    let size = NSSize::new(shape.width as f64 * scale, shape.height as f64 * scale);
    let image = NSImage::initWithCGImage_size(NSImage::alloc(), &image, size);
    let hotspot = NSPoint::new(
        f64::from(shape.hot.0) * scale,
        f64::from(shape.hot.1) * scale,
    );
    Some(NSCursor::initWithImage_hotSpot(
        NSCursor::alloc(),
        &image,
        hotspot,
    ))
}

/// A `width` x `height` BGRA IOSurface.
fn create_surface(width: usize, height: usize) -> Option<CFRetained<IOSurfaceRef>> {
    let values = [
        CFNumber::new_i32(width as i32),
        CFNumber::new_i32(height as i32),
        CFNumber::new_i32(4),
        CFNumber::new_i32(u32::from_be_bytes(*b"BGRA") as i32),
    ];
    // SAFETY: IOSurface's property-name constants.
    let keys: [&CFString; 4] = unsafe {
        [
            kIOSurfaceWidth,
            kIOSurfaceHeight,
            kIOSurfaceBytesPerElement,
            kIOSurfacePixelFormat,
        ]
    };
    let values: Vec<&CFNumber> = values.iter().map(|value| &**value).collect();
    let properties = CFDictionary::from_slices(&keys, &values);
    // SAFETY: the dictionary holds IOSurface creation properties.
    unsafe { IOSurfaceRef::new(properties.as_opaque()) }
}

fn frame_length(width: usize, height: usize, stride: usize) -> Option<usize> {
    stride
        .checked_mul(height.checked_sub(1)?)?
        .checked_add(width.checked_mul(4)?)
}

#[cfg(test)]
mod waker_tests {
    use super::Waker;

    #[test]
    fn a_wake_asks_for_one_kick_until_the_devices_are_polled() {
        let waker = Waker::default();
        assert!(!waker.kick_due());
        waker.wake();
        assert!(waker.kick_due());
        // Further data before vCPU 0 polls needs no second kick.
        waker.wake();
        assert!(!waker.kick_due());
        waker.polled();
        waker.wake();
        assert!(waker.kick_due());
    }
}
