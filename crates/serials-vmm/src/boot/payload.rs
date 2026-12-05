//! A tiny AArch64 assembler enough for a boot payload, plus a hello payload.
//!
//! Keeping the payload as encoded instructions avoids a cross toolchain and
//! makes the first HVF milestone self-contained.

pub fn movz(rd: u32, imm16: u16, shift: u32) -> u32 {
    0xd280_0000 | ((shift / 16) << 21) | ((imm16 as u32) << 5) | rd
}

pub fn movk(rd: u32, imm16: u16, shift: u32) -> u32 {
    0xf280_0000 | ((shift / 16) << 21) | ((imm16 as u32) << 5) | rd
}

pub fn adr(rd: u32, offset: i32) -> u32 {
    let imm = offset as i64;
    let immlo = (imm & 3) as u32;
    let immhi = ((imm >> 2) & 0x7ffff) as u32;
    0x1000_0000 | (immlo << 29) | (immhi << 5) | rd
}

pub fn ldrb_post(rt: u32, rn: u32, imm9: i32) -> u32 {
    0x3840_0400 | (((imm9 as u32) & 0x1ff) << 12) | (rn << 5) | rt
}

pub fn strb_offset(rt: u32, rn: u32, imm12: u32) -> u32 {
    0x3900_0000 | ((imm12 & 0xfff) << 10) | (rn << 5) | rt
}

pub fn cbz(rt: u32, offset: i32) -> u32 {
    let imm19 = ((offset >> 2) as u32) & 0x7ffff;
    0x3400_0000 | (imm19 << 5) | rt
}

pub fn b(offset: i32) -> u32 {
    let imm26 = ((offset >> 2) as u32) & 0x03ff_ffff;
    0x1400_0000 | imm26
}

pub fn hvc(imm16: u16) -> u32 {
    0xd400_0002 | ((imm16 as u32) << 5)
}

#[allow(dead_code)]
pub const NOP: u32 = 0xd503_201f;

/// "Hello from Serials\n", then PSCI SYSTEM_OFF.
pub fn hello_payload() -> Vec<u8> {
    let mut w: Vec<u32> = Vec::new();
    w.push(movz(1, 0x0900, 16)); // x1 = 0x0900_0000 (UART)
    w.push(adr(2, 0)); // x2 = msg (patched below)
    let loop_idx = w.len() as i32;
    w.push(ldrb_post(3, 2, 1)); // w3 = *x2++
    let cbz_idx = w.len() as i32;
    w.push(cbz(3, 0)); // if 0 -> done
    w.push(strb_offset(3, 1, 0)); // UART_DR = w3
    w.push(b(0)); // back to loop (patched)
    let done_idx = w.len() as i32;
    w.push(movz(0, 0x8400, 16)); // x0 = 0x8400_0000
    w.push(movk(0, 0x0008, 0)); // x0 = 0x8400_0008 (SYSTEM_OFF)
    w.push(hvc(0));
    w.push(b(0)); // spin if the PSCI call returns
    let msg_idx = w.len() as i32;

    w[1] = adr(2, (msg_idx - 1) * 4);
    w[cbz_idx as usize] = cbz(3, (done_idx - cbz_idx) * 4);
    w[(loop_idx + 3) as usize] = b((loop_idx - (loop_idx + 3)) * 4);

    let mut bytes = Vec::with_capacity(w.len() * 4 + 32);
    for insn in w {
        bytes.extend_from_slice(&insn.to_le_bytes());
    }
    bytes.extend_from_slice(b"Hello from Serials\n\0");
    while bytes.len() % 4 != 0 {
        bytes.push(0);
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodings_match_reference() {
        assert_eq!(movz(1, 0x0900, 16), 0xd2a1_2001);
        assert_eq!(movz(0, 0x8400, 16), 0xd2b0_8000);
        assert_eq!(movk(0, 0x0008, 0), 0xf280_0100);
        assert_eq!(strb_offset(3, 1, 0), 0x3900_0023);
        assert_eq!(ldrb_post(3, 2, 1), 0x3840_1443);
        assert_eq!(cbz(3, 12), 0x3400_0063);
        assert_eq!(b(-12), 0x17ff_fffd);
        assert_eq!(adr(2, 36), 0x1000_0122);
        assert_eq!(hvc(0), 0xd400_0002);
        assert_eq!(NOP, 0xd503_201f);
    }

    #[test]
    fn hello_payload_is_word_aligned_and_has_message() {
        let p = hello_payload();
        assert_eq!(p.len() % 4, 0);
        let message = b"Hello from Serials\n";
        assert!(p.windows(message.len()).any(|w| w == message));
        // First instruction is MOVZ x1, #0x900, lsl #16.
        assert_eq!(u32::from_le_bytes(p[0..4].try_into().unwrap()), 0xd2a1_2001);
    }
}
