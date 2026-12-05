use crate::build::sign;
use crate::launch::balloon;
use crate::{Result, execute, target};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Machine {
    id: String,
    name: String,
    cpus: u32,
    memory_gi_b: u64,
    disk_gi_b: u64,
    network: bool,
    retina: bool,
    command_as_windows: bool,
    virtio_mouse: bool,
    firmware: PathBuf,
    variables: PathBuf,
    disk: PathBuf,
    boot_image: PathBuf,
    tools_iso: Option<PathBuf>,
    installation_iso: Option<PathBuf>,
    boot_installer: bool,
    /// Seeds the guest's SMBIOS UUID. A machine moved into the VM store
    /// keeps the identity its old disk path gave it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct State {
    pid: u32,
}

fn read(path: &Path) -> Result<Machine> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

impl Machine {
    fn provisioned(&self) -> bool {
        !self.disk.as_os_str().is_empty()
    }

    fn validate(&self) -> Result<()> {
        if self.id.is_empty() || !self.id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            return Err("invalid machine identifier".into());
        }
        if self.name.trim().is_empty() || self.name.len() > 160 {
            return Err("enter a machine name of at most 160 bytes".into());
        }
        if !(1..=8).contains(&self.cpus) {
            return Err("CPU count must be between 1 and 8".into());
        }
        if !(4..=64).contains(&self.memory_gi_b) {
            return Err("memory must be between 4 and 64 GiB".into());
        }
        if !(64..=2048).contains(&self.disk_gi_b) {
            return Err("disk capacity must be between 64 and 2048 GiB".into());
        }
        // Once provisioned, the firmware and variables are in the VM store,
        // which only the sandboxed VMM can see.
        if !self.provisioned() {
            for path in [&self.firmware, &self.variables] {
                if !path.is_absolute() || !path.is_file() {
                    return Err(format!("required asset not found: {}", path.display()).into());
                }
            }
        }
        for path in [&self.tools_iso, &self.installation_iso]
            .into_iter()
            .flatten()
        {
            if !path.is_absolute() || !path.is_file() {
                return Err(format!("media not found: {}", path.display()).into());
            }
        }
        if self.boot_installer && self.installation_iso.is_none() {
            return Err("choose installation media before booting the installer".into());
        }
        Ok(())
    }
}

fn root(path: &Path) -> Result<&Path> {
    if !path.is_absolute() {
        return Err("machine configuration path must be absolute".into());
    }
    path.parent()
        .ok_or_else(|| "missing machine directory".into())
}

fn lock(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    file.try_lock()
        .map_err(|_| format!("machine or disk is already in use: {}", path.display()))?;
    Ok(file)
}

/// The sandboxed VMM, whose `store` command is the only way in or out of
/// the VM store: the container is invisible to this process.
fn vmm(runtime: &Path) -> PathBuf {
    runtime.join("Serials.app/Contents/MacOS/serials")
}

fn store(runtime: &Path) -> Command {
    let mut command = Command::new(vmm(runtime));
    command.arg("store");
    command
}

fn is_store(path: &Path) -> bool {
    path.to_str().is_some_and(|path| path.starts_with("store:"))
}

/// A store path (`store:machines/ID/...`) without its scheme.
fn relative(path: &Path) -> Result<&str> {
    path.to_str()
        .and_then(|path| path.strip_prefix("store:"))
        .ok_or_else(|| format!("{} is not in the VM store", path.display()).into())
}

fn machine_store(id: &str) -> String {
    format!("machines/{id}")
}

/// Copies `source` into the store as `relative`.
fn put(runtime: &Path, relative: &str, source: &Path, replace: bool) -> Result<()> {
    let mut command = store(runtime);
    command.args(["import", relative]);
    if replace {
        command.arg("--force");
    }
    execute(command.stdin(File::open(source)?))
}

/// `put`, unless the store already has this version of `source`.
fn sync(runtime: &Path, dir: &Path, source: &Path, relative: &str) -> Result<()> {
    let metadata = fs::metadata(source)?;
    let stamp = serde_json::json!({
        "source": source.canonicalize()?,
        "size": metadata.len(),
        "modified": metadata.modified()?.duration_since(UNIX_EPOCH)?.as_nanos().to_string(),
    });
    let marker = dir
        .join("synced")
        .join(format!("{}.json", relative.replace('/', "_")));
    let present = store(runtime).args(["has", relative]).status()?.success();
    if present
        && fs::read(&marker)
            .ok()
            .and_then(|data| serde_json::from_slice::<Value>(&data).ok())
            .is_some_and(|previous| previous == stamp)
    {
        return Ok(());
    }
    put(runtime, relative, source, true)?;
    fs::create_dir_all(marker.parent().ok_or("missing marker directory")?)?;
    fs::write(marker, serde_json::to_vec(&stamp)?)?;
    Ok(())
}

