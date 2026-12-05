//! The Mac's general pasteboard, as plain text. Safe to use from any thread:
//! `NSPasteboard` does not need the main thread.

use objc2::rc::autoreleasepool;
use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
use objc2_foundation::NSString;

/// Increments whenever anything (this process included) changes the
/// pasteboard.
pub fn change_count() -> i64 {
    autoreleasepool(|_| NSPasteboard::generalPasteboard().changeCount() as i64)
}

/// The pasteboard's plain text, if it holds any.
pub fn text() -> Option<String> {
    autoreleasepool(|_| {
        let board = NSPasteboard::generalPasteboard();
        // SAFETY: the constant is a valid pasteboard type for the process's
        // lifetime.
        let kind = unsafe { NSPasteboardTypeString };
        board.stringForType(kind).map(|text| text.to_string())
    })
}

/// Replaces the pasteboard's contents with `text`. Returns the change count
/// the replacement produced, so the caller can tell its own write from the
/// user's.
pub fn set_text(text: &str) -> i64 {
    autoreleasepool(|_| {
        let board = NSPasteboard::generalPasteboard();
        board.clearContents();
        // SAFETY: as in `text`.
        let kind = unsafe { NSPasteboardTypeString };
        board.setString_forType(&NSString::from_str(text), kind);
        board.changeCount() as i64
    })
}
