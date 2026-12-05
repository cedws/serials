//! ISO mastering: Windows media as an ISO 9660 + UDF bridge image with an
//! El Torito UEFI boot entry.
//!
//! Windows installs from the UDF view of the disc and boots the UEFI entry
//! that points at `efi/microsoft/boot/efisys.bin`. Building both filesystems
//! over the same file data is what `mkisofs -udf` / `hdiutil makehybrid`
//! do for retail media; ISO 9660 level 3 keeps `install.wim` (which is
//! larger than 4 GiB) addressable.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use hadris_fs::host::{TreeOptions, read_tree};
use hadris_iso::{BootEntry, ElTorito, IsoId, IsoLevel, IsoOptions, NameCase};
use hadris_storage::BlockSize;
use hadris_storage::host::FileDevice;
use hadris_udf::sync::write_bridge;
use hadris_udf::{UdfId, UdfOptions};

/// UEFI El Torito boot image, present in image 1 of every retail ESD.
pub const UEFI_BOOT_IMAGE: &str = "efi/microsoft/boot/efisys.bin";
/// Legacy BIOS El Torito boot image, present in x86/x64 media only.
pub const BIOS_BOOT_IMAGE: &str = "boot/etfsboot.com";

#[derive(Debug, Clone)]
pub struct BuildOptions {
    pub volume_label: String,
    pub uefi: bool,
    pub bios: bool,
    /// Use ISO 9660:1999 names, so long media paths survive the primary tree.
    pub iso1999: bool,
    /// Also write a Joliet tree (Windows itself reads UDF).
    pub joliet: bool,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            volume_label: "WINDOWS".to_string(),
            uefi: true,
            bios: false,
            iso1999: true,
            joliet: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BuildReport {
    pub path: PathBuf,
    pub bytes: u64,
    pub files: usize,
    #[allow(dead_code)]
    pub warnings: Vec<String>,
}

/// Master `media_dir` into `out`.
pub fn build(media_dir: &Path, out: &Path, options: &BuildOptions) -> Result<BuildReport> {
    if !media_dir.is_dir() {
        bail!("{} is not a directory", media_dir.display());
    }
    if options.uefi && !media_dir.join(UEFI_BOOT_IMAGE).is_file() {
        bail!(
            "{} is missing (the UEFI El Torito boot image); is this extracted setup media?",
            media_dir.join(UEFI_BOOT_IMAGE).display()
        );
    }
    if options.bios && !media_dir.join(BIOS_BOOT_IMAGE).is_file() {
        bail!(
            "{} is missing (x64 media only); build a UEFI ISO or drop --bios",
            media_dir.join(BIOS_BOOT_IMAGE).display()
        );
    }

    crate::ui::step("Scanning the media tree");
    let (tree, entry_errors) = read_tree(media_dir, &TreeOptions::new())
        .with_context(|| format!("cannot read {}", media_dir.display()))?;
    for error in &entry_errors {
        crate::ui::warn(format!("{error}"));
    }

    let (iso_options, udf_options) = filesystem_options(options);
    crate::ui::step("Planning the ISO 9660 + UDF layout");
    let (plan, iso_options) = match hadris_udf::plan_bridge(&tree, &iso_options, &udf_options) {
        Ok(report) => (report, iso_options),
        Err(error) if options.iso1999 => {
            return Err(error).context("cannot lay out the ISO 9660 + UDF bridge image");
        }
        Err(_) => {
            let relaxed = iso_options.clone().with_iso1999();
            crate::ui::warn("plain ISO 9660 names did not fit; retrying with ISO 9660:1999");
            let plan = hadris_udf::plan_bridge(&tree, &relaxed, &udf_options)
                .context("cannot lay out the ISO 9660 + UDF bridge image")?;
            (plan, relaxed)
        }
    };

    let size = plan.size();
    if let Some(parent) = out.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }

    crate::ui::step(format!("Writing {}", out.display()));
    crate::ui::info(format!(
        "{} files, {} image",
        plan.files().count(),
        crate::paths::human_size(size)
    ));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(out)
        .with_context(|| format!("cannot create {}", out.display()))?;
    file.set_len(size)
        .with_context(|| format!("cannot size {} to {size} bytes", out.display()))?;
    let device = FileDevice::with_block_size(file, BlockSize::new(2048).expect("2048 is nonzero"))
        .context("cannot wrap the ISO file as a block device")?;
    write_bridge(device, &tree, &iso_options, &udf_options)
        .with_context(|| format!("cannot write {}", out.display()))?;

    let bytes = std::fs::metadata(out)?.len();
    let warnings: Vec<String> = plan
        .warnings()
        .iter()
        .map(|warning| format!("{warning}"))
        .collect();
    for warning in &warnings {
        crate::ui::warn(warning.clone());
    }

    Ok(BuildReport {
        path: out.to_path_buf(),
        bytes,
        files: plan.files().count(),
        warnings,
    })
}

fn filesystem_options(options: &BuildOptions) -> (IsoOptions, UdfOptions) {
    let mut iso = IsoOptions::new()
        .with_id(IsoId::Volume, &options.volume_label)
        .with_id(IsoId::Application, "Serials")
        .with_level(IsoLevel::L3)
        .with_name_case(NameCase::Preserve);
    if options.iso1999 {
        iso = iso.with_iso1999();
    }
    if options.joliet {
        iso = iso.with_joliet();
    }

    let mut torito = ElTorito::new();
    if options.bios {
        torito = torito.with_entry(BootEntry::bios(BIOS_BOOT_IMAGE));
    }
    if options.uefi {
        torito = torito.with_entry(BootEntry::uefi(UEFI_BOOT_IMAGE));
    }
    if !torito.entries().is_empty() {
        iso = iso.with_el_torito(torito);
    }

    let udf = UdfOptions::new().with_id(UdfId::Volume, &options.volume_label);
    (iso, udf)
}
