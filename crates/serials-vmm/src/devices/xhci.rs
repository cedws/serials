//! xHCI host controller with one USB 2.0 port and a full-speed HID tablet.
//!
//! The tablet gives Windows an absolute pointer with hover and real buttons
//! through its inbox drivers (usbxhci, hidusb, mouhid), like QEMU's
//! usb-tablet. vioinput cannot: its tablet is a pen that only tracks while
//! the tip is down, and its relative mouse loses whole reports whenever the
//! guest is slow, which made the pointer drift.
//!
//! The controller follows the xHCI 1.1 specification, with QEMU's
//! `hw/usb/hcd-xhci.c` as the reference for what Windows expects: one
//! interrupter, 32-byte contexts, no scratchpad, a USB 2 Supported Protocol
//! capability, and Event Data TRBs reported the way QEMU's
//! `xhci_xfer_report` does. Interrupts are a single INTx line.

use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use crate::platform::{GuestMem, MmioDevice};

pub const BAR_SIZE: u64 = 0x4000;

const MAX_SLOTS: usize = 8;
const OPER: u64 = 0x40;
const PORTSC: u64 = OPER + 0x400;
const RUNTIME: u64 = 0x1000;
const DOORBELL: u64 = 0x2000;

// USBCMD / USBSTS
const CMD_RUN: u32 = 1 << 0;
const CMD_RESET: u32 = 1 << 1;
const CMD_INTE: u32 = 1 << 2;
const STS_HALTED: u32 = 1 << 0;
const STS_EINT: u32 = 1 << 3;
const STS_PCD: u32 = 1 << 4;

// PORTSC
const PORT_CCS: u32 = 1 << 0;
const PORT_PED: u32 = 1 << 1;
const PORT_PR: u32 = 1 << 4;
const PORT_PLS_SHIFT: u32 = 5;
const PORT_PLS_MASK: u32 = 0xf << PORT_PLS_SHIFT;
const PORT_PP: u32 = 1 << 9;
const PORT_SPEED_FULL: u32 = 1 << 10;
const PORT_LWS: u32 = 1 << 16;
const PORT_CSC: u32 = 1 << 17;
const PORT_PEC: u32 = 1 << 18;
const PORT_WRC: u32 = 1 << 19;
const PORT_OCC: u32 = 1 << 20;
const PORT_PRC: u32 = 1 << 21;
const PORT_PLC: u32 = 1 << 22;
const PORT_CEC: u32 = 1 << 23;
const PORT_WAKE_BITS: u32 = 0x7 << 25;
const PORT_WPR: u32 = 1 << 31;
const PORT_CHANGE_BITS: u32 =
    PORT_CSC | PORT_PEC | PORT_WRC | PORT_OCC | PORT_PRC | PORT_PLC | PORT_CEC;
const PLS_U0: u32 = 0;
const PLS_U3: u32 = 3;
const PLS_POLLING: u32 = 7;

// TRB types
const TRB_NORMAL: u32 = 1;
const TRB_SETUP: u32 = 2;
const TRB_DATA: u32 = 3;
const TRB_STATUS: u32 = 4;
const TRB_LINK: u32 = 6;
const TRB_EVENT_DATA: u32 = 7;
const TRB_NOOP: u32 = 8;
const CMD_ENABLE_SLOT: u32 = 9;
const CMD_DISABLE_SLOT: u32 = 10;
const CMD_ADDRESS_DEVICE: u32 = 11;
const CMD_CONFIGURE_ENDPOINT: u32 = 12;
const CMD_EVALUATE_CONTEXT: u32 = 13;
const CMD_RESET_ENDPOINT: u32 = 14;
const CMD_STOP_ENDPOINT: u32 = 15;
const CMD_SET_TR_DEQUEUE: u32 = 16;
const CMD_RESET_DEVICE: u32 = 17;
const CMD_NOOP: u32 = 23;
const EVENT_TRANSFER: u32 = 32;
const EVENT_COMMAND: u32 = 33;
const EVENT_PORT: u32 = 34;

// TRB control bits
const TRB_CYCLE: u32 = 1 << 0;
const TRB_TOGGLE: u32 = 1 << 1;
const TRB_ISP: u32 = 1 << 2;
const TRB_CHAIN: u32 = 1 << 4;
const TRB_IOC: u32 = 1 << 5;
const TRB_IDT: u32 = 1 << 6;
const TRB_EVENT_DATA_FLAG: u32 = 1 << 2;

// Completion codes
const CC_SUCCESS: u32 = 1;
const CC_TRB_ERROR: u32 = 5;
const CC_STALL: u32 = 6;
const CC_NO_SLOTS: u32 = 9;
const CC_SLOT_NOT_ENABLED: u32 = 11;
const CC_EP_NOT_ENABLED: u32 = 12;
const CC_SHORT_PACKET: u32 = 13;
const CC_CONTEXT_STATE: u32 = 19;
const CC_STOPPED: u32 = 26;

// Endpoint states (endpoint context dword 0) and slot states (dword 3).
const EP_DISABLED: u32 = 0;
const EP_RUNNING: u32 = 1;
const EP_HALTED: u32 = 2;
const EP_STOPPED: u32 = 3;
const SLOT_DEFAULT: u32 = 1;
const SLOT_ADDRESSED: u32 = 2;
const SLOT_CONFIGURED: u32 = 3;

/// DCI of the tablet's interrupt IN endpoint (endpoint 1 IN).
const TABLET_DCI: usize = 3;

fn trace_enabled() -> bool {
    crate::env_flag!("SERIALS_TRACE_USB")
}

/// Pointer input for the tablet, filled by the display: evdev-style events
/// (EV_ABS X/Y 0..=32767, EV_KEY BTN_LEFT.., EV_REL REL_WHEEL, EV_SYN).
pub type PointerQueue = Arc<Mutex<VecDeque<serials_display::InputEvent>>>;

#[derive(Clone, Copy, Default, Debug)]
struct Trb {
    parameter: u64,
    status: u32,
    control: u32,
    address: u64,
}

impl Trb {
    fn kind(&self) -> u32 {
        (self.control >> 10) & 0x3f
    }

    fn length(&self) -> usize {
        (self.status & 0x1ffff) as usize
    }
}

/// A producer/consumer TRB ring as seen from the consumer (controller) side.
#[derive(Clone, Copy, Default)]
struct Ring {
    dequeue: u64,
    cycle: bool,
}

impl Ring {
    fn new(pointer: u64) -> Self {
        Self {
            dequeue: pointer & !0xf,
            cycle: pointer & 1 != 0,
        }
    }

    /// Reads the next TRB owned by the controller, following links.
    fn next(&mut self, mem: &dyn GuestMem) -> Option<Trb> {
        for _ in 0..16 {
            let mut bytes = [0u8; 16];
            if self.dequeue == 0 || !mem.read_guest(self.dequeue, &mut bytes) {
                return None;
            }
            let trb = Trb {
                parameter: u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
                status: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
                control: u32::from_le_bytes(bytes[12..16].try_into().unwrap()),
                address: self.dequeue,
            };
            if (trb.control & TRB_CYCLE != 0) != self.cycle {
                return None;
            }
            if trb.kind() == TRB_LINK {
                self.dequeue = trb.parameter & !0xf;
                if trb.control & TRB_TOGGLE != 0 {
                    self.cycle = !self.cycle;
                }
                continue;
            }
            self.dequeue += 16;
            return Some(trb);
        }
        None
    }
}

#[derive(Clone, Copy, Default)]
struct Endpoint {
    state: u32,
    ring: Ring,
    /// Guest address of this endpoint's output context.
    context: u64,
}

#[derive(Clone, Copy, Default)]
struct Slot {
    enabled: bool,
    /// Guest address of the output device context.
    context: u64,
    endpoints: [Endpoint; 32],
}

