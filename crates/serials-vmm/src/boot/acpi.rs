//! Minimal ACPI tables and the QEMU fw_cfg linker/loader script.
//!
//! AAVMF's `InstallQemuFwCfgTables` requires `etc/table-loader`; it installs
//! every table that an `AddPointer` command points at. We publish an XSDT whose
//! entry points at an MCFG table, so the firmware learns the PCIe ECAM base
//! instead of falling back to an invalid default.

const LOADER_ENTRY_SIZE: usize = 128;
const FILE_NAME_SIZE: usize = 56;

const ALLOCATE: u32 = 1;
const ADD_POINTER: u32 = 2;
const ADD_CHECKSUM: u32 = 3;

const TABLES_FILE: &str = "etc/acpi/tables";
const LOADER_FILE: &str = "etc/table-loader";

const XSDT_OFFSET: usize = 0;
const XSDT_LEN: usize = 68;
const DSDT_OFFSET: usize = 0x80;
const FADT_OFFSET: usize = 0x240;
const FADT_LEN: usize = 276;
const GTDT_OFFSET: usize = 0x480;
const GTDT_LEN: usize = 104;
const MCFG_OFFSET: usize = 0x500;
const MCFG_LEN: usize = 60;
const TPM2_OFFSET: usize = 0x540;
const TPM2_LEN: usize = 76;
const TPM_SSDT_OFFSET: usize = 0x5c0;
#[cfg(test)]
const TPM_SSDT_END: usize = 0x640;
const SPCR_OFFSET: usize = 0x6c0;
/// The DSDT device both SPCR and DBG2 refer to (see dsdt.asl), NUL included.
const UART_NAMESPACE: &[u8] = b"\\_SB.COM1\0";
const SPCR_LEN: usize = 88 + UART_NAMESPACE.len();
const DBG2_OFFSET: usize = 0x740;
const DBG2_LEN: usize = 44 + 38 + UART_NAMESPACE.len();
/// MADT, PPTT and the CPU SSDT follow here; their size depends on the
/// number of CPUs.
const TAIL_OFFSET: usize = 0x7c0;
pub const MAX_CPUS: usize = 8;

// The fixed-offset tables must not overlap.
const _: () = assert!(GTDT_OFFSET + GTDT_LEN <= MCFG_OFFSET);
const _: () = assert!(MCFG_OFFSET + MCFG_LEN <= TPM2_OFFSET);
const _: () = assert!(DBG2_OFFSET + DBG2_LEN <= TAIL_OFFSET);

fn madt_len(cpus: usize, msi: bool) -> usize {
    44 + 24 + 80 * cpus + 16 + if msi { 24 } else { 0 }
}

/// A GICv2m-style MSI frame (HVF's GIC MSI region): writing an SPI number
/// to its SETSPI register raises that SPI.
#[derive(Clone, Copy)]
pub struct MsiFrame {
    pub base: u64,
    pub spi_base: u16,
    pub spi_count: u16,
}

/// PPTT: header, package, one cluster, one leaf per core, a cache node for
/// the cluster's shared L2 and two private caches per core (L1 data and
/// instruction). Sizes are the host's: 64 KiB L1D, 128 KiB L1I, 16 MiB L2.
fn pptt_len(cpus: usize) -> usize {
    36 + 20 + 24 + 28 * cpus + 24 * (1 + 2 * cpus)
}

fn align16(value: usize) -> usize {
    (value + 15) & !15
}

/// Where the CPU-dependent tables go: (MADT, PPTT, CPU SSDT, end).
fn tail_layout(cpus: usize, msi: bool, devices: &[u8]) -> (usize, usize, usize, usize) {
    let madt = TAIL_OFFSET;
    let pptt = align16(madt + madt_len(cpus, msi));
    let ssdt = align16(pptt + pptt_len(cpus));
    (madt, pptt, ssdt, ssdt + cpu_ssdt(cpus, devices).len())
}

/// An AML PkgLength for `len` bytes of contents (the encoding counts its
/// own bytes).
pub fn pkg_length(len: usize) -> Vec<u8> {
    if len + 1 < 0x40 {
        return vec![(len + 1) as u8];
    }
    let total = len + 2;
    if total < 0x1000 {
        return vec![0x40 | (total & 0xf) as u8, (total >> 4) as u8];
    }
    let total = len + 3;
    vec![
        0x80 | (total & 0xf) as u8,
        (total >> 4) as u8,
        (total >> 12) as u8,
    ]
}

