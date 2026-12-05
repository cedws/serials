mod build;
mod installer;
mod launch;
mod manager;
mod sac;

use std::env;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() {
    if let Err(error) = run() {
        eprintln!("xtask: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    // `machine` is what the Manager app runs, from inside its bundle.
    let managed: Vec<_> = env::args().skip(1).collect();
    if managed.first().is_some_and(|arg| arg == "machine") {
        return manager::run(&managed[1..]);
    }
    env::set_current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap())?;
    let args: Vec<_> = env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        [] | ["--help"] => {
            println!("cargo xtask build | bundle | run [install|legacy]");
            println!("cargo xtask gui | gui-check   the Manager app: build it, or run its tests");
            println!("cargo xtask prepare-media WINDOWS_ISO   build the unattended install image");
            println!("cargo xtask signing-identity   create the local code-signing certificate");
            println!("cargo xtask sac COMMAND | sac --raw COMMAND | login");
            println!("cargo xtask stop | reboot | logs");
            println!("cargo xtask store ARGS      the VM store (serials store --help)");
            Ok(())
        }
        ["build"] => build::vmm(),
        ["gui"] => manager::bundle(),
        ["gui-check"] => manager::check(),
        ["bundle"] => build::bundle(),
        ["signing-identity"] => build::create_identity(),
        ["prepare-media", iso] => {
            installer::prepare(Path::new(iso), Path::new("vm/media/efiboot-install.img"))
        }
        ["run"] => launch::run(""),
        ["run", mode] => launch::run(mode),
        ["store", args @ ..] => launch::store(args),
        ["sac", args @ ..] => sac::run(args.iter().map(|arg| (*arg).to_owned())),
        ["login"] => sac::run(["--login".to_owned()].into_iter()),
        ["stop"] => sac::run(["shutdown /s /t 0".to_owned()].into_iter()),
        ["reboot"] => sac::run(["shutdown /r /t 0".to_owned()].into_iter()),
        ["logs"] => Err(Command::new("tail")
            .arg("-f")
            .arg(logs().join("run.log"))
            .exec()
            .into()),
        _ => Err("unknown task or arguments; use cargo xtask --help".into()),
    }
}

fn execute(command: &mut Command) -> Result<()> {
    let status = command.status()?;
    if !status.success() {
        return Err(format!("{command:?} failed: {status}").into());
    }
    Ok(())
}

fn cargo(args: &[&str]) -> Result<()> {
    execute(Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into())).args(args))
}

fn target() -> PathBuf {
    env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| "target".into())
}

fn logs() -> PathBuf {
    env::var_os("SERIALS_LOG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| "vm/logs".into())
}
