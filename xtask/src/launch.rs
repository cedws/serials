use crate::build::bundle;
use crate::{Result, execute, logs, target};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The sandboxed VMM. Its files live in its app container, which this
/// launcher cannot and should not read: it names them `store:...` and moves
/// data in through `serials store`.
fn vmm() -> PathBuf {
    target().join("Serials.app/Contents/MacOS/serials")
}

/// Copies `source` into the VM store as `relative`, unless it is there.
fn ensure(relative: &str, source: &Path) -> Result<()> {
    let present = Command::new(vmm())
        .args(["store", "has", relative])
        .status()?
        .success();
    if present {
        return Ok(());
    }
    if !source.is_file() {
        return Err(format!(
            "{relative} is not in the VM store and {} does not exist",
            source.display()
        )
        .into());
    }
    eprintln!("xtask: importing {} into the VM store", source.display());
    execute(
        Command::new(vmm())
            .args(["store", "import", relative])
            .stdin(File::open(source)?),
    )
}

/// `cargo xtask store ...`: the VMM's store tool, for moving disks, media
/// and firmware into and out of the sandbox container.
pub fn store(args: &[&str]) -> Result<()> {
    if !vmm().is_file() {
        return Err("no Serials.app: run just bundle first".into());
    }
    Err(Command::new(vmm()).arg("store").args(args).exec().into())
}

pub fn run(mode: &str) -> Result<()> {
    let mut command = Command::new(vmm());
    command.arg("run");
    match mode {
        "" => {}
        "install" => {
            let iso = env::var_os("WINDOWS_ISO").ok_or("set WINDOWS_ISO")?;
            command.args(["--nvme", "store:media/efiboot-install.img", "--iso"]);
            command.arg(format!("store:media/{}", windows_iso_name(&iso)));
        }
        "legacy" => {
            command.args(["--nvme", "store:media/efiboot-install.img"]);
        }
        _ => return Err("usage: cargo xtask run [install|legacy]".into()),
    }
    bundle()?;
    ensure(
        "firmware/AAVMF_CODE.secboot.fd",
        Path::new("vm/firmware/AAVMF_CODE.secboot.fd"),
    )?;
    ensure(
        "firmware/AAVMF_VARS.ms.fd",
        Path::new("vm/firmware/AAVMF_VARS.ms.fd"),
    )?;
    ensure("media/tools.iso", Path::new("vm/media/tools.iso"))?;
    if !mode.is_empty() {
        ensure(
            "media/efiboot-install.img",
            Path::new("vm/media/efiboot-install.img"),
        )?;
    }
    if mode == "install" {
        let iso = env::var_os("WINDOWS_ISO").ok_or("set WINDOWS_ISO")?;
        ensure(
            &format!("media/{}", windows_iso_name(&iso)),
            Path::new(&iso),
        )?;
    }
    let has_disk = Command::new(vmm())
        .args(["store", "has", "disk/windows.img"])
        .status()?
        .success();
    if !has_disk {
        if mode != "install" {
            return Err("no Windows disk in the VM store. Import one with:\n  \
                 just store import disk/windows.img < path/to/windows.img"
                .into());
        }
        execute(Command::new(vmm()).args(["store", "create", "disk/windows.img", "128"]))?;
    }
    fs::create_dir_all(logs())?;
    let fifo = logs().join("serial.in");
    if !fifo.try_exists()? {
        execute(Command::new("mkfifo").arg(&fifo))?;
    }
    if !fifo.metadata()?.file_type().is_fifo() {
        return Err("serial.in is not a FIFO".into());
    }
    let input = OpenOptions::new().read(true).write(true).open(fifo)?;
    let output = File::create(logs().join("run.log"))?;
    balloon(&mut command);
    command.args([
        "--serial-input",
        "--ram-mb",
        "8192",
        "--timeout-secs",
        &env::var("SERIALS_TIMEOUT").unwrap_or_else(|_| "86400".into()),
        "--firmware",
        "store:firmware/AAVMF_CODE.secboot.fd",
        "--vars",
        "store:firmware/AAVMF_VARS.ms.fd",
        "--vars-store",
        "store:nvram/vars.fd",
        "--nvme-target",
        "store:disk/windows.img",
        "--tools-iso",
        "store:media/tools.iso",
        "--tpm-state",
        "store:tpm",
    ]);
    Err(command
        .stdin(input)
        .stdout(output.try_clone()?)
        .stderr(output)
        .exec()
        .into())
}

/// The memory balloon follows the Mac's memory pressure by default. Set
/// `SERIALS_BALLOON=0` to leave it out, or `SERIALS_BALLOON=1` for a fixed
/// target (see `balloon.rs` in the VMM).
pub fn balloon(command: &mut Command) {
    if env::var_os("SERIALS_BALLOON").is_none() {
        command.env("SERIALS_BALLOON", "auto");
    }
}

/// The name an installation ISO is kept under in the store.
fn windows_iso_name(source: &std::ffi::OsStr) -> String {
    Path::new(source)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "windows.iso".into())
}