/// An SSDT declaring one `ACPI0007` processor device per CPU, `\_SB.CPUn`
/// with `_UID` n (matching the MADT's processor UIDs), followed by
/// `devices` (further device objects for `\_SB`).
fn cpu_ssdt(cpus: usize, devices_aml: &[u8]) -> Vec<u8> {
    let mut devices = Vec::new();
    for cpu in 0..cpus {
        // Device (CPUn) { Name (_HID, "ACPI0007") Name (_UID, n) }
        let mut body = vec![0x08];
        body.extend_from_slice(b"_HID\x0dACPI0007\x00");
        body.push(0x08);
        body.extend_from_slice(b"_UID");
        body.extend_from_slice(&[0x0a, cpu as u8]);
        devices.extend_from_slice(&[0x5b, 0x82, (1 + 4 + body.len()) as u8]);
        devices.extend_from_slice(format!("CPU{cpu:X}").as_bytes());
        devices.extend_from_slice(&body);
    }
    devices.extend_from_slice(devices_aml);
    // Scope (\_SB)
    let mut scope = b"\\_SB_".to_vec();
    scope.extend_from_slice(&devices);
    let mut aml = vec![0x10];
    aml.extend_from_slice(&pkg_length(scope.len()));
    aml.extend_from_slice(&scope);
    let mut ssdt = header(b"SSDT", 36 + aml.len(), b"SERLCPUS");
    ssdt[8] = 2;
    ssdt.extend_from_slice(&aml);
    ssdt[9] = checksum(&ssdt);
    ssdt
}

pub struct Acpi {
    pub tables: Vec<u8>,
    pub loader: Vec<u8>,
}

fn checksum(bytes: &[u8]) -> u8 {
    let sum = bytes.iter().fold(0u8, |a, b| a.wrapping_add(*b));
    0u8.wrapping_sub(sum)
}

fn header(sig: &[u8; 4], len: usize, table_id: &[u8; 8]) -> Vec<u8> {
    let mut t = vec![0u8; 36];
    t[0..4].copy_from_slice(sig);
    t[4..8].copy_from_slice(&(len as u32).to_le_bytes());
    t[8] = 1; // revision
    t[9] = 0; // checksum, filled later
    t[10..16].copy_from_slice(b"SERIAL");
    t[16..24].copy_from_slice(table_id);
    t[24..28].copy_from_slice(&1u32.to_le_bytes());
    t[28..32].copy_from_slice(b"SERL");
    t[32..36].copy_from_slice(&1u32.to_le_bytes());
    t
}

fn entry(kind: u32) -> [u8; LOADER_ENTRY_SIZE] {
    let mut e = [0u8; LOADER_ENTRY_SIZE];
    e[0..4].copy_from_slice(&kind.to_le_bytes());
    e
}

fn set_name(dst: &mut [u8], name: &str) {
    let b = name.as_bytes();
    dst[..b.len()].copy_from_slice(b);
}

fn allocate(name: &str, alignment: u32, zone: u8) -> [u8; LOADER_ENTRY_SIZE] {
    let mut e = entry(ALLOCATE);
    set_name(&mut e[4..4 + FILE_NAME_SIZE], name);
    e[60..64].copy_from_slice(&alignment.to_le_bytes());
    e[64] = zone;
    e
}

fn add_pointer(
    pointer_file: &str,
    pointee_file: &str,
    offset: u32,
    size: u8,
) -> [u8; LOADER_ENTRY_SIZE] {
    let mut e = entry(ADD_POINTER);
    set_name(&mut e[4..4 + FILE_NAME_SIZE], pointer_file);
    set_name(&mut e[60..60 + FILE_NAME_SIZE], pointee_file);
    e[116..120].copy_from_slice(&offset.to_le_bytes());
    e[120] = size;
    e
}

fn add_checksum(file: &str, result: u32, start: u32, len: u32) -> [u8; LOADER_ENTRY_SIZE] {
    let mut e = entry(ADD_CHECKSUM);
    set_name(&mut e[4..4 + FILE_NAME_SIZE], file);
    e[60..64].copy_from_slice(&result.to_le_bytes());
    e[64..68].copy_from_slice(&start.to_le_bytes());
    e[68..72].copy_from_slice(&len.to_le_bytes());
    e
}

/// DBG2 makes Windows Boot Manager fault on this platform,
/// so it is published only when asked for.
fn dbg2_enabled() -> bool {
    std::env::var_os("SERIALS_DBG2").is_some()
}

