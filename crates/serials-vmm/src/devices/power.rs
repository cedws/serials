//! The ACPI power button.
//!
//! The FADT is hardware-reduced, so there is no PM1 register block to press.
//! The button is the pair QEMU's `virt` machine uses: a Generic Event Device
//! (`ACPI0013`) with one edge-triggered interrupt, whose `_EVT` method sends
//! Notify(0x80) to a control-method power button (`PNP0C0C`). Windows then
//! shuts down as it does for a real button, and ends with PSCI SYSTEM_OFF,
//! which stops the VM.
//!
//! Pressing it needs no guest account or agent. The Manager sends the VMM
//! `SIGUSR1`; the handler only sets a flag and [`PowerButton::spawn`]'s thread
//! raises the interrupt.

use std::sync::atomic::{AtomicBool, Ordering};

/// The GED's shared peripheral interrupt (33 is the UART, 64-73 devices).
pub const IRQ: u32 = 74;

static PRESSED: AtomicBool = AtomicBool::new(false);

extern "C" fn pressed(_: libc::c_int) {
    PRESSED.store(true, Ordering::Release);
}

/// Makes `SIGUSR1` press the button. Without a handler that signal would
/// terminate the VMM.
pub fn install_handler() {
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGUSR1, pressed as *const () as libc::sighandler_t);
    }
}

/// Whether the button was pressed since the last call.
pub fn take_press() -> bool {
    PRESSED.swap(false, Ordering::AcqRel)
}

/// The AML for `\_SB.PWRB` and `\_SB.GED0`, as objects for the `\_SB` scope.
pub fn aml() -> Vec<u8> {
    let pkg = crate::boot::acpi::pkg_length;
    let device = |name: &[u8; 4], body: &[u8]| {
        let mut named = name.to_vec();
        named.extend_from_slice(body);
        let mut out = vec![0x5b, 0x82];
        out.extend_from_slice(&pkg(named.len()));
        out.extend_from_slice(&named);
        out
    };

    // Device (PWRB) { Name (_HID, "PNP0C0C") Name (_UID, Zero) }
    let mut button = Vec::new();
    button.extend_from_slice(b"\x08_HID\x0dPNP0C0C\x00");
    button.extend_from_slice(b"\x08_UID\x00");
    let mut out = device(b"PWRB", &button);

    // Name (_CRS, ResourceTemplate () {
    //     Interrupt (ResourceConsumer, Edge, ActiveHigh, Exclusive) { IRQ } })
    let mut resources = vec![0x89, 0x06, 0x00, 0x03, 0x01];
    resources.extend_from_slice(&IRQ.to_le_bytes());
    resources.extend_from_slice(&[0x79, 0x00]);
    let mut buffer = vec![0x0a, resources.len() as u8];
    buffer.extend_from_slice(&resources);

    // Method (_EVT, 1) { Notify (\_SB.PWRB, 0x80) }. There is one event, so
    // the interrupt number in Arg0 is not looked at.
    let mut notify = vec![0x86, 0x5c, 0x2e];
    notify.extend_from_slice(b"_SB_PWRB");
    notify.extend_from_slice(&[0x0a, 0x80]);
    let mut method = b"_EVT\x01".to_vec();
    method.extend_from_slice(&notify);
    let mut event = vec![0x14];
    event.extend_from_slice(&pkg(method.len()));
    event.extend_from_slice(&method);

    let mut ged = Vec::new();
    ged.extend_from_slice(b"\x08_HID\x0dACPI0013\x00");
    ged.extend_from_slice(b"\x08_UID\x00");
    ged.extend_from_slice(b"\x08_CRS\x11");
    ged.extend_from_slice(&pkg(buffer.len()));
    ged.extend_from_slice(&buffer);
    ged.extend_from_slice(&event);
    out.extend_from_slice(&device(b"GED0", &ged));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads an AML PkgLength; returns (length, bytes it took).
    fn pkg_length(at: &[u8]) -> (usize, usize) {
        let extra = (at[0] >> 6) as usize;
        let mut len = if extra == 0 {
            (at[0] & 0x3f) as usize
        } else {
            (at[0] & 0xf) as usize
        };
        for i in 0..extra {
            len |= (at[1 + i] as usize) << (4 + 8 * i);
        }
        (len, 1 + extra)
    }

    #[test]
    fn declares_a_button_and_an_event_device() {
        let aml = aml();
        let text = String::from_utf8_lossy(&aml);
        for name in ["PWRB", "PNP0C0C", "GED0", "ACPI0013", "_EVT", "_SB_PWRB"] {
            assert!(text.contains(name), "{name} missing");
        }
        // The first object is the button.
        assert_eq!(&aml[..2], &[0x5b, 0x82]);
        let (len, used) = pkg_length(&aml[2..]);
        assert_eq!(&aml[2 + used..2 + used + 4], b"PWRB");
        // The second starts right after it and its length ends the table.
        let second = 2 + len;
        assert_eq!(&aml[second..second + 2], &[0x5b, 0x82]);
        let (len, used) = pkg_length(&aml[second + 2..]);
        assert_eq!(second + 2 + len, aml.len());
        assert_eq!(&aml[second + 2 + used..second + 2 + used + 4], b"GED0");
    }

    #[test]
    fn the_interrupt_is_an_edge_ending_the_resources() {
        let aml = aml();
        let at = aml
            .windows(5)
            .position(|w| w == [0x89, 0x06, 0x00, 0x03, 0x01])
            .unwrap();
        assert_eq!(&aml[at + 5..at + 9], IRQ.to_le_bytes());
        assert_eq!(&aml[at + 9..at + 11], &[0x79, 0x00]);
    }

    #[test]
    fn the_method_notifies_with_80() {
        let aml = aml();
        let at = aml.windows(4).position(|w| w == b"_EVT").unwrap();
        // 0x14 PkgLength _EVT flags(1 argument) Notify (path) 0x0a 0x80
        assert_eq!(aml[at - 2], 0x14);
        let (len, _) = pkg_length(&aml[at - 1..]);
        assert_eq!(aml[at + 4], 1);
        assert_eq!(aml[at + 5], 0x86);
        // The path is `\` + DualNamePrefix + two names, then the value.
        assert_eq!(&aml[at + 16..at + 18], &[0x0a, 0x80]);
        assert_eq!(at - 1 + len, at + 18);
    }

    #[test]
    fn a_press_is_taken_once() {
        install_handler();
        assert!(!take_press());
        // SAFETY: the handler is installed.
        unsafe { libc::raise(libc::SIGUSR1) };
        assert!(take_press());
        assert!(!take_press());
    }
}