fn store_size(runtime: &Path, relative: &str) -> Result<u64> {
    let output = store(runtime).args(["size", relative]).output()?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr)
            .trim()
            .to_owned()
            .into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().parse()?)
}

fn provision(path: &Path, runtime: &Path) -> Result<()> {
    let mut vm = read(path)?;
    vm.validate()?;
    let dir = root(path)?;
    let _lock = lock(&dir.join("machine.lock"))?;
    let home = machine_store(&vm.id);
    let disk = format!("{home}/disk.img");
    let mut command = store(runtime);
    execute(command.args(["create", &disk, &vm.disk_gi_b.to_string()]))?;
    let outcome = (|| -> Result<()> {
        for (source, name) in [
            (&mut vm.firmware, "firmware.fd"),
            (&mut vm.variables, "vars.fd"),
        ] {
            let relative = format!("{home}/{name}");
            put(runtime, &relative, source, false)?;
            *source = PathBuf::from(format!("store:{relative}"));
        }
        vm.disk = PathBuf::from(format!("store:{disk}"));
        vm.boot_image = dir.join("boot.img");
        write_json(path, &vm)
    })();
    if outcome.is_err() {
        let _ = store(runtime).args(["rm", &home]).status();
    }
    outcome
}

/// Moves a machine created before the sandbox (its disk, firmware, variables
/// and TPM state in its own directory) into the VM store. The originals stay
/// where they are, readable by every process, until the machine has been
/// checked and they are deleted by hand.
fn migrate(path: &Path, runtime: &Path) -> Result<()> {
    let mut vm = read(path)?;
    let dir = root(path)?;
    let _lock = lock(&dir.join("machine.lock"))?;
    if is_store(&vm.disk) {
        return Err("this machine is already in the VM store".into());
    }
    let home = machine_store(&vm.id);
    if store(runtime).args(["has", &home]).status()?.success() {
        return Err(format!("the VM store already has {home}").into());
    }
    // The old disk path seeded the guest's identity; keep it.
    vm.identity
        .get_or_insert_with(|| vm.disk.to_string_lossy().into_owned());
    let outcome = (|| -> Result<()> {
        for (source, name) in [
            (&mut vm.disk, "disk.img"),
            (&mut vm.firmware, "firmware.fd"),
            (&mut vm.variables, "vars.fd"),
        ] {
            let relative = format!("{home}/{name}");
            put(runtime, &relative, source, false)?;
            *source = PathBuf::from(format!("store:{relative}"));
        }
        if let Ok(files) = fs::read_dir(dir.join("tpm")) {
            for file in files.flatten().filter(|file| file.path().is_file()) {
                let name = file.file_name();
                put(
                    runtime,
                    &format!("{home}/tpm/{}", name.to_string_lossy()),
                    &file.path(),
                    false,
                )?;
            }
        }
        write_json(path, &vm)
    })();
    if outcome.is_err() {
        let _ = store(runtime).args(["rm", &home]).status();
    }
    outcome?;
    println!(
        "Moved {} into the VM store. The originals remain in {}; delete \
         disk.img, vars.fd, firmware.fd and tpm/ there once it boots.",
        vm.name,
        dir.display()
    );
    Ok(())
}

fn remove(path: &Path, runtime: &Path) -> Result<()> {
    let vm = read(path)?;
    let _lock = lock(&root(path)?.join("machine.lock"))?;
    let home = machine_store(&vm.id);
    if store(runtime).args(["has", &home]).status()?.success() {
        execute(store(runtime).args(["rm", &home]))?;
    }
    Ok(())
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let temporary = path.with_extension("pending");
    fs::write(&temporary, serde_json::to_vec_pretty(value)?)?;
    fs::rename(temporary, path)?;
    Ok(())
}

fn prepare(path: &Path) -> Result<()> {
    let vm = read(path)?;
    vm.validate()?;
    let _lock = lock(&root(path)?.join("machine.lock"))?;
    crate::installer::prepare(
        vm.installation_iso
            .as_ref()
            .ok_or("choose an installation ISO")?,
        &vm.boot_image,
    )
}

/// Whether Windows has finished installing, judged from the start of its
/// disk, which holds the EFI system partition. Only the sandboxed VMM can
/// read the disk, so the head is exported to a scratch file to be mounted.
fn installed(runtime: &Path, dir: &Path, disk: &str) -> Result<bool> {
    let head = dir.join("installer/disk-head.img");
    fs::create_dir_all(dir.join("installer"))?;
    let outcome = execute(
        store(runtime)
            .args(["export", disk, "--head", "268435456"])
            .stdout(File::create(&head)?),
    )
    .and_then(|()| crate::installer::installed(&head));
    let _ = fs::remove_file(&head);
    outcome
}