#[derive(Default)]
struct Interrupter {
    iman: u32,
    imod: u32,
    erst_size: u32,
    erst_base: u64,
    erdp: u64,
    /// Producer position: segment index, index within it, cycle state.
    segment: u32,
    index: u32,
    cycle: bool,
}

/// One TRB of a transfer descriptor with the bytes it moved.
struct Moved {
    trb: Trb,
    chunk: usize,
}

pub struct Xhci {
    base: Rc<Cell<u64>>,
    interrupt: Rc<Cell<bool>>,
    usbcmd: u32,
    usbsts: u32,
    dnctrl: u32,
    config: u32,
    dcbaap: u64,
    command_ring: Ring,
    command_running: bool,
    portsc: u32,
    interrupter: Interrupter,
    slots: [Slot; MAX_SLOTS],
    started: std::time::Instant,
    tablet: Tablet,
    pointer: PointerQueue,
    /// Port events raised by register writes that have no memory access.
    deferred_port_event: bool,
}

impl Xhci {
    pub fn new(base: Rc<Cell<u64>>, interrupt: Rc<Cell<bool>>, pointer: PointerQueue) -> Self {
        let mut xhci = Self {
            base,
            interrupt,
            usbcmd: 0,
            usbsts: STS_HALTED,
            dnctrl: 0,
            config: 0,
            dcbaap: 0,
            command_ring: Ring::default(),
            command_running: false,
            portsc: 0,
            interrupter: Interrupter::default(),
            slots: [Slot::default(); MAX_SLOTS],
            started: std::time::Instant::now(),
            tablet: Tablet::default(),
            pointer,
            deferred_port_event: false,
        };
        xhci.reset();
        xhci
    }

    fn reset(&mut self) {
        self.usbcmd = 0;
        self.usbsts = STS_HALTED;
        self.dnctrl = 0;
        self.config = 0;
        self.dcbaap = 0;
        self.command_ring = Ring::default();
        self.command_running = false;
        self.interrupter = Interrupter::default();
        self.slots = [Slot::default(); MAX_SLOTS];
        self.tablet.reset();
        // The tablet is always attached: connected, powered, not enabled.
        self.portsc =
            PORT_PP | PORT_CCS | PORT_SPEED_FULL | (PLS_POLLING << PORT_PLS_SHIFT) | PORT_CSC;
        self.update_interrupt();
    }

    fn update_interrupt(&self) {
        let iman = self.interrupter.iman;
        self.interrupt
            .set(self.usbcmd & CMD_INTE != 0 && iman & 1 != 0 && iman & 2 != 0);
    }

    // ---- registers -------------------------------------------------------

    fn capability(offset: u64) -> u32 {
        match offset & !3 {
            // CAPLENGTH 0x40, HCIVERSION 1.0
            0x00 => 0x0100_0000 | OPER as u32,
            // HCSPARAMS1: slots, one interrupter, one port.
            0x04 => (1 << 24) | (1 << 8) | MAX_SLOTS as u32,
            // HCSPARAMS2: IST 15, no ERST growth, no scratchpad.
            0x08 => 0x0000_000f,
            0x0c => 0,
            // HCCPARAMS1: 64-bit addressing, extended capabilities at 0x20.
            0x10 => (0x20 / 4) << 16 | 1,
            0x14 => DOORBELL as u32,
            0x18 => RUNTIME as u32,
            0x1c => 0,
            // Supported Protocol: USB 2.0, ports 1..=1, last capability.
            0x20 => 0x0200_0002,
            0x24 => u32::from_le_bytes(*b"USB "),
            0x28 => (1 << 8) | 1,
            _ => 0,
        }
    }

    fn read32(&mut self, offset: u64) -> u32 {
        match offset {
            0x00..=0x3f => Self::capability(offset),
            0x40 => self.usbcmd,
            0x44 => self.usbsts,
            0x48 => 1, // PAGESIZE: 4 KiB
            0x54 => self.dnctrl,
            // CRCR reads back only Command Ring Running.
            0x58 => u32::from(self.command_running) << 3,
            0x5c => 0,
            0x70 => self.dcbaap as u32,
            0x74 => (self.dcbaap >> 32) as u32,
            0x78 => self.config,
            PORTSC => self.portsc,
            o if o == PORTSC + 4 || o == PORTSC + 8 || o == PORTSC + 12 => 0,
            // MFINDEX: 125 us microframes.
            RUNTIME => (self.started.elapsed().as_micros() / 125) as u32 & 0x3fff,
            o if (RUNTIME + 0x20..RUNTIME + 0x40).contains(&o) => {
                let i = &self.interrupter;
                match o - RUNTIME - 0x20 {
                    0x00 => i.iman,
                    0x04 => i.imod,
                    0x08 => i.erst_size,
                    0x10 => i.erst_base as u32,
                    0x14 => (i.erst_base >> 32) as u32,
                    0x18 => i.erdp as u32,
                    0x1c => (i.erdp >> 32) as u32,
                    _ => 0,
                }
            }
            _ => 0,
        }
    }

    fn write32(&mut self, offset: u64, value: u32, mem: Option<&mut dyn GuestMem>) {
        match offset {
            0x40 => {
                if value & CMD_RESET != 0 {
                    self.reset();
                    return;
                }
                let was_running = self.usbcmd & CMD_RUN != 0;
                self.usbcmd = value & !CMD_RESET;
                if self.usbcmd & CMD_RUN != 0 {
                    self.usbsts &= !STS_HALTED;
                    if !was_running && self.portsc & PORT_CHANGE_BITS != 0 {
                        self.port_event(mem);
                    }
                } else {
                    self.usbsts |= STS_HALTED;
                    self.command_running = false;
                }
                self.update_interrupt();
            }
            0x44 => {
                self.usbsts &= !(value & (STS_EINT | STS_PCD | (1 << 2) | (1 << 10)));
            }
            0x54 => self.dnctrl = value,
            0x58 => {
                if self.command_running {
                    // Command Stop / Abort: nothing is ever left mid-command.
                    if value & 0x6 != 0 {
                        self.command_running = false;
                    }
                } else {
                    let high = self.command_ring.dequeue & !0xffff_ffff;
                    self.command_ring =
                        Ring::new(high | u64::from(value & !0x3f) | u64::from(value & 1));
                }
            }
            0x5c => {
                if !self.command_running {
                    let low = self.command_ring.dequeue & 0xffff_ffff;
                    self.command_ring.dequeue = low | (u64::from(value) << 32);
                }
            }
            0x70 => self.dcbaap = (self.dcbaap & !0xffff_ffff) | u64::from(value & !0x3f),
            0x74 => self.dcbaap = (self.dcbaap & 0xffff_ffff) | (u64::from(value) << 32),
            0x78 => self.config = value & 0xff,
            PORTSC => self.write_portsc(value, mem),
            o if (RUNTIME + 0x20..RUNTIME + 0x40).contains(&o) => {
                self.write_interrupter(o - RUNTIME - 0x20, value)
            }
            o if (DOORBELL..DOORBELL + 4 * (MAX_SLOTS as u64 + 1)).contains(&o) => {
                if let Some(mem) = mem {
                    self.doorbell(((o - DOORBELL) / 4) as usize, value, mem);
                }
            }
            _ => {}
        }
    }

