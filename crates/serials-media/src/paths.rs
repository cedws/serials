//! Cache and work directory locations.

use std::path::{Path, PathBuf};

/// Base directory for catalog CABS, downloaded ESDs and intermediate images.
///
/// Order: `$ISO_CACHE_DIR`, `$XDG_CACHE_HOME/iso`, `~/.cache/iso`, `./.iso-cache`.
pub fn cache_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("ISO_CACHE_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("XDG_CACHE_HOME") {
        return PathBuf::from(dir).join("iso");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".cache").join("iso");
    }
    PathBuf::from(".iso-cache")
}

/// A directory name that is safe on every platform we support.
pub fn sanitize(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        "media".to_string()
    } else {
        trimmed
    }
}

/// Stem of an ESD/ISO file name, e.g. `26100.4349...x64FRE_en-us`.
pub fn stem(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "media".to_string())
}

/// Human readable size, also used by the `--json` payloads.
pub fn human_size(bytes: u64) -> String {
    crate::ui::human_bytes(bytes)
}
