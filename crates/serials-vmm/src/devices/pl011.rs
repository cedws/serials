//! ARM PL011 UART, polled. Serial output goes to the host's stdout.

use std::cell::Cell;
use std::io::Write;
use std::rc::Rc;

use crate::platform::{MmioDevice, UART_BASE, UART_SIZE};

const DR: u64 = 0x00;
const FR: u64 = 0x18;
const IBRD: u64 = 0x24;
const FBRD: u64 = 0x28;
const LCR_H: u64 = 0x2c;
const CR: u64 = 0x30;
const IFLS: u64 = 0x34;
const IMSC: u64 = 0x38;
const RIS: u64 = 0x3c;
const MIS: u64 = 0x40;
const ICR: u64 = 0x44;

const INT_RX: u32 = 1 << 4;
const INT_TX: u32 = 1 << 5;
/// Receive timeout: raised with received data, as a driver that unmasks only
/// this one still sees a lone byte.
const INT_RT: u32 = 1 << 6;

pub struct Pl011 {
    cr: u32,
    lcr_h: u32,
    ibrd: u32,
    fbrd: u32,
    imsc: u32,
    ifls: u32,
    ris: u32,
    input: Option<std::sync::mpsc::Receiver<u8>>,
    pending: Option<u8>,
    interrupt: Rc<Cell<bool>>,
}

impl Default for Pl011 {
    fn default() -> Self {
        // UARTEN | TXE | RXE
        Pl011 {
            cr: 0x301,
            lcr_h: 0x70,
            ibrd: 13,
            fbrd: 1,
            imsc: 0,
            ifls: 0,
            ris: 0,
            input: None,
            pending: None,
            interrupt: Rc::new(Cell::new(false)),
        }
    }
}

impl Pl011 {
    pub fn with_input(input: std::sync::mpsc::Receiver<u8>) -> Self {
        Self {
            input: Some(input),
            ..Self::default()
        }
    }

    /// The interrupt line, to be wired to `UART_IRQ`. Level: raised while an
    /// enabled interrupt (receive data, transmit empty) is pending.
    pub fn interrupt(&self) -> Rc<Cell<bool>> {
        Rc::clone(&self.interrupt)
    }

    fn raw_status(&self) -> u32 {
        self.ris
            | if self.pending.is_some() {
                INT_RX | INT_RT
            } else {
                0
            }
    }

    fn update_interrupt(&self) {
        self.interrupt.set(self.raw_status() & self.imsc != 0);
    }

    fn receive(&mut self) {
        if self.pending.is_none() {
            self.pending = self.input.as_ref().and_then(|input| input.try_recv().ok());
        }
    }

    fn store(&mut self, offset: u64, value: u64) {
        let v = value as u32;
        match offset & !3 {
            CR => self.cr = v,
            LCR_H => self.lcr_h = v,
            IBRD => self.ibrd = v,
            FBRD => self.fbrd = v,
            IMSC => {
                self.imsc = v;
                // Transmission is instant, so enabling the transmit
                // interrupt fires it at once.
                if v & INT_TX != 0 {
                    self.ris |= INT_TX;
                }
            }
            IFLS => self.ifls = v,
            ICR => {
                // Clear the requested interrupt bits.
                self.ris &= !v;
            }
            _ => {}
        }
    }
}

impl MmioDevice for Pl011 {
    fn base(&self) -> u64 {
        UART_BASE
    }

    fn size(&self) -> u64 {
        UART_SIZE
    }

    fn read(&mut self, offset: u64, _size: usize) -> u64 {
        if trace_uart() {
            eprintln!("pl011: read {offset:#x}");
        }
        self.receive();
        let value = self.read_register(offset);
        self.update_interrupt();
        value
    }

    fn write(&mut self, offset: u64, value: u64, _size: usize) {
        self.write_register(offset, value);
        self.update_interrupt();
    }

    fn poll(&mut self, _mem: &mut dyn crate::platform::GuestMem) {
        self.receive();
        self.update_interrupt();
    }
}

impl Pl011 {
    fn read_register(&mut self, offset: u64) -> u64 {
        let off = offset & !3;
        // PL011 identification registers, as QEMU exposes them. AAVMF's
        // serial driver probes these before it prints anything.
        if (0xfe0..=0xfec).contains(&off) {
            return [0x11u64, 0x10, 0x34, 0x00][((off - 0xfe0) / 4) as usize];
        }
        if (0xff0..=0xffc).contains(&off) {
            return [0x0du64, 0xf0, 0x05, 0xb1][((off - 0xff0) / 4) as usize];
        }
        match off {
            DR => u64::from(self.pending.take().unwrap_or(0)),
            FR => {
                if self.pending.is_some() {
                    0x80
                } else {
                    0x90
                }
            }
            CR => self.cr as u64,
            LCR_H => self.lcr_h as u64,
            IBRD => self.ibrd as u64,
            FBRD => self.fbrd as u64,
            IMSC => self.imsc as u64,
            IFLS => self.ifls as u64,
            RIS => self.raw_status() as u64,
            MIS => (self.raw_status() & self.imsc) as u64,
            _ => 0,
        }
    }

    fn write_register(&mut self, offset: u64, value: u64) {
        if trace_uart() {
            eprintln!("pl011: write {offset:#x} = {value:#x}");
        }
        match offset & !3 {
            DR => {
                let byte = value as u8;
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(&[byte]);
                let _ = out.flush();
                self.ris |= INT_TX;
            }
            ICR => {
                self.ris &= !(value as u32);
            }
            other => self.store(other, value),
        }
    }
}

/// SERIALS_TRACE_UART, read once.
fn trace_uart() -> bool {
    crate::env_flag!("SERIALS_TRACE_UART")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_is_available_until_the_data_register_is_read() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut uart = Pl011::with_input(rx);
        assert_eq!(uart.read(FR, 4) & 0x10, 0x10);
        tx.send(b'A').unwrap();
        tx.send(b'B').unwrap();
        assert_eq!(uart.read(FR, 4) & 0x10, 0);
        assert_eq!(uart.read(FR, 4) & 0x10, 0);
        assert_eq!(uart.read(DR, 4), u64::from(b'A'));
        assert_eq!(uart.read(DR, 4), u64::from(b'B'));
        assert_eq!(uart.read(FR, 4) & 0x10, 0x10);
    }

    #[test]
    fn interrupt_line_follows_the_mask_for_receive_and_transmit() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut uart = Pl011::with_input(rx);
        let line = uart.interrupt();
        assert!(!line.get());
        uart.write(IMSC, u64::from(INT_RX), 4);
        assert!(!line.get());
        tx.send(b'k').unwrap();
        uart.poll(&mut NoMem);
        assert!(line.get());
        assert_eq!(uart.read(MIS, 4), u64::from(INT_RX));
        uart.write(IMSC, u64::from(INT_RT), 4);
        assert!(line.get());
        uart.write(IMSC, u64::from(INT_RX), 4);
        assert_eq!(uart.read(DR, 4), u64::from(b'k'));
        assert!(!line.get());

        uart.write(IMSC, u64::from(INT_TX), 4);
        assert!(line.get());
        uart.write(ICR, u64::from(INT_TX), 4);
        assert!(!line.get());
    }

    struct NoMem;

    impl crate::platform::GuestMem for NoMem {
        fn read_guest(&self, _: u64, _: &mut [u8]) -> bool {
            false
        }

        fn write_guest(&mut self, _: u64, _: &[u8]) -> bool {
            false
        }
    }
}
