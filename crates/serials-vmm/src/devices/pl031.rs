//! ARM PL031 real-time clock (QEMU virt: `0x0901_0000`, IRQ 34).

use std::time::{SystemTime, UNIX_EPOCH};

use crate::platform::{MmioDevice, RTC_BASE, RTC_SIZE};

#[derive(Default)]
pub struct Pl031 {
    match_value: u32,
    load: u32,
    control: u32,
    imsc: u32,
    ris: u32,
}

fn now() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0)
}

impl MmioDevice for Pl031 {
    fn base(&self) -> u64 {
        RTC_BASE
    }

    fn size(&self) -> u64 {
        RTC_SIZE
    }

    fn read(&mut self, offset: u64, _size: usize) -> u64 {
        match offset & !3 {
            0x00 => now() as u64,
            0x04 => self.match_value as u64,
            0x08 => self.load as u64,
            0x0c => self.control as u64,
            0x10 => self.imsc as u64,
            0x14 => self.ris as u64,
            0x18 => (self.ris & self.imsc) as u64,
            // PrimeCell peripheral and cell IDs (QEMU's values). AAVMF's
            // PL031 library refuses a device that does not report them,
            // and then the firmware has no clock to give Windows.
            0xfe0..=0xffc => {
                const ID: [u8; 8] = [0x31, 0x10, 0x14, 0x00, 0x0d, 0xf0, 0x05, 0xb1];
                u64::from(ID[((offset & !3) - 0xfe0) as usize / 4])
            }
            _ => 0,
        }
    }

    fn write(&mut self, offset: u64, value: u64, _size: usize) {
        let v = value as u32;
        match offset & !3 {
            0x04 => self.match_value = v,
            0x08 => self.load = v,
            0x0c => self.control = v,
            0x10 => self.imsc = v,
            0x1c => self.ris &= !v,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_is_plausible_and_registers_hold() {
        let mut rtc = Pl031::default();
        let t = rtc.read(0x00, 4);
        // After 2020-01-01 and before 2100.
        assert!(t > 1_577_836_800 && t < 4_102_444_800);
        assert_eq!(
            [0xfe0, 0xfe4, 0xfe8, 0xfec, 0xff0, 0xff4, 0xff8, 0xffc].map(|o| rtc.read(o, 4)),
            [0x31, 0x10, 0x14, 0x00, 0x0d, 0xf0, 0x05, 0xb1]
        );
        rtc.write(0x04, 0x1234, 4);
        assert_eq!(rtc.read(0x04, 4), 0x1234);
        rtc.write(0x0c, 1, 4);
        assert_eq!(rtc.read(0x0c, 4), 1);
    }
}