    fn write_portsc(&mut self, value: u32, mem: Option<&mut dyn GuestMem>) {
        if value & (PORT_PR | PORT_WPR) != 0 {
            // Port reset: the device answers at once and the port is enabled.
            self.tablet.reset();
            self.portsc &= !(PORT_PLS_MASK | PORT_PR);
            self.portsc |= PORT_PED | (PLS_U0 << PORT_PLS_SHIFT) | PORT_PRC;
            if value & PORT_WPR != 0 {
                self.portsc |= PORT_WRC;
            }
            self.port_event(mem);
            return;
        }
        self.portsc &= !(value & PORT_CHANGE_BITS);
        // Writing PED disables the port (USB 2).
        if value & PORT_PED != 0 {
            self.portsc &= !PORT_PED;
        }
        if value & PORT_LWS != 0 {
            let pls = (value & PORT_PLS_MASK) >> PORT_PLS_SHIFT;
            let old = (self.portsc & PORT_PLS_MASK) >> PORT_PLS_SHIFT;
            if pls == PLS_U0 || pls == PLS_U3 {
                self.portsc = (self.portsc & !PORT_PLS_MASK) | (pls << PORT_PLS_SHIFT);
                if pls == PLS_U0 && old != PLS_U0 {
                    self.portsc |= PORT_PLC;
                    self.port_event(mem);
                }
            }
        }
        self.portsc = (self.portsc & !PORT_WAKE_BITS) | (value & PORT_WAKE_BITS) | PORT_PP;
    }

    fn write_interrupter(&mut self, register: u64, value: u32) {
        let i = &mut self.interrupter;
        match register {
            0x00 => {
                if value & 1 != 0 {
                    i.iman &= !1;
                }
                i.iman = (i.iman & !2) | (value & 2);
            }
            0x04 => i.imod = value,
            0x08 => i.erst_size = value & 0xffff,
            0x10 => i.erst_base = (i.erst_base & !0xffff_ffff) | u64::from(value & !0x3f),
            0x14 => {
                i.erst_base = (i.erst_base & 0xffff_ffff) | (u64::from(value) << 32);
                // Writing ERSTBA (high half last) restarts the event ring.
                i.segment = 0;
                i.index = 0;
                i.cycle = true;
            }
            0x18 => {
                // EHB (bit 3) is write-1-to-clear; the rest is the dequeue
                // pointer.
                let busy = if value & 8 != 0 { 0 } else { i.erdp & 8 };
                i.erdp = (i.erdp & !0xffff_ffff) | u64::from(value & !0xf) | busy;
            }
            0x1c => i.erdp = (i.erdp & 0xffff_ffff) | (u64::from(value) << 32),
            _ => {}
        }
        self.update_interrupt();
    }

    // ---- events ----------------------------------------------------------

    /// Address of the current producer slot in the event ring.
    fn event_slot(&self, mem: &dyn GuestMem) -> Option<(u64, u32)> {
        let i = &self.interrupter;
        if i.erst_size == 0 || i.erst_base == 0 {
            return None;
        }
        let mut entry = [0u8; 16];
        if !mem.read_guest(i.erst_base + u64::from(i.segment) * 16, &mut entry) {
            return None;
        }
        let base = u64::from_le_bytes(entry[0..8].try_into().unwrap()) & !0x3f;
        let size = u32::from_le_bytes(entry[8..12].try_into().unwrap()) & 0xffff;
        (size != 0).then_some((base + u64::from(i.index) * 16, size))
    }

    fn post_event(&mut self, mem: &mut dyn GuestMem, parameter: u64, status: u32, control: u32) {
        let Some((address, size)) = self.event_slot(mem) else {
            return;
        };
        // Leave one slot free so a full ring is not mistaken for an empty
        // one (checked for the usual single segment).
        if self.interrupter.erst_size == 1 {
            let first = address - u64::from(self.interrupter.index) * 16;
            let next = if self.interrupter.index + 1 >= size {
                first
            } else {
                address + 16
            };
            if next == self.interrupter.erdp & !0xf {
                if trace_enabled() {
                    eprintln!("xhci: event ring full, dropping event");
                }
                return;
            }
        }
        let control = (control & !TRB_CYCLE) | u32::from(self.interrupter.cycle);
        let mut trb = [0u8; 16];
        trb[0..8].copy_from_slice(&parameter.to_le_bytes());
        trb[8..12].copy_from_slice(&status.to_le_bytes());
        trb[12..16].copy_from_slice(&control.to_le_bytes());
        if !mem.write_guest(address, &trb) {
            return;
        }
        if trace_enabled() {
            eprintln!(
                "xhci: event type {} cc {} slot {} ep {} param {parameter:#x} len {}",
                (control >> 10) & 0x3f,
                status >> 24,
                control >> 24,
                (control >> 16) & 0x1f,
                status & 0xff_ffff
            );
        }
        let i = &mut self.interrupter;
        i.index += 1;
        if i.index >= size {
            i.index = 0;
            i.segment += 1;
            if i.segment >= i.erst_size {
                i.segment = 0;
                i.cycle = !i.cycle;
            }
        }
        i.erdp |= 1 << 3; // Event Handler Busy
        i.iman |= 1;
        self.usbsts |= STS_EINT;
        self.update_interrupt();
    }

    fn port_event(&mut self, mem: Option<&mut dyn GuestMem>) {
        self.usbsts |= STS_PCD;
        match mem {
            Some(mem) if self.usbcmd & CMD_RUN != 0 => {
                self.post_event(mem, 1 << 24, CC_SUCCESS << 24, EVENT_PORT << 10)
            }
            _ => self.deferred_port_event = self.usbcmd & CMD_RUN != 0,
        }
    }

    fn command_done(&mut self, mem: &mut dyn GuestMem, trb: &Trb, code: u32, slot: u32) {
        self.post_event(
            mem,
            trb.address,
            code << 24,
            (EVENT_COMMAND << 10) | (slot << 24),
        );
    }

    // ---- doorbells and commands -----------------------------------------

    fn doorbell(&mut self, index: usize, value: u32, mem: &mut dyn GuestMem) {
        if self.usbcmd & CMD_RUN == 0 {
            return;
        }
        if index == 0 {
            self.command_running = true;
            while let Some(trb) = self.command_ring.next(mem) {
                self.command(trb, mem);
            }
            return;
        }
        let slot = index as u32;
        let dci = (value & 0xff) as usize;
        // Ringing a stopped endpoint restarts it (a halted one stays halted
        // until Reset Endpoint).
        if let Some(ep) = self
            .slot_mut(slot)
            .and_then(|s| s.endpoints.get_mut(dci))
            .filter(|ep| ep.state == EP_STOPPED)
        {
            ep.state = EP_RUNNING;
            let ep = *ep;
            Self::sync_endpoint(mem, &ep);
        }
        match dci {
            1 => self.control_transfers(slot, mem),
            TABLET_DCI => self.interrupt_transfers(slot, mem),
            _ => {}
        }
    }

    fn slot_mut(&mut self, id: u32) -> Option<&mut Slot> {
        let index = (id as usize).checked_sub(1)?;
        self.slots.get_mut(index).filter(|slot| slot.enabled)
    }

    fn command(&mut self, trb: Trb, mem: &mut dyn GuestMem) {
        let slot_id = trb.control >> 24;
        let dci = ((trb.control >> 16) & 0x1f) as usize;
        if trace_enabled() {
            eprintln!(
                "xhci: command {} slot {slot_id} dci {dci} param {:#x}",
                trb.kind(),
                trb.parameter
            );
        }
        let (code, slot_out) = match trb.kind() {
            CMD_ENABLE_SLOT => match self.slots.iter().position(|s| !s.enabled) {
                Some(index) => {
                    self.slots[index] = Slot {
                        enabled: true,
                        ..Slot::default()
                    };
                    (CC_SUCCESS, index as u32 + 1)
                }
                None => (CC_NO_SLOTS, 0),
            },
            CMD_DISABLE_SLOT => match self.slot_mut(slot_id) {
                Some(slot) => {
                    *slot = Slot::default();
                    (CC_SUCCESS, slot_id)
                }
                None => (CC_SLOT_NOT_ENABLED, slot_id),
            },
            CMD_ADDRESS_DEVICE => (
                self.address_device(slot_id, trb.parameter, trb.control & (1 << 9) != 0, mem),
                slot_id,
            ),
            CMD_CONFIGURE_ENDPOINT => (
                self.configure_endpoint(slot_id, trb.parameter, trb.control & (1 << 9) != 0, mem),
                slot_id,
            ),
            CMD_EVALUATE_CONTEXT => (self.evaluate_context(slot_id, trb.parameter, mem), slot_id),
            CMD_RESET_ENDPOINT => (
                self.endpoint_command(slot_id, dci, mem, |ep| {
                    let halted = ep.state == EP_HALTED;
                    if halted {
                        ep.state = EP_STOPPED;
                    }
                    halted
                }),
                slot_id,
            ),
            CMD_STOP_ENDPOINT => (self.stop_endpoint(slot_id, dci, mem), slot_id),
            CMD_SET_TR_DEQUEUE => {
                let pointer = trb.parameter;
                (
                    self.endpoint_command(slot_id, dci, mem, |ep| {
                        if ep.state != EP_STOPPED && ep.state != EP_HALTED {
                            return false;
                        }
                        ep.ring = Ring::new(pointer);
                        ep.state = EP_STOPPED;
                        true
                    }),
                    slot_id,
                )
            }
            CMD_RESET_DEVICE => (self.reset_device(slot_id, mem), slot_id),
            CMD_NOOP => (CC_SUCCESS, 0),
            _ => (CC_TRB_ERROR, 0),
        };
        self.command_done(mem, &trb, code, slot_out);
    }

