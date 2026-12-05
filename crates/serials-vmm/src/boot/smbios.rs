//! SMBIOS tables for the guest, in QEMU's fw_cfg format.
//!
//! AAVMF's SmbiosPlatformDxe installs every structure in
//! `etc/smbios/smbios-tables`, and DetectSmbiosVersionLib takes the version
//! from the SMBIOS 3.0 entry point in `etc/smbios/smbios-anchor` (only when
//! its maximum size equals the tables' length). Without them Windows has no
//! processor record and makes up a clock speed (3072 MHz = 128 x CNTFRQ) and
//! leaves the manufacturer, model and memory fields empty.

use crate::platform::RAM_BASE;

pub const TABLES_FILE: &str = "etc/smbios/smbios-tables";
pub const ANCHOR_FILE: &str = "etc/smbios/smbios-anchor";

pub struct Tables {
    pub tables: Vec<u8>,
    pub anchor: Vec<u8>,
}

/// One structure: the formatted area (header included, handle and length
/// filled in here) followed by its strings.
fn structure(out: &mut Vec<u8>, kind: u8, handle: u16, body: &[u8], strings: &[&str]) {
    out.push(kind);
    out.push(4 + body.len() as u8);
    out.extend_from_slice(&handle.to_le_bytes());
    out.extend_from_slice(body);
    for s in strings {
        out.extend_from_slice(s.as_bytes());
        out.push(0);
    }
    if strings.is_empty() {
        out.push(0);
    }
    out.push(0);
}

const ARRAY_HANDLE: u16 = 0x1000;

