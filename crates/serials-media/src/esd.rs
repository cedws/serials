//! WIM/ESD operations: inspection, extraction and export.
//!
//! A retail MCT ESD is a WIM with this layout:
//!
//! | image | contents |
//! |-------|----------|
//! | 1     | Windows Setup media (the ISO tree) |
//! | 2     | Windows PE |
//! | 3     | Windows Setup (boot image) |
//! | 4+    | Windows editions |
//!
//! Converting to an ISO means extracting image 1, exporting images 2 and 3
//! into `sources/boot.wim`, and exporting 4+ into `sources/install.wim`.

use std::fs::File;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::process::Command;
use wim_format::file_archive::{read_header, read_resource};
use wim_format::xml::XmlInfo;

/// Image 1 of a retail ESD: the setup media tree.
pub const MEDIA_IMAGE: u32 = 1;

#[derive(Debug, Clone, Serialize)]
pub struct ImageInfo {
    pub index: u32,
    pub name: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EsdInfo {
    pub image_count: u32,
    pub boot_index: u32,
    pub compression: String,
    pub images: Vec<ImageInfo>,
}

/// Read the WIM header and XML metadata without touching image data.
pub fn inspect(path: &Path) -> Result<EsdInfo> {
    let mut file = File::open(path)?;
    let header = read_header(&mut file).context("cannot read the WIM header")?;
    let xml_bytes = read_resource(&mut file, &header, &header.xml_data)
        .context("cannot read the WIM XML metadata")?;
    let xml = XmlInfo::parse_utf16le(&xml_bytes).context("cannot parse the WIM XML metadata")?;

    let images = (1..=header.image_count)
        .map(|index| ImageInfo {
            index,
            name: xml.name(index as i32).map(str::to_string),
            description: xml.description(index as i32).map(str::to_string),
        })
        .collect();

    Ok(EsdInfo {
        image_count: header.image_count,
        boot_index: header.boot_index,
        compression: format!("{:?}", header.validate_compression()?),
        images,
    })
}

/// Compression used for `sources/install.wim`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallCompression {
    Lzx,
    Lzms,
    Store,
}

impl InstallCompression {
    pub fn name(self) -> &'static str {
        match self {
            Self::Lzx => "LZX",
            Self::Lzms => "LZMS",
            Self::Store => "none",
        }
    }
}

/// Options for turning an ESD into setup media.
#[derive(Debug, Clone, Copy)]
pub struct ConvertOptions {
    pub install_compression: InstallCompression,
    /// Skip work whose output already exists in the destination.
    pub resume: bool,
}

impl Default for ConvertOptions {
    fn default() -> Self {
        Self {
            install_compression: InstallCompression::Lzx,
            resume: true,
        }
    }
}

pub fn wimlib() -> Command {
    Command::new(std::env::var_os("SERIALS_WIMLIB").unwrap_or_else(|| "wimlib-imagex".into()))
}

fn execute(command: &mut Command) -> Result<()> {
    let status = command.status().context("cannot start wimlib-imagex")?;
    if !status.success() {
        bail!("wimlib-imagex failed: {status}");
    }
    Ok(())
}

pub fn extract_media(esd_path: &Path, media_dir: &Path) -> Result<()> {
    if inspect(esd_path)?.image_count < 4 {
        bail!("not a retail MCT ESD");
    }
    std::fs::create_dir_all(media_dir)?;
    execute(
        wimlib()
            .arg("apply")
            .arg(esd_path)
            .arg("1")
            .arg(media_dir)
            .arg("--no-acls"),
    )
}

fn export(
    source: &Path,
    destination: &Path,
    indices: std::ops::RangeInclusive<u32>,
    compression: &str,
    boot: bool,
) -> Result<()> {
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = destination.with_extension("wim.tmp");
    if temporary.exists() {
        std::fs::remove_file(&temporary)?;
    }
    for index in indices {
        let mut command = wimlib();
        command
            .arg("export")
            .arg(source)
            .arg(index.to_string())
            .arg(&temporary)
            .arg(format!("--compress={compression}"));
        if boot && index == 3 {
            command.arg("--boot");
        }
        execute(&mut command)?;
    }
    std::fs::rename(temporary, destination)?;
    Ok(())
}

