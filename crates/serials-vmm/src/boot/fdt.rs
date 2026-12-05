//! The machine's flattened device tree (written with `vm-fdt`), and the
//! checks on a device tree handed to the firmware.

use crate::platform::{
    FLASH_CODE_SIZE, FLASH_VARS_BASE, FLASH_VARS_SIZE, FW_CFG_BASE, GIC_DIST_BASE, GIC_REDIST_BASE,
    PCI_ECAM_BASE, PCI_ECAM_SIZE, PCI_MMIO_BASE, PCI_MMIO_SIZE, RAM_BASE, RTC_BASE, RTC_SIZE,
    UART_BASE, UART_IRQ, UART_SIZE,
};

use vm_fdt::FdtWriter;

const FDT_MAGIC: u32 = 0xd00d_feed;

const PHANDLE_GIC: u32 = 1;
const PHANDLE_CLK: u32 = 2;

pub fn prepare_boot(dtb: &mut Vec<u8>) -> Result<(), String> {
    if dtb.len() < 40 {
        return Err("device tree header is truncated".into());
    }
    let word = |offset| u32::from_be_bytes(dtb[offset..offset + 4].try_into().unwrap());
    if word(0) != FDT_MAGIC {
        return Err("invalid device tree magic".into());
    }
    let total = word(4) as usize;
    if !(40..=dtb.len()).contains(&total) {
        return Err("device tree size exceeds its input buffer".into());
    }
    if word(20) < 17 || word(24) > 17 {
        return Err("unsupported device tree version".into());
    }
    let mut used = 40;
    for (offset, size, alignment) in [
        (word(8), word(36), 4),
        (word(12), word(32), 1),
        (word(16), 16, 8),
    ] {
        let end = u64::from(offset) + u64::from(size);
        if offset < 40 || offset % alignment != 0 || end > total as u64 {
            return Err("device tree block lies outside its declared size".into());
        }
        used = used.max(end as usize);
    }
    let mut reservation = word(16) as usize;
    loop {
        let end = reservation + 16;
        if end > total {
            return Err("device tree reservation map is unterminated".into());
        }
        used = used.max(end);
        if dtb[reservation..end].iter().all(|byte| *byte == 0) {
            break;
        }
        reservation = end;
    }
    if used > 0x7_c000 {
        return Err("device tree overlaps the firmware stack".into());
    }
    dtb.truncate(used);
    dtb[4..8].copy_from_slice(&(used as u32).to_be_bytes());
    Ok(())
}

fn reg(base: u64, size: u64) -> [u64; 2] {
    [base, size]
}

/// Build the device tree for the fixed machine layout.
pub fn virt(ram_len: u64, cpus: usize) -> Vec<u8> {
    build(ram_len, cpus).expect("the machine's device tree is well formed")
}

