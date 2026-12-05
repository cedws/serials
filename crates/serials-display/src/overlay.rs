//! The debug overlay: frame timing and status lines drawn in the window's
//! top-left corner, toggled with Control+Option+Command+I (the key never
//! reaches the guest).
//!
//! The text is a `CATextLayer` above the guest image, composited by
//! WindowServer like the image itself: frames are not touched, and the
//! overlay costs nothing while hidden. Timing is gathered all the time
//! (a timestamp per frame), so the first view already has a full window.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write;
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_core_foundation::{CFString, CFType, CGPoint, CGRect, CGSize};
use objc2_core_graphics::CGColor;
use objc2_foundation::NSString;
use objc2_quartz_core::{CALayer, CATextLayer, CATransaction};

/// The macOS key code of `I` and the device-independent modifier bits
/// (Control, Option, Command) of the toggle.
pub const TOGGLE_KEY: u16 = 34;
pub const TOGGLE_MODIFIERS: usize = (1 << 18) | (1 << 19) | (1 << 20);
pub const TOGGLE_NAME: &str = "⌃⌥⌘I";

/// How far back rates and percentiles look.
const WINDOW: Duration = Duration::from_secs(1);
/// Frame intervals kept for the sparkline.
const HISTORY: usize = 48;
/// The sparkline's full scale: anything slower is a full bar.
const SPARK_MS: f64 = 50.0;

/// Rolling display statistics, recorded as frames are published and shown.
#[derive(Default)]
pub struct Stats {
    /// Presentation times and the interval since the previous one (ms).
    presents: VecDeque<(Instant, f64)>,
    history: VecDeque<f64>,
    last_present: Option<Instant>,
    /// Publish times, copy time (ms) and bytes copied.
    publishes: VecDeque<(Instant, f64, usize)>,
    busy: VecDeque<Instant>,
}

/// A summary of the last [`WINDOW`].
#[derive(Debug, Default, PartialEq)]
pub struct Summary {
    pub fps: f64,
    pub interval_avg: f64,
    pub interval_p95: f64,
    pub interval_max: f64,
    pub history: Vec<f64>,
    pub idle: bool,
    pub publishes: usize,
    pub copy_avg: f64,
    pub copy_max: f64,
    pub copied_mb: f64,
    pub busy: usize,
}

fn prune<T>(queue: &mut VecDeque<T>, now: Instant, at: impl Fn(&T) -> Instant) {
    while queue
        .front()
        .is_some_and(|item| now.duration_since(at(item)) > WINDOW)
    {
        queue.pop_front();
    }
}

impl Stats {
    pub fn present(&mut self, now: Instant) {
        if let Some(previous) = self.last_present.replace(now) {
            let interval = now.duration_since(previous).as_secs_f64() * 1000.0;
            self.presents.push_back((now, interval));
            self.history.push_back(interval);
            if self.history.len() > HISTORY {
                self.history.pop_front();
            }
        }
        prune(&mut self.presents, now, |item| item.0);
    }

    pub fn publish(&mut self, now: Instant, copy: Duration, bytes: usize) {
        self.publishes
            .push_back((now, copy.as_secs_f64() * 1000.0, bytes));
        prune(&mut self.publishes, now, |item| item.0);
    }

    pub fn busy(&mut self, now: Instant) {
        self.busy.push_back(now);
        prune(&mut self.busy, now, |item| *item);
    }

