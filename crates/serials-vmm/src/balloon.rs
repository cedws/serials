//! Host control of the memory balloon (see devices::virtio_balloon): the
//! environment switches, the command FIFO, the status file and, in automatic
//! mode, a controller that follows macOS memory pressure.
//!
//! - `SERIALS_BALLOON=1` adds the device with a manual target;
//!   `SERIALS_BALLOON=auto` lets the host's memory pressure steer it.
//! - `SERIALS_BALLOON_MB=N` is the initial target.
//! - `SERIALS_BALLOON_MAX_MB=N` caps automatic inflation.
//! - `SERIALS_BALLOON_CONTROL=PATH` is a FIFO that takes `target MiB`,
//!   `auto`, `manual` and `stats` lines.
//! - `SERIALS_BALLOON_STATUS=PATH` is rewritten about once a second.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::devices::virtio_balloon::Shared;

const PAGES_PER_MIB: u64 = 256;
const MIB: u64 = 1 << 20;
/// How often automatic mode looks at the host, at most.
const ACT_EVERY: Duration = Duration::from_secs(5);
/// How long the host must be calm before automatic mode gives memory back.
const RELAX_AFTER: Duration = Duration::from_secs(30);
const STEP_MIB: u64 = 512;
/// What automatic mode leaves the guest as available memory.
const RESERVE_MIB: u64 = 1024;
const STATUS_EVERY: Duration = Duration::from_secs(1);

/// What `SERIALS_BALLOON` and its companions ask for.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Config {
    pub auto: bool,
    pub initial_mib: Option<u64>,
    pub max_mib: Option<u64>,
    pub control: Option<PathBuf>,
    pub status: Option<PathBuf>,
}