/// Builds the tables for `cpus` CPUs (1..=MAX_CPUS); with more than one
/// there is also a PPTT.
/// `msi` adds a GIC MSI frame to the MADT.
pub fn build(tpm: bool, cpus: usize, msi: Option<MsiFrame>, devices: &[u8]) -> Acpi {
    let cpus = cpus.clamp(1, MAX_CPUS);
    let smp = cpus > 1;
    let dbg2 = dbg2_enabled();
    let ssdt = include_bytes!("tpm.aml");
    let (madt_offset, pptt_offset, cpu_ssdt_offset, tables_len) =
        tail_layout(cpus, msi.is_some(), devices);
    let xsdt_len = XSDT_LEN
        + if smp { 8 } else { 0 }
        + if tpm { 16 } else { 0 }
        + 8
        + if dbg2 { 8 } else { 0 }
        + 8;
    let mut tables = vec![0u8; tables_len];

    let mut xsdt = header(b"XSDT", xsdt_len, b"SERLXSDT");
    for offset in [FADT_OFFSET, madt_offset, GTDT_OFFSET, MCFG_OFFSET] {
        xsdt.extend_from_slice(&(offset as u64).to_le_bytes());
    }
    if smp {
        xsdt.extend_from_slice(&(pptt_offset as u64).to_le_bytes());
    }
    if tpm {
        xsdt.extend_from_slice(&(TPM2_OFFSET as u64).to_le_bytes());
        xsdt.extend_from_slice(&(TPM_SSDT_OFFSET as u64).to_le_bytes());
        let mut tpm2 = header(b"TPM2", TPM2_LEN, b"SERLTPM2");
        tpm2.resize(TPM2_LEN, 0);
        tpm2[8] = 4;
        tpm2[40..48].copy_from_slice(&(crate::devices::tpm::BASE + 0x40).to_le_bytes());
        tpm2[48..52].copy_from_slice(&7u32.to_le_bytes());
        tables[TPM2_OFFSET..TPM2_OFFSET + TPM2_LEN].copy_from_slice(&tpm2);
        tables[TPM_SSDT_OFFSET..TPM_SSDT_OFFSET + ssdt.len()].copy_from_slice(ssdt);
    }
    xsdt.extend_from_slice(&(SPCR_OFFSET as u64).to_le_bytes());
    if dbg2 {
        xsdt.extend_from_slice(&(DBG2_OFFSET as u64).to_le_bytes());
    }
    xsdt.extend_from_slice(&(cpu_ssdt_offset as u64).to_le_bytes());
    tables[XSDT_OFFSET..XSDT_OFFSET + xsdt_len].copy_from_slice(&xsdt);
    let cpu_ssdt = cpu_ssdt(cpus, devices);
    tables[cpu_ssdt_offset..cpu_ssdt_offset + cpu_ssdt.len()].copy_from_slice(&cpu_ssdt);

    let dsdt = include_bytes!("dsdt.aml");
    assert!(DSDT_OFFSET + dsdt.len() <= FADT_OFFSET);
    tables[DSDT_OFFSET..DSDT_OFFSET + dsdt.len()].copy_from_slice(dsdt);

    let mut fadt = header(b"FACP", FADT_LEN, b"SERLFADT");
    fadt.resize(FADT_LEN, 0);
    fadt[8] = 6;
    fadt[112..116].copy_from_slice(&(1u32 << 20).to_le_bytes());
    // ARM boot flags: PSCI compliant, PSCI over HVC.
    fadt[129..131].copy_from_slice(&3u16.to_le_bytes());
    fadt[131] = 3;
    fadt[140..148].copy_from_slice(&(DSDT_OFFSET as u64).to_le_bytes());
    tables[FADT_OFFSET..FADT_OFFSET + FADT_LEN].copy_from_slice(&fadt);

    // MADT: distributor, one GICC per CPU (MPIDR Aff0 = index, PMU on PPI
    // 23), one GICR range covering every redistributor.
    let madt_len = madt_len(cpus, msi.is_some());
    let mut madt = header(b"APIC", madt_len, b"SERLMADT");
    madt.resize(madt_len, 0);
    madt[8] = 4;
    let dist = 44;
    madt[dist] = 0x0c;
    madt[dist + 1] = 24;
    madt[dist + 20] = 3;
    madt[dist + 8..dist + 16].copy_from_slice(&0x0800_0000u64.to_le_bytes());
    for index in 0..cpus {
        let cpu = dist + 24 + 80 * index;
        madt[cpu] = 0x0b;
        madt[cpu + 1] = 80;
        madt[cpu + 4..cpu + 8].copy_from_slice(&(index as u32).to_le_bytes());
        madt[cpu + 8..cpu + 12].copy_from_slice(&(index as u32).to_le_bytes());
        madt[cpu + 12..cpu + 16].copy_from_slice(&1u32.to_le_bytes());
        madt[cpu + 20..cpu + 24].copy_from_slice(&23u32.to_le_bytes());
        madt[cpu + 68..cpu + 76].copy_from_slice(&(index as u64).to_le_bytes());
    }
    let redist = dist + 24 + 80 * cpus;
    madt[redist] = 0x0e;
    madt[redist + 1] = 16;
    madt[redist + 4..redist + 12].copy_from_slice(&0x080a_0000u64.to_le_bytes());
    madt[redist + 12..redist + 16].copy_from_slice(&(0x2_0000 * cpus as u32).to_le_bytes());
    if let Some(frame) = msi {
        // GIC MSI frame, its SPI range given here (flags bit 0) rather than
        // read from the frame's TYPER.
        let at = redist + 16;
        madt[at] = 0x0d;
        madt[at + 1] = 24;
        madt[at + 8..at + 16].copy_from_slice(&frame.base.to_le_bytes());
        madt[at + 16..at + 20].copy_from_slice(&1u32.to_le_bytes());
        madt[at + 20..at + 22].copy_from_slice(&frame.spi_count.to_le_bytes());
        madt[at + 22..at + 24].copy_from_slice(&frame.spi_base.to_le_bytes());
    }
    tables[madt_offset..madt_offset + madt_len].copy_from_slice(&madt);

    if smp {
        // Windows derives cores/packages from the PPTT; without it every CPU
        // is its own single-core package and Setup rejects the machine.
        let pptt_len = pptt_len(cpus);
        let mut pptt = header(b"PPTT", pptt_len, b"SERLPPTT");
        pptt[8] = 2;
        // Processor hierarchy node with private-resource offsets (byte
        // offsets into this table for private caches).
        let node = |flags: u32, parent: u32, id: u32, resources: &[u32]| {
            let mut n = vec![0u8; 20 + 4 * resources.len()];
            n[1] = n.len() as u8;
            n[4..8].copy_from_slice(&flags.to_le_bytes());
            n[8..12].copy_from_slice(&parent.to_le_bytes());
            n[12..16].copy_from_slice(&id.to_le_bytes());
            n[16..20].copy_from_slice(&(resources.len() as u32).to_le_bytes());
            for (slot, offset) in resources.iter().enumerate() {
                n[20 + 4 * slot..24 + 4 * slot].copy_from_slice(&offset.to_le_bytes());
            }
            n
        };
        // Cache type node: read/write allocate, type and size valid.
        let cache = |cache_type: u32, next: u32, size: u32| {
            let mut n = vec![0u8; 24];
            n[0] = 1;
            n[1] = 24;
            let flags = 0x1 | 0x2 | 0x4 | (cache_type << 3) | 0x20;
            n[4..8].copy_from_slice(&flags.to_le_bytes());
            n[8..12].copy_from_slice(&next.to_le_bytes());
            n[12..16].copy_from_slice(&size.to_le_bytes());
            n[16..18].copy_from_slice(&0u16.to_le_bytes()); // sets: unknown
            n[18] = 0; // associativity: unknown
            n[19] = 128; // cache line size in bytes (Apple silicon)
            n
        };
        let package = 36u32;
        let cluster = package + 20;
        // Caches follow the core nodes.
        let l2 = cluster + 24 + 28 * cpus as u32;
        // Package: physical package + identical implementation.
        pptt.extend(node(0x11, 0, 0, &[]));
        // One P-cluster: identical implementation, with the shared L2.
        pptt.extend(node(0x10, package, 0, &[l2]));
        // Leaf cores: ACPI processor ID valid + leaf, each with its own L1D
        // and L1I.
        for index in 0..cpus {
            let l1d = l2 + 24 + 48 * index as u32;
            pptt.extend(node(0x0a, cluster, index as u32, &[l1d, l1d + 24]));
        }
        // Shared, unified L2 for the cluster; no next level.
        pptt.extend(cache(2, 0, 16 << 20));
        for _ in 0..cpus {
            pptt.extend(cache(0, l2, 64 << 10)); // L1 data
            pptt.extend(cache(1, l2, 128 << 10)); // L1 instruction
        }
        debug_assert_eq!(pptt.len(), pptt_len);
        tables[pptt_offset..pptt_offset + pptt_len].copy_from_slice(&pptt);
    }

    let mut gtdt = header(b"GTDT", GTDT_LEN, b"SERLGTDT");
    gtdt.resize(GTDT_LEN, 0);
    gtdt[8] = 3;
    gtdt[36..44].copy_from_slice(&u64::MAX.to_le_bytes());
    for (offset, interrupt) in [(48, 29u32), (56, 30), (64, 27), (72, 26)] {
        gtdt[offset..offset + 4].copy_from_slice(&interrupt.to_le_bytes());
    }
    gtdt[60..64].copy_from_slice(&4u32.to_le_bytes());
    gtdt[80..88].copy_from_slice(&u64::MAX.to_le_bytes());
    tables[GTDT_OFFSET..GTDT_OFFSET + GTDT_LEN].copy_from_slice(&gtdt);

    let mut mcfg = header(b"MCFG", MCFG_LEN, b"SERLMCFG");
    mcfg.extend_from_slice(&0u64.to_le_bytes()); // reserved
    mcfg.extend_from_slice(&0x1000_0000u64.to_le_bytes());
    mcfg.extend_from_slice(&0u16.to_le_bytes()); // segment
    mcfg.push(0); // start bus
    mcfg.push(0xff); // end bus
    mcfg.extend_from_slice(&0u32.to_le_bytes()); // reserved
    tables[MCFG_OFFSET..MCFG_OFFSET + MCFG_LEN].copy_from_slice(&mcfg);

    // Serial Port Console Redirection: tells Windows which UART its Special
    // Administration Console (bcdedit /ems) and boot debugger may use.
    let mut spcr = header(b"SPCR", SPCR_LEN, b"SERLSPCR");
    spcr.resize(SPCR_LEN, 0);
    spcr[8] = 4; // revision 4: adds clock, precise baud and namespace string
    spcr[36] = 0x03; // Arm PL011 UART
    spcr[40] = 0; // GAS: system memory
    spcr[41] = 32; // register bit width
    spcr[43] = 3; // dword access
    spcr[44..52].copy_from_slice(&crate::platform::UART_BASE.to_le_bytes());
    spcr[52] = 1 << 3; // GIC interrupt
    spcr[54..58].copy_from_slice(&crate::platform::UART_IRQ.to_le_bytes());
    spcr[58] = 7; // 115200 baud
    spcr[60] = 1; // one stop bit
    spcr[62] = 0; // VT100
    spcr[64..66].copy_from_slice(&0xffffu16.to_le_bytes()); // no PCI device
    spcr[66..68].copy_from_slice(&0xffffu16.to_le_bytes());
    // UART clock frequency (0 = indeterminate) and precise baud rate (0 = use
    // the configured one) stay zero. The namespace string names the DSDT
    // device for this UART.
    spcr[84..86].copy_from_slice(&(UART_NAMESPACE.len() as u16).to_le_bytes());
    spcr[86..88].copy_from_slice(&88u16.to_le_bytes()); // namespace offset
    spcr[88..88 + UART_NAMESPACE.len()].copy_from_slice(UART_NAMESPACE);
    tables[SPCR_OFFSET..SPCR_OFFSET + SPCR_LEN].copy_from_slice(&spcr);

    // Debug Port Table 2: Windows expects a described debug port alongside
    // SPCR. One serial device, the same 16550 the SPCR table points at.
    let dbg2_on = dbg2;
    let mut dbg2_table = header(b"DBG2", DBG2_LEN, b"SERLDBG2");
    dbg2_table.resize(DBG2_LEN, 0);
    dbg2_table[8] = 0;
    dbg2_table[36..40].copy_from_slice(&44u32.to_le_bytes()); // device info offset
    dbg2_table[40..44].copy_from_slice(&1u32.to_le_bytes()); // one device
    let dev = 44;
    dbg2_table[dev] = 0; // structure revision
    let device_len = 38 + UART_NAMESPACE.len();
    dbg2_table[dev + 1..dev + 3].copy_from_slice(&(device_len as u16).to_le_bytes()); // length
    dbg2_table[dev + 3] = 1; // one generic address register
    dbg2_table[dev + 4..dev + 6].copy_from_slice(&(UART_NAMESPACE.len() as u16).to_le_bytes()); // ns length
    dbg2_table[dev + 6..dev + 8].copy_from_slice(&38u16.to_le_bytes()); // ns offset
    dbg2_table[dev + 12..dev + 14].copy_from_slice(&0x8000u16.to_le_bytes()); // serial
    dbg2_table[dev + 14..dev + 16].copy_from_slice(&0x0003u16.to_le_bytes()); // Arm PL011
    dbg2_table[dev + 18..dev + 20].copy_from_slice(&22u16.to_le_bytes()); // GAS offset
    dbg2_table[dev + 20..dev + 22].copy_from_slice(&34u16.to_le_bytes()); // size offset
    dbg2_table[dev + 23] = 32; // GAS register bit width
    dbg2_table[dev + 25] = 3; // GAS access size: dword
    dbg2_table[dev + 26..dev + 34].copy_from_slice(&crate::platform::UART_BASE.to_le_bytes());
    dbg2_table[dev + 34..dev + 38]
        .copy_from_slice(&(crate::platform::UART_SIZE as u32).to_le_bytes());
    dbg2_table[dev + 38..dev + 38 + UART_NAMESPACE.len()].copy_from_slice(UART_NAMESPACE);
    if dbg2_on {
        tables[DBG2_OFFSET..DBG2_OFFSET + DBG2_LEN].copy_from_slice(&dbg2_table);
    }

    let mut loader = Vec::new();
    loader.extend_from_slice(&allocate(TABLES_FILE, 0x1000, 1));
    loader.extend_from_slice(&add_pointer(
        TABLES_FILE,
        TABLES_FILE,
        (FADT_OFFSET + 140) as u32,
        8,
    ));
    let xsdt_entries = 6 + usize::from(dbg2) + usize::from(smp) + if tpm { 2 } else { 0 };
    for index in 0..xsdt_entries {
        loader.extend_from_slice(&add_pointer(
            TABLES_FILE,
            TABLES_FILE,
            (36 + index * 8) as u32,
            8,
        ));
    }
    loader.extend_from_slice(&add_checksum(
        TABLES_FILE,
        0x09,
        XSDT_OFFSET as u32,
        xsdt_len as u32,
    ));
    loader.extend_from_slice(&add_checksum(
        TABLES_FILE,
        (FADT_OFFSET + 9) as u32,
        FADT_OFFSET as u32,
        FADT_LEN as u32,
    ));
    loader.extend_from_slice(&add_checksum(
        TABLES_FILE,
        (madt_offset + 9) as u32,
        madt_offset as u32,
        madt_len as u32,
    ));
    loader.extend_from_slice(&add_checksum(
        TABLES_FILE,
        (GTDT_OFFSET + 9) as u32,
        GTDT_OFFSET as u32,
        GTDT_LEN as u32,
    ));
    loader.extend_from_slice(&add_checksum(
        TABLES_FILE,
        (MCFG_OFFSET + 9) as u32,
        MCFG_OFFSET as u32,
        MCFG_LEN as u32,
    ));
    loader.extend_from_slice(&add_checksum(
        TABLES_FILE,
        (SPCR_OFFSET + 9) as u32,
        SPCR_OFFSET as u32,
        SPCR_LEN as u32,
    ));
    if dbg2 {
        loader.extend_from_slice(&add_checksum(
            TABLES_FILE,
            (DBG2_OFFSET + 9) as u32,
            DBG2_OFFSET as u32,
            DBG2_LEN as u32,
        ));
    }
    if smp {
        loader.extend_from_slice(&add_checksum(
            TABLES_FILE,
            (pptt_offset + 9) as u32,
            pptt_offset as u32,
            pptt_len(cpus) as u32,
        ));
    }
    if tpm {
        loader.extend_from_slice(&add_checksum(
            TABLES_FILE,
            (TPM2_OFFSET + 9) as u32,
            TPM2_OFFSET as u32,
            TPM2_LEN as u32,
        ));
    }

    Acpi { tables, loader }
}