fn start(path: &Path, runtime: &Path) -> Result<()> {
    let vm = read(path)?;
    vm.validate()?;
    let dir = root(path)?;
    let _machine_lock = lock(&dir.join("machine.lock"))?;
    for file in [&vm.firmware, &vm.variables, &vm.disk] {
        if !is_store(file) {
            return Err(format!(
                "{} is outside the VM store, which the sandboxed VMM cannot read. \
                 Move this machine in with: serials-host machine import {} {}",
                file.display(),
                path.display(),
                runtime.display()
            )
            .into());
        }
    }
    if vm.boot_installer {
        crate::installer::prepare(vm.installation_iso.as_ref().unwrap(), &vm.boot_image)?;
    }
    let home = machine_store(&vm.id);
    if store_size(runtime, relative(&vm.disk)?)? < 64 * 1024 * 1024 * 1024 {
        return Err("the Windows disk must be at least 64 GiB".into());
    }
    // Install media lives outside the store; the VMM gets copies.
    if vm.boot_installer {
        sync(runtime, dir, &vm.boot_image, &format!("{home}/boot.img"))?;
        sync(
            runtime,
            dir,
            vm.installation_iso.as_ref().unwrap(),
            &format!("{home}/install.iso"),
        )?;
    }
    if let Some(tools) = &vm.tools_iso {
        sync(runtime, dir, tools, &format!("{home}/tools.iso"))?;
    }
    let logs = dir.join("logs");
    fs::create_dir_all(&logs)?;
    let fifo = logs.join("serial.in");
    if !fifo.try_exists()? {
        execute(Command::new("/usr/bin/mkfifo").arg(&fifo))?;
    }
    if !fifo.metadata()?.file_type().is_fifo() {
        return Err("serial.in is not a FIFO".into());
    }
    let output = File::create(logs.join("run.log"))?;
    let input = OpenOptions::new().read(true).write(true).open(fifo)?;
    let mut command = Command::new(vmm(runtime));
    for key in [
        "SERIALS_NO_GPU",
        "SERIALS_NO_NET",
        "SERIALS_RETINA",
        "SERIALS_CMD_AS_WIN",
        "SERIALS_VIRTIO_MOUSE",
        "SERIALS_NO_RAMFB",
    ] {
        command.env_remove(key);
    }
    command
        .current_dir(dir)
        .args(["run", "--serial-input", "--display", "--ram-mb"])
        .arg((vm.memory_gi_b * 1024).to_string())
        .args(["--timeout-secs"])
        .arg(std::env::var("SERIALS_TIMEOUT").unwrap_or_else(|_| "86400".into()))
        .arg("--firmware")
        .arg(&vm.firmware)
        .arg("--vars-store")
        .arg(&vm.variables)
        .arg("--nvme-target")
        .arg(&vm.disk)
        .arg("--tpm-state")
        .arg(format!("store:{home}/tpm"))
        .env("SERIALS_CPUS", vm.cpus.to_string())
        .env("SERIALS_VM_NAME", &vm.name)
        .stdin(input)
        .stdout(output.try_clone()?)
        .stderr(output.try_clone()?);
    if let Some(identity) = &vm.identity {
        command.args(["--identity", identity]);
    }
    if vm.boot_installer {
        command
            .args(["--nvme", &format!("store:{home}/boot.img")])
            .args(["--iso", &format!("store:{home}/install.iso")]);
    }
    if vm.tools_iso.is_some() {
        command.args(["--tools-iso", &format!("store:{home}/tools.iso")]);
    }
    for (enabled, key) in [
        (!vm.network, "SERIALS_NO_NET"),
        (vm.retina, "SERIALS_RETINA"),
        (vm.command_as_windows, "SERIALS_CMD_AS_WIN"),
        (vm.virtio_mouse, "SERIALS_VIRTIO_MOUSE"),
    ] {
        if enabled {
            command.env(key, "1");
        }
    }
    // The shared clipboard is on unless SERIALS_CLIPBOARD=0 is set.
    if std::env::var_os("SERIALS_CLIPBOARD").is_none_or(|value| value != "0") {
        command.env("SERIALS_CLIPBOARD", "1");
    }
    balloon(&mut command);
    let mut child = command.spawn()?;
    if let Err(error) = write_json(&dir.join("state.json"), &State { pid: child.id() }) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    let status = child.wait()?;
    if !status.success() {
        return Err(format!("VM exited with {status}; see run.log").into());
    }
    if vm.boot_installer
        && fs::read_to_string(logs.join("run.log"))?.contains("halted: psci system_reset")
        && installed(runtime, dir, relative(&vm.disk)?)?
    {
        let mut updated = read(path)?;
        updated.boot_installer = false;
        write_json(path, &updated)?;
    }
    Ok(())
}