    fn read_u32s<const N: usize>(mem: &dyn GuestMem, address: u64) -> [u32; N] {
        let mut out = [0u32; N];
        for (i, word) in out.iter_mut().enumerate() {
            let mut bytes = [0u8; 4];
            if mem.read_guest(address + i as u64 * 4, &mut bytes) {
                *word = u32::from_le_bytes(bytes);
            }
        }
        out
    }

    fn write_u32s(mem: &mut dyn GuestMem, address: u64, words: &[u32]) {
        for (i, word) in words.iter().enumerate() {
            mem.write_guest(address + i as u64 * 4, &word.to_le_bytes());
        }
    }

    /// Writes an endpoint's state and dequeue pointer to its output context.
    fn sync_endpoint(mem: &mut dyn GuestMem, ep: &Endpoint) {
        if ep.context == 0 {
            return;
        }
        let mut ctx: [u32; 5] = Self::read_u32s(mem, ep.context);
        ctx[0] = (ctx[0] & !7) | ep.state;
        ctx[2] = (ep.ring.dequeue as u32 & !0xf) | u32::from(ep.ring.cycle);
        ctx[3] = (ep.ring.dequeue >> 32) as u32;
        Self::write_u32s(mem, ep.context, &ctx);
    }

    fn address_device(&mut self, id: u32, input: u64, bsr: bool, mem: &mut dyn GuestMem) -> u32 {
        let dcbaap = self.dcbaap;
        let Some(slot) = self.slot_mut(id) else {
            return CC_SLOT_NOT_ENABLED;
        };
        let input = input & !0xf;
        let control: [u32; 2] = Self::read_u32s(mem, input);
        if control[0] != 0 || control[1] & 3 != 3 {
            return CC_TRB_ERROR;
        }
        let mut slot_ctx: [u32; 8] = Self::read_u32s(mem, input + 32);
        let mut ep0: [u32; 8] = Self::read_u32s(mem, input + 64);
        if (slot_ctx[1] >> 16) & 0xff != 1 {
            return CC_TRB_ERROR; // only root hub port 1 exists
        }
        let mut pointer = [0u8; 8];
        mem.read_guest(dcbaap + u64::from(id) * 8, &mut pointer);
        slot.context = u64::from_le_bytes(pointer) & !0x3f;
        slot_ctx[3] = if bsr {
            SLOT_DEFAULT << 27
        } else {
            (SLOT_ADDRESSED << 27) | id
        };
        ep0[0] = (ep0[0] & !7) | EP_RUNNING;
        let ring = Ring::new(u64::from(ep0[2]) | (u64::from(ep0[3]) << 32));
        slot.endpoints = [Endpoint::default(); 32];
        slot.endpoints[1] = Endpoint {
            state: EP_RUNNING,
            ring,
            context: slot.context + 32,
        };
        let context = slot.context;
        Self::write_u32s(mem, context, &slot_ctx);
        Self::write_u32s(mem, context + 32, &ep0);
        self.tablet.reset();
        CC_SUCCESS
    }

    fn configure_endpoint(
        &mut self,
        id: u32,
        input: u64,
        deconfigure: bool,
        mem: &mut dyn GuestMem,
    ) -> u32 {
        let Some(slot) = self.slot_mut(id) else {
            return CC_SLOT_NOT_ENABLED;
        };
        let context = slot.context;
        let mut slot_ctx: [u32; 8] = Self::read_u32s(mem, context);
        if slot_ctx[3] >> 27 < SLOT_ADDRESSED {
            return CC_CONTEXT_STATE;
        }
        if deconfigure {
            for ep in &mut slot.endpoints[2..] {
                *ep = Endpoint::default();
            }
            slot_ctx[3] = (slot_ctx[3] & !(0x1f << 27)) | (SLOT_ADDRESSED << 27);
            Self::write_u32s(mem, context, &slot_ctx);
            return CC_SUCCESS;
        }
        let input = input & !0xf;
        let control: [u32; 2] = Self::read_u32s(mem, input);
        let input_slot: [u32; 8] = Self::read_u32s(mem, input + 32);
        for (dci, endpoint) in slot.endpoints.iter_mut().enumerate().skip(2) {
            if control[0] & (1 << dci) != 0 {
                *endpoint = Endpoint::default();
                let mut ctx: [u32; 5] = Self::read_u32s(mem, context + 32 * dci as u64);
                ctx[0] &= !7;
                Self::write_u32s(mem, context + 32 * dci as u64, &ctx);
            }
            if control[1] & (1 << dci) != 0 {
                let mut ctx: [u32; 8] = Self::read_u32s(mem, input + 32 + 32 * dci as u64);
                ctx[0] = (ctx[0] & !7) | EP_RUNNING;
                *endpoint = Endpoint {
                    state: EP_RUNNING,
                    ring: Ring::new(u64::from(ctx[2]) | (u64::from(ctx[3]) << 32)),
                    context: context + 32 * dci as u64,
                };
                Self::write_u32s(mem, context + 32 * dci as u64, &ctx);
            }
        }
        // Context Entries come from the input; the slot is now configured.
        slot_ctx[0] = (slot_ctx[0] & !(0x1f << 27)) | (input_slot[0] & (0x1f << 27));
        slot_ctx[3] = (slot_ctx[3] & !(0x1f << 27)) | (SLOT_CONFIGURED << 27);
        Self::write_u32s(mem, context, &slot_ctx);
        CC_SUCCESS
    }

    fn evaluate_context(&mut self, id: u32, input: u64, mem: &mut dyn GuestMem) -> u32 {
        let Some(slot) = self.slot_mut(id) else {
            return CC_SLOT_NOT_ENABLED;
        };
        let context = slot.context;
        let input = input & !0xf;
        let control: [u32; 2] = Self::read_u32s(mem, input);
        if control[1] & 1 != 0 {
            // Slot: Max Exit Latency and Interrupter Target.
            let new: [u32; 8] = Self::read_u32s(mem, input + 32);
            let mut ctx: [u32; 8] = Self::read_u32s(mem, context);
            ctx[1] = (ctx[1] & !0xffff) | (new[1] & 0xffff);
            ctx[2] = (ctx[2] & 0x003f_ffff) | (new[2] & !0x003f_ffff);
            Self::write_u32s(mem, context, &ctx);
        }
        if control[1] & 2 != 0 {
            // EP0: Max Packet Size.
            let new: [u32; 8] = Self::read_u32s(mem, input + 64);
            let mut ctx: [u32; 8] = Self::read_u32s(mem, context + 32);
            ctx[1] = (ctx[1] & 0xffff) | (new[1] & 0xffff_0000);
            Self::write_u32s(mem, context + 32, &ctx);
        }
        CC_SUCCESS
    }