impl Config {
    /// `None` leaves the guest without a balloon.
    pub fn from_env() -> Option<Self> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let mode = get("SERIALS_BALLOON")?;
        let auto = match mode.as_str() {
            "" | "0" | "off" => return None,
            "auto" => true,
            _ => false,
        };
        let number = |name| get(name).and_then(|v| v.parse().ok());
        Some(Self {
            auto,
            initial_mib: number("SERIALS_BALLOON_MB"),
            max_mib: number("SERIALS_BALLOON_MAX_MB"),
            control: get("SERIALS_BALLOON_CONTROL").map(PathBuf::from),
            status: get("SERIALS_BALLOON_STATUS").map(PathBuf::from),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Target(u64),
    Auto(bool),
    Stats,
}

pub fn parse_command(line: &str) -> Option<Command> {
    let mut words = line.split_whitespace();
    let command = match (words.next()?, words.next()) {
        ("target", Some(mib)) => Command::Target(mib.parse().ok()?),
        ("auto", None) => Command::Auto(true),
        ("manual", None) => Command::Auto(false),
        ("stats", None) => Command::Stats,
        _ => return None,
    };
    words.next().is_none().then_some(command)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pressure {
    Normal,
    Warn,
    Critical,
}

impl Pressure {
    /// The host's memory pressure level, as the kernel reports it.
    pub fn read() -> Self {
        let mut level: libc::c_int = 0;
        let mut length = std::mem::size_of_val(&level);
        // SAFETY: the name is NUL-terminated and the buffer is the c_int the
        // sysctl documents.
        let status = unsafe {
            libc::sysctlbyname(
                c"kern.memorystatus_vm_pressure_level".as_ptr(),
                (&mut level as *mut libc::c_int).cast(),
                &mut length,
                std::ptr::null_mut(),
                0,
            )
        };
        if status != 0 {
            return Self::Normal;
        }
        Self::from_level(level)
    }

    fn from_level(level: libc::c_int) -> Self {
        match level {
            4.. => Self::Critical,
            2 | 3 => Self::Warn,
            _ => Self::Normal,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Warn => "warn",
            Self::Critical => "critical",
        }
    }
}

/// How automatic mode moves the target.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    pub step_pages: u64,
    pub max_pages: u64,
    pub reserve_pages: u64,
    pub relax_after: Duration,
}

/// The next target, in pages, given the host's pressure and how long it has
/// been normal, the pages the guest has handed over, and the guest's
/// available memory if it has reported it.
///
/// Pressure grows the balloon a step (two when critical); calm shrinks it a
/// step once `relax_after` has passed. Growth stops at `max_pages` and at
/// what would leave the guest less than `reserve_pages` available.
pub fn next_target(
    policy: &Policy,
    current: u64,
    inflated: u64,
    pressure: Pressure,
    calm_for: Duration,
    guest_available: Option<u64>,
) -> u64 {
    let grown = match pressure {
        Pressure::Normal if calm_for >= policy.relax_after => {
            return current.saturating_sub(policy.step_pages);
        }
        Pressure::Normal => return current,
        Pressure::Warn => current.saturating_add(policy.step_pages),
        Pressure::Critical => current.saturating_add(policy.step_pages.saturating_mul(2)),
    };
    let mut cap = policy.max_pages;
    if let Some(available) = guest_available {
        cap = cap.min(inflated.saturating_add(available.saturating_sub(policy.reserve_pages)));
    }
    grown.min(cap.max(current))
}

/// The status file's contents.
pub fn status_text(shared: &Shared, auto: bool, pressure: Pressure, now_unix: u64) -> String {
    let mib = |pages: u64| pages / PAGES_PER_MIB;
    let mut text = format!(
        "ram_mib {}\nmode {}\ndriver {}\ntarget_mib {}\ninflated_mib {}\n\
         released_mib {}\ndriver_actual_mib {}\nhost_pressure {}\n",
        mib(shared.ram_pages()),
        if auto { "auto" } else { "manual" },
        if shared.driver_ready() {
            "ready"
        } else {
            "absent"
        },
        mib(shared.target_pages()),
        mib(shared.inflated_pages()),
        shared.released_bytes() / MIB,
        mib(shared.driver_actual_pages()),
        pressure.name(),
    );
    let guest = shared.guest_stats();
    for (name, value) in [
        ("guest_free_mib", guest.free),
        ("guest_available_mib", guest.available),
        ("guest_total_mib", guest.total),
    ] {
        if let Some(bytes) = value {
            text.push_str(&format!("{name} {}\n", bytes / MIB));
        }
    }
    text.push_str(&format!(
        "guest_reports {}\nupdated {now_unix}\n",
        guest.reports
    ));
    text
}

fn write_status(path: &Path, text: &str) {
    // A launcher outside the sandbox passes the status file as an inherited
    // descriptor (`/dev/fd/N`): it cannot be replaced by renaming over it.
    if path.starts_with("/dev/fd") {
        let _ = std::fs::write(path, text);
        return;
    }
    let temporary = path.with_extension("tmp");
    if std::fs::write(&temporary, text).is_ok() {
        let _ = std::fs::rename(&temporary, path);
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Starts the control threads. `wake` makes vCPU 0 poll the device, which is
/// when a changed target reaches the guest.
pub fn spawn(shared: Arc<Shared>, config: Config, wake: Arc<dyn Fn() + Send + Sync>) {
    let auto = Arc::new(AtomicBool::new(config.auto));
    if let Some(mib) = config.initial_mib {
        let set = shared.set_target_mib(mib);
        eprintln!("[balloon] initial target {} MiB", set / PAGES_PER_MIB);
        wake();
    }
    if let Some(path) = config.control {
        let (shared, auto, wake) = (Arc::clone(&shared), Arc::clone(&auto), Arc::clone(&wake));
        spawn_commands(path, shared, auto, wake);
    }
    let policy = Policy {
        step_pages: STEP_MIB * PAGES_PER_MIB,
        max_pages: config
            .max_mib
            .map_or(shared.max_target_pages(), |mib| mib * PAGES_PER_MIB)
            .min(shared.max_target_pages()),
        reserve_pages: RESERVE_MIB * PAGES_PER_MIB,
        relax_after: RELAX_AFTER,
    };
    let status = config.status;
    std::thread::spawn(move || {
        let mut calm_since = Instant::now();
        let mut last_action = Instant::now();
        let mut last_stats = Instant::now();
        loop {
            std::thread::sleep(STATUS_EVERY);
            let pressure = Pressure::read();
            if pressure != Pressure::Normal {
                calm_since = Instant::now();
            }
            let driver = shared.driver_ready();
            if auto.load(Ordering::Acquire) && driver && last_action.elapsed() >= ACT_EVERY {
                last_action = Instant::now();
                let available = shared
                    .guest_stats()
                    .available
                    .map(|bytes| bytes / MIB * PAGES_PER_MIB);
                let current = shared.target_pages();
                let next = next_target(
                    &policy,
                    current,
                    shared.inflated_pages(),
                    pressure,
                    calm_since.elapsed(),
                    available,
                );
                if next != current {
                    let next = shared.set_target_pages(next);
                    eprintln!(
                        "[balloon] host pressure {}: target {} -> {} MiB",
                        pressure.name(),
                        current / PAGES_PER_MIB,
                        next / PAGES_PER_MIB
                    );
                    wake();
                }
            }
            if driver && last_stats.elapsed() >= ACT_EVERY {
                last_stats = Instant::now();
                shared.request_stats();
                wake();
            }
            if let Some(path) = &status {
                let text = status_text(&shared, auto.load(Ordering::Acquire), pressure, unix_now());
                write_status(path, &text);
            }
        }
    });
}

fn spawn_commands(
    path: PathBuf,
    shared: Arc<Shared>,
    auto: Arc<AtomicBool>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let _ = std::process::Command::new("mkfifo").arg(&path).status();
    std::thread::spawn(move || {
        loop {
            let Ok(file) = std::fs::File::open(&path) else {
                return;
            };
            for line in std::io::BufReader::new(file)
                .lines()
                .map_while(|line| line.ok())
            {
                let Some(command) = parse_command(&line) else {
                    eprintln!("[balloon] ignoring command {line:?}");
                    continue;
                };
                match command {
                    Command::Target(mib) => {
                        // An explicit target takes the balloon out of
                        // automatic mode, or the next tick would undo it.
                        auto.store(false, Ordering::Release);
                        let set = shared.set_target_mib(mib);
                        eprintln!("[balloon] target {} MiB (asked {mib})", set / PAGES_PER_MIB);
                    }
                    Command::Auto(on) => {
                        auto.store(on, Ordering::Release);
                        eprintln!("[balloon] {} mode", if on { "auto" } else { "manual" });
                    }
                    Command::Stats => shared.request_stats(),
                }
                wake();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_parse() {
        assert_eq!(parse_command("target 2048"), Some(Command::Target(2048)));
        assert_eq!(parse_command("  auto \n"), Some(Command::Auto(true)));
        assert_eq!(parse_command("manual"), Some(Command::Auto(false)));
        assert_eq!(parse_command("stats"), Some(Command::Stats));
        for bad in [
            "",
            "target",
            "target x",
            "target 1 2",
            "auto 1",
            "inflate 5",
        ] {
            assert_eq!(parse_command(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn environment_selects_the_mode() {
        let env = |pairs: &'static [(&str, &str)]| {
            Config::from_lookup(move |name| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| (*v).to_owned())
            })
        };
        assert_eq!(env(&[]), None);
        assert_eq!(env(&[("SERIALS_BALLOON", "0")]), None);
        assert_eq!(
            env(&[("SERIALS_BALLOON", "1"), ("SERIALS_BALLOON_MB", "512")]),
            Some(Config {
                initial_mib: Some(512),
                ..Config::default()
            })
        );
        let auto = env(&[
            ("SERIALS_BALLOON", "auto"),
            ("SERIALS_BALLOON_MAX_MB", "3000"),
            ("SERIALS_BALLOON_STATUS", "/tmp/b.status"),
        ])
        .unwrap();
        assert!(auto.auto);
        assert_eq!(auto.max_mib, Some(3000));
        assert_eq!(auto.status, Some(PathBuf::from("/tmp/b.status")));
    }

    #[test]
    fn pressure_levels_follow_the_kernel_values() {
        assert_eq!(Pressure::from_level(1), Pressure::Normal);
        assert_eq!(Pressure::from_level(2), Pressure::Warn);
        assert_eq!(Pressure::from_level(4), Pressure::Critical);
        // The sysctl is readable on this host.
        let _ = Pressure::read();
    }

    const POLICY: Policy = Policy {
        step_pages: 100,
        max_pages: 450,
        reserve_pages: 1000,
        relax_after: Duration::from_secs(30),
    };
    const SHORT: Duration = Duration::from_secs(5);
    const LONG: Duration = Duration::from_secs(60);

    #[test]
    fn pressure_inflates_by_steps_up_to_the_cap() {
        let next = |current, pressure| {
            next_target(&POLICY, current, current, pressure, SHORT, Some(1_000_000))
        };
        assert_eq!(next(0, Pressure::Warn), 100);
        assert_eq!(next(100, Pressure::Critical), 300);
        assert_eq!(next(300, Pressure::Critical), 450, "capped");
        assert_eq!(next(450, Pressure::Warn), 450);
    }

    #[test]
    fn calm_deflates_only_after_the_relax_period() {
        let next = |calm| next_target(&POLICY, 250, 250, Pressure::Normal, calm, None);
        assert_eq!(next(SHORT), 250);
        assert_eq!(next(LONG), 150);
        assert_eq!(
            next_target(&POLICY, 50, 50, Pressure::Normal, LONG, None),
            0
        );
    }

    #[test]
    fn growth_leaves_the_guest_its_reserve() {
        // 1100 pages available with 100 ballooned: 100 more leaves exactly
        // the 1000-page reserve, so one step is fine.
        assert_eq!(
            next_target(&POLICY, 100, 100, Pressure::Warn, SHORT, Some(1100)),
            200
        );
        // Then the guest reports 1000 available: no further step.
        assert_eq!(
            next_target(&POLICY, 200, 200, Pressure::Warn, SHORT, Some(1000)),
            200
        );
        // A guest already below its reserve is never pushed further, and the
        // balloon does not shrink just because of that.
        assert_eq!(
            next_target(&POLICY, 300, 300, Pressure::Critical, SHORT, Some(500)),
            300
        );
        // Unknown guest memory: pressure alone decides.
        assert_eq!(next_target(&POLICY, 0, 0, Pressure::Warn, SHORT, None), 100);
    }

    #[test]
    fn status_reports_the_device_state() {
        let shared = Shared::new(8192 * MIB, 16384);
        shared.set_target_mib(2048);
        let text = status_text(&shared, true, Pressure::Warn, 99);
        for line in [
            "ram_mib 8192",
            "mode auto",
            "driver absent",
            "target_mib 2048",
            "inflated_mib 0",
            "released_mib 0",
            "host_pressure warn",
            "guest_reports 0",
            "updated 99",
        ] {
            assert!(
                text.lines().any(|l| l == line),
                "missing {line:?} in\n{text}"
            );
        }
        assert!(!text.contains("guest_free_mib"), "no statistics yet");
    }
}
