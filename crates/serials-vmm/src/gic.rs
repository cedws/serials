//! The interrupt controller: Hypervisor.framework's GICv3, its MSI frame,
//! and the wired device lines (SPIs) the primary vCPU raises.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use applevisor::prelude::*;
use std::result::Result;

use crate::boot::acpi;
use crate::platform::GIC_MSI_BASE;
use crate::stats::note_interrupt;

/// The GIC MSI frame, once configured (see `msi_frame_config`).
pub static MSI_FRAME: std::sync::OnceLock<acpi::MsiFrame> = std::sync::OnceLock::new();

/// SPIs handed out to MSIs: above every wired device line.
const MSI_SPI_BASE: u32 = 96;
const MSI_SPI_COUNT: u32 = 64;

/// Wired SPIs, matching `_PRT` in `boot/dsdt.asl` (the UART, balloon, console
/// and power button have theirs beside their device models).
pub const SPI_AHCI: u32 = 64;
/// The first NVMe controller; the second is the next SPI.
pub const SPI_NVME: u32 = 65;
pub const SPI_GPU: u32 = 67;
pub const SPI_INPUT: u32 = 68;
pub const SPI_NET: u32 = 69;
pub const SPI_XHCI: u32 = 70;

/// Where HVF's MSI region goes and which SPIs it may raise, if this HVF
/// supports it and SERIALS_NO_MSI is unset.
pub fn msi_frame_config() -> Option<acpi::MsiFrame> {
    if std::env::var_os("SERIALS_NO_MSI").is_some() {
        return None;
    }
    let align = GicConfig::get_msi_region_base_alignment().ok()? as u64;
    let size = GicConfig::get_msi_region_size().ok()? as u64;
    let (spi_base, spi_count) = GicConfig::get_spi_interrupt_range().ok()?;
    if crate::platform::trace() {
        eprintln!("gic msi region size={size:#x} align={align:#x} spis={spi_base}+{spi_count}");
    }
    let fits = GIC_MSI_BASE.is_multiple_of(align.max(1))
        && size <= 0x10_0000
        && MSI_SPI_BASE >= spi_base
        && MSI_SPI_BASE + MSI_SPI_COUNT <= spi_base + spi_count;
    if !fits {
        eprintln!(
            "[serials] GIC MSI region unusable (size {size:#x}, align {align:#x}); devices use INTx"
        );
        return None;
    }
    Some(acpi::MsiFrame {
        base: GIC_MSI_BASE,
        spi_base: MSI_SPI_BASE as u16,
        spi_count: MSI_SPI_COUNT as u16,
    })
}

/// Configures the GIC's MSI region from [`msi_frame_config`], recording it in
/// [`MSI_FRAME`].
pub fn configure_msi(config: &mut GicConfig) -> Result<(), String> {
    // QEMU's HVF backend configures only the distributor and redistributor.
    // HVF's MSI region is added for the devices' MSI-X (SERIALS_NO_MSI leaves
    // them on INTx).
    if let Some(frame) = msi_frame_config() {
        config
            .set_msi_region_base(frame.base)
            .map_err(|e| format!("GIC MSI region: {e}"))?;
        config
            .set_msi_interrupt_range(u32::from(frame.spi_base), u32::from(frame.spi_count))
            .map_err(|e| format!("GIC MSI range: {e}"))?;
        let _ = MSI_FRAME.set(frame);
    }
    Ok(())
}

/// Sends a device's MSI-X message to HVF's GIC.
pub fn send_msi(address: u64, data: u32) {
    note_interrupt(data);
    // SAFETY: the GIC and its MSI region exist for the VM's lifetime.
    let status = unsafe { applevisor_sys::hv_gic_send_msi(address, data) };
    if status != 0 {
        static FAILED: std::sync::Once = std::sync::Once::new();
        FAILED.call_once(|| {
            eprintln!("[serials] hv_gic_send_msi({address:#x}, {data}) failed: {status:#x}")
        });
    }
}

/// Pulses `spi` as an edge, forcing its ICFGR bit to edge-triggered first
/// (the guest may configure it as level). Called from vCPU 0 and from the
/// NVMe workers; HVF's GIC calls are thread-safe.
///
/// # Safety
/// Must be called with a live HVF GIC.
pub unsafe fn raise_spi_edge(spi: u32) -> i32 {
    // GICD_ICFGR<n> lives at 0xc00 + 4n and holds 16 SPIs, two bits each.
    let offset = 0xc00 + (spi / 16) * 4;
    // SAFETY: hv_gic_distributor_reg_t is repr(C) and every ICFGR offset is
    // a variant of the enum.
    let reg: applevisor_sys::hv_gic_distributor_reg_t = unsafe { std::mem::transmute(offset) };
    let mut value = 0u64;
    let mut status = unsafe { applevisor_sys::hv_gic_get_distributor_reg(reg, &mut value) };
    if status == 0 {
        let edge = 1u64 << ((spi % 16) * 2 + 1);
        if value & edge == 0 {
            status = unsafe { applevisor_sys::hv_gic_set_distributor_reg(reg, value | edge) };
        }
    }
    if status != 0 {
        return status;
    }
    let status = unsafe { applevisor_sys::hv_gic_set_spi(spi, true) };
    if status != 0 {
        return status;
    }
    unsafe { applevisor_sys::hv_gic_set_spi(spi, false) }
}

/// One device's wired interrupt line, as the primary vCPU raises it.
pub struct SpiLine {
    pub spi: u32,
    /// The device's level, set by its model.
    pub level: Rc<Cell<bool>>,
    /// The guest has masked the device's INTx (PCI command bit 10).
    pub disabled: Rc<Cell<bool>>,
    /// The level last raised.
    pub last: bool,
    pub pulsed: Instant,
}

impl SpiLine {
    pub fn new(spi: u32, level: Rc<Cell<bool>>, disabled: Rc<Cell<bool>>) -> Self {
        Self {
            spi,
            level,
            disabled,
            last: false,
            pulsed: Instant::now(),
        }
    }

    /// Raises an edge if the line went high, or re-pulses one that stayed
    /// high: an edge cannot re-fire on its own, so a line that stays high (a
    /// completion arrived before the guest acked the queue head) is pulsed
    /// again after a short pause.
    pub fn service(&mut self, trace: bool) -> Result<(), String> {
        let new_level = self.level.get() && !self.disabled.get();
        let repulse = new_level && self.last && self.pulsed.elapsed() >= Duration::from_millis(2);
        if new_level != self.last || repulse {
            if trace && new_level != self.last {
                eprintln!("gic spi {} level -> {new_level}", self.spi);
            }
            if new_level {
                // Level-triggered deassert races with the guest's EOI and
                // can leave HVF with a stale running priority, losing every
                // later interrupt. Make the SPI edge-triggered and pulse it
                // per completion.
                note_interrupt(self.spi);
                // SAFETY: the GIC exists for the VM's lifetime.
                let status = unsafe { raise_spi_edge(self.spi) };
                if status != 0 {
                    return Err(format!("GIC SPI {}: {status:#x}", self.spi));
                }
                self.pulsed = Instant::now();
            }
            self.last = new_level;
        }
        Ok(())
    }
}
