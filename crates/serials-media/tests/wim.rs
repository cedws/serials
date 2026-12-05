//! WIM layer checks against a synthetic multi-image ESD.

use std::fs;
use std::path::Path;

use iso::esd;

fn write_file(path: &Path, contents: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

/// Build a four-image WIM that mimics the retail ESD layout.
fn make_fake_esd(root: &Path) -> std::path::PathBuf {
    let media = root.join("src-media");
    write_file(&media.join("setup.exe"), b"setup media");
    write_file(
        &media.join("efi/microsoft/boot/efisys.bin"),
        &vec![0x5au8; 4096],
    );
    write_file(&media.join("boot/etfsboot.com"), &vec![0x42u8; 2048]);

    let mut paths = vec![media];
    for (index, name) in [(2u32, "winpe"), (3, "setup"), (4, "edition")] {
        let dir = root.join(format!("src-{name}"));
        write_file(&dir.join(format!("payload-{index}.txt")), name.as_bytes());
        paths.push(dir);
    }

    let esd_path = root.join("install.esd");
    for (index, path) in paths.iter().enumerate() {
        assert!(
            esd::wimlib()
                .arg(if index == 0 { "capture" } else { "append" })
                .arg(path)
                .arg(&esd_path)
                .arg("--compress=LZX")
                .status()
                .unwrap()
                .success()
        );
    }
    esd_path
}

#[test]
fn inspect_extract_and_export_a_retail_shaped_esd() {
    let root = tempfile::tempdir().unwrap();
    let esd_path = make_fake_esd(root.path());

    let info = esd::inspect(&esd_path).unwrap();
    assert_eq!(info.image_count, 4, "captured four images");
    assert_eq!(info.images.len(), 4);
    assert_eq!(info.images[0].index, 1);

    let media = root.path().join("media");
    esd::extract_media(&esd_path, &media).unwrap();
    assert_eq!(fs::read(media.join("setup.exe")).unwrap(), b"setup media");
    assert_eq!(
        fs::read(media.join("efi/microsoft/boot/efisys.bin")).unwrap(),
        vec![0x5au8; 4096]
    );

    let boot_wim = media.join("sources/boot.wim");
    esd::build_boot_wim(&esd_path, &boot_wim).unwrap();
    let boot = esd::inspect(&boot_wim).unwrap();
    assert_eq!(boot.image_count, 2, "WinPE + Setup");
    assert_eq!(boot.boot_index, 2, "image 3 is exported as bootable");

    let install_wim = media.join("sources/install.wim");
    let exported =
        esd::build_install_wim(&esd_path, &install_wim, esd::InstallCompression::Lzms).unwrap();
    assert_eq!(exported, 1);
    let install = esd::inspect(&install_wim).unwrap();
    assert_eq!(install.image_count, 1);
    assert_eq!(install.compression, "Lzms");

    // The exported image must still carry its file.
    let extracted = root.path().join("install-tree");
    assert!(
        esd::wimlib()
            .arg("apply")
            .arg(&install_wim)
            .arg("1")
            .arg(&extracted)
            .arg("--no-acls")
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        fs::read(extracted.join("payload-4.txt")).unwrap(),
        b"edition"
    );
}

#[test]
fn convert_reports_a_non_retail_esd() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("single");
    write_file(&dir.join("only.txt"), b"x");
    let wim_path = root.path().join("single.wim");
    assert!(
        esd::wimlib()
            .arg("capture")
            .arg(&dir)
            .arg(&wim_path)
            .arg("--compress=LZX")
            .status()
            .unwrap()
            .success()
    );

    let error =
        esd::convert(&wim_path, &root.path().join("media"), &Default::default()).unwrap_err();
    assert!(
        error.to_string().contains("not a retail MCT ESD"),
        "unexpected error: {error}"
    );
}