    pub fn summary(&mut self, now: Instant) -> Summary {
        prune(&mut self.presents, now, |item| item.0);
        prune(&mut self.publishes, now, |item| item.0);
        prune(&mut self.busy, now, |item| *item);
        let mut intervals: Vec<f64> = self.presents.iter().map(|item| item.1).collect();
        intervals.sort_by(f64::total_cmp);
        let percentile = |p: usize| {
            let index = (intervals.len() * p).div_ceil(100).saturating_sub(1);
            intervals.get(index).copied().unwrap_or(0.0)
        };
        let count = intervals.len();
        let copies: Vec<f64> = self.publishes.iter().map(|item| item.1).collect();
        Summary {
            fps: count as f64 / WINDOW.as_secs_f64(),
            interval_avg: if count == 0 {
                0.0
            } else {
                intervals.iter().sum::<f64>() / count as f64
            },
            interval_p95: percentile(95),
            interval_max: percentile(100),
            history: self.history.iter().copied().collect(),
            idle: self
                .last_present
                .is_none_or(|last| now.duration_since(last) > WINDOW),
            publishes: copies.len(),
            copy_avg: if copies.is_empty() {
                0.0
            } else {
                copies.iter().sum::<f64>() / copies.len() as f64
            },
            copy_max: copies.iter().copied().fold(0.0, f64::max),
            copied_mb: self.publishes.iter().map(|item| item.2).sum::<usize>() as f64 / 1e6,
            busy: self.busy.len(),
        }
    }
}

/// Frame intervals as a bar per frame, `SPARK_MS` full scale.
pub fn sparkline(intervals: &[f64]) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    intervals
        .iter()
        .map(|&ms| {
            let level = (ms / SPARK_MS * BARS.len() as f64).ceil() as usize;
            BARS[level.clamp(1, BARS.len()) - 1]
        })
        .collect()
}

/// What the overlay shows besides the frame statistics.
pub struct Context<'a> {
    pub guest: (usize, usize),
    pub view: (u32, u32),
    pub scale: f64,
    /// Lines from other parts of the VMM, by label.
    pub status: &'a BTreeMap<String, String>,
}

/// The overlay's text: one labelled line per subject.
pub fn text(summary: &Summary, context: &Context<'_>) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Serials debug            {TOGGLE_NAME} hides");
    if summary.idle {
        let _ = writeln!(out, "present  idle (no frame for 1 s)");
    } else {
        let _ = writeln!(
            out,
            "present  {:5.1} fps  {:6.2} ms avg  p95 {:6.2}  max {:6.2}",
            summary.fps, summary.interval_avg, summary.interval_p95, summary.interval_max
        );
    }
    let _ = writeln!(
        out,
        "frames   {}  (0–{SPARK_MS:.0} ms)",
        sparkline(&summary.history)
    );
    let _ = writeln!(
        out,
        "publish  {:3}/s  copy {:5.2} avg {:5.2} max ms  {:6.1} MB/s  busy {}",
        summary.publishes, summary.copy_avg, summary.copy_max, summary.copied_mb, summary.busy
    );
    let _ = writeln!(
        out,
        "guest    {}×{}  view {}×{} @{}x",
        context.guest.0, context.guest.1, context.view.0, context.view.1, context.scale
    );
    for (label, line) in context.status {
        let _ = writeln!(out, "{label:<8} {line}");
    }
    out.truncate(out.trim_end().len());
    out
}

/// The overlay's layers: a translucent panel holding the text.
pub struct Layer {
    panel: Retained<CALayer>,
    text: Retained<CATextLayer>,
}

const PADDING: f64 = 8.0;
const MARGIN: f64 = 12.0;

impl Layer {
    /// Adds the (hidden) overlay above `parent`'s contents.
    pub fn new(parent: &CALayer, scale: f64) -> Self {
        let panel = CALayer::new();
        panel.setBackgroundColor(Some(&CGColor::new_generic_gray(0.0, 0.65)));
        panel.setCornerRadius(6.0);
        panel.setHidden(true);
        panel.setZPosition(1.0);
        let text = CATextLayer::new();
        let font = CFString::from_str("Menlo");
        let font: &CFType = &font;
        // SAFETY: a font name is a valid `font` value.
        unsafe { text.setFont(Some(font)) };
        text.setFontSize(11.0);
        text.setForegroundColor(Some(&CGColor::new_generic_gray(1.0, 1.0)));
        text.setWrapped(false);
        text.setContentsScale(scale);
        panel.setContentsScale(scale);
        panel.addSublayer(&text);
        parent.addSublayer(&panel);
        Self { panel, text }
    }