pub fn file_names() -> [&'static str; 2] {
    [TABLES_FILE, LOADER_FILE]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkg_length_counts_its_own_bytes() {
        assert_eq!(pkg_length(10), [11]);
        assert_eq!(pkg_length(62), [63]);
        // 63 bytes of contents need two length bytes: 65 in all.
        assert_eq!(pkg_length(63), [0x41, 0x04]);
        assert_eq!(pkg_length(0xffd), [0x4f, 0xff]);
        assert_eq!(pkg_length(0xffe), [0x81, 0x00, 0x01]);
    }

    #[test]
    fn table_blob_is_valid() {
        let a = build(false, 2, None, &[]);
        assert_eq!(&a.tables[0..4], b"XSDT");
        assert_eq!(&a.tables[MCFG_OFFSET..MCFG_OFFSET + 4], b"MCFG");
        assert_eq!(
            u64::from_le_bytes(a.tables[0x24..0x2c].try_into().unwrap()),
            FADT_OFFSET as u64
        );
    }

    #[test]
    fn tpm_tables_advertise_the_crb_address() {
        let a = build(true, 2, None, &[]);
        assert_eq!(
            u32::from_le_bytes(a.tables[4..8].try_into().unwrap()),
            (XSDT_LEN + 8 + 16 + 8 + 8) as u32
        );
        assert_eq!(&a.tables[TPM2_OFFSET..TPM2_OFFSET + 4], b"TPM2");
        assert_eq!(
            u64::from_le_bytes(
                a.tables[TPM2_OFFSET + 40..TPM2_OFFSET + 48]
                    .try_into()
                    .unwrap()
            ),
            crate::devices::tpm::BASE + 0x40
        );
        let ssdt = &a.tables[TPM_SSDT_OFFSET..TPM_SSDT_END];
        assert_eq!(&ssdt[..4], b"SSDT");
        assert_eq!(checksum(ssdt), 0);
        assert!(ssdt.windows(4).any(|v| v == [0, 0, 4, 9]));
    }

    #[test]
    fn loader_has_allocate_pointer_and_checksums() {
        let a = build(false, 2, None, &[]);
        assert_eq!(a.loader.len(), LOADER_ENTRY_SIZE * 16);
        let kind =
            |i: usize| u32::from_le_bytes(a.loader[i * 128..i * 128 + 4].try_into().unwrap());
        assert_eq!(kind(0), ALLOCATE);
        assert_eq!(kind(1), ADD_POINTER);
        assert_eq!(kind(8), ADD_POINTER);
        assert_eq!(kind(9), ADD_CHECKSUM);
        assert_eq!(kind(15), ADD_CHECKSUM);
    }

    #[test]
    fn pptt_describes_one_cluster_with_caches() {
        for cpus in [2, 4, MAX_CPUS] {
            let a = build(false, cpus, None, &[]);
            let (_, pptt_offset, _, _) = tail_layout(cpus, false, &[]);
            let t = &a.tables[pptt_offset..pptt_offset + pptt_len(cpus)];
            assert_eq!(&t[0..4], b"PPTT");
            assert_eq!(
                u32::from_le_bytes(t[4..8].try_into().unwrap()) as usize,
                pptt_len(cpus)
            );
            // Package: physical package, identical implementation, no caches.
            assert_eq!(t[36], 0);
            assert_eq!(t[37], 20);
            assert_eq!(u32::from_le_bytes(t[40..44].try_into().unwrap()), 0x11);
            // Cluster: 24 bytes, parent package, one private resource (L2).
            assert_eq!(t[56], 0);
            assert_eq!(t[57], 24);
            assert_eq!(u32::from_le_bytes(t[60..64].try_into().unwrap()), 0x10);
            assert_eq!(u32::from_le_bytes(t[64..68].try_into().unwrap()), 36);
            assert_eq!(u32::from_le_bytes(t[72..76].try_into().unwrap()), 1);
            let l2 = u32::from_le_bytes(t[76..80].try_into().unwrap()) as usize;
            assert_eq!(l2, 80 + 28 * cpus);
            assert_eq!(t[l2], 1);
            assert_eq!(
                u32::from_le_bytes(t[l2 + 12..l2 + 16].try_into().unwrap()),
                16 << 20
            );
            // Cores: leaf, parent cluster, L1 data and instruction caches.
            for core in 0..cpus {
                let at = 80 + 28 * core;
                assert_eq!(t[at + 1], 28);
                assert_eq!(
                    u32::from_le_bytes(t[at + 8..at + 12].try_into().unwrap()),
                    56
                );
                assert_eq!(
                    u32::from_le_bytes(t[at + 12..at + 16].try_into().unwrap()),
                    core as u32
                );
                assert_eq!(
                    u32::from_le_bytes(t[at + 16..at + 20].try_into().unwrap()),
                    2
                );
                let l1d = u32::from_le_bytes(t[at + 20..at + 24].try_into().unwrap()) as usize;
                let l1i = u32::from_le_bytes(t[at + 24..at + 28].try_into().unwrap()) as usize;
                assert_eq!(t[l1d], 1);
                assert_eq!(
                    u32::from_le_bytes(t[l1d + 12..l1d + 16].try_into().unwrap()),
                    64 << 10
                );
                assert_eq!(
                    u32::from_le_bytes(t[l1d + 8..l1d + 12].try_into().unwrap()) as usize,
                    l2
                );
                assert_eq!(
                    u32::from_le_bytes(t[l1i + 12..l1i + 16].try_into().unwrap()),
                    128 << 10
                );
                assert_eq!(l1i, l1d + 24);
            }
        }
    }

    #[test]
    fn relocated_tables_have_valid_checksums_and_platform_addresses() {
        for cpus in [1, 2, 4, MAX_CPUS] {
            relocated_tables_check(cpus);
        }
    }

    fn relocated_tables_check(cpus: usize) {
        let msi = MsiFrame {
            base: 0x0b00_0000,
            spi_base: 96,
            spi_count: 64,
        };
        let a = build(false, cpus, Some(msi), &[]);
        let (madt_offset, pptt_offset, ssdt_offset, _) = tail_layout(cpus, true, &[]);
        let mut data = a.tables.clone();
        let base = 0x1234_0000u64;
        for entry in a.loader.as_chunks::<LOADER_ENTRY_SIZE>().0 {
            let kind = u32::from_le_bytes(entry[0..4].try_into().unwrap());
            if kind == ADD_POINTER {
                let offset = u32::from_le_bytes(entry[116..120].try_into().unwrap()) as usize;
                let value = u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap());
                data[offset..offset + 8].copy_from_slice(&(value + base).to_le_bytes());
            } else if kind == ADD_CHECKSUM {
                let result = u32::from_le_bytes(entry[60..64].try_into().unwrap()) as usize;
                let start = u32::from_le_bytes(entry[64..68].try_into().unwrap()) as usize;
                let len = u32::from_le_bytes(entry[68..72].try_into().unwrap()) as usize;
                data[result] = checksum(&data[start..start + len]);
            }
        }
        let mut expected = vec![
            (0, XSDT_LEN + 8 * usize::from(cpus > 1) + 8 + 8, b"XSDT"),
            (FADT_OFFSET, FADT_LEN, b"FACP"),
            (madt_offset, madt_len(cpus, true), b"APIC"),
            (GTDT_OFFSET, GTDT_LEN, b"GTDT"),
            (MCFG_OFFSET, MCFG_LEN, b"MCFG"),
            (SPCR_OFFSET, SPCR_LEN, b"SPCR"),
            (ssdt_offset, cpu_ssdt(cpus, &[]).len(), b"SSDT"),
        ];
        if cpus > 1 {
            expected.push((pptt_offset, pptt_len(cpus), b"PPTT"));
        }
        let frame = madt_offset + 44 + 24 + 80 * cpus + 16;
        assert_eq!(data[frame..frame + 2], [0x0d, 24]);
        assert_eq!(&data[frame + 20..frame + 24], &[64, 0, 96, 0]);
        for (offset, len, sig) in expected {
            assert_eq!(&data[offset..offset + 4], sig);
            assert_eq!(checksum(&data[offset..offset + len]), 0);
        }
        assert_eq!(
            u64::from_le_bytes(
                data[FADT_OFFSET + 140..FADT_OFFSET + 148]
                    .try_into()
                    .unwrap()
            ),
            base + DSDT_OFFSET as u64
        );
        assert_eq!(&data[DSDT_OFFSET..DSDT_OFFSET + 4], b"DSDT");
        assert_eq!(
            u16::from_le_bytes(
                data[FADT_OFFSET + 129..FADT_OFFSET + 131]
                    .try_into()
                    .unwrap()
            ),
            3
        );
        assert_eq!(
            u64::from_le_bytes(data[madt_offset + 52..madt_offset + 60].try_into().unwrap()),
            0x0800_0000
        );
        // The last GICC carries the last CPU's MPIDR.
        let last = madt_offset + 44 + 24 + 80 * (cpus - 1);
        assert_eq!(
            u64::from_le_bytes(data[last + 68..last + 76].try_into().unwrap()),
            cpus as u64 - 1
        );
        let ssdt = &data[ssdt_offset..ssdt_offset + cpu_ssdt(cpus, &[]).len()];
        assert_eq!(ssdt.windows(4).filter(|w| w == b"_HID").count(), cpus);
        assert_eq!(
            u32::from_le_bytes(data[GTDT_OFFSET + 64..GTDT_OFFSET + 68].try_into().unwrap()),
            27
        );
    }
}