pub fn build(cpus: usize, ram_len: u64, cpu_name: &str, cpu_mhz: u16, uuid: [u8; 16]) -> Tables {
    let mut t = Vec::new();

    // Type 0, BIOS: characteristics not supported; UEFI and virtual machine.
    let mut b = vec![1, 2, 0x00, 0xe8, 3, 0];
    b.extend_from_slice(&0x08u64.to_le_bytes());
    b.extend_from_slice(&[0x00, 0x18, 0, 1, 0xff, 0xff]);
    structure(&mut t, 0, 0x0000, &b, &["Serials", "0.1", "10/31/2026"]);

    // Type 1, system: wake-up type power switch.
    let mut b = vec![1, 2, 3, 0];
    b.extend_from_slice(&uuid);
    b.extend_from_slice(&[6, 0, 4]);
    structure(
        &mut t,
        1,
        0x0100,
        &b,
        &[
            "Serials",
            "Serials Virtual Machine",
            "0.1",
            "Virtual Machine",
        ],
    );

    // Type 3, chassis: other; states safe; no security.
    let mut b = vec![1, 0x01, 0, 0, 0, 3, 3, 3, 2];
    b.extend_from_slice(&[0; 4]);
    b.extend_from_slice(&[0, 0, 0, 0]);
    structure(&mut t, 3, 0x0300, &b, &["Serials"]);

    // Type 4, processor: one package of `cpus` cores. Family 0xfe defers to
    // Family 2 (0x101, ARMv8); characteristics are 64-bit capable,
    // multi-core, execute protection and ARM64 SoC ID.
    let cores = cpus as u8;
    let mut b = vec![1, 3, 0xfe, 2];
    b.extend_from_slice(&0u64.to_le_bytes());
    b.extend_from_slice(&[3, 0]);
    b.extend_from_slice(&0u16.to_le_bytes());
    b.extend_from_slice(&cpu_mhz.to_le_bytes());
    b.extend_from_slice(&cpu_mhz.to_le_bytes());
    b.extend_from_slice(&[0x41, 0x06]);
    b.extend_from_slice(&[0xff; 6]);
    b.extend_from_slice(&[0, 0, 0, cores, cores, cores]);
    b.extend_from_slice(&0x022cu16.to_le_bytes());
    b.extend_from_slice(&0x0101u16.to_le_bytes());
    for _ in 0..3 {
        b.extend_from_slice(&(cpus as u16).to_le_bytes());
    }
    structure(&mut t, 4, 0x0400, &b, &["CPU 0", "Apple", cpu_name]);

    // Type 16, physical memory array: system memory, one device. The
    // capacity is in KiB, or 0x8000_0000 and the extended field in bytes.
    let kib = ram_len / 1024;
    let mut b = vec![0x01, 0x03, 0x03];
    if kib < 0x8000_0000 {
        b.extend_from_slice(&(kib as u32).to_le_bytes());
    } else {
        b.extend_from_slice(&0x8000_0000u32.to_le_bytes());
    }
    b.extend_from_slice(&0xfffeu16.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&if kib < 0x8000_0000 { 0 } else { ram_len }.to_le_bytes());
    structure(&mut t, 16, ARRAY_HANDLE, &b, &[]);

    // Type 17, memory device: one DIMM holding all of RAM. Sizes of 32 GiB
    // and up use the extended size (MiB).
    let mib = ram_len / (1024 * 1024);
    let mut b = Vec::new();
    b.extend_from_slice(&ARRAY_HANDLE.to_le_bytes());
    b.extend_from_slice(&0xfffeu16.to_le_bytes());
    b.extend_from_slice(&0xffffu16.to_le_bytes());
    b.extend_from_slice(&0xffffu16.to_le_bytes());
    b.extend_from_slice(&(if mib < 0x7fff { mib as u16 } else { 0x7fff }).to_le_bytes());
    b.extend_from_slice(&[0x09, 0, 1, 0, 0x07]);
    b.extend_from_slice(&0x0002u16.to_le_bytes());
    b.extend_from_slice(&0u16.to_le_bytes());
    b.extend_from_slice(&[2, 0, 0, 0, 0]);
    b.extend_from_slice(&(if mib < 0x7fff { 0 } else { mib as u32 }).to_le_bytes());
    b.extend_from_slice(&[0; 8]);
    structure(&mut t, 17, 0x1100, &b, &["DIMM 0", "Serials"]);

    // Type 19, memory array mapped address, in KiB.
    let start = RAM_BASE / 1024;
    let end = start + kib - 1;
    let mut b = Vec::new();
    b.extend_from_slice(&(start as u32).to_le_bytes());
    b.extend_from_slice(&(end as u32).to_le_bytes());
    b.extend_from_slice(&ARRAY_HANDLE.to_le_bytes());
    b.push(1);
    b.extend_from_slice(&[0; 16]);
    structure(&mut t, 19, 0x1300, &b, &[]);

    // Type 32, system boot information: no errors.
    structure(&mut t, 32, 0x2000, &[0; 7], &[]);
    structure(&mut t, 127, 0x7f00, &[], &[]);

    let mut anchor = b"_SM3_".to_vec();
    anchor.extend_from_slice(&[0, 0x18, 3, 0, 0, 1, 0]);
    anchor.extend_from_slice(&(t.len() as u32).to_le_bytes());
    anchor.extend_from_slice(&0u64.to_le_bytes());
    anchor[5] = 0u8.wrapping_sub(anchor.iter().fold(0u8, |a, b| a.wrapping_add(*b)));
    Tables { tables: t, anchor }
}

/// The host CPU's name and its performance cores' top clock. macOS reports
/// no clock on Apple silicon, so it comes from the chip generation;
/// SERIALS_CPU_MHZ overrides it.
pub fn host_cpu() -> (String, u16) {
    let name = sysctl_string("machdep.cpu.brand_string").unwrap_or_else(|| "Apple silicon".into());
    let mhz = std::env::var("SERIALS_CPU_MHZ")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| {
            let generation = |g: &str| name.split_whitespace().any(|w| w == g);
            let pro = name.contains("Pro") || name.contains("Max") || name.contains("Ultra");
            match () {
                _ if generation("M1") => 3200,
                _ if generation("M2") => 3500,
                _ if generation("M3") => 4050,
                _ if generation("M4") && pro => 4500,
                _ if generation("M4") => 4400,
                _ => 3200,
            }
        });
    (name, mhz)
}