    pub fn set_visible(&self, visible: bool) {
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        self.panel.setHidden(!visible);
        CATransaction::commit();
    }

    /// Shows `text` in the top-left corner of `bounds` (points, origin at
    /// the bottom left as in the view's layer).
    pub fn update(&self, text: &str, bounds: CGRect, scale: f64) {
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        let string = NSString::from_str(text);
        let string: &AnyObject = &string;
        // SAFETY: an NSString is a valid `string` value.
        unsafe { self.text.setString(Some(string)) };
        self.text.setContentsScale(scale);
        let size = self.text.preferredFrameSize();
        self.text.setFrame(CGRect::new(
            CGPoint::new(PADDING, PADDING),
            CGSize::new(size.width, size.height),
        ));
        let panel = CGSize::new(size.width + 2.0 * PADDING, size.height + 2.0 * PADDING);
        self.panel.setFrame(CGRect::new(
            CGPoint::new(
                bounds.origin.x + MARGIN,
                bounds.origin.y + bounds.size.height - panel.height - MARGIN,
            ),
            panel,
        ));
        CATransaction::commit();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_sixty_hertz_summarises_as_sixty_fps() {
        let mut stats = Stats::default();
        let start = Instant::now();
        let frame = Duration::from_micros(16_667);
        for i in 0..121 {
            let at = start + frame * i;
            stats.publish(at, Duration::from_micros(500), 1000);
            stats.present(at);
        }
        let now = start + frame * 120;
        let summary = stats.summary(now);
        assert!((summary.fps - 60.0).abs() <= 1.0, "{summary:?}");
        assert!((summary.interval_avg - 16.667).abs() < 0.01);
        assert!((summary.interval_max - 16.667).abs() < 0.01);
        assert_eq!(summary.history.len(), HISTORY);
        assert!(!summary.idle);
        assert!((summary.copy_avg - 0.5).abs() < 1e-9);
        assert_eq!(summary.busy, 0);
    }

    #[test]
    fn stalls_show_in_the_tail_and_an_idle_display_says_so() {
        let mut stats = Stats::default();
        let start = Instant::now();
        let mut at = start;
        for i in 0..40 {
            at += Duration::from_millis(if i == 20 { 100 } else { 16 });
            stats.present(at);
        }
        let summary = stats.summary(at);
        assert_eq!(summary.interval_max, 100.0);
        assert_eq!(summary.interval_p95, 16.0);
        assert!(stats.summary(at + Duration::from_secs(2)).idle);
        assert!(Stats::default().summary(start).idle);
    }

    #[test]
    fn sparkline_scales_to_fifty_milliseconds() {
        assert_eq!(sparkline(&[0.0, 6.25, 25.0, 50.0, 400.0]), "▁▁▄██");
        assert_eq!(sparkline(&[]), "");
    }

    #[test]
    fn text_has_frame_lines_and_status_lines_in_label_order() {
        let mut status = BTreeMap::new();
        status.insert("vm".to_owned(), "cpu 1.00 cores".to_owned());
        status.insert("gpu".to_owned(), "net 120 pkt/s".to_owned());
        let summary = Summary {
            fps: 60.0,
            interval_avg: 16.7,
            interval_p95: 17.0,
            interval_max: 18.0,
            history: vec![16.7; 3],
            ..Summary::default()
        };
        let text = text(
            &summary,
            &Context {
                guest: (2560, 1440),
                view: (2560, 1440),
                scale: 2.0,
                status: &status,
            },
        );
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].contains(TOGGLE_NAME));
        assert!(lines[1].starts_with("present   60.0 fps"), "{text}");
        assert!(lines[2].contains("▃▃▃"), "{text}");
        assert!(lines[4].contains("2560×1440  view 2560×1440 @2x"), "{text}");
        assert_eq!(lines[5], "gpu      net 120 pkt/s");
        assert_eq!(lines[6], "vm       cpu 1.00 cores");
        assert!(!text.ends_with('\n'));
    }
}
