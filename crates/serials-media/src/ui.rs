//! Small console helpers so every subcommand prints the same way.

use std::sync::atomic::{AtomicBool, Ordering};

use indicatif::{ProgressBar, ProgressStyle};

static VERBOSE: AtomicBool = AtomicBool::new(false);
static JSON: AtomicBool = AtomicBool::new(false);

pub fn set_json(value: bool) {
    JSON.store(value, Ordering::Relaxed);
}

pub fn set_verbose(value: bool) {
    VERBOSE.store(value, Ordering::Relaxed);
}

pub fn verbose() -> bool {
    VERBOSE.load(Ordering::Relaxed)
}

pub fn step(message: impl AsRef<str>) {
    if JSON.load(Ordering::Relaxed) {
        eprintln!("{}", message.as_ref());
    } else {
        println!("\x1b[1m==>\x1b[0m {}", message.as_ref());
    }
}

pub fn info(message: impl AsRef<str>) {
    if JSON.load(Ordering::Relaxed) {
        eprintln!("{}", message.as_ref());
    } else {
        println!("    {}", message.as_ref());
    }
}

pub fn debug(message: impl AsRef<str>) {
    if verbose() {
        println!("    \x1b[2m{}\x1b[0m", message.as_ref());
    }
}

pub fn warn(message: impl AsRef<str>) {
    eprintln!("\x1b[33mwarning:\x1b[0m {}", message.as_ref());
}

pub fn error(message: impl AsRef<str>) {
    eprintln!("\x1b[31merror:\x1b[0m {}", message.as_ref());
}

/// `1.5 GiB`, `512 KiB`, ... for tables.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// A byte-counting progress bar for a known length.
pub fn bytes_bar(length: u64, message: &str) -> ProgressBar {
    let bar = ProgressBar::new(length);
    let style = ProgressStyle::with_template(
        "{msg:>12} {bar:32.cyan/blue} {bytes:>12}/{total_bytes:>12} {bytes_per_sec:>12} eta {eta}",
    )
    .unwrap_or_else(|_| ProgressStyle::default_bar());
    bar.set_style(style.progress_chars("=> "));
    bar.set_message(message.to_string());
    bar
}

/// A spinner for phases without a reliable byte count.
pub fn spinner(message: &str) -> ProgressBar {
    let bar = ProgressBar::new_spinner();
    let style = ProgressStyle::with_template("{spinner:.cyan} {msg} {elapsed:.dim}")
        .unwrap_or_else(|_| ProgressStyle::default_spinner());
    bar.set_style(style);
    bar.set_message(message.to_string());
    bar.enable_steady_tick(std::time::Duration::from_millis(120));
    bar
}
