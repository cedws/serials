//! The VM store: where a sandboxed VMM keeps its files.
//!
//! The App Sandbox lets the VMM touch only its own container, which other
//! apps cannot read. A launcher outside the sandbox therefore names a file
//! as `store:RELATIVE/PATH` and the VMM resolves it under the container's
//! Application Support directory, and `serials store` moves data in and out
//! by standard input and output, so a launcher never needs access to the
//! container itself.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

const SCHEME: &str = "store:";
const BLOCK: usize = 1 << 20;
/// The unit of sparseness: APFS allocates in 4 KiB blocks.
const PAGE: usize = 4096;

/// The store's root. Inside the sandbox `HOME` is the app container.
pub fn root() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| "/".into());
    home.join("Library/Application Support/Serials")
}

/// Resolves a command-line path: `store:REL` names a file in the store and
/// anything else is an ordinary path.
pub fn resolve(argument: &str) -> Result<PathBuf, String> {
    match argument.strip_prefix(SCHEME) {
        Some(relative) => within(relative),
        None => Ok(argument.into()),
    }
}

/// A path under the store; it may not leave it.
fn within(relative: &str) -> Result<PathBuf, String> {
    let path = Path::new(relative);
    if relative.is_empty()
        || !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(format!("invalid store path: {relative:?}"));
    }
    Ok(root().join(path))
}

fn usage() -> String {
    "usage: serials store path [PATH] | has PATH | ls [PATH] | rm PATH\n\
     \x20      serials store import PATH [--force] < SOURCE\n\
     \x20      serials store export PATH [--head BYTES] > DESTINATION\n\
     \x20      serials store size PATH\n\
     \x20      serials store create PATH GIB"
        .into()
}

/// Prints a line, treating a closed pipe (`serials store ls | head`) as the
/// reader being done.
fn say(line: impl std::fmt::Display) {
    use std::io::Write;
    if writeln!(io::stdout(), "{line}").is_err() {
        std::process::exit(0);
    }
}

pub fn command(mut args: impl Iterator<Item = String>) -> Result<(), String> {
    let verb = args.next().ok_or_else(usage)?;
    let rest: Vec<String> = args.collect();
    let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
    match (verb.as_str(), rest.as_slice()) {
        ("path", []) => say(root().display()),
        ("path", [path]) => say(within(path)?.display()),
        ("has", [path]) => {
            if !within(path)?.exists() {
                std::process::exit(1);
            }
        }
        ("ls", []) => list(&root(), &root())?,
        ("ls", [path]) => list(&within(path)?, &root())?,
        ("rm", [path]) => {
            let target = within(path)?;
            if target.is_dir() {
                std::fs::remove_dir_all(&target)
            } else {
                std::fs::remove_file(&target)
            }
            .map_err(|e| format!("remove {path}: {e}"))?;
        }
        ("import", [path]) => import(path, false)?,
        ("import", [path, "--force"]) | ("import", ["--force", path]) => import(path, true)?,
        ("size", [path]) => {
            let metadata =
                std::fs::metadata(within(path)?).map_err(|e| format!("cannot stat {path}: {e}"))?;
            say(metadata.len());
        }
        ("export", [path]) => export(path, u64::MAX)?,
        ("export", [path, "--head", bytes]) => {
            export(path, bytes.parse().map_err(|_| usage())?)?;
        }
        ("create", [path, gib]) => {
            let gib: u64 = gib.parse().map_err(|_| usage())?;
            let target = within(path)?;
            make_parent(&target)?;
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&target)
                .and_then(|file| file.set_len(gib << 30))
                .map_err(|e| format!("create {path}: {e}"))?;
        }
        _ => return Err(usage()),
    }
    Ok(())
}

/// Writes the first `limit` bytes of a store file to standard output. When
/// that is a regular file the copy is sparse, so a mostly empty disk does not
/// grow to its full size.
fn export(path: &str, limit: u64) -> Result<(), String> {
    let file = File::open(within(path)?).map_err(|e| format!("cannot read {path}: {e}"))?;
    let mut input = file.take(limit);
    let stdout = io::stdout().lock();
    let fd = stdout.as_raw_fd();
    // SAFETY: fstat and lseek on standard output, which we hold.
    let (regular, start) = unsafe {
        let mut stat: libc::stat = std::mem::zeroed();
        (
            libc::fstat(fd, &mut stat) == 0 && stat.st_mode & libc::S_IFMT == libc::S_IFREG,
            libc::lseek(fd, 0, libc::SEEK_CUR),
        )
    };
    let result = if regular && start >= 0 {
        // SAFETY: borrows descriptor 1 without closing it.
        let output = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
        write_sparse(&mut input, &output, start as u64).and_then(|copied| {
            let end = start as u64 + copied;
            if output.metadata()?.len() < end {
                output.set_len(end)?;
            }
            Ok(())
        })
    } else {
        io::copy(&mut input, &mut { stdout }).map(drop)
    };
    result.map_err(|e| format!("export {path}: {e}"))
}

