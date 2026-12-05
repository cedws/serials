//! End-to-end CLI checks that need no network: catalog JSON, ESD inspection and
//! a full ESD -> ISO build from a synthetic retail-shaped WIM.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use hadris_fs::sync::FileSystem;
use hadris_fs::{MountOptions, OpenMode, Resolve};
use hadris_iso::Platform;
use hadris_iso::sync::IsoFs;
use hadris_storage::host::FileDevice;

fn iso_bin() -> &'static str {
    env!("CARGO_BIN_EXE_iso")
}

fn run(args: &[&str]) -> std::process::Output {
    let output = Command::new(iso_bin())
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("run iso");
    assert!(
        output.status.success(),
        "iso {:?} failed\nstdout:\n{}\nstderr:\n{}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn write_file(path: &Path, contents: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

/// A 4-image retail-shaped ESD whose image 1 is the setup media tree.
fn make_fake_esd(root: &Path) -> PathBuf {
    let media = root.join("src-media");
    write_file(&media.join("setup.exe"), b"MZ fake setup");
    write_file(
        &media.join("efi/microsoft/boot/efisys.bin"),
        &vec![0x5au8; 4096],
    );
    write_file(&media.join("boot/etfsboot.com"), &vec![0x42u8; 2048]);

    let mut paths = vec![media];
    for name in ["winpe", "setup", "edition"] {
        let dir = root.join(format!("src-{name}"));
        write_file(&dir.join("payload.txt"), name.as_bytes());
        paths.push(dir);
    }

    let path = root.join("install.esd");
    for (index, dir) in paths.iter().enumerate() {
        let status = iso::esd::wimlib()
            .arg(if index == 0 { "capture" } else { "append" })
            .arg(dir)
            .arg(&path)
            .arg("--compress=LZX")
            .status()
            .unwrap();
        assert!(status.success());
    }
    path
}

#[test]
fn catalog_json_is_filterable() {
    let output = run(&["catalog", "--cab", "tests/fixtures/products.xml", "--json"]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["windows"], 11);
    assert_eq!(json["count"], 3);

    let output = run(&[
        "catalog",
        "--cab",
        "tests/fixtures/products.xml",
        "--arch",
        "arm64",
        "--json",
    ]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["count"], 1);
    assert_eq!(json["media"][0]["architecture"], "ARM64");

    let output = run(&[
        "catalog",
        "--cab",
        "tests/fixtures/products.xml",
        "--edition",
        "Enterprise",
    ]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("Windows 11 Enterprise"), "{text}");
}

#[test]
fn inspect_reports_the_retail_image_layout() {
    let temp = tempfile::tempdir().unwrap();
    let esd = make_fake_esd(temp.path());

    let output = run(&["inspect", esd.to_str().unwrap(), "--json"]);
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["image_count"], 4);
    assert_eq!(json["compression"], "Lzx");
    assert_eq!(json["images"][0]["index"], 1);
}

#[test]
fn build_turns_an_esd_into_a_bootable_iso_and_reuses_the_work_dir() {
    let temp = tempfile::tempdir().unwrap();
    let esd = make_fake_esd(temp.path());
    let iso_path = temp.path().join("media.iso");
    let work = temp.path().join("work");

    let args = [
        "build",
        "--esd",
        esd.to_str().unwrap(),
        "--out",
        iso_path.to_str().unwrap(),
        "--work",
        work.to_str().unwrap(),
        "--label",
        "TEST_MEDIA",
        "--keep-work",
    ];
    let output = run(&args);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("Done"), "{text}");

    assert!(iso_path.is_file());
    assert!(work.join("media/sources/boot.wim").is_file());
    assert!(work.join("media/sources/install.wim").is_file());
    assert!(work.join("media/efi/microsoft/boot/efisys.bin").is_file());

    // The produced image boots from the UEFI entry and exposes the setup files.
    let device = FileDevice::open(&iso_path).unwrap();
    let mut iso = IsoFs::mount(device, MountOptions::new()).unwrap();
    let node = iso.resolve(b"/setup.exe", Resolve::Lexical).unwrap();
    iso.open(node, OpenMode::Read).unwrap();
    let mut buffer = [0u8; 64];
    let read = iso.read(node, 0, &mut buffer).unwrap();
    assert_eq!(&buffer[..read], b"MZ fake setup");
    drop(iso);

    let device = FileDevice::open(&iso_path).unwrap();
    let mut iso = IsoFs::mount(device, MountOptions::new()).unwrap();
    let mut catalog_buffer = vec![0u8; 4096];
    let catalog = iso
        .boot_catalog(&mut catalog_buffer)
        .unwrap()
        .expect("boot catalog");
    assert_eq!(catalog.default_entry().platform(), Platform::Efi);

    // A second run reuses the converted media instead of re-extracting.
    let output = run(&args);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("Reusing the converted media"), "{text}");
}
