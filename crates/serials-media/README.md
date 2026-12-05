# iso — a pure-Rust Windows ISO fetcher

`iso` downloads retail Windows media from Microsoft's Media Creation Tool (MCT)
catalog and masters a bootable ISO — without shelling out to `wimlib`,
`DISM`, `oscdimg`, `mkisofs`, `cabextract` or `aria2c`. Everything runs
in-process:

| stage | implementation |
|-------|----------------|
| catalog CAB | [`cab`](https://crates.io/crates/cab) (MIT) |
| `products.xml` | [`quick-xml`](https://crates.io/crates/quick-xml) |
| HTTP + resume + SHA-1 | [`reqwest`](https://crates.io/crates/reqwest) + [`sha1`](https://crates.io/crates/sha1) |
| WIM/ESD read, extract, export | [`wim`](https://crates.io/crates/wim) / `wim-format` (LGPL-2.1-or-later) |
| ISO 9660 + UDF bridge, El Torito | [`hadris-udf`](https://crates.io/crates/hadris-udf) / `hadris-iso` (MIT) |

## What it does

```
MCT products.cab ──► catalog (arch / language / editions)
                         │
                         ▼
             ESD download (resume + SHA-1)
                         │
                         ▼
   image 1 ──► ISO tree      images 2+3 ──► sources/boot.wim (LZX)
                             images 4+   ──► sources/install.wim (LZX, or LZMS)
                         │
                         ▼
    UDF + ISO 9660 bridge image, UEFI El Torito entry (efisys.bin)
```

This is the same conversion the macOS-only CrystalFetch app performs with
`wimlib-imagex`, `aria2c` and `hdiutil makehybrid`, reimplemented in Rust.

## Quick start

```sh
# list what Microsoft currently publishes for the MCT release index
iso releases

# list Windows 11 ARM64 English ESDs
iso catalog --windows 11 --arch arm64 --lang en-us

# download + convert + master (needs ~15 GB free in the cache/work dirs)
iso build --windows 11 --arch arm64 --lang en-us --media consumer \
          --out win11-arm64.iso

# x64 with a legacy BIOS entry as well
iso build --windows 11 --arch x64 --lang en-us --media consumer --bios \
          --out win11-x64.iso
```

Choose an exact catalog vintage with `--release`:

```sh
iso catalog --windows 11 --release 26100.4349 --arch x64 --lang de-de
```

An ESD you already have can bypass the catalog and the download:

```sh
iso inspect /path/to/install.esd
iso build --esd /path/to/install.esd --out win11.iso --keep-work
```

`iso inspect` shows the retail image layout (1 = setup media, 2 = WinPE,
3 = Windows Setup, 4+ = editions) and the compression codec.

### Options

```
iso build --help
  --windows <10|11>       catalog to read (default 11)
  --release <BUILD>       catalog vintage from `iso releases`
  --cab <PATH|URL>        explicit products.cab, or a products.xml
  --media <TOKEN>         ESD group: consumer, business, china, ...
  --edition <NAME>        pick the ESD carrying an edition
  --arch / --lang         x64, arm64, x86 / en-us, de-de, ...
  --out <FILE>            ISO path (default: <esd name>.iso)
  --work <DIR>            extracted media + intermediate WIMs
  --keep-work             keep the work directory
  --download-only         stop after the verified ESD download
  --bios                  add the legacy BIOS El Torito entry
  --no-uefi               omit the UEFI entry (diagnostics)
  --install-lzms          compress install.wim with LZMS (smaller ISO, ~1 GB RAM)
  --label <LABEL>         ISO volume label (default WINDOWS)
  --joliet                add a Joliet tree
  --no-iso1999            keep plain ISO 9660 names
  --force                 rebuild even when the work directory is reusable
  --verbose               per-file detail and debug output
```

All subcommands accept `--cache-dir <DIR>` (or `ISO_CACHE_DIR`). Defaults:
`$XDG_CACHE_HOME/iso` / `~/.cache/iso` / `./.iso-cache`.

Layout of the cache:

```
<cache>/catalog/<name>-<hash>.cab    MCT catalog (kept fresh with --refresh)
<cache>/esd/<file>.esd               verified ESD download (resumable .part)
<cache>/work/<esd>/media/            extracted setup media + boot.wim/install.wim
```

## Scope and known limits

* **Retail MCT media only.** The catalog is the MCT one, so there is no UUP
  Dump, no Insider builds, no Server media, and no Windows Update ESD payloads.
* **UEFI by default.** The El Torito entry boots
  `efi/microsoft/boot/efisys.bin`; `--bios` adds `boot/etfsboot.com` for
  x64/x86 media (image 1 must contain it).
* **Windows 10/11 x64, ARM64 (and x86 where the catalog has it).** Windows 10
  ARM64 media is not useful for Apple Silicon virtualisation but converts the
  same way.
* **UDF + ISO 9660 level 3.** `install.wim` is larger than 4 GiB, so the ISO
  half uses level 3 multi-extent files and ISO 9660:1999 names; Windows reads
  the UDF half.
* **Disk space.** A build holds the ESD, the extracted media, both WIMs and the
  ISO at once — budget roughly three times the ESD size.
* `install.wim` is LZX by default: it keeps the peak memory low because the
  `wim` writer snapshots the whole source ESD in memory before exporting.
  `--install-lzms` produces Microsoft-sized media but needs roughly a gigabyte
  more; on a machine with 4 GB RAM this may be killed.
* The WIM/ESD path has been exercised against synthetic retail-shaped ESDs and
  one real Microsoft ESD end to end (see below). The `wim` crate itself states
  it is not a complete `wimlib` replacement; Windows *installation* from the
  produced ISO is not something this repository can assert.

## Building

```sh
cargo build --release
cargo test
```

The `wim`/`ms-compress` crates declare `rust-version = "1.96"`. With an older
toolchain (1.95 is enough to compile them) add `--ignore-rust-version`:

```sh
cargo build --release --ignore-rust-version
```

## Testing

The test suite is offline and covers each layer:

* `tests/catalog.rs` — `products.xml` parsing, localization, filters, selection
  ambiguity, release index.
* `tests/wim.rs` — 4-image synthetic ESD: inspect, extract image 1, export
  `boot.wim` (LZX, bootable image 3) and `install.wim` (LZMS).
* `tests/iso.rs` — masters an image and reads it back through both the ISO 9660
  and UDF views; checks the EFI El Torito entry points at `efisys.bin`.
* `tests/cli.rs` — runs the real binary: catalog JSON, `inspect`, and a full
  `build --esd` run including work-directory reuse.

## Licensing

* Project code: MIT OR Apache-2.0 (see `Cargo.toml`).
* `wim` / `wim-format` are **LGPL-2.1-or-later OR GPL-3.0-or-later**. Linking
  them into a distributed binary has LGPL obligations (relinkable object
  form or dynamic linking); settle that before shipping this as a product.
  `ms-compress` (the codec layer) is also LGPL-2.1-or-later.
* `hadris-*`, `cab`, `quick-xml`, `reqwest`, `clap`, `indicatif`, `sha1` are
  permissive (MIT/Apache-2.0/ISC).

No Microsoft binaries are bundled or redistributed; the tool downloads media
from Microsoft's own delivery endpoints, under Microsoft's terms.
