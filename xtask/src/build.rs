use crate::{Result, cargo, execute, target};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const APP_ENTITLEMENTS: &str = "crates/serials-vmm/serials.entitlements";
const HELPER_ENTITLEMENTS: &str = "crates/serials-vmm/serials-helper.entitlements";

/// The signing identifier of the VMM executable. A sandboxed process's
/// container is named after it, so a bare executable and the app bundle
/// share one container.
const IDENTIFIER: &str = "dev.serials.Serials";

/// The common name of the local signing certificate `cargo xtask
/// signing-identity` creates.
const LOCAL_IDENTITY: &str = "Serials Local Signing";

/// What to sign with: `SERIALS_SIGN_IDENTITY`, else the local certificate if
/// the keychain has it, else an ad-hoc signature (`-`).
///
/// The choice matters for security. The App Sandbox confines the VMM either
/// way, but macOS only keeps other apps out of the VMM's container (and so
/// out of the VM's disk) when the app has a real signing identity. An ad-hoc
/// app's container is readable by every process of the user.
pub fn identity() -> &'static str {
    static IDENTITY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    IDENTITY.get_or_init(choose_identity)
}

fn choose_identity() -> String {
    if let Some(identity) = std::env::var_os("SERIALS_SIGN_IDENTITY") {
        return identity.to_string_lossy().into_owned();
    }
    let known = Command::new("/usr/bin/security")
        .args(["find-identity", "-p", "codesigning"])
        .output()
        .is_ok_and(|found| String::from_utf8_lossy(&found.stdout).contains(LOCAL_IDENTITY));
    if known {
        return LOCAL_IDENTITY.into();
    }
    eprintln!(
        "xtask: signing ad hoc: the VM's container will NOT be protected from other \
         processes. Run `cargo xtask signing-identity` once, then build again."
    );
    "-".into()
}

fn codesign() -> Command {
    let mut command = Command::new("/usr/bin/codesign");
    command.args(["--force", "--sign", identity()]);
    if let Some(keychain) = std::env::var_os("SERIALS_SIGN_KEYCHAIN") {
        command.arg("--keychain").arg(keychain);
    }
    command
}

/// Signs the VMM and, with `entitlements`, gives it the hardened runtime and
/// the sandbox entitlements. Plain signing is for helper libraries.
pub fn sign(path: &Path, entitlements: bool) -> Result<()> {
    let mut command = codesign();
    if entitlements {
        command.args(["--options", "runtime", "--entitlements", APP_ENTITLEMENTS]);
        if path.is_file() {
            command.args(["--identifier", IDENTIFIER]);
        }
    }
    execute(command.arg(path))
}

/// Signs a process the VMM starts. It runs inside the VMM's sandbox, so it
/// is entitled only to inherit it. It has no hardened runtime: it loads
/// libraries signed ad hoc, which library validation would refuse.
pub fn sign_helper(path: &Path) -> Result<()> {
    execute(
        codesign()
            .args(["--entitlements", HELPER_ENTITLEMENTS])
            .arg(path),
    )
}

/// `cargo xtask signing-identity`: creates the self-signed certificate the
/// build signs with. It stays in the keychain, and only its common name and
/// the fact that it is stable matter: no Apple account is involved.
pub fn create_identity() -> Result<()> {
    let keychain = std::env::var_os("SERIALS_SIGN_KEYCHAIN");
    let present = Command::new("/usr/bin/security")
        .args(["find-identity", "-p", "codesigning"])
        .args(keychain.iter())
        .output()?;
    if String::from_utf8_lossy(&present.stdout).contains(LOCAL_IDENTITY) {
        println!("{LOCAL_IDENTITY} already exists.");
        return Ok(());
    }
    let dir = std::env::temp_dir().join(format!("serials-identity-{}", std::process::id()));
    fs::create_dir_all(&dir)?;
    let result = (|| -> Result<()> {
        fs::write(
            dir.join("request.cnf"),
            format!(
                "[req]\ndistinguished_name=name\nx509_extensions=extensions\nprompt=no\n\
                 [name]\nCN={LOCAL_IDENTITY}\n[extensions]\nbasicConstraints=critical,CA:false\n\
                 keyUsage=critical,digitalSignature\nextendedKeyUsage=critical,codeSigning\n"
            ),
        )?;
        let key = dir.join("key.pem");
        let certificate = dir.join("certificate.pem");
        execute(Command::new("/usr/bin/openssl").args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "3650",
            "-config",
            &dir.join("request.cnf").display().to_string(),
            "-keyout",
            &key.display().to_string(),
            "-out",
            &certificate.display().to_string(),
        ]))?;
        let bundle = dir.join("identity.p12");
        execute(Command::new("/usr/bin/openssl").args([
            "pkcs12",
            "-export",
            "-passout",
            "pass:serials",
            "-inkey",
            &key.display().to_string(),
            "-in",
            &certificate.display().to_string(),
            "-out",
            &bundle.display().to_string(),
        ]))?;
        let mut import = Command::new("/usr/bin/security");
        import
            .args(["import", &bundle.display().to_string(), "-P", "serials"])
            .args(["-T", "/usr/bin/codesign"]);
        if let Some(keychain) = &keychain {
            import.arg("-k").arg(keychain);
        }
        execute(&mut import)
    })();
    let _ = fs::remove_dir_all(&dir);
    result?;
    println!(
        "Created {LOCAL_IDENTITY}. The first build asks to let codesign use its key: \
         choose Always Allow."
    );
    Ok(())
}

