//! Command line interface.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use sha1::{Digest, Sha1};

use crate::catalog::{self, Catalog, EsdMedia, Filter};
use crate::download;
use crate::{esd, iso_builder, paths, ui};

#[derive(Parser)]
#[command(
    name = "iso",
    version,
    about = "Download Windows media (MCT ESD) and master a bootable ISO",
    long_about = "Fetches the Microsoft Media Creation Tool catalog, downloads the retail ESD for \
                  the selected language/architecture, rebuilds sources/boot.wim and \
                  sources/install.wim, and masters a UDF ISO with a UEFI El Torito boot entry. \
                  WIM conversion uses wimlib-imagex."
)]
pub struct Cli {
    /// Print extra detail while working.
    #[arg(long, global = true)]
    pub verbose: bool,

    /// Where catalogs, ESDs and intermediate images are cached.
    #[arg(long, global = true, env = "ISO_CACHE_DIR", value_name = "DIR")]
    pub cache_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List the MCT releases that are currently served.
    Releases {
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
    /// List the ESDs published in an MCT catalog.
    Catalog {
        #[command(flatten)]
        catalog: CatalogArgs,
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the images inside an ESD or WIM file.
    Inspect {
        /// ESD or WIM file.
        file: PathBuf,
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
    /// Download a retail ESD and master a bootable ISO from it.
    Build(BuildArgs),
}

#[derive(Args, Clone)]
pub struct CatalogArgs {
    /// Windows version whose MCT catalog to read.
    #[arg(long, default_value_t = 11, value_parser = parse_windows_version)]
    pub windows: u32,

    /// Release build to use, as listed by `iso releases` (e.g. 26100.4349).
    #[arg(long, value_name = "BUILD")]
    pub release: Option<String>,

    /// Use this products.cab, or a products.xml, instead of the MCT link.
    #[arg(long, value_name = "PATH|URL")]
    pub cab: Option<String>,

    /// Re-download the catalog even when it is cached.
    #[arg(long)]
    pub refresh: bool,

    /// Filter by architecture (x64, arm64, x86).
    #[arg(long, value_name = "ARCH")]
    pub arch: Option<String>,

    /// Filter by language code (e.g. en-us, de-de).
    #[arg(long, value_name = "LANG")]
    pub lang: Option<String>,

    /// Filter by edition (internal or display name, e.g. Professional).
    #[arg(long, value_name = "EDITION")]
    pub edition: Option<String>,

    /// Filter by ESD media token in the file name (e.g. CLIENTCONSUMER).
    #[arg(long, value_name = "TOKEN")]
    pub media: Option<String>,
}

impl CatalogArgs {
    fn filter(&self) -> Filter {
        Filter {
            arch: self.arch.clone(),
            lang: self.lang.clone(),
            edition: self.edition.clone(),
            media: self.media.clone(),
        }
    }
}

#[derive(Args)]
struct BuildArgs {
    #[command(flatten)]
    catalog: CatalogArgs,

    /// Use an already downloaded ESD instead of consulting the catalog.
    #[arg(long, value_name = "FILE")]
    esd: Option<PathBuf>,

    /// Output ISO path (default: `<esd name>.iso` in the current directory).
    #[arg(long, value_name = "FILE")]
    out: Option<PathBuf>,

    /// Directory for extracted media and intermediate WIMs.
    #[arg(long, value_name = "DIR")]
    work: Option<PathBuf>,

    /// Keep the work directory after a successful build.
    #[arg(long)]
    keep_work: bool,

    /// Stop after downloading the ESD.
    #[arg(long)]
    download_only: bool,

    /// Also add a legacy BIOS El Torito entry (x64 media only).
    #[arg(long)]
    bios: bool,

    /// Do not add the UEFI El Torito entry (diagnostics only).
    #[arg(long)]
    no_uefi: bool,

    /// ISO volume label.
    #[arg(long, default_value = "WINDOWS")]
    label: String,

    /// Add a Joliet tree (Windows reads the UDF tree).
    #[arg(long)]
    joliet: bool,

    /// Compress sources/install.wim with LZMS (smaller ISO, about 1 GB more RAM).
    #[arg(long)]
    install_lzms: bool,

    #[arg(long)]
    install_store: bool,

    /// Keep plain ISO 9660 names instead of ISO 9660:1999.
    #[arg(long)]
    no_iso1999: bool,

    /// Re-extract and rebuild even when cached results exist.
    #[arg(long)]
    force: bool,
}

pub fn run(cli: Cli) -> Result<()> {
    ui::set_verbose(cli.verbose);
    ui::set_json(matches!(
        &cli.command,
        Command::Releases { json: true }
            | Command::Catalog { json: true, .. }
            | Command::Inspect { json: true, .. }
    ));
    let cache = cli.cache_dir.clone().unwrap_or_else(paths::cache_dir);
    match cli.command {
        Command::Releases { json } => run_releases(json),
        Command::Catalog { catalog, json } => {
            let client = download::client()?;
            let parsed = load_catalog(&client, &catalog, &cache)?;
            let selected = catalog.filter().apply(&parsed);
            if json {
                print_catalog_json(catalog.windows, &selected)
            } else {
                print_catalog(catalog.windows, &selected);
                Ok(())
            }
        }
        Command::Inspect { file, json } => run_inspect(&file, json),
        Command::Build(args) => run_build(cache, args),
    }
}

fn run_releases(json: bool) -> Result<()> {
    let client = download::client()?;
    ui::step("Fetching the MCT release index");
    let text = download::fetch_text(&client, catalog::RELEASE_INDEX_URL)?;
    let versions = catalog::parse_release_index(&text)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&versions)?);
        return Ok(());
    }
    for version in &versions {
        println!();
        println!("Windows {}", version.windows);
        if let Some(url) = &version.latest_cab_url {
            ui::info(format!("latest catalog: {url}"));
        }
        println!("  {:<14} {:<10} CATALOG", "BUILD", "DATE");
        for release in &version.releases {
            println!(
                "  {:<14} {:<10} {}",
                release.build,
                release.date.as_deref().unwrap_or("-"),
                release.cab_url.as_deref().unwrap_or("-")
            );
        }
    }
    println!();
    ui::info("pick one with: iso catalog --windows 11 --release <BUILD>");
    Ok(())
}