    fn endpoint_command(
        &mut self,
        id: u32,
        dci: usize,
        mem: &mut dyn GuestMem,
        change: impl FnOnce(&mut Endpoint) -> bool,
    ) -> u32 {
        let Some(slot) = self.slot_mut(id) else {
            return CC_SLOT_NOT_ENABLED;
        };
        let Some(ep) = slot
            .endpoints
            .get_mut(dci)
            .filter(|ep| ep.state != EP_DISABLED)
        else {
            return CC_EP_NOT_ENABLED;
        };
        if !change(ep) {
            return CC_CONTEXT_STATE;
        }
        let ep = *ep;
        Self::sync_endpoint(mem, &ep);
        CC_SUCCESS
    }

    fn stop_endpoint(&mut self, id: u32, dci: usize, mem: &mut dyn GuestMem) -> u32 {
        let Some(slot) = self.slot_mut(id) else {
            return CC_SLOT_NOT_ENABLED;
        };
        let Some(ep) = slot
            .endpoints
            .get_mut(dci)
            .filter(|ep| ep.state != EP_DISABLED)
        else {
            return CC_EP_NOT_ENABLED;
        };
        // A transfer the guest queued and that is still waiting for data (an
        // interrupt IN with no report yet) completes as Stopped; the dequeue
        // pointer stays on it.
        let pending = if ep.state == EP_RUNNING {
            let mut ring = ep.ring;
            ring.next(mem)
        } else {
            None
        };
        ep.state = EP_STOPPED;
        let ep = *ep;
        Self::sync_endpoint(mem, &ep);
        if let Some(trb) = pending {
            self.post_event(
                mem,
                trb.address,
                (CC_STOPPED << 24) | trb.length() as u32,
                (EVENT_TRANSFER << 10) | (id << 24) | ((dci as u32) << 16),
            );
        }
        CC_SUCCESS
    }

    fn reset_device(&mut self, id: u32, mem: &mut dyn GuestMem) -> u32 {
        let Some(slot) = self.slot_mut(id) else {
            return CC_SLOT_NOT_ENABLED;
        };
        let context = slot.context;
        for ep in &mut slot.endpoints[2..] {
            *ep = Endpoint::default();
        }
        let mut ctx: [u32; 8] = Self::read_u32s(mem, context);
        ctx[0] = (ctx[0] & !(0x1f << 27)) | (1 << 27);
        ctx[3] = SLOT_DEFAULT << 27;
        Self::write_u32s(mem, context, &ctx);
        self.tablet.reset();
        CC_SUCCESS
    }

    // ---- transfers -------------------------------------------------------

    /// Collects one transfer descriptor: TRBs up to the first one without
    /// the chain bit (for control, from Setup through Status). Returns
    /// `None`, consuming nothing, if the guest has not finished queuing it.
    fn take_td(ring: &mut Ring, mem: &dyn GuestMem, control: bool) -> Option<Vec<Trb>> {
        let mut probe = *ring;
        let mut trbs = Vec::new();
        let mut seen_status = false;
        while trbs.len() < 64 {
            let trb = probe.next(mem)?;
            seen_status |= trb.kind() == TRB_STATUS;
            let chained = trb.control & TRB_CHAIN != 0;
            trbs.push(trb);
            let ends = if control {
                seen_status && !chained
            } else {
                !chained
            };
            if ends {
                *ring = probe;
                return Some(trbs);
            }
        }
        None
    }

    /// Reports a finished TD the way QEMU's `xhci_xfer_report` does.
    fn report(
        &mut self,
        mem: &mut dyn GuestMem,
        slot: u32,
        dci: usize,
        moved: &[Moved],
        code: u32,
    ) {
        let mut edtla = 0usize;
        let mut short = false;
        let mut reported = false;
        let mut left_zero = false;
        for item in moved {
            let trb = &item.trb;
            match trb.kind() {
                TRB_DATA | TRB_NORMAL => {
                    if item.chunk < trb.length() && code == CC_SUCCESS {
                        short = true;
                    }
                    edtla += item.chunk;
                }
                TRB_STATUS => {
                    reported = false;
                    short = false;
                }
                _ => {}
            }
            left_zero |= code != CC_SUCCESS;
            let fire = trb.control & TRB_IOC != 0
                || (short && trb.control & TRB_ISP != 0)
                || (code != CC_SUCCESS && left_zero);
            if !reported && fire {
                let ccode = if code != CC_SUCCESS {
                    code
                } else if short {
                    CC_SHORT_PACKET
                } else {
                    CC_SUCCESS
                };
                let (parameter, length, flags) = if trb.kind() == TRB_EVENT_DATA {
                    let length = edtla & 0xff_ffff;
                    edtla = 0;
                    (trb.parameter, length, TRB_EVENT_DATA_FLAG)
                } else {
                    (trb.address, trb.length().saturating_sub(item.chunk), 0)
                };
                self.post_event(
                    mem,
                    parameter,
                    (ccode << 24) | length as u32,
                    (EVENT_TRANSFER << 10) | flags | (slot << 24) | ((dci as u32) << 16),
                );
                reported = true;
                if code != CC_SUCCESS {
                    return;
                }
            }
            if trb.kind() == TRB_SETUP {
                reported = false;
                short = false;
            }
        }
    }

    fn control_transfers(&mut self, id: u32, mem: &mut dyn GuestMem) {
        loop {
            let Some(slot) = self.slot_mut(id) else {
                return;
            };
            let ep = &mut slot.endpoints[1];
            if ep.state != EP_RUNNING {
                return;
            }
            let mut ring = ep.ring;
            let Some(trbs) = Self::take_td(&mut ring, mem, true) else {
                return;
            };
            ep.ring = ring;
            let Some(setup) = trbs.first().filter(|t| t.kind() == TRB_SETUP).copied() else {
                // Not a control TD: complete it with an error and move on.
                let moved: Vec<Moved> = trbs
                    .into_iter()
                    .map(|trb| Moved { trb, chunk: 0 })
                    .collect();
                self.report(mem, id, 1, &moved, CC_TRB_ERROR);
                continue;
            };
            let request = setup.parameter.to_le_bytes();
            let reply = self.tablet.control(&request);
            let device_to_host = request[0] & 0x80 != 0;
            let mut code = CC_SUCCESS;
            let mut data = match reply {
                Some(data) => data,
                None => {
                    code = CC_STALL;
                    Vec::new()
                }
            };
            let w_length = u16::from_le_bytes([request[6], request[7]]) as usize;
            data.truncate(w_length);
            let mut offset = 0usize;
            let mut moved = Vec::new();
            for trb in trbs {
                let chunk = match trb.kind() {
                    TRB_SETUP => 8,
                    TRB_DATA | TRB_NORMAL if code == CC_SUCCESS => {
                        let take = trb.length().min(data.len().saturating_sub(offset));
                        if device_to_host && take > 0 && trb.control & TRB_IDT == 0 {
                            mem.write_guest(trb.parameter, &data[offset..offset + take]);
                        }
                        // OUT data (SET_REPORT and such) is accepted and ignored.
                        let take = if device_to_host { take } else { trb.length() };
                        offset += take;
                        take
                    }
                    _ => 0,
                };
                moved.push(Moved { trb, chunk });
            }
            if code != CC_SUCCESS
                && let Some(slot) = self.slot_mut(id)
            {
                slot.endpoints[1].state = EP_HALTED;
                let ep = slot.endpoints[1];
                Self::sync_endpoint(mem, &ep);
            }
            self.report(mem, id, 1, &moved, code);
        }
    }

