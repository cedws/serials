//! HTTP fetching with resumable downloads and SHA-1 verification.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::StatusCode;
use reqwest::blocking::{Client, Response};
use reqwest::header::RANGE;
use sha1::{Digest, Sha1};

const USER_AGENT: &str = concat!(
    "iso/",
    env!("CARGO_PKG_VERSION"),
    " (pure-rust MCT ISO fetcher)"
);

/// A client with timeouts that are generous enough for multi-gigabyte media.
pub fn client() -> Result<Client> {
    Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(30))
        .build()
        .context("cannot build the HTTP client")
}

pub fn fetch_text(client: &Client, url: &str) -> Result<String> {
    let bytes = fetch_bytes(client, url)?;
    String::from_utf8(bytes).with_context(|| format!("{url} did not return UTF-8"))
}

pub fn fetch_bytes(client: &Client, url: &str) -> Result<Vec<u8>> {
    let mut last_error = None;
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(1 << attempt));
        }
        match client.get(url).send().and_then(Response::error_for_status) {
            Ok(response) => {
                return response
                    .bytes()
                    .map(|bytes| bytes.to_vec())
                    .context("cannot read the response body");
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.expect("at least one attempt")).with_context(|| format!("cannot fetch {url}"))
}

/// Download `url` to `dest`, resuming a previous `.part` file when possible.
///
/// The finished file is SHA-1 checked (when the catalog provides a hash) and
/// only then renamed from `<dest>.part` to `dest`.
pub fn download(
    client: &Client,
    url: &str,
    dest: &Path,
    expected_sha1: Option<&str>,
    expected_size: Option<u64>,
    show_progress: bool,
) -> Result<PathBuf> {
    if dest.is_file() {
        let size_matches =
            expected_size.is_none_or(|size| dest.metadata().is_ok_and(|meta| meta.len() == size));
        let hash_matches = match expected_sha1 {
            Some(expected) => sha1_file(dest)?.eq_ignore_ascii_case(expected),
            None => true,
        };
        if size_matches && hash_matches {
            crate::ui::debug(format!("{} is already complete", dest.display()));
            return Ok(dest.to_path_buf());
        }
        if !hash_matches && expected_sha1.is_some() {
            crate::ui::warn(format!(
                "{} exists but its SHA-1 does not match; downloading again",
                dest.display()
            ));
            fs::remove_file(dest).ok();
        } else {
            // A partial file: keep the bytes and resume from them.
            crate::ui::debug(format!("{} is incomplete; resuming", dest.display()));
            let part = part_path(dest);
            if !part.is_file()
                || part.metadata().map(|meta| meta.len()).unwrap_or(0) < dest.metadata()?.len()
            {
                fs::rename(dest, &part)
                    .with_context(|| format!("cannot move {} aside", dest.display()))?;
            }
        }
    }

    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let part = part_path(dest);
    let mut offset = part.metadata().map(|meta| meta.len()).unwrap_or(0);
    if let Some(size) = expected_size
        && offset > size
    {
        fs::remove_file(&part).ok();
        offset = 0;
    }

    crate::ui::debug(format!(
        "GET {url}{}",
        if offset > 0 {
            format!(" (resuming at {})", crate::ui::human_bytes(offset))
        } else {
            String::new()
        }
    ));

    let mut request = client.get(url);
    if offset > 0 {
        request = request.header(RANGE, format!("bytes={offset}-"));
    }
    let mut response = request
        .send()
        .with_context(|| format!("cannot request {url}"))?;

    let mut append = offset > 0;
    match response.status() {
        StatusCode::PARTIAL_CONTENT => {}
        StatusCode::RANGE_NOT_SATISFIABLE if expected_size == Some(offset) => append = true,
        status if status.is_success() => {
            // No range support (or nothing to resume): start over.
            append = false;
            offset = 0;
        }
        status => {
            bail!("{url} returned HTTP {status}");
        }
    }

    let total = response
        .content_length()
        .map(|length| length + offset)
        .or(expected_size);
    let bar = if show_progress {
        Some(total.map_or_else(
            || crate::ui::spinner("download"),
            |total| crate::ui::bytes_bar(total, "download"),
        ))
    } else {
        None
    };
    if let Some(bar) = &bar {
        if let Some(size) = expected_size {
            bar.set_length(size.max(offset + response.content_length().unwrap_or(0)));
        }
        if offset > 0 {
            bar.set_position(offset);
        }
    }

    let mut file = if append && offset > 0 {
        let mut file = OpenOptions::new()
            .append(true)
            .open(&part)
            .with_context(|| format!("cannot reopen {}", part.display()))?;
        file.seek(SeekFrom::End(0))?;
        file
    } else {
        File::create(&part).with_context(|| format!("cannot create {}", part.display()))?
    };

    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = response
            .read(&mut buffer)
            .context("cannot read the download stream")?;
        if read == 0 {
            break;
        }
        file.write_all(&buffer[..read])?;
        if let Some(bar) = &bar {
            bar.inc(read as u64);
        }
    }
    file.flush()?;
    drop(file);

    let written = part.metadata().map(|meta| meta.len()).unwrap_or(0);
    if let Some(bar) = &bar {
        bar.finish_and_clear();
    }

    if let Some(size) = expected_size
        && written != size
    {
        bail!("{url}: expected {size} bytes, downloaded {written}; rerun to resume");
    }

    if let Some(expected) = expected_sha1 {
        let spinner = show_progress.then(|| crate::ui::spinner("verifying SHA-1"));
        let actual = sha1_file(&part)?;
        if let Some(spinner) = spinner {
            spinner.finish_and_clear();
        }
        if !actual.eq_ignore_ascii_case(expected) {
            fs::remove_file(&part).ok();
            bail!("SHA-1 mismatch for {url}: expected {expected}, got {actual}");
        }
    }

    if dest.exists() {
        fs::remove_file(dest).ok();
    }
    fs::rename(&part, dest)
        .with_context(|| format!("cannot move {} to {}", part.display(), dest.display()))?;
    Ok(dest.to_path_buf())
}

/// The partial-download sibling of `dest`.
pub fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_owned();
    name.push(".part");
    PathBuf::from(name)
}

/// SHA-1 of a file, streamed.
pub fn sha1_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let mut digest = Sha1::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    let mut hex = String::with_capacity(40);
    for byte in digest.finalize() {
        use std::fmt::Write;
        write!(hex, "{byte:02x}")?;
    }
    Ok(hex)
}

/// Whether a string is an HTTP(S) URL rather than a local path.
pub fn is_url(value: &str) -> bool {
    value.starts_with("http://") || value.starts_with("https://")
}