fn print_catalog(windows: u32, media: &[&EsdMedia]) {
    if media.is_empty() {
        ui::warn("no ESD matches that filter");
        return;
    }
    println!();
    println!("Windows {windows} - {} ESD(s)", media.len());
    println!(
        "  {:<6} {:<8} {:<12} {:<10} EDITIONS",
        "ARCH", "LANG", "BUILD", "SIZE"
    );
    for esd in media {
        let editions = esd.edition_labels();
        let editions = if editions.chars().count() > 72 {
            format!("{}...", editions.chars().take(69).collect::<String>())
        } else {
            editions
        };
        println!(
            "  {:<6} {:<8} {:<12} {:<10} {}",
            esd.architecture,
            esd.language_code,
            build_of(esd),
            paths::human_size(esd.size),
            editions
        );
        ui::debug(format!("      {}", esd.file_name));
    }
    println!();
    ui::info("build with: iso build --windows <N> --arch <ARCH> --lang <LANG> [--edition <NAME>]");
}

fn print_catalog_json(windows: u32, media: &[&EsdMedia]) -> Result<()> {
    #[derive(Serialize)]
    struct Output<'a> {
        windows: u32,
        count: usize,
        media: Vec<&'a EsdMedia>,
    }
    let output = Output {
        windows,
        count: media.len(),
        media: media.to_vec(),
    };
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

fn run_inspect(file: &Path, json: bool) -> Result<()> {
    let info = esd::inspect(file)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&info)?);
        return Ok(());
    }
    ui::step(format!("{}", file.display()));
    ui::info(format!(
        "{} images, {} compression, boot image {}",
        info.image_count, info.compression, info.boot_index
    ));
    println!();
    println!("  {:>5}  {:<42} DESCRIPTION", "IMAGE", "NAME");
    for image in &info.images {
        println!(
            "  {:>5}  {:<42} {}",
            image.index,
            image.name.as_deref().unwrap_or("-"),
            image.description.as_deref().unwrap_or("")
        );
    }
    if info.image_count >= 4 {
        println!();
        ui::info("retail layout: 1 = setup media, 2 = WinPE, 3 = Setup, 4+ = editions");
    }
    Ok(())
}