    /// Fills queued interrupt IN transfers with tablet reports.
    fn interrupt_transfers(&mut self, id: u32, mem: &mut dyn GuestMem) {
        while self.tablet.has_report() {
            let Some(slot) = self.slot_mut(id) else {
                return;
            };
            let ep = &mut slot.endpoints[TABLET_DCI];
            if ep.state != EP_RUNNING {
                return;
            }
            let mut ring = ep.ring;
            let Some(trbs) = Self::take_td(&mut ring, mem, false) else {
                return;
            };
            ep.ring = ring;
            let report = self.tablet.take_report();
            let mut offset = 0usize;
            let mut moved = Vec::new();
            for trb in trbs {
                let chunk = if matches!(trb.kind(), TRB_NORMAL | TRB_DATA) {
                    let take = trb.length().min(report.len() - offset);
                    if take > 0 {
                        mem.write_guest(trb.parameter, &report[offset..offset + take]);
                    }
                    offset += take;
                    take
                } else {
                    0
                };
                if trb.kind() != TRB_NOOP || trb.control & TRB_IOC != 0 {
                    moved.push(Moved { trb, chunk });
                }
            }
            self.report(mem, id, TABLET_DCI, &moved, CC_SUCCESS);
        }
    }

    /// The slot the tablet is configured in, if any.
    fn tablet_slot(&self) -> Option<u32> {
        self.slots
            .iter()
            .position(|s| s.enabled && s.endpoints[TABLET_DCI].state == EP_RUNNING)
            .map(|i| i as u32 + 1)
    }
}

impl MmioDevice for Xhci {
    fn base(&self) -> u64 {
        self.base.get()
    }

    fn size(&self) -> u64 {
        if self.base.get() == 0 { 0 } else { BAR_SIZE }
    }

    fn read(&mut self, offset: u64, size: usize) -> u64 {
        let aligned = offset & !3;
        let low = u64::from(self.read32(aligned));
        let value = if size == 8 {
            low | (u64::from(self.read32(aligned + 4)) << 32)
        } else {
            low >> ((offset & 3) * 8)
        };
        let value = if size >= 8 {
            value
        } else {
            value & ((1u64 << (size * 8)) - 1)
        };
        if trace_enabled() && offset >= OPER && !(RUNTIME..RUNTIME + 4).contains(&offset) {
            eprintln!("xhci: read  {offset:#06x} size {size} -> {value:#x}");
        }
        value
    }

    fn write(&mut self, offset: u64, value: u64, size: usize) {
        if trace_enabled() {
            eprintln!("xhci: write {offset:#06x} size {size} <- {value:#x}");
        }
        self.write32(offset, value as u32, None);
        if size == 8 {
            self.write32(offset + 4, (value >> 32) as u32, None);
        }
    }

    fn write_with_mem(&mut self, offset: u64, value: u64, size: usize, mem: &mut dyn GuestMem) {
        if trace_enabled() {
            eprintln!("xhci: write {offset:#06x} size {size} <- {value:#x}");
        }
        self.write32(offset, value as u32, Some(mem));
        if size == 8 {
            self.write32(offset + 4, (value >> 32) as u32, Some(mem));
        }
    }

    fn poll(&mut self, mem: &mut dyn GuestMem) {
        if self.deferred_port_event && self.usbcmd & CMD_RUN != 0 {
            self.deferred_port_event = false;
            self.post_event(mem, 1 << 24, CC_SUCCESS << 24, EVENT_PORT << 10);
        }
        let events: Vec<_> = self
            .pointer
            .lock()
            .map(|mut queue| queue.drain(..).collect())
            .unwrap_or_default();
        for event in events {
            self.tablet.input(event);
        }
        if let Some(slot) = self.tablet_slot() {
            self.interrupt_transfers(slot, mem);
        }
    }
}

/// The USB HID tablet: descriptors, control requests and reports. Its
/// report is QEMU's usb-tablet one: buttons (5 bits), X and Y (0..=32767,
/// 16 bits each), wheel (relative, 8 bits).
#[derive(Default)]
struct Tablet {
    configuration: u8,
    idle: u8,
    protocol: u8,
    buttons: u8,
    x: u16,
    y: u16,
    wheel: i32,
    /// The state at each EV_SYN that the guest has not been sent yet.
    reports: VecDeque<[u8; 6]>,
}

const REPORT_DESCRIPTOR: [u8; 74] = [
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x02, // Usage (Mouse)
    0xa1, 0x01, // Collection (Application)
    0x09, 0x01, //   Usage (Pointer)
    0xa1, 0x00, //   Collection (Physical)
    0x05, 0x09, //     Usage Page (Button)
    0x19, 0x01, //     Usage Minimum (1)
    0x29, 0x05, //     Usage Maximum (5)
    0x15, 0x00, //     Logical Minimum (0)
    0x25, 0x01, //     Logical Maximum (1)
    0x95, 0x05, //     Report Count (5)
    0x75, 0x01, //     Report Size (1)
    0x81, 0x02, //     Input (Data, Variable, Absolute)
    0x95, 0x01, //     Report Count (1)
    0x75, 0x03, //     Report Size (3)
    0x81, 0x01, //     Input (Constant)
    0x05, 0x01, //     Usage Page (Generic Desktop)
    0x09, 0x30, //     Usage (X)
    0x09, 0x31, //     Usage (Y)
    0x15, 0x00, //     Logical Minimum (0)
    0x26, 0xff, 0x7f, // Logical Maximum (0x7fff)
    0x35, 0x00, //     Physical Minimum (0)
    0x46, 0xff, 0x7f, // Physical Maximum (0x7fff)
    0x75, 0x10, //     Report Size (16)
    0x95, 0x02, //     Report Count (2)
    0x81, 0x02, //     Input (Data, Variable, Absolute)
    0x05, 0x01, //     Usage Page (Generic Desktop)
    0x09, 0x38, //     Usage (Wheel)
    0x15, 0x81, //     Logical Minimum (-0x7f)
    0x25, 0x7f, //     Logical Maximum (0x7f)
    0x35, 0x00, //     Physical Minimum (same as logical)
    0x45, 0x00, //     Physical Maximum (same as logical)
    0x75, 0x08, //     Report Size (8)
    0x95, 0x01, //     Report Count (1)
    0x81, 0x06, //     Input (Data, Variable, Relative)
    0xc0, //   End Collection
    0xc0, // End Collection
];

const DEVICE_DESCRIPTOR: [u8; 18] = [
    18, 1, // bLength, DEVICE
    0x00, 0x02, // bcdUSB 2.00
    0, 0, 0,  // class, subclass, protocol: per interface
    64, // bMaxPacketSize0
    0x27, 0x06, // idVendor 0x0627 (as QEMU's tablet)
    0x01, 0x00, // idProduct 0x0001
    0x00, 0x01, // bcdDevice 1.00
    1, 2, 3, // iManufacturer, iProduct, iSerialNumber
    1, // bNumConfigurations
];

fn configuration_descriptor() -> Vec<u8> {
    let report_length = REPORT_DESCRIPTOR.len() as u16;
    let mut out = vec![
        // Configuration: total length 34, one interface, value 1, bus
        // powered with remote wakeup, 100 mA.
        9, 2, 34, 0, 1, 1, 0, 0xa0, 50, // Interface 0: HID, no boot protocol.
        9, 4, 0, 0, 1, 3, 0, 0, 0, // HID 1.01, one report descriptor.
        9, 0x21, 0x01, 0x01, 0, 1, 0x22,
    ];
    out.extend_from_slice(&report_length.to_le_bytes());
    // Endpoint 1 IN, interrupt, 8 bytes, every 1 ms.
    out.extend_from_slice(&[7, 5, 0x81, 3, 8, 0, 1]);
    out
}

fn string_descriptor(text: &str) -> Vec<u8> {
    let mut out = vec![0, 3];
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out[0] = out.len() as u8;
    out
}

impl Tablet {
    fn reset(&mut self) {
        self.configuration = 0;
        self.idle = 0;
        self.protocol = 1;
        self.reports.clear();
    }

