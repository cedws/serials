//! Command line of `serials run`.

use std::path::PathBuf;
use std::time::Duration;

use crate::boot::payload;
use crate::platform::RAM_SIZE_DEFAULT;
use crate::store;

pub struct Args {
    pub ram_mb: usize,
    pub payload: Vec<u8>,
    pub timeout: Duration,
    pub firmware: Option<PathBuf>,
    pub vars: Option<PathBuf>,
    pub vars_store: Option<PathBuf>,
    pub dtb: Option<PathBuf>,
    pub no_gic: bool,
    pub disk: Option<PathBuf>,
    pub iso: Option<PathBuf>,
    pub nvme: Option<PathBuf>,
    pub nvme_target: Option<PathBuf>,
    pub nvme_iso: Option<PathBuf>,
    pub tools_iso: Option<PathBuf>,
    /// A Linux kernel image the firmware boots directly (`--kernel`), with
    /// an optional initial RAM disk and command line.
    pub kernel: Option<PathBuf>,
    pub initrd: Option<PathBuf>,
    pub cmdline: String,
    pub tpm_socket: Option<PathBuf>,
    /// Keep a software TPM's state here, running the bundled `swtpm` as a
    /// child of this process.
    pub tpm_state: Option<PathBuf>,
    /// Seeds the SMBIOS UUID; defaults to the NVMe target's path.
    pub identity: Option<String>,
    /// Feed standard input to the guest's serial port.
    pub serial_input: bool,
    /// Show the guest's display in a window and send it the Mac's input.
    pub display: bool,
}

pub fn usage() -> ! {
    eprintln!(
        "usage: serials run [--ram-mb N] [--timeout-secs N] [--payload hello|raw:PATH]\n\
         \x20      [--firmware CODE.fd] [--vars VARS.fd] [--vars-store PATH]\n\
         \x20      [--nvme DISK.img] [--nvme-target DISK.img]\n\
         \x20      [--nvme-iso WINDOWS.iso]\n\
         \x20      [--iso WINDOWS.iso] [--tools-iso DRIVERS.iso]\n\
         \x20      [--tpm-socket PATH | --tpm-state DIR] [--identity TEXT]\n\
         \x20      [--kernel Image [--initrd FILE] [--cmdline STRING]]\n\
         \x20      [--display] [--serial-input] [--dtb FILE] [--no-gic]\n\
         \x20      serials boot-media INPUT.img OUTPUT.img [--image-name NAME]\n\
         \x20      [--product-key-file PATH] [--disk-id N]\n\
         \x20      serials tools-iso OUTPUT [--boot-drivers DIR] [--drivers DIR]\n\
         \x20      [--fod DIR] [--image-name NAME] [--product-key-file PATH]\n\
         \x20      [--disk-id N]\n\
         \x20      serials dtb PATH [--ram-mb N]\n\
         \x20      serials store path|has|ls|rm|import|export|create ...\n\
         \x20      (a PATH may be store:RELATIVE, a file in the VM store)"
    );
    std::process::exit(2)
}

/// The next argument as a path: `store:REL` names a file in the VM store.
fn path_arg(it: &mut impl Iterator<Item = String>) -> PathBuf {
    let value = it.next().unwrap_or_else(|| usage());
    store::resolve(&value).unwrap_or_else(|e| {
        eprintln!("serials: {e}");
        std::process::exit(2)
    })
}

/// The next argument parsed as a number.
fn number_arg<T: std::str::FromStr>(it: &mut impl Iterator<Item = String>) -> T {
    it.next()
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| usage())
}

pub fn parse_args() -> Args {
    let mut args = Args {
        ram_mb: RAM_SIZE_DEFAULT / (1024 * 1024),
        payload: payload::hello_payload(),
        timeout: Duration::from_secs(5),
        firmware: None,
        vars: None,
        vars_store: None,
        dtb: None,
        no_gic: false,
        disk: None,
        iso: None,
        nvme: None,
        nvme_target: None,
        nvme_iso: None,
        tools_iso: None,
        kernel: None,
        initrd: None,
        cmdline: String::new(),
        tpm_socket: None,
        tpm_state: None,
        identity: None,
        serial_input: false,
        display: false,
    };
    let mut it = std::env::args().skip(1);
    match it.next().as_deref() {
        None | Some("run") => {}
        Some("-h") | Some("--help") => usage(),
        Some(other) => {
            eprintln!("unknown command: {other}");
            usage();
        }
    }
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--ram-mb" => args.ram_mb = number_arg(&mut it),
            "--timeout-secs" => args.timeout = Duration::from_secs(number_arg(&mut it)),
            "--firmware" => args.firmware = Some(path_arg(&mut it)),
            "--no-gic" => args.no_gic = true,
            "--disk" => args.disk = Some(path_arg(&mut it)),
            "--iso" => args.iso = Some(path_arg(&mut it)),
            "--nvme" => args.nvme = Some(path_arg(&mut it)),
            "--nvme-target" => args.nvme_target = Some(path_arg(&mut it)),
            "--nvme-iso" => args.nvme_iso = Some(path_arg(&mut it)),
            "--serial-input" => args.serial_input = true,
            "--display" => args.display = true,
            "--tpm-socket" => args.tpm_socket = Some(path_arg(&mut it)),
            "--tpm-state" => args.tpm_state = Some(path_arg(&mut it)),
            "--identity" => args.identity = Some(it.next().unwrap_or_else(|| usage())),
            "--kernel" => args.kernel = Some(path_arg(&mut it)),
            "--initrd" => args.initrd = Some(path_arg(&mut it)),
            "--cmdline" => args.cmdline = it.next().unwrap_or_else(|| usage()),
            "--tools-iso" => args.tools_iso = Some(path_arg(&mut it)),
            "--dtb" => args.dtb = Some(path_arg(&mut it)),
            "--vars" => args.vars = Some(path_arg(&mut it)),
            "--vars-store" => args.vars_store = Some(path_arg(&mut it)),
            "--payload" => {
                let v = it.next().unwrap_or_else(|| usage());
                args.payload = if let Some(path) = v.strip_prefix("raw:") {
                    std::fs::read(path).unwrap_or_else(|e| {
                        eprintln!("cannot read {path}: {e}");
                        std::process::exit(2)
                    })
                } else if v == "hello" {
                    payload::hello_payload()
                } else {
                    usage()
                };
            }
            other => {
                eprintln!("unknown option: {other}");
                usage();
            }
        }
    }
    args
}