fn sysctl_string(name: &str) -> Option<String> {
    let key = std::ffi::CString::new(name).ok()?;
    let mut buf = [0u8; 128];
    let mut len = buf.len();
    // SAFETY: buf and len describe a writable buffer; no new value is set.
    let rc = unsafe {
        libc::sysctlbyname(
            key.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    let text = buf[..len].split(|b| *b == 0).next()?;
    Some(String::from_utf8_lossy(text).trim().to_string())
}

/// A stable system UUID derived from `seed` (the disk path), so Windows sees
/// the same machine on every boot. Version 4 / variant 1 bits are set.
pub fn uuid_from(seed: &[u8]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for (half, chunk) in out.chunks_mut(8).enumerate() {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ half as u64;
        for b in seed {
            h = (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3);
        }
        chunk.copy_from_slice(&h.to_le_bytes());
    }
    out[7] = (out[7] & 0x0f) | 0x40;
    out[8] = (out[8] & 0x3f) | 0x80;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (type, formatted length, strings, offset) for each structure.
    fn walk(t: &[u8]) -> Vec<(u8, usize, Vec<String>, usize)> {
        let mut out = Vec::new();
        let mut at = 0;
        while at < t.len() {
            let (kind, len) = (t[at], t[at + 1] as usize);
            let mut p = at + len;
            let mut strings = Vec::new();
            while t[p] != 0 {
                let end = p + t[p..].iter().position(|b| *b == 0).unwrap();
                strings.push(String::from_utf8(t[p..end].to_vec()).unwrap());
                p = end + 1;
            }
            p += if strings.is_empty() { 2 } else { 1 };
            out.push((kind, len, strings, at));
            at = p;
        }
        out
    }

    #[test]
    fn structures_have_spec_lengths_and_strings() {
        let tables = build(4, 4 << 30, "Apple M4", 4400, uuid_from(b"disk"));
        let found = walk(&tables.tables);
        let kinds: Vec<(u8, usize)> = found.iter().map(|(k, l, _, _)| (*k, *l)).collect();
        assert_eq!(
            kinds,
            [
                (0, 0x18),
                (1, 0x1b),
                (3, 0x15),
                (4, 0x30),
                (16, 0x17),
                (17, 0x28),
                (19, 0x1f),
                (32, 0x0b),
                (127, 4)
            ]
        );
        assert_eq!(found[3].2, ["CPU 0", "Apple", "Apple M4"]);
        let t4 = &tables.tables[found[3].3..];
        assert_eq!(u16::from_le_bytes([t4[0x16], t4[0x17]]), 4400);
        assert_eq!(t4[0x23], 4);
    }

    #[test]
    fn anchor_matches_tables_and_checksums() {
        let tables = build(1, 1 << 30, "x", 1000, [0; 16]);
        let a = &tables.anchor;
        assert_eq!((a.len(), &a[..5], a[7]), (24, &b"_SM3_"[..], 3));
        assert_eq!(
            u32::from_le_bytes(a[12..16].try_into().unwrap()) as usize,
            tables.tables.len()
        );
        assert_eq!(a.iter().fold(0u8, |s, b| s.wrapping_add(*b)), 0);
    }

    #[test]
    fn memory_ranges_follow_ram() {
        let tables = build(1, 4 << 30, "x", 1000, [0; 16]);
        let t = &tables.tables;
        let at = walk(t).iter().find(|s| s.0 == 19).unwrap().3;
        let start = u32::from_le_bytes(t[at + 4..at + 8].try_into().unwrap());
        let end = u32::from_le_bytes(t[at + 8..at + 12].try_into().unwrap());
        assert_eq!((start, end), (0x10_0000, 0x10_0000 + (4 << 20) - 1));
    }
}
