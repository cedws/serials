//! ISO mastering checks: build an image, then read it back through both the
//! ISO 9660 and the UDF view, and inspect the El Torito catalog.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use hadris_fs::sync::{FileSystem, Volume};
use hadris_fs::{MountOptions, OpenMode, OpenOptions as FsOpenOptions, Resolve};
use hadris_iso::Platform;
use hadris_iso::sync::IsoFs;
use hadris_storage::host::FileDevice;
use hadris_udf::sync::UdfFs;

use iso::iso_builder::{self, BuildOptions};

fn write_file(path: &Path, contents: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

/// A minimal Windows-like media tree.
fn make_media(root: &Path) -> PathBuf {
    let media = root.join("media");
    write_file(&media.join("setup.exe"), b"MZ fake setup");
    write_file(
        &media.join("efi/microsoft/boot/efisys.bin"),
        &vec![0x5au8; 4096],
    );
    write_file(&media.join("boot/etfsboot.com"), &vec![0x42u8; 2048]);
    // A payload larger than one ISO sector and one UDF chunk.
    let payload: Vec<u8> = (0..300_000u32).map(|index| (index % 251) as u8).collect();
    write_file(&media.join("sources/install.wim"), &payload);
    media
}

fn read_iso_file(iso_path: &Path, path: &str) -> Vec<u8> {
    let device = FileDevice::open(iso_path).unwrap();
    let mut iso = IsoFs::mount(device, MountOptions::new()).unwrap();
    let node = iso.resolve(path.as_bytes(), Resolve::Lexical).unwrap();
    iso.open(node, OpenMode::Read).unwrap();
    let size = iso.stat(node).unwrap().len() as usize;
    let mut buffer = vec![0u8; size];
    let mut offset = 0;
    while offset < size {
        let read = iso
            .read(node, offset as u64, &mut buffer[offset..])
            .unwrap();
        assert_ne!(read, 0, "short read at {offset}");
        offset += read;
    }
    buffer
}

fn read_udf_file(iso_path: &Path, path: &str) -> Vec<u8> {
    let device = FileDevice::open(iso_path).unwrap();
    let udf = UdfFs::mount(device, MountOptions::new()).unwrap();
    let volume = Volume::new(udf);
    let mut file = volume.open(path, FsOpenOptions::new().read()).unwrap();
    let mut contents = Vec::new();
    file.read_to_end(&mut contents).unwrap();
    contents
}

#[test]
fn builds_a_bootable_udf_bridge_image() {
    let root = tempfile::tempdir().unwrap();
    let media = make_media(root.path());
    let iso_path = root.path().join("out.iso");

    let options = BuildOptions {
        volume_label: "TEST_MEDIA".to_string(),
        ..BuildOptions::default()
    };
    let report = iso_builder::build(&media, &iso_path, &options).unwrap();
    assert_eq!(report.path, iso_path);
    assert!(report.bytes > 300_000);
    assert_eq!(fs::metadata(&iso_path).unwrap().len(), report.bytes);

    // ISO 9660 view.
    assert_eq!(read_iso_file(&iso_path, "/setup.exe"), b"MZ fake setup");
    assert_eq!(
        read_iso_file(&iso_path, "/sources/install.wim").len(),
        300_000
    );

    // UDF view (what Windows Setup actually reads).
    assert_eq!(read_udf_file(&iso_path, "/setup.exe"), b"MZ fake setup");
    let install = read_udf_file(&iso_path, "/sources/install.wim");
    assert_eq!(install.len(), 300_000);
    assert_eq!(install[0], 0);
    assert_eq!(install[299_999], (299_999u32 % 251) as u8);

    // El Torito: the default entry boots efisys.bin on the EFI platform.
    let device = FileDevice::open(&iso_path).unwrap();
    let mut iso = IsoFs::mount(device, MountOptions::new()).unwrap();
    let mut buffer = vec![0u8; 4096];
    let catalog = iso
        .boot_catalog(&mut buffer)
        .unwrap()
        .expect("boot catalog");
    let entry = catalog.default_entry();
    assert!(entry.is_bootable());
    assert_eq!(entry.platform(), Platform::Efi);
    assert_eq!(catalog.entries().count(), 1);

    // The entry points at the efisys.bin extents (compared byte for byte).
    let extent = iso.boot_image(&entry);
    assert_eq!(extent.len(), 4096);
    let image = fs::read(&iso_path).unwrap();
    let start = extent.offset() as usize;
    assert_eq!(&image[start..start + 4096], &vec![0x5au8; 4096][..]);
}

#[test]
fn adds_a_bios_entry_before_the_uefi_entry() {
    let root = tempfile::tempdir().unwrap();
    let media = make_media(root.path());
    let iso_path = root.path().join("bios.iso");

    let options = BuildOptions {
        bios: true,
        ..BuildOptions::default()
    };
    iso_builder::build(&media, &iso_path, &options).unwrap();

    let device = FileDevice::open(&iso_path).unwrap();
    let mut iso = IsoFs::mount(device, MountOptions::new()).unwrap();
    let mut buffer = vec![0u8; 8192];
    let catalog = iso
        .boot_catalog(&mut buffer)
        .unwrap()
        .expect("boot catalog");
    assert_eq!(catalog.platform(), Platform::X86);
    let entries: Vec<_> = catalog.entries().collect();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].platform(), Platform::X86);
    assert_eq!(entries[1].platform(), Platform::Efi);
}

#[test]
fn refuses_media_without_the_uefi_boot_image() {
    let root = tempfile::tempdir().unwrap();
    let media = root.path().join("media");
    write_file(&media.join("setup.exe"), b"x");
    let error = iso_builder::build(
        &media,
        &root.path().join("out.iso"),
        &BuildOptions::default(),
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("efisys.bin"),
        "unexpected error: {error:#}"
    );
}