fn run_build(cache: PathBuf, args: BuildArgs) -> Result<()> {
    let cache = cache.as_path();
    fs::create_dir_all(cache)
        .with_context(|| format!("cannot create the cache directory {}", cache.display()))?;
    let client = download::client()?;

    let (esd_path, selected) = match &args.esd {
        Some(path) => {
            if !path.is_file() {
                bail!("{} does not exist", path.display());
            }
            (path.clone(), None)
        }
        None => {
            let catalog = load_catalog(&client, &args.catalog, cache)?;
            let media = catalog::select(&catalog, &args.catalog.filter())?.clone();
            ui::step("Selected ESD");
            ui::info(format!("file:    {}", media.file_name));
            ui::info(format!(
                "lang:    {} ({})",
                media.language, media.language_code
            ));
            ui::info(format!("arch:    {}", media.architecture));
            ui::info(format!(
                "size:    {} (SHA-1 {})",
                paths::human_size(media.size),
                media.sha1
            ));
            ui::info(format!("editions: {}", media.edition_labels()));
            let dest = cache.join("esd").join(&media.file_name);
            ui::step("Downloading the ESD");
            download::download(
                &client,
                &media.url,
                &dest,
                Some(&media.sha1),
                Some(media.size),
                true,
            )?;
            (dest, Some(media))
        }
    };

    ui::step("Inspecting the ESD");
    let info = esd::inspect(&esd_path)?;
    ui::info(format!(
        "{} images, {} compression",
        info.image_count, info.compression
    ));
    if info.image_count < 4 {
        bail!(
            "{} is not a retail MCT ESD ({} images); it cannot be turned into installation media",
            esd_path.display(),
            info.image_count
        );
    }
    if args.download_only {
        ui::step("Download complete");
        return Ok(());
    }

    let work = args.work.clone().unwrap_or_else(|| {
        cache
            .join("work")
            .join(paths::sanitize(&paths::stem(&esd_path)))
    });
    let media_dir = work.join("media");
    let marker = work.join(".converted");
    let stamp = esd_stamp(&esd_path)?;
    let reusable = !args.force
        && marker.is_file()
        && fs::read_to_string(&marker).is_ok_and(|value| value.trim() == stamp)
        && media_dir.is_dir();

    if reusable {
        ui::step("Reusing the converted media");
        ui::info(format!("{}", media_dir.display()));
    } else {
        if media_dir.exists() {
            fs::remove_dir_all(&media_dir)
                .with_context(|| format!("cannot clear {}", media_dir.display()))?;
        }
        fs::create_dir_all(&work)?;
        ui::step("Converting the ESD to installation media");
        let convert_options = esd::ConvertOptions {
            install_compression: if args.install_store {
                esd::InstallCompression::Store
            } else if args.install_lzms {
                esd::InstallCompression::Lzms
            } else {
                esd::InstallCompression::Lzx
            },
            resume: true,
        };
        esd::convert(&esd_path, &media_dir, &convert_options)?;
        fs::write(&marker, format!("{stamp}\n"))?;
    }

    let out = args.out.clone().unwrap_or_else(|| {
        let mut name = paths::stem(&esd_path);
        name.push_str(".iso");
        PathBuf::from(name)
    });
    let options = iso_builder::BuildOptions {
        volume_label: args.label.clone(),
        uefi: !args.no_uefi,
        bios: args.bios,
        iso1999: !args.no_iso1999,
        joliet: args.joliet,
    };
    let report = iso_builder::build(&media_dir, &out, &options)?;

    if !args.keep_work {
        ui::debug(format!("removing {}", work.display()));
        fs::remove_dir_all(&work).ok();
    }

    println!();
    ui::step("Done");
    ui::info(format!(
        "{} ({}, {} files)",
        report.path.display(),
        paths::human_size(report.bytes),
        report.files
    ));
    if let Some(media) = &selected {
        ui::info(format!("source ESD SHA-1 verified: {}", media.sha1));
    }
    if options.uefi {
        ui::info("boot entry: UEFI El Torito -> efi/microsoft/boot/efisys.bin");
    }
    if options.bios {
        ui::info("boot entry: BIOS El Torito -> boot/etfsboot.com");
    }
    Ok(())
}

