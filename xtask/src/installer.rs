use crate::{Result, execute};
use serde_json::Value;
use std::fs;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn plist(command: &mut Command) -> Result<Value> {
    let output = command.output()?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
    }
    let mut convert = Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    convert
        .stdin
        .take()
        .ok_or("missing plist input")?
        .write_all(&output.stdout)?;
    let output = convert.wait_with_output()?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

struct MountedImage {
    device: String,
    directory: PathBuf,
    detached: bool,
}

struct MountDirectory(PathBuf);

impl MountDirectory {
    fn new() -> Result<Self> {
        let path =
            Path::new("/private/tmp").join(format!("serials-install-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for MountDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}

impl MountedImage {
    fn attach(image: &Path, directory: &Path, readonly: bool) -> Result<Self> {
        let mut command = Command::new("/usr/sbin/diskutil");
        command
            .args(["image", "attach", "--plist", "--nobrowse", "--mountPoint"])
            .arg(directory);
        if readonly {
            command.arg("--readOnly");
        }
        let metadata = plist(command.arg(image))?;
        let entities = metadata["system-entities"]
            .as_array()
            .ok_or("disk image did not report its devices")?;
        let device = entities
            .first()
            .and_then(|item| item["dev-entry"].as_str())
            .ok_or("disk image did not report its device")?;
        let mounted = Self {
            device: format!("/dev/{}", device.trim_start_matches("/dev/")),
            directory: directory.to_owned(),
            detached: false,
        };
        if !entities.iter().any(|item| {
            item["mount-point"]
                .as_str()
                .is_some_and(|path| Path::new(path) == directory)
        }) {
            return Err("disk image did not mount at the requested location".into());
        }
        Ok(mounted)
    }

    fn detach(&mut self) -> Result<()> {
        execute(
            Command::new("/usr/sbin/diskutil")
                .arg("eject")
                .arg(&self.device),
        )?;
        self.detached = true;
        Ok(())
    }
}

impl Drop for MountedImage {
    fn drop(&mut self) {
        if !self.detached {
            let _ = Command::new("/usr/sbin/diskutil")
                .arg("eject")
                .arg(&self.device)
                .status();
        }
    }
}

/// Builds the unattended FAT32 boot image the VMM boots Windows Setup from
/// out of a Windows ARM64 installation ISO: its EFI boot files, `boot.wim`
/// and the answer file. A previous image made from the same ISO is kept.
pub fn prepare(iso: &Path, destination: &Path) -> Result<()> {
    let metadata = fs::metadata(iso)?;
    let stamp = serde_json::json!({
        "source": iso.canonicalize()?,
        "size": metadata.len(),
        "modified": metadata.modified()?.duration_since(
            std::time::UNIX_EPOCH
        )?.as_nanos().to_string(),
    });
    let marker = destination.with_extension("source.json");
    if destination.is_file()
        && fs::read(&marker)
            .ok()
            .and_then(|data| serde_json::from_slice::<Value>(&data).ok())
            .is_some_and(|previous| previous == stamp)
    {
        return Ok(());
    }
    let work = destination
        .parent()
        .ok_or("missing boot image directory")?
        .join("installer");
    fs::create_dir_all(&work)?;
    let mounts = MountDirectory::new()?;
    let mut source = MountedImage::attach(iso, &mounts.0.join("source"), true)?;
    for path in [
        "efi/boot/bootaa64.efi",
        "efi/microsoft/boot/bcd",
        "boot/boot.sdi",
        "sources/boot.wim",
    ] {
        if !source.directory.join(path).is_file() {
            return Err(format!("Windows ARM64 ISO is missing {path}").into());
        }
    }
    let boot_wim = source.directory.join("sources/boot.wim");
    let bytes = fs::metadata(&boot_wim)?.len();
    if bytes >= 4 * 1024 * 1024 * 1024 {
        return Err("boot.wim is too large for FAT32 installation media".into());
    }
    let pending = work.join("boot.pending.img");
    if pending.exists() {
        fs::remove_file(&pending)?;
    }
    execute(
        Command::new("/usr/sbin/diskutil")
            .args(["image", "create", "blank", "--format", "RAW", "--size"])
            .arg((bytes + 512 * 1024 * 1024).max(2_000_000_000).to_string())
            .args(["--fs", "MS-DOS", "--volumeName", "SERIALSBOOT"])
            .arg(&pending),
    )?;
    let mut target = MountedImage::attach(&pending, &mounts.0.join("boot"), false)?;
    for name in ["efi", "boot"] {
        execute(
            Command::new("/usr/bin/ditto")
                .arg(source.directory.join(name))
                .arg(target.directory.join(name)),
        )?;
    }
    fs::create_dir_all(target.directory.join("sources"))?;
    fs::copy(boot_wim, target.directory.join("sources/boot.wim"))?;
    let answer = serials_installer::answer_file(None, None, 1)?;
    fs::write(target.directory.join("Autounattend.xml"), &answer)?;
    fs::write(target.directory.join("sources/Autounattend.xml"), answer)?;
    target.detach()?;
    source.detach()?;
    fs::rename(pending, destination)?;
    fs::write(marker, serde_json::to_vec(&stamp)?)?;
    Ok(())
}

/// Whether Windows has finished installing: the EFI system partition of the
/// disk image holds the boot manager and its configuration.
pub fn installed(disk: &Path) -> Result<bool> {
    let mounts = MountDirectory::new()?;
    let metadata = plist(
        Command::new("/usr/sbin/diskutil")
            .args(["image", "attach", "--plist", "--readOnly", "--noMount"])
            .arg(disk),
    )?;
    let entities = metadata["system-entities"]
        .as_array()
        .ok_or("disk image did not report its devices")?;
    let device = entities
        .first()
        .and_then(|item| item["dev-entry"].as_str())
        .ok_or("disk image did not report its device")?;
    let mut image = MountedImage {
        device: format!("/dev/{}", device.trim_start_matches("/dev/")),
        directory: mounts.0.join("efi"),
        detached: false,
    };
    let Some(efi) = entities
        .iter()
        .find(|item| item["content-hint"] == "EFI")
        .and_then(|item| item["dev-entry"].as_str())
    else {
        return Ok(false);
    };
    execute(
        Command::new("/usr/sbin/diskutil")
            .args(["mount", "readOnly", "-mountPoint"])
            .arg(&image.directory)
            .arg(format!("/dev/{}", efi.trim_start_matches("/dev/"))),
    )?;
    let ready = ["efi/boot/bootaa64.efi", "efi/microsoft/boot/bcd"]
        .iter()
        .all(|path| image.directory.join(path).is_file());
    image.detach()?;
    Ok(ready)
}