fn make_parent(target: &Path) -> Result<(), String> {
    let parent = target.parent().ok_or("store path has no directory")?;
    std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))
}

fn list(path: &Path, root: &Path) -> Result<(), String> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if metadata.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(path)
            .map_err(|e| format!("{}: {e}", path.display()))?
            .flatten()
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        for entry in entries {
            list(&entry, root)?;
        }
    } else {
        let name = path.strip_prefix(root).unwrap_or(path);
        say(format_args!(
            "{:>14} {:>14} {}",
            metadata.len(),
            metadata.blocks() * 512,
            name.display()
        ));
    }
    Ok(())
}

/// Writes standard input to `path`, leaving holes where the data is zero.
/// The file appears only once complete.
fn import(path: &str, force: bool) -> Result<(), String> {
    let target = within(path)?;
    if target.exists() && !force {
        return Err(format!("{path} already exists; use --force to replace it"));
    }
    make_parent(&target)?;
    let partial = target.with_file_name(format!(
        ".{}.partial",
        target.file_name().unwrap().to_string_lossy()
    ));
    let output = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&partial)
        .map_err(|e| format!("create {}: {e}", partial.display()))?;
    // Standard input unbuffered: the copy seeks the descriptor itself, which
    // would leave a buffered reader's contents stale.
    // SAFETY: duplicates descriptor 0 into a `File` we own.
    let mut input = unsafe { File::from_raw_fd(libc::dup(0)) };
    let copied = copy_sparse(&mut input, &output).map_err(|e| {
        let _ = std::fs::remove_file(&partial);
        format!("import {path}: {e}")
    })?;
    output
        .sync_all()
        .and_then(|()| std::fs::rename(&partial, &target))
        .map_err(|e| format!("import {path}: {e}"))?;
    eprintln!("imported {copied} bytes into {path}");
    Ok(())
}

/// Copies `input` to `output`, seeking over zero blocks so the result is
/// sparse, and returns the length. A regular file is read only where it has
/// data, so a mostly empty disk image is cheap.
fn copy_sparse(input: &mut (impl Read + AsRawFd), output: &File) -> io::Result<u64> {
    let fd = input.as_raw_fd();
    // SAFETY: fstat on a descriptor we hold.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    let regular =
        unsafe { libc::fstat(fd, &mut stat) } == 0 && stat.st_mode & libc::S_IFMT == libc::S_IFREG;
    let mut extended = output.metadata()?.len();
    let length = if regular {
        let mut block = vec![0u8; BLOCK];
        // SAFETY: lseek on a descriptor we hold.
        let seek = |offset: i64, whence| unsafe { libc::lseek(fd, offset, whence) };
        let size = stat.st_size;
        let mut position = seek(0, libc::SEEK_CUR).max(0);
        while position < size {
            let data = seek(position, libc::SEEK_DATA);
            if data < 0 {
                break; // only a hole remains
            }
            let end = match seek(data, libc::SEEK_HOLE) {
                end if end >= 0 => end,
                _ => size,
            };
            seek(data, libc::SEEK_SET);
            let mut offset = data as u64;
            while offset < end as u64 {
                let want = block.len().min((end as u64 - offset) as usize);
                let got = input.read(&mut block[..want])?;
                if got == 0 {
                    break;
                }
                write_data(output, &block[..got], offset, &mut extended)?;
                offset += got as u64;
            }
            position = end;
        }
        size as u64
    } else {
        write_sparse(input, output, 0)?
    };
    output.set_len(length)?;
    Ok(length)
}

/// Writes `data` at `offset`, leaving a hole wherever a whole page is zero.
/// Pages are the file system's block size: skipping only larger zero blocks
/// would write most of a disk whose data is scattered thinly across it.
///
/// `end` is how far the file has been extended. A write far beyond it makes
/// macOS fill the whole gap with allocated zeros, so the file is grown first
/// (`ftruncate` leaves a hole) and written inside.
fn write_data(output: &File, data: &[u8], offset: u64, end: &mut u64) -> io::Result<()> {
    let mut put = |from: usize, to: usize| -> io::Result<()> {
        let at = offset + from as u64;
        if at > *end {
            output.set_len(at)?;
        }
        output.write_all_at(&data[from..to], at)?;
        *end = (*end).max(offset + to as u64);
        Ok(())
    };
    let mut start = None;
    for (index, page) in data.chunks(PAGE).enumerate() {
        let used = page.iter().any(|&byte| byte != 0);
        match (used, start) {
            (true, None) => start = Some(index * PAGE),
            (false, Some(from)) => {
                put(from, index * PAGE)?;
                start = None;
            }
            _ => {}
        }
    }
    if let Some(from) = start {
        put(from, data.len())?;
    }
    Ok(())
}