    fn current(&self) -> [u8; 6] {
        let x = self.x.to_le_bytes();
        let y = self.y.to_le_bytes();
        [
            self.buttons,
            x[0],
            x[1],
            y[0],
            y[1],
            self.wheel.clamp(-127, 127) as i8 as u8,
        ]
    }

    fn input(&mut self, event: serials_display::InputEvent) {
        match (event.kind, event.code) {
            (3, 0) => self.x = event.value.min(0x7fff) as u16,
            (3, 1) => self.y = event.value.min(0x7fff) as u16,
            (1, code @ 272..=276) => {
                let bit = match code {
                    272 => 0, // left
                    273 => 1, // right
                    274 => 2, // middle
                    275 => 3, // side
                    _ => 4,   // extra
                };
                if event.value != 0 {
                    self.buttons |= 1 << bit;
                } else {
                    self.buttons &= !(1 << bit);
                }
            }
            (2, 8) => self.wheel += event.value as i32,
            (0, _) => {
                if self.configuration == 0 {
                    self.wheel = 0;
                    return;
                }
                let report = self.current();
                self.wheel = 0;
                // Absolute motion can be merged: keep only the newest of a
                // run of reports that differ in position alone.
                if let Some(last) = self.reports.back_mut()
                    && last[0] == report[0]
                    && last[5] == 0
                    && report[5] == 0
                {
                    *last = report;
                    return;
                }
                if self.reports.len() < 256 {
                    self.reports.push_back(report);
                }
            }
            _ => {}
        }
    }

    fn has_report(&self) -> bool {
        !self.reports.is_empty()
    }

    fn take_report(&mut self) -> [u8; 6] {
        self.reports.pop_front().unwrap_or_else(|| self.current())
    }

    /// Handles a control request (the 8 setup bytes). Returns the data to
    /// send for an IN request (empty for OUT), or `None` to stall.
    fn control(&mut self, setup: &[u8; 8]) -> Option<Vec<u8>> {
        let (kind, request) = (setup[0], setup[1]);
        let value = u16::from_le_bytes([setup[2], setup[3]]);
        if trace_enabled() {
            eprintln!("xhci: tablet request {kind:#04x} {request:#04x} value {value:#06x}");
        }
        match (kind, request) {
            // GET_STATUS (device, interface, endpoint)
            (0x80..=0x82, 0x00) => Some(vec![0, 0]),
            // CLEAR_FEATURE / SET_FEATURE
            (0x00..=0x02, 0x01 | 0x03) => Some(Vec::new()),
            // SET_ADDRESS (normally done by Address Device)
            (0x00, 0x05) => Some(Vec::new()),
            (0x80, 0x06) => match (value >> 8, value & 0xff) {
                (1, _) => Some(DEVICE_DESCRIPTOR.to_vec()),
                (2, 0) => Some(configuration_descriptor()),
                (3, 0) => Some(vec![4, 3, 0x09, 0x04]),
                (3, 1) => Some(string_descriptor("Serials")),
                (3, 2) => Some(string_descriptor("Serials USB Tablet")),
                (3, 3) => Some(string_descriptor("1")),
                // Device qualifier, BOS, Microsoft OS string: not a
                // high-speed device, no such descriptors.
                _ => None,
            },
            // GET_DESCRIPTOR (interface): HID and report descriptors.
            (0x81, 0x06) => match value >> 8 {
                0x21 => Some(configuration_descriptor()[18..27].to_vec()),
                0x22 => Some(REPORT_DESCRIPTOR.to_vec()),
                _ => None,
            },
            (0x80, 0x08) => Some(vec![self.configuration]),
            (0x00, 0x09) => {
                self.configuration = value as u8;
                Some(Vec::new())
            }
            (0x81, 0x0a) => Some(vec![0]),    // GET_INTERFACE
            (0x01, 0x0b) => Some(Vec::new()), // SET_INTERFACE
            // HID class: GET_REPORT, GET_IDLE, GET_PROTOCOL, SET_REPORT,
            // SET_IDLE, SET_PROTOCOL.
            (0xa1, 0x01) => Some(self.current().to_vec()),
            (0xa1, 0x02) => Some(vec![self.idle]),
            (0xa1, 0x03) => Some(vec![self.protocol]),
            (0x21, 0x09) => Some(Vec::new()),
            (0x21, 0x0a) => {
                self.idle = (value >> 8) as u8;
                Some(Vec::new())
            }
            (0x21, 0x0b) => {
                self.protocol = value as u8;
                Some(Vec::new())
            }
            _ => None,
        }
    }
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

    // Guest memory layout for the tests.
    const DCBAA: u64 = 0x1000;
    const CMD_RING: u64 = 0x2000;
    const ERST: u64 = 0x3000;
    const EVENT_RING: u64 = 0x4000;
    const INPUT_CTX: u64 = 0x5000;
    const OUTPUT_CTX: u64 = 0x6000;
    const EP0_RING: u64 = 0x7000;
    const EP1_RING: u64 = 0x8000;
    const BUFFER: u64 = 0x9000;

    /// A guest driver stand-in: rings it produces into and the events it
    /// has consumed.
    struct Guest {
        ram: Ram,
        xhci: Xhci,
        pointer: PointerQueue,
        command: u64,
        ep0: u64,
        ep1: u64,
        events: u64,
    }

    impl Guest {
        fn new() -> Self {
            let pointer: PointerQueue = Arc::default();
            let mut guest = Self {
                ram: Ram(vec![0; 0x10000]),
                xhci: Xhci::new(
                    Rc::new(Cell::new(0x1000_0000)),
                    Rc::new(Cell::new(false)),
                    Arc::clone(&pointer),
                ),
                pointer,
                command: CMD_RING,
                ep0: EP0_RING,
                ep1: EP1_RING,
                events: EVENT_RING,
            };
            // One event ring segment of 16 TRBs.
            guest.ram.0[ERST as usize..ERST as usize + 8]
                .copy_from_slice(&EVENT_RING.to_le_bytes());
            guest.ram.0[ERST as usize + 8] = 16;
            guest.write(0x70, DCBAA);
            guest.write(0x58, CMD_RING | 1);
            guest.write(RUNTIME + 0x28, 1);
            guest.write(RUNTIME + 0x30, ERST);
            guest.write(RUNTIME + 0x38, EVENT_RING);
            guest.write(RUNTIME + 0x20, 2);
            guest.write(0x40, u64::from(CMD_RUN | CMD_INTE));
            guest
        }

        fn write(&mut self, offset: u64, value: u64) {
            self.xhci.write_with_mem(offset, value, 8, &mut self.ram);
        }

        fn put_trb(&mut self, at: u64, parameter: u64, status: u32, control: u32) {
            let a = at as usize;
            self.ram.0[a..a + 8].copy_from_slice(&parameter.to_le_bytes());
            self.ram.0[a + 8..a + 12].copy_from_slice(&status.to_le_bytes());
            self.ram.0[a + 12..a + 16].copy_from_slice(&(control | TRB_CYCLE).to_le_bytes());
        }

        /// Pops the next event: (parameter, status, control).
        fn event(&mut self) -> Option<(u64, u32, u32)> {
            let a = self.events as usize;
            let control = u32::from_le_bytes(self.ram.0[a + 12..a + 16].try_into().unwrap());
            if control & TRB_CYCLE == 0 {
                return None;
            }
            self.events += 16;
            Some((
                u64::from_le_bytes(self.ram.0[a..a + 8].try_into().unwrap()),
                u32::from_le_bytes(self.ram.0[a + 8..a + 12].try_into().unwrap()),
                control,
            ))
        }

        fn command(&mut self, parameter: u64, control: u32) -> (u32, u32) {
            let at = self.command;
            self.put_trb(at, parameter, 0, control);
            self.command += 16;
            self.write(DOORBELL, 0);
            let (p, status, control) = self.event().expect("command completion");
            assert_eq!(p, at);
            assert_eq!((control >> 10) & 0x3f, EVENT_COMMAND);
            (status >> 24, control >> 24)
        }