/// Resolve and parse a catalog, downloading the CAB when needed.
fn load_catalog(
    client: &reqwest::blocking::Client,
    args: &CatalogArgs,
    cache: &Path,
) -> Result<Catalog> {
    if let Some(value) = &args.cab
        && !download::is_url(value)
    {
        let path = PathBuf::from(value);
        return catalog_from_path(&path);
    }

    let url = match &args.cab {
        Some(value) => value.clone(),
        None => match &args.release {
            Some(build) => release_cab_url(client, args.windows, build)?,
            None => default_catalog_url(args.windows).to_string(),
        },
    };

    let dest = cache.join("catalog").join(cache_name(&url));
    if args.refresh && dest.is_file() {
        fs::remove_file(&dest).ok();
    }
    if !dest.is_file() {
        ui::step("Fetching the MCT catalog");
        ui::debug(&url);
        download::download(client, &url, &dest, None, None, true)?;
    }
    match catalog_from_path(&dest) {
        Ok(catalog) => Ok(catalog),
        Err(error) if !args.refresh => {
            // A truncated cache entry: fetch the catalog once more.
            ui::warn(format!(
                "cached catalog is unusable ({error}); downloading it again"
            ));
            fs::remove_file(&dest).ok();
            download::download(client, &url, &dest, None, None, true)?;
            catalog_from_path(&dest)
        }
        Err(error) => Err(error),
    }
}

fn catalog_from_path(path: &Path) -> Result<Catalog> {
    let xml = if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("xml"))
    {
        fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?
    } else {
        catalog::products_xml_from_cab(path)?
    };
    Catalog::parse(&xml)
}

fn release_cab_url(
    client: &reqwest::blocking::Client,
    windows: u32,
    build: &str,
) -> Result<String> {
    ui::step("Resolving the release catalog");
    let text = download::fetch_text(client, catalog::RELEASE_INDEX_URL)?;
    let versions = catalog::parse_release_index(&text)?;
    let version = versions
        .into_iter()
        .find(|version| version.windows == windows)
        .with_context(|| format!("the release index has no Windows {windows} entries"))?;
    version
        .releases
        .into_iter()
        .find(|release| release.build == build)
        .and_then(|release| release.cab_url)
        .with_context(|| {
            format!("the release index has no Windows {windows} build {build} with a catalog")
        })
}

fn default_catalog_url(windows: u32) -> &'static str {
    match windows {
        10 => catalog::WIN10_CATALOG_URL,
        _ => catalog::WIN11_CATALOG_URL,
    }
}

fn cache_name(url: &str) -> String {
    let tail = url
        .rsplit('/')
        .next()
        .unwrap_or("catalog")
        .split('?')
        .next()
        .unwrap_or("catalog");
    let tail = paths::sanitize(tail);
    let hash = Sha1::digest(url.as_bytes());
    format!(
        "{tail}-{:02x}{:02x}{:02x}{:02x}.cab",
        hash[0], hash[1], hash[2], hash[3]
    )
}

/// A cheap fingerprint of the ESD used to decide whether conversion can be reused.
fn esd_stamp(path: &Path) -> Result<String> {
    let metadata = fs::metadata(path)?;
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or_default();
    Ok(format!(
        "{}:{}:{modified}",
        paths::stem(path),
        metadata.len()
    ))
}

/// `26100.4349` from `26100.4349.250607-1500....esd`.
fn build_of(media: &EsdMedia) -> String {
    media
        .file_name
        .split('.')
        .take(2)
        .collect::<Vec<_>>()
        .join(".")
}

fn parse_windows_version(value: &str) -> Result<u32, String> {
    match value.parse::<u32>() {
        Ok(version @ (10 | 11)) => Ok(version),
        _ => Err("supported Windows versions are 10 and 11".to_string()),
    }
}
