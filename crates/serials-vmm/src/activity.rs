//! Tells macOS the process is doing user-initiated work, so App Nap and
//! timer coalescing do not slow the guest down while the Mac is otherwise
//! idle.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSActivityOptions, NSObjectProtocol, NSProcessInfo, NSString};

pub struct VmActivity {
    process: Retained<NSProcessInfo>,
    token: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

impl VmActivity {
    pub fn new() -> Self {
        let process = NSProcessInfo::processInfo();
        let token = process.beginActivityWithOptions_reason(
            NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
            &NSString::from_str("Running a virtual machine"),
        );
        Self { process, token }
    }
}

impl Drop for VmActivity {
    fn drop(&mut self) {
        // SAFETY: `token` came from `beginActivityWithOptions_reason`.
        unsafe { self.process.endActivity(&self.token) };
    }
}