        /// A control IN request with one data stage into BUFFER.
        fn control_in(&mut self, setup: [u8; 8], length: u32) -> (u32, Vec<u8>) {
            let setup = u64::from_le_bytes(setup);
            self.put_trb(self.ep0, setup, 8, (TRB_SETUP << 10) | TRB_IDT | (3 << 16));
            self.put_trb(
                self.ep0 + 16,
                BUFFER,
                length,
                (TRB_DATA << 10) | (1 << 16) | TRB_ISP,
            );
            self.put_trb(self.ep0 + 32, 0, 0, (TRB_STATUS << 10) | TRB_IOC);
            self.ep0 += 48;
            self.write(DOORBELL + 4, 1);
            let mut code = CC_SUCCESS;
            let mut residual = 0;
            while let Some((_, status, _)) = self.event() {
                if status >> 24 != CC_SUCCESS {
                    code = status >> 24;
                    residual = status & 0xff_ffff;
                }
            }
            let got = length - residual;
            (
                code,
                self.ram.0[BUFFER as usize..(BUFFER as u32 + got) as usize].to_vec(),
            )
        }
    }

    fn enumerate(guest: &mut Guest) -> u32 {
        // The port shows a connected full-speed device; reset enables it.
        let (_, _, control) = guest.event().expect("port status change at start");
        assert_eq!((control >> 10) & 0x3f, EVENT_PORT);
        guest.write(PORTSC, u64::from(PORT_PP | PORT_PR));
        let (parameter, _, _) = guest.event().expect("port reset change");
        assert_eq!(parameter >> 24, 1);
        assert_ne!(guest.xhci.portsc & PORT_PED, 0);
        let (code, slot) = guest.command(0, CMD_ENABLE_SLOT << 10);
        assert_eq!((code, slot), (CC_SUCCESS, 1));
        guest.ram.0[DCBAA as usize + 8..DCBAA as usize + 16]
            .copy_from_slice(&OUTPUT_CTX.to_le_bytes());
        // Input context: add slot and EP0; root hub port 1; EP0 ring.
        let ictx = INPUT_CTX as usize;
        guest.ram.0[ictx + 4..ictx + 8].copy_from_slice(&3u32.to_le_bytes());
        guest.ram.0[ictx + 32 + 4..ictx + 32 + 8].copy_from_slice(&(1u32 << 16).to_le_bytes());
        guest.ram.0[ictx + 64 + 8..ictx + 64 + 16].copy_from_slice(&(EP0_RING | 1).to_le_bytes());
        let (code, _) = guest.command(INPUT_CTX, (CMD_ADDRESS_DEVICE << 10) | (1 << 24));
        assert_eq!(code, CC_SUCCESS);
        let state = u32::from_le_bytes(
            guest.ram.0[OUTPUT_CTX as usize + 12..OUTPUT_CTX as usize + 16]
                .try_into()
                .unwrap(),
        );
        assert_eq!(state >> 27, SLOT_ADDRESSED);
        1
    }

    #[test]
    fn enumerates_and_serves_descriptors() {
        let mut guest = Guest::new();
        enumerate(&mut guest);
        let (code, device) = guest.control_in([0x80, 6, 0, 1, 0, 0, 18, 0], 64);
        assert_eq!(code, CC_SHORT_PACKET);
        assert_eq!(device, DEVICE_DESCRIPTOR);
        let (_, config) = guest.control_in([0x80, 6, 0, 2, 0, 0, 255, 0], 255);
        assert_eq!(config.len(), 34);
        assert_eq!(config[2], 34);
        let (_, report) = guest.control_in([0x81, 6, 0, 0x22, 0, 0, 74, 0], 74);
        assert_eq!(report, REPORT_DESCRIPTOR);
        // Unknown descriptors stall EP0, which then needs a Reset Endpoint.
        let (code, _) = guest.control_in([0x80, 6, 0, 6, 0, 0, 10, 0], 10);
        assert_eq!(code, CC_STALL);
        assert_eq!(guest.xhci.slots[0].endpoints[1].state, EP_HALTED);
        let (code, _) = guest.command(0, (CMD_RESET_ENDPOINT << 10) | (1 << 16) | (1 << 24));
        assert_eq!(code, CC_SUCCESS);
        // The guest moves the dequeue pointer past the failed request; the
        // next doorbell restarts the stopped endpoint.
        let (code, _) = guest.command(
            guest.ep0 | 1,
            (CMD_SET_TR_DEQUEUE << 10) | (1 << 16) | (1 << 24),
        );
        assert_eq!(code, CC_SUCCESS);
        let (code, device) = guest.control_in([0x80, 6, 0, 1, 0, 0, 18, 0], 18);
        assert_eq!((code, device.len()), (CC_SUCCESS, 18));
    }

    #[test]
    fn delivers_pointer_reports_on_the_interrupt_endpoint() {
        let mut guest = Guest::new();
        enumerate(&mut guest);
        let (code, _) = guest.control_in([0x00, 9, 1, 0, 0, 0, 0, 0], 0);
        assert_eq!(code, CC_SUCCESS);
        // Configure EP1 IN (DCI 3) with its ring.
        let ictx = INPUT_CTX as usize;
        guest.ram.0[ictx..ictx + 8].fill(0);
        guest.ram.0[ictx + 4..ictx + 8].copy_from_slice(&((1u32 << 3) | 1).to_le_bytes());
        guest.ram.0[ictx + 32..ictx + 36].copy_from_slice(&(3u32 << 27).to_le_bytes());
        let ep = ictx + 32 + 32 * 3;
        guest.ram.0[ep + 8..ep + 16].copy_from_slice(&(EP1_RING | 1).to_le_bytes());
        let (code, _) = guest.command(INPUT_CTX, (CMD_CONFIGURE_ENDPOINT << 10) | (1 << 24));
        assert_eq!(code, CC_SUCCESS);
        // The guest queues an 8-byte read (Normal + Event Data) before any
        // input exists: nothing completes.
        guest.put_trb(
            guest.ep1,
            BUFFER,
            8,
            (TRB_NORMAL << 10) | TRB_ISP | TRB_CHAIN,
        );
        guest.put_trb(guest.ep1 + 16, 0xabcd, 0, (TRB_EVENT_DATA << 10) | TRB_IOC);
        guest.ep1 += 32;
        guest.write(DOORBELL + 4, 3);
        assert!(guest.event().is_none());
        // A move then a click: two reports, the first one delivered now.
        {
            let mut queue = guest.pointer.lock().unwrap();
            for (kind, code, value) in [
                (3, 0, 16384),
                (3, 1, 8192),
                (0, 0, 0),
                (1, 272, 1),
                (0, 0, 0),
            ] {
                queue.push_back(serials_display::InputEvent { kind, code, value });
            }
        }
        guest.xhci.poll(&mut guest.ram);
        let (parameter, status, control) = guest.event().expect("short packet on the Normal TRB");
        assert_eq!((status >> 24, status & 0xffffff), (CC_SHORT_PACKET, 2));
        assert_eq!(parameter, EP1_RING);
        assert_eq!(control & TRB_EVENT_DATA_FLAG, 0);
        assert!(
            guest.event().is_none(),
            "one event per TD after a short packet"
        );
        assert_eq!(
            &guest.ram.0[BUFFER as usize..BUFFER as usize + 6],
            &[0, 0, 0x40, 0, 0x20, 0]
        );
        // The click waits for the next queued read.
        guest.put_trb(guest.ep1, BUFFER, 8, (TRB_NORMAL << 10) | TRB_IOC);
        guest.write(DOORBELL + 4, 3);
        let (_, status, _) = guest.event().expect("second report");
        assert_eq!(status >> 24, CC_SHORT_PACKET);
        assert_eq!(guest.ram.0[BUFFER as usize], 1, "left button down");
    }
}