/// Copies `input` to `output` from offset `start`, seeking over zero blocks,
/// and returns the number of bytes read. The caller sets the final length.
fn write_sparse(input: &mut impl Read, output: &File, start: u64) -> io::Result<u64> {
    let mut end = output.metadata()?.len();
    let mut block = vec![0u8; BLOCK];
    let mut length = 0;
    loop {
        let mut filled = 0;
        while filled < block.len() {
            match input.read(&mut block[filled..])? {
                0 => break,
                got => filled += got,
            }
        }
        write_data(output, &block[..filled], start + length, &mut end)?;
        length += filled as u64;
        if filled < block.len() {
            return Ok(length);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("serials-store-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn store_paths_stay_inside_the_store() {
        assert!(
            resolve("store:disk/windows.img")
                .unwrap()
                .ends_with("Serials/disk/windows.img")
        );
        assert_eq!(resolve("/tmp/x").unwrap(), PathBuf::from("/tmp/x"));
        for bad in [
            "store:",
            "store:/etc/passwd",
            "store:../x",
            "store:a/../../x",
            "store:./a",
        ] {
            assert!(resolve(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_sparse_file_stays_sparse_and_keeps_its_length() {
        let dir = scratch("sparse");
        let source = dir.join("in");
        let file = File::create(&source).unwrap();
        file.set_len(256 << 20).unwrap();
        file.write_all_at(b"head", 0).unwrap();
        file.write_all_at(b"middle", (100 << 20) + 5).unwrap();
        file.write_all_at(b"tail", (256 << 20) - 4).unwrap();
        let mut input = File::open(&source).unwrap();
        let destination = dir.join("out");
        let output = File::create(&destination).unwrap();
        assert_eq!(copy_sparse(&mut input, &output).unwrap(), 256 << 20);
        let copy = std::fs::metadata(&destination).unwrap();
        assert_eq!(copy.len(), 256 << 20);
        assert!(copy.blocks() * 512 < 16 << 20, "copy is not sparse");
        let output = File::open(&destination).unwrap();
        let read = |offset: u64, len: usize| {
            let mut bytes = vec![0; len];
            output.read_exact_at(&mut bytes, offset).unwrap();
            bytes
        };
        assert_eq!(read(0, 4), b"head");
        assert_eq!(read((100 << 20) + 5, 6), b"middle");
        assert_eq!(read((256 << 20) - 4, 4), b"tail");
        assert_eq!(read(50 << 20, 4), [0; 4]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn thinly_scattered_data_does_not_fill_the_copy() {
        let dir = scratch("scatter");
        let source = dir.join("in");
        let file = File::create(&source).unwrap();
        file.set_len(64 << 20).unwrap();
        // One data page every 300 KiB: every 1 MiB block has some.
        for page in (0..(64u64 << 20)).step_by(300 * 1024) {
            file.write_all_at(&[7; PAGE], page & !(PAGE as u64 - 1))
                .unwrap();
        }
        let mut input = File::open(&source).unwrap();
        let destination = dir.join("out");
        let output = File::create(&destination).unwrap();
        copy_sparse(&mut input, &output).unwrap();
        let original = std::fs::metadata(&source).unwrap().blocks();
        let copy = std::fs::metadata(&destination).unwrap().blocks();
        assert!(
            copy <= original,
            "copy uses {copy} blocks, source {original}"
        );
        assert_eq!(
            std::fs::read(&source).unwrap(),
            std::fs::read(&destination).unwrap()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_wide_gap_between_data_stays_a_hole() {
        let dir = scratch("gap");
        let source = dir.join("in");
        let file = File::create(&source).unwrap();
        file.set_len(6 << 30).unwrap();
        file.write_all_at(&[1; PAGE], 0).unwrap();
        file.write_all_at(&[2; PAGE], (6 << 30) - PAGE as u64)
            .unwrap();
        let mut input = File::open(&source).unwrap();
        let destination = dir.join("out");
        let output = File::create(&destination).unwrap();
        copy_sparse(&mut input, &output).unwrap();
        let copy = std::fs::metadata(&destination).unwrap().blocks() * 512;
        assert!(copy < 1 << 20, "copy allocated {copy} bytes for two pages");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_pipe_is_copied_and_zero_blocks_become_holes() {
        let dir = scratch("pipe");
        let (mut reader, writer) = {
            let mut fds = [0; 2];
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            use std::os::fd::FromRawFd;
            unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) }
        };
        let feeder = std::thread::spawn(move || {
            let mut writer = writer;
            let mut data = vec![0u8; 3 * BLOCK + 10];
            data[0] = 1;
            data[3 * BLOCK + 9] = 2;
            writer.write_all(&data).unwrap();
        });
        let destination = dir.join("out");
        let output = File::create(&destination).unwrap();
        assert_eq!(
            copy_sparse(&mut reader, &output).unwrap(),
            3 * BLOCK as u64 + 10
        );
        feeder.join().unwrap();
        let bytes = std::fs::read(&destination).unwrap();
        assert_eq!(
            (bytes[0], bytes[bytes.len() - 1], bytes.len()),
            (1, 2, 3 * BLOCK + 10)
        );
        assert!(bytes[1..bytes.len() - 1].iter().all(|&b| b == 0));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