fn build(ram_len: u64, cpus: usize) -> Result<Vec<u8>, vm_fdt::Error> {
    let gic_redist_size = 0x2_0000 * cpus.max(1) as u64;
    let mut f = FdtWriter::new()?;
    let root = f.begin_node("")?;
    f.property_u32("#address-cells", 2)?;
    f.property_u32("#size-cells", 2)?;
    f.property_u32("interrupt-parent", PHANDLE_GIC)?;
    f.property_string("compatible", "linux,dummy-virt")?;
    f.property_string("model", "linux,dummy-virt")?;
    f.property_null("dma-coherent")?;

    let node = f.begin_node("aliases")?;
    f.property_string("serial0", "/pl011@9000000")?;
    f.end_node(node)?;

    let node = f.begin_node("chosen")?;
    f.property_string("stdout-path", "/pl011@9000000")?;
    f.end_node(node)?;

    // QEMU's firmware expects the pflash to be described under /flash.
    let node = f.begin_node("flash@0")?;
    f.property_string("compatible", "cfi-flash")?;
    f.property_array_u64(
        "reg",
        &[
            0,
            FLASH_CODE_SIZE as u64,
            FLASH_VARS_BASE,
            FLASH_VARS_SIZE as u64,
        ],
    )?;
    f.property_u32("bank-width", 4)?;
    f.end_node(node)?;

    let node = f.begin_node(&format!("memory@{RAM_BASE:x}"))?;
    f.property_string("device_type", "memory")?;
    f.property_array_u64("reg", &reg(RAM_BASE, ram_len))?;
    f.end_node(node)?;

    let node = f.begin_node("cpus")?;
    f.property_u32("#address-cells", 1)?;
    f.property_u32("#size-cells", 0)?;
    for cpu in 0..cpus.max(1) {
        let node = f.begin_node(&format!("cpu@{cpu:x}"))?;
        f.property_string("device_type", "cpu")?;
        f.property_string("compatible", "arm,cortex-a57")?;
        f.property_u32("reg", cpu as u32)?;
        f.property_string("enable-method", "psci")?;
        f.end_node(node)?;
    }
    f.end_node(node)?;

    let node = f.begin_node("psci")?;
    f.property_string("compatible", "arm,psci-1.0")?;
    f.property_string("method", "hvc")?;
    f.property_u32("cpu_suspend", 0xc400_0001)?;
    f.property_u32("cpu_off", 0x8400_0002)?;
    f.property_u32("cpu_on", 0xc400_0003)?;
    f.property_u32("migrate", 0xc400_0005)?;
    f.end_node(node)?;

    let node = f.begin_node("interrupt-controller@8000000")?;
    f.property_string("compatible", "arm,gic-v3")?;
    f.property_array_u64(
        "reg",
        &[GIC_DIST_BASE, 0x1_0000, GIC_REDIST_BASE, gic_redist_size],
    )?;
    f.property_u32("#interrupt-cells", 3)?;
    f.property_u32("#address-cells", 2)?;
    f.property_u32("#size-cells", 2)?;
    f.property_u32("#redistributor-regions", 1)?;
    f.property_null("interrupt-controller")?;
    f.property_u32("phandle", PHANDLE_GIC)?;
    f.end_node(node)?;

    let node = f.begin_node("timer")?;
    f.property_string("compatible", "arm,armv8-timer")?;
    f.property_array_u32("interrupts", &[1, 13, 4, 1, 14, 4, 1, 11, 4, 1, 10, 4])?;
    f.property_null("always-on")?;
    f.end_node(node)?;

    let node = f.begin_node("pl011@9000000")?;
    f.property_string("compatible", "arm,pl011")?;
    f.property_array_u64("reg", &reg(UART_BASE, UART_SIZE))?;
    f.property_array_u32("interrupts", &[0, UART_IRQ - 32, 4])?;
    f.property_array_u32("clocks", &[PHANDLE_CLK, PHANDLE_CLK])?;
    f.property_string_list("clock-names", vec!["uartclk".into(), "apb_pclk".into()])?;
    f.end_node(node)?;

    let node = f.begin_node("rtc@9010000")?;
    f.property_string("compatible", "arm,pl031")?;
    f.property_array_u64("reg", &reg(RTC_BASE, RTC_SIZE))?;
    f.property_array_u32("interrupts", &[0, 2, 4])?;
    f.end_node(node)?;

    let node = f.begin_node("fw-cfg@9020000")?;
    f.property_string("compatible", "qemu,fw-cfg-mmio")?;
    f.property_array_u64("reg", &reg(FW_CFG_BASE, 0x18))?;
    f.property_null("dma-coherent")?;
    f.end_node(node)?;

    let node = f.begin_node("apb-pclk")?;
    f.property_string("compatible", "fixed-clock")?;
    f.property_u32("#clock-cells", 0)?;
    f.property_u32("clock-frequency", 24_000_000)?;
    f.property_string("clock-output-names", "clk24mhz")?;
    f.property_u32("phandle", PHANDLE_CLK)?;
    f.end_node(node)?;

    let node = f.begin_node("pcie@10000000")?;
    f.property_string("compatible", "pci-host-ecam-generic")?;
    f.property_string("device_type", "pci")?;
    f.property_array_u64("reg", &reg(PCI_ECAM_BASE, PCI_ECAM_SIZE))?;
    f.property_u32("#address-cells", 3)?;
    f.property_u32("#size-cells", 2)?;
    f.property_u32("#interrupt-cells", 1)?;
    f.property_array_u32("bus-range", &[0, 0xff])?;
    f.property_u32("linux,pci-domain", 0)?;
    f.property_null("dma-coherent")?;
    f.property_array_u32(
        "ranges",
        &[
            // I/O: PCI 0 -> CPU 0x3eff0000, 64 KiB.
            0x0100_0000,
            0,
            0,
            0,
            0x3eff_0000,
            0,
            0x1_0000,
            // 32-bit memory, identity mapped.
            0x0200_0000,
            0,
            PCI_MMIO_BASE as u32,
            0,
            PCI_MMIO_BASE as u32,
            0,
            PCI_MMIO_SIZE as u32,
        ],
    )?;
    f.end_node(node)?;

    let node = f.begin_node("pmu")?;
    f.property_string("compatible", "arm,armv8-pmuv3")?;
    f.property_array_u32("interrupts", &[1, 7, 4])?;
    f.end_node(node)?;

    f.end_node(root)?;
    f.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_tree_accepts_qemu_padding() {
        let mut dtb = virt(512 << 20, 1);
        let original = dtb.clone();
        dtb.resize(1024 * 1024, 0);
        dtb[4..8].copy_from_slice(&(1024u32 * 1024).to_be_bytes());
        prepare_boot(&mut dtb).unwrap();
        assert_eq!(dtb, original);
    }

    #[test]
    fn boot_tree_rejects_invalid_headers_and_blocks() {
        assert!(prepare_boot(&mut vec![0; 39]).is_err());
        for (offset, value) in [
            (0, 0),
            (4, 39),
            (4, u32::MAX),
            (8, 41),
            (12, u32::MAX),
            (16, 0),
            (20, 16),
            (24, 18),
            (32, u32::MAX),
            (36, u32::MAX),
        ] {
            let mut dtb = virt(512 << 20, 1);
            dtb[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
            assert!(prepare_boot(&mut dtb).is_err(), "field {offset}");
        }
    }

    #[test]
    fn header_is_well_formed() {
        let dtb = virt(128 << 20, 1);
        let be = |o: usize| u32::from_be_bytes(dtb[o..o + 4].try_into().unwrap());
        assert_eq!(be(0), FDT_MAGIC);
        assert_eq!(be(4) as usize, dtb.len());
        assert_eq!(be(8) as usize + be(36) as usize, be(12) as usize); // struct + size = strings off
        assert_eq!(be(20), 17);
        assert_eq!(be(24), 16);
        assert_eq!(
            &dtb[be(8) as usize..be(8) as usize + 4],
            &1u32.to_be_bytes() // FDT_BEGIN_NODE
        );
    }

    #[test]
    fn contains_platform_nodes() {
        let dtb = virt(128 << 20, 1);
        let text = String::from_utf8_lossy(&dtb);
        for needle in [
            "fw-cfg@9020000",
            "qemu,fw-cfg-mmio",
            "interrupt-controller@8000000",
            "arm,pl011",
            "arm,pl031",
            "psci",
        ] {
            assert!(text.contains(needle), "missing {needle}");
        }
    }
}