pub fn build_boot_wim(esd_path: &Path, destination: &Path) -> Result<()> {
    export(esd_path, destination, 2..=3, "LZX", true)
}

pub fn build_install_wim(
    esd_path: &Path,
    destination: &Path,
    compression: InstallCompression,
) -> Result<u32> {
    let count = inspect(esd_path)?.image_count;
    if count < 4 {
        bail!("not a retail MCT ESD");
    }
    export(esd_path, destination, 4..=count, compression.name(), false)?;
    Ok(count - 3)
}

/// Sidecar markers live beside `media/` in the work directory.
fn marker(media_dir: &Path, name: &str) -> std::path::PathBuf {
    media_dir
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(media_dir)
        .join(name)
}

fn is_complete(path: &Path, minimum: u64) -> bool {
    path.metadata()
        .map(|metadata| metadata.is_file() && metadata.len() >= minimum)
        .unwrap_or(false)
}

/// Whether a previous run extracted the setup media in full.
fn media_complete(media_dir: &Path) -> bool {
    is_complete(&media_dir.join("setup.exe"), 1)
        && is_complete(&media_dir.join("efi/microsoft/boot/efisys.bin"), 1)
        && media_dir.join("sources").is_dir()
        && marker(media_dir, ".media.ok").is_file()
}

/// Full ESD to ISO-tree conversion: extract, boot.wim, install.wim.
pub fn convert(esd_path: &Path, media_dir: &Path, options: &ConvertOptions) -> Result<EsdInfo> {
    let info = inspect(esd_path)?;
    crate::ui::info(format!(
        "{} images, {} compression",
        info.image_count, info.compression
    ));
    if info.image_count < 4 {
        bail!(
            "{} holds {} images; this is not a retail MCT ESD",
            esd_path.display(),
            info.image_count
        );
    }

    let reuse_media = options.resume && media_complete(media_dir);
    if reuse_media {
        crate::ui::step("Reusing the extracted Windows Setup media");
    } else {
        crate::ui::step("Extracting Windows Setup media (image 1)");
        if media_dir.exists() {
            std::fs::remove_dir_all(media_dir)
                .with_context(|| format!("cannot clear {}", media_dir.display()))?;
        }
        extract_media(esd_path, media_dir)?;
        std::fs::write(marker(media_dir, ".media.ok"), "ok\n")?;
    }

    let sources = media_dir.join("sources");
    std::fs::create_dir_all(&sources)?;

    let boot_wim = sources.join("boot.wim");
    let boot_marker = marker(media_dir, ".boot-wim.ok");
    if options.resume && boot_marker.is_file() && is_complete(&boot_wim, 1_000_000) {
        crate::ui::step("Reusing sources/boot.wim");
    } else {
        crate::ui::step("Building sources/boot.wim (WinPE + Windows Setup)");
        let _ = std::fs::remove_file(&boot_marker);
        build_boot_wim(esd_path, &boot_wim)?;
        std::fs::write(&boot_marker, "ok\n")?;
        crate::ui::info(format!(
            "{} ({})",
            boot_wim.display(),
            crate::paths::human_size(std::fs::metadata(&boot_wim)?.len())
        ));
    }

    let install_wim = sources.join("install.wim");
    let install_marker = marker(media_dir, ".install-wim.ok");
    let stamp = options.install_compression.name();
    let install_ready = options.resume
        && is_complete(&install_wim, 1_000_000)
        && install_marker.is_file()
        && std::fs::read_to_string(&install_marker).is_ok_and(|value| value.trim() == stamp);
    if install_ready {
        crate::ui::step(format!("Reusing sources/install.wim ({stamp})"));
    } else {
        let _ = std::fs::remove_file(&install_marker);
        crate::ui::step(format!(
            "Building sources/install.wim ({} edition images, {stamp})",
            info.image_count.saturating_sub(3)
        ));
        if install_wim.exists() {
            let _ = std::fs::remove_file(&install_wim);
        }
        let exported = build_install_wim(esd_path, &install_wim, options.install_compression)?;
        std::fs::write(&install_marker, format!("{stamp}\n"))?;
        crate::ui::info(format!(
            "{} ({}, {exported} images)",
            install_wim.display(),
            crate::paths::human_size(std::fs::metadata(&install_wim)?.len())
        ));
    }

    Ok(info)
}