fn status(path: &Path) -> Result<()> {
    let dir = root(path)?;
    let state = if lock(&dir.join("machine.lock")).is_ok() {
        None
    } else {
        fs::read(dir.join("state.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<State>(&bytes).ok())
    };
    println!("{}", serde_json::to_string(&state)?);
    Ok(())
}

pub fn run(args: &[String]) -> Result<()> {
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["create", path, runtime] => provision(Path::new(path), Path::new(runtime)),
        ["import", path, runtime] => migrate(Path::new(path), Path::new(runtime)),
        ["remove", path, runtime] => remove(Path::new(path), Path::new(runtime)),
        ["prepare", path] => prepare(Path::new(path)),
        ["start", path, runtime] => start(Path::new(path), Path::new(runtime)),
        ["status", path] => status(Path::new(path)),
        ["sac", _path, args @ ..] => crate::sac::run(args.iter().map(|arg| (*arg).to_owned())),
        _ => Err(
            "usage: machine create|import|remove|start CONFIG RUNTIME | prepare|status CONFIG"
                .into(),
        ),
    }
}

fn swift(output: &Path, testing: bool) -> Result<()> {
    fs::create_dir_all(target().join("swift-cache"))?;
    let mut command = Command::new("/usr/bin/xcrun");
    command.args([
        "swiftc",
        "-swift-version",
        "6",
        "-strict-concurrency=complete",
        "-target",
        "arm64-apple-macosx26.0",
        "-module-cache-path",
    ]);
    command.arg(target().join("swift-cache"));
    for source in ["Models.swift", "Library.swift", "Views.swift", "App.swift"] {
        command.arg(Path::new("macos/Serials").join(source));
    }
    if testing {
        command.args(["-D", "MANAGER_TESTS"]);
        command.arg("macos/Tests/ManagerTests.swift");
    }
    command.arg("-o").arg(output);
    execute(&mut command)
}

pub fn check() -> Result<()> {
    let binary = target().join("manager-tests");
    swift(&binary, true)?;
    // An unsigned debug VMM: unlike the sandboxed one, its VM store follows
    // $HOME, so the tests can keep it in a scratch directory.
    crate::cargo(&["build", "--locked", "-p", "serials"])?;
    execute(
        Command::new(binary)
            .env("SERIALS_TEST_HOST", std::env::current_exe()?)
            .env(
                "SERIALS_TEST_VMM",
                target().join("debug/serials").canonicalize()?,
            ),
    )
}

pub fn bundle() -> Result<()> {
    crate::build::bundle()?;
    crate::cargo(&[
        "build",
        "--release",
        "--locked",
        "-p",
        "xtask",
        "-p",
        "serials-media",
    ])?;
    let app = target().join("Serials Manager.app");
    let macos = app.join("Contents/MacOS");
    let resources = app.join("Contents/Resources");
    fs::create_dir_all(&macos)?;
    fs::create_dir_all(&resources)?;
    swift(&macos.join("serials-manager"), false)?;
    fs::copy("macos/Info.plist", app.join("Contents/Info.plist"))?;
    for (source, name) in [("xtask", "serials-host"), ("iso", "iso")] {
        fs::copy(target().join("release").join(source), resources.join(name))?;
        sign(&resources.join(name), false)?;
    }
    execute(
        Command::new("/usr/bin/ditto")
            .arg(target().join("Serials.app"))
            .arg(resources.join("Serials.app")),
    )?;
    let wimlib = Command::new("/usr/bin/which")
        .arg("wimlib-imagex")
        .output()?;
    if !wimlib.status.success() {
        return Err("wimlib-imagex not found; build inside nix develop".into());
    }
    let wimlib = String::from_utf8(wimlib.stdout)?.trim().to_owned();
    write_json(
        &resources.join("Runtime.json"),
        &serde_json::json!({
            "wimlib": wimlib,
            "assets": std::env::current_dir()?.join("vm"),
        }),
    )?;
    sign(&app, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_exclude_another_launcher() {
        let path = std::env::temp_dir().join(format!("serials-lock-{}", std::process::id()));
        let held = lock(&path).unwrap();
        assert!(lock(&path).is_err());
        drop(held);
        assert!(lock(&path).is_ok());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_relative_configuration_paths() {
        assert!(root(Path::new("machine.json")).is_err());
    }
}