pub fn vmm() -> Result<()> {
    cargo(&["build", "--release", "--locked", "-p", "serials"])?;
    sign(&target().join("release/serials"), true)?;
    Ok(())
}

/// Assembles `target/Serials.app`: the signed VMM and the software TPM it
/// runs as a child.
pub fn bundle() -> Result<()> {
    vmm()?;
    let app = target().join("Serials.app");
    let macos = app.join("Contents/MacOS");
    fs::create_dir_all(&macos)?;
    fs::copy(target().join("release/serials"), macos.join("serials"))?;
    bundle_swtpm(&app)?;
    fs::copy(
        "crates/serials-vmm/Info.plist",
        app.join("Contents/Info.plist"),
    )?;
    sign(&app, true)
}

/// Where the VM's software TPM comes from: `SERIALS_SWTPM`, else `swtpm` on
/// `PATH` (the Nix development shell provides it).
fn swtpm_source() -> Result<PathBuf> {
    let path = match std::env::var_os("SERIALS_SWTPM") {
        Some(path) => PathBuf::from(path),
        None => {
            let found = Command::new("/usr/bin/which").arg("swtpm").output()?;
            if !found.status.success() {
                return Err("swtpm not found; build inside nix develop".into());
            }
            PathBuf::from(String::from_utf8(found.stdout)?.trim())
        }
    };
    Ok(fs::canonicalize(path)?)
}

/// Libraries a Mach-O file loads, as named in its load commands.
fn linked(file: &Path) -> Result<Vec<String>> {
    let output = Command::new("/usr/bin/otool")
        .arg("-L")
        .arg(file)
        .output()?;
    if !output.status.success() {
        return Err(format!("otool -L {} failed", file.display()).into());
    }
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .skip(1)
        .filter_map(|line| line.strip_prefix('\t'))
        .filter_map(|line| line.split(" (").next())
        .map(str::to_owned)
        .collect())
}

fn is_system_library(path: &str) -> bool {
    path.starts_with("/usr/lib/") || path.starts_with("/System/")
}

/// Copies swtpm and every non-system library it needs into
/// `Contents/Helpers/swtpm`, pointing the load commands at the copies. The
/// sandbox cannot read the Nix store the originals live in.
fn bundle_swtpm(app: &Path) -> Result<()> {
    let root = app.join("Contents/Helpers/swtpm");
    let _ = fs::remove_dir_all(&root);
    let (bin, lib) = (root.join("bin"), root.join("lib"));
    fs::create_dir_all(&bin)?;
    fs::create_dir_all(&lib)?;
    let exe = bin.join("swtpm");
    fs::copy(swtpm_source()?, &exe)?;
    let mut pending = vec![exe.clone()];
    let mut done = BTreeSet::new();
    while let Some(file) = pending.pop() {
        let prefix = if file == exe {
            "@loader_path/../lib"
        } else {
            "@loader_path"
        };
        make_writable(&file)?;
        if file != exe {
            let name = file.file_name().unwrap().to_string_lossy();
            execute(
                Command::new("/usr/bin/install_name_tool")
                    .args(["-id", &format!("@loader_path/{name}")])
                    .arg(&file),
            )?;
        }
        for dependency in linked(&file)? {
            if is_system_library(&dependency) || dependency.starts_with("@loader_path") {
                continue;
            }
            if dependency.starts_with('@') {
                return Err(
                    format!("{}: unsupported load path {dependency}", file.display()).into(),
                );
            }
            let name = Path::new(&dependency)
                .file_name()
                .ok_or("library without a name")?
                .to_owned();
            let copy = lib.join(&name);
            if done.insert(name.clone()) {
                fs::copy(fs::canonicalize(&dependency)?, &copy)?;
                pending.push(copy);
            }
            execute(
                Command::new("/usr/bin/install_name_tool")
                    .args([
                        "-change",
                        &dependency,
                        &format!("{prefix}/{}", name.to_string_lossy()),
                    ])
                    .arg(&file),
            )?;
        }
    }
    for entry in fs::read_dir(&lib)? {
        sign(&entry?.path(), false)?;
    }
    sign_helper(&exe)
}

fn make_writable(path: &Path) -> Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_mode(permissions.mode() | 0o200);
    Ok(fs::set_permissions(path, permissions)?)
}
