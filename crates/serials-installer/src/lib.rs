use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const ANSWER: &str = include_str!("autounattend.xml");
const SAC_INSTALLER: &str = include_str!("sac.cmd");

pub fn build(args: impl Iterator<Item = String>) -> Result<(), String> {
    let mut args = args;
    let output = PathBuf::from(args.next().ok_or("missing output ISO path")?);
    if output.extension().and_then(|s| s.to_str()) != Some("iso") {
        return Err("output must have an .iso extension".into());
    }
    if output.exists() {
        return Err(format!("output already exists: {}", output.display()));
    }
    let mut boot = None;
    let mut drivers = None;
    let mut fod = None;
    let mut image = None;
    let mut key_file = None;
    let mut disk_id = None;
    while let Some(arg) = args.next() {
        if arg == "--image-name" {
            if image.is_some() {
                return Err(format!("option specified twice: {arg}"));
            }
            image = Some(args.next().ok_or("missing image name")?);
            continue;
        }
        if arg == "--disk-id" {
            if disk_id.is_some() {
                return Err(format!("option specified twice: {arg}"));
            }
            disk_id = Some(
                args.next()
                    .ok_or("missing disk ID")?
                    .parse::<u32>()
                    .map_err(|_| "invalid disk ID")?,
            );
            continue;
        }
        let slot = match arg.as_str() {
            "--boot-drivers" => &mut boot,
            "--drivers" => &mut drivers,
            "--fod" => &mut fod,
            "--product-key-file" => &mut key_file,
            _ => return Err(format!("unknown tools-iso option: {arg}")),
        };
        if slot.is_some() {
            return Err(format!("option specified twice: {arg}"));
        }
        *slot = Some(PathBuf::from(
            args.next()
                .ok_or_else(|| format!("missing value for {arg}"))?,
        ));
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let stage = std::env::temp_dir().join(format!("serials-tools-{}-{stamp}", std::process::id()));
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&stage)
        .map_err(|e| format!("create staging directory: {e}"))?;
    let answer = answer_file(image.as_deref(), key_file.as_deref(), disk_id.unwrap_or(0))?;
    fs::write(stage.join("Autounattend.xml"), answer)
        .map_err(|e| format!("write answer file: {e}"))?;
    fs::write(stage.join("serials-tools.tag"), b"serials tools\n")
        .map_err(|e| format!("write media marker: {e}"))?;
    if let Some(path) = boot {
        copy_directory(&path, &stage.join("$WinPEDriver$"))
            .map_err(|e| format!("copy boot drivers: {e}"))?;
    }
    if let Some(path) = drivers {
        copy_directory(&path, &stage.join("Drivers")).map_err(|e| format!("copy drivers: {e}"))?;
    }
    // Offline Feature on Demand packages (for example EMS and SAC), installed
    // by sac.cmd with DISM; they are copied as given and never trusted blindly:
    // Windows verifies each package's catalog at install time.
    if let Some(path) = fod {
        copy_directory(&path, &stage.join("fod"))
            .map_err(|e| format!("copy feature packages: {e}"))?;
        fs::write(stage.join("sac.cmd"), SAC_INSTALLER.replace('\n', "\r\n"))
            .map_err(|e| format!("write SAC installer: {e}"))?;
    }
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&output)
        .map_err(|e| format!("reserve output ISO: {e}"))?;
    let status = Command::new("hdiutil")
        .args([
            "makehybrid",
            "-iso",
            "-joliet",
            "-udf",
            "-default-volume-name",
        ])
        .arg("SERIALSTOOLS")
        .arg("-ov")
        .arg("-o")
        .arg(&output)
        .arg(&stage)
        .status()
        .map_err(|e| format!("run hdiutil: {e}"))?;
    if !status.success() {
        return Err(format!("hdiutil failed: {status}"));
    }
    Ok(())
}

pub fn build_boot_media(args: impl Iterator<Item = String>) -> Result<(), String> {
    let mut args = args;
    let source = PathBuf::from(args.next().ok_or("missing boot image path")?);
    let output = PathBuf::from(args.next().ok_or("missing output image path")?);
    let mut image = None;
    let mut key_file = None;
    let mut disk_id = None;
    while let Some(arg) = args.next() {
        if arg == "--disk-id" {
            if disk_id.is_some() {
                return Err(format!("option specified twice: {arg}"));
            }
            disk_id = Some(
                args.next()
                    .ok_or("missing disk ID")?
                    .parse::<u32>()
                    .map_err(|_| "invalid disk ID")?,
            );
            continue;
        }
        let slot = match arg.as_str() {
            "--image-name" => &mut image,
            "--product-key-file" => &mut key_file,
            _ => return Err(format!("unknown boot-media option: {arg}")),
        };
        if slot.is_some() {
            return Err(format!("option specified twice: {arg}"));
        }
        if arg == "--image-name" {
            *slot = Some(PathBuf::from(args.next().ok_or("missing image name")?));
        } else {
            *slot = Some(PathBuf::from(
                args.next().ok_or("missing product key file")?,
            ));
        }
    }
    if !source.is_file() || output.exists() {
        return Err("boot input must exist and output must not exist".into());
    }
    let image_name = image
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned());
    let answer = answer_file(
        image_name.as_deref(),
        key_file.as_deref(),
        disk_id.unwrap_or(0),
    )?;
    let partial = output.with_extension("partial.img");
    fs::copy(&source, &partial).map_err(|e| format!("copy boot image: {e}"))?;
    inject_fat_file(&partial, "SOURCES", "Autounattend.xml", answer.as_bytes())?;
    fs::rename(partial, output).map_err(|e| format!("publish boot image: {e}"))
}

pub fn answer_file(
    image: Option<&str>,
    key_file: Option<&Path>,
    disk_id: u32,
) -> Result<String, String> {
    let selection = match image {
        Some(name) => {
            if name.is_empty() || name.chars().any(|c| c.is_control()) {
                return Err("invalid image name".into());
            }
            let name = name
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            format!(
                "<ImageInstall><OSImage><InstallFrom>\
                 <MetaData wcm:action=\"add\"><Key>/IMAGE/NAME</Key>\
                 <Value>{name}</Value></MetaData></InstallFrom>\
                 <InstallTo><DiskID>{disk_id}</DiskID><PartitionID>3</PartitionID></InstallTo>\
                 <WillShowUI>Never</WillShowUI>\
                 </OSImage></ImageInstall>"
            )
        }
        None => {
            format!(
                "<ImageInstall><OSImage><InstallFrom>\
             <MetaData wcm:action=\"add\"><Key>/IMAGE/INDEX</Key>\
             <Value>1</Value></MetaData></InstallFrom>\
             <InstallTo><DiskID>{disk_id}</DiskID><PartitionID>3</PartitionID>\
             </InstallTo><WillShowUI>Never</WillShowUI>\
             </OSImage></ImageInstall>"
            )
        }
    };
    let product_key = match key_file {
        Some(path) => {
            let key = fs::read_to_string(path).map_err(|e| format!("read product key: {e}"))?;
            let key = key.trim();
            if key.len() != 29
                || !key.bytes().enumerate().all(|(i, b)| {
                    if i % 6 == 5 {
                        b == b'-'
                    } else {
                        b.is_ascii_alphanumeric()
                    }
                })
            {
                return Err("invalid product key format".into());
            }
            format!(
                "<ProductKey><Key>{key}</Key>\
                 <WillShowUI>OnError</WillShowUI></ProductKey>"
            )
        }
        None => String::new(),
    };
    Ok(ANSWER
        .replace("{{DISK_ID}}", &disk_id.to_string())
        .replace("{{IMAGE_INSTALL}}", &selection)
        .replace("{{PRODUCT_KEY}}", &product_key))
}

fn inject_fat_file(
    image: &Path,
    directory: &str,
    name: &str,
    contents: &[u8],
) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(image)
        .map_err(|e| format!("open boot image: {e}"))?;
    let mut header = [0u8; 512];
    read_at(&mut file, 512, &mut header)?;
    if &header[0..8] != b"EFI PART" {
        return Err("boot image has no GPT".into());
    }
    let table_lba = u64::from_le_bytes(header[72..80].try_into().unwrap());
    let entries = u32::from_le_bytes(header[80..84].try_into().unwrap());
    let entry_size = u32::from_le_bytes(header[84..88].try_into().unwrap());
    if entries > 4096 || !(128..=4096).contains(&entry_size) {
        return Err("invalid GPT partition table".into());
    }
    let mut partition = None;
    for index in 0..entries {
        let mut entry = vec![0u8; entry_size as usize];
        read_at(
            &mut file,
            table_lba * 512 + u64::from(index) * u64::from(entry_size),
            &mut entry,
        )?;
        if entry[..16]
            == [
                0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e,
                0xc9, 0x3b,
            ]
        {
            partition = Some((
                u64::from_le_bytes(entry[32..40].try_into().unwrap()),
                u64::from_le_bytes(entry[40..48].try_into().unwrap()),
            ));
            break;
        }
    }
    let (first_lba, last_lba) = partition.ok_or("no EFI system partition")?;
    let partition_start = first_lba.checked_mul(512).ok_or("partition overflow")?;
    let mut boot = [0u8; 512];
    read_at(&mut file, partition_start, &mut boot)?;
    let bytes_per_sector = u64::from(u16::from_le_bytes([boot[11], boot[12]]));
    let sectors_per_cluster = u64::from(boot[13]);
    let reserved = u64::from(u16::from_le_bytes([boot[14], boot[15]]));
    let fat_count = u64::from(boot[16]);
    let sectors_per_fat = u64::from_le_bytes([boot[36], boot[37], boot[38], boot[39], 0, 0, 0, 0]);
    let root = u32::from_le_bytes(boot[44..48].try_into().unwrap());
    if bytes_per_sector != 512
        || sectors_per_cluster == 0
        || !sectors_per_cluster.is_power_of_two()
        || reserved == 0
        || fat_count == 0
        || sectors_per_fat == 0
        || root < 2
    {
        return Err("unsupported boot partition filesystem".into());
    }
    let cluster_size = bytes_per_sector * sectors_per_cluster;
    let fat_offset = partition_start + reserved * bytes_per_sector;
    let fat_len = sectors_per_fat * bytes_per_sector;
    if fat_len > 64 * 1024 * 1024 {
        return Err("boot partition FAT is too large".into());
    }
    let data_offset = fat_offset + fat_len * fat_count;
    let partition_end = (last_lba + 1)
        .checked_mul(512)
        .ok_or("partition overflow")?;
    if data_offset >= partition_end {
        return Err("invalid boot partition data area".into());
    }
    let cluster_count = ((partition_end - data_offset) / cluster_size) as u32;
    let mut fat = vec![0; fat_len as usize];
    read_at(&mut file, fat_offset, &mut fat)?;
    let dir_cluster = find_directory(
        &mut file,
        &fat,
        data_offset,
        cluster_size,
        cluster_count,
        root,
        directory,
    )?;
    let needed = contents.len().div_ceil(cluster_size as usize).max(1);
    if needed > 4096 {
        return Err("answer file exceeds the supported size".into());
    }
    let file_clusters = allocate_clusters(&mut fat, cluster_count, needed)?;
    let dir_slots = free_directory_slots(
        &mut file,
        &fat,
        data_offset,
        cluster_size,
        cluster_count,
        dir_cluster,
        3,
    )?;
    let alias = *b"AUTOUN~1XML";
    if directory_has_alias(
        &mut file,
        &fat,
        data_offset,
        cluster_size,
        cluster_count,
        dir_cluster,
        &alias,
    )? {
        return Err("answer file already exists on boot media".into());
    }
    let checksum = short_checksum(&alias);
    let long_entries = long_name_entries(name, checksum)?;
    if long_entries.len() + 1 != dir_slots.len() {
        return Err("invalid answer-file directory entry count".into());
    }
    let mut entries = long_entries;
    entries.push(short_entry(alias, file_clusters[0], contents.len() as u32));
    for (slot, entry) in dir_slots.iter().zip(&entries) {
        let offset = slot.0 + u64::from(slot.1) * 32;
        write_at(&mut file, offset, entry)?;
    }
    write_fats(&mut file, fat_offset, fat_len, fat_count, &fat)?;
    for (index, cluster) in file_clusters.iter().enumerate() {
        let offset = data_offset + u64::from(*cluster - 2) * cluster_size;
        let mut buffer = vec![0; cluster_size as usize];
        let start = index * cluster_size as usize;
        let end = contents.len().min(start + buffer.len());
        if start < end {
            buffer[..end - start].copy_from_slice(&contents[start..end]);
        }
        write_at(&mut file, offset, &buffer)?;
    }
    file.flush().map_err(|e| format!("flush boot image: {e}"))
}

fn find_directory(
    file: &mut fs::File,
    fat: &[u8],
    data_offset: u64,
    cluster_size: u64,
    cluster_count: u32,
    start: u32,
    wanted: &str,
) -> Result<u32, String> {
    let mut cluster = start;
    let short = short_name(wanted)?;
    for _ in 0..cluster_count {
        let entries = read_cluster(file, data_offset, cluster_size, cluster)?;
        for entry in entries.as_chunks::<32>().0 {
            if entry[0] == 0 {
                break;
            }
            if entry[0] != 0xe5 && entry[11] != 0x0f && entry[..11] == short {
                if entry[11] & 0x10 == 0 {
                    return Err(format!("{wanted} is not a directory"));
                }
                return Ok(u32::from_le_bytes([
                    entry[26], entry[27], entry[20], entry[21],
                ]));
            }
        }
        cluster = next_cluster(fat, cluster)?;
        if cluster >= 0x0fff_fff8 {
            break;
        }
    }
    Err(format!("{wanted} directory is missing from boot media"))
}

fn free_directory_slots(
    file: &mut fs::File,
    fat: &[u8],
    data_offset: u64,
    cluster_size: u64,
    cluster_count: u32,
    start: u32,
    count: usize,
) -> Result<Vec<(u64, u32)>, String> {
    let mut clusters = Vec::new();
    let mut cluster = start;
    for _ in 0..cluster_count {
        clusters.push(cluster);
        cluster = next_cluster(fat, cluster)?;
        if cluster >= 0x0fff_fff8 {
            break;
        }
    }
    let mut slots = Vec::new();
    for cluster in clusters {
        let bytes = read_cluster(file, data_offset, cluster_size, cluster)?;
        for (index, entry) in bytes.as_chunks::<32>().0.iter().enumerate() {
            if entry[0] == 0 || entry[0] == 0xe5 {
                slots.push((
                    data_offset + u64::from(cluster - 2) * cluster_size,
                    index as u32,
                ));
                if slots.len() == count {
                    return Ok(slots);
                }
            } else {
                slots.clear();
            }
        }
    }
    Err("boot media directory has no free answer-file slots".into())
}

fn directory_has_alias(
    file: &mut fs::File,
    fat: &[u8],
    data_offset: u64,
    cluster_size: u64,
    cluster_count: u32,
    start: u32,
    alias: &[u8; 11],
) -> Result<bool, String> {
    let mut cluster = start;
    for _ in 0..cluster_count {
        let bytes = read_cluster(file, data_offset, cluster_size, cluster)?;
        for entry in bytes.as_chunks::<32>().0 {
            if entry[0] == 0 {
                return Ok(false);
            }
            if entry[0] != 0xe5 && entry[11] != 0x0f && entry[..11] == alias[..] {
                return Ok(true);
            }
        }
        cluster = next_cluster(fat, cluster)?;
        if cluster >= 0x0fff_fff8 {
            break;
        }
    }
    Ok(false)
}

fn allocate_clusters(fat: &mut [u8], cluster_count: u32, count: usize) -> Result<Vec<u32>, String> {
    let mut selected = Vec::with_capacity(count);
    for cluster in 2..cluster_count + 2 {
        let offset = cluster as usize * 4;
        if u32::from_le_bytes(fat[offset..offset + 4].try_into().unwrap()) & 0x0fff_ffff == 0 {
            selected.push(cluster);
            if selected.len() == count {
                break;
            }
        }
    }
    if selected.len() != count {
        return Err("boot partition has insufficient free clusters".into());
    }
    for (index, cluster) in selected.iter().enumerate() {
        let next = selected.get(index + 1).copied().unwrap_or(0x0fff_ffff);
        let offset = *cluster as usize * 4;
        fat[offset..offset + 4].copy_from_slice(&next.to_le_bytes());
    }
    Ok(selected)
}

fn next_cluster(fat: &[u8], cluster: u32) -> Result<u32, String> {
    let offset = cluster as usize * 4;
    if offset + 4 > fat.len() {
        return Err("invalid FAT cluster chain".into());
    }
    Ok(u32::from_le_bytes(fat[offset..offset + 4].try_into().unwrap()) & 0x0fff_ffff)
}

fn read_cluster(
    file: &mut fs::File,
    data_offset: u64,
    cluster_size: u64,
    cluster: u32,
) -> Result<Vec<u8>, String> {
    let offset = data_offset + u64::from(cluster - 2) * cluster_size;
    let mut bytes = vec![0; cluster_size as usize];
    read_at(file, offset, &mut bytes)?;
    Ok(bytes)
}

fn write_fats(
    file: &mut fs::File,
    first: u64,
    length: u64,
    count: u64,
    bytes: &[u8],
) -> Result<(), String> {
    for index in 0..count {
        write_at(file, first + index * length, bytes)?;
    }
    Ok(())
}

fn long_name_entries(name: &str, checksum: u8) -> Result<Vec<[u8; 32]>, String> {
    let units = name.encode_utf16().collect::<Vec<_>>();
    if units.is_empty() || units.len() > 255 {
        return Err("invalid FAT long filename".into());
    }
    let count = units.len().div_ceil(13);
    let positions = [(1usize, 5usize), (14, 6), (28, 2)];
    let mut entries = Vec::with_capacity(count);
    for sequence in (1..=count).rev() {
        let mut entry = [0xff; 32];
        entry[0] = sequence as u8 | if sequence == count { 0x40 } else { 0 };
        entry[11] = 0x0f;
        entry[12] = 0;
        entry[13] = checksum;
        entry[26] = 0;
        entry[27] = 0;
        let start = (sequence - 1) * 13;
        for (offset, length) in positions {
            for index in 0..length {
                let at = start + positions_index(offset, &positions) + index;
                let value = if at < units.len() {
                    units[at]
                } else if at == units.len() {
                    0
                } else {
                    0xffff
                };
                let byte = offset + index * 2;
                entry[byte..byte + 2].copy_from_slice(&value.to_le_bytes());
            }
        }
        entries.push(entry);
    }
    Ok(entries)
}

fn positions_index(offset: usize, positions: &[(usize, usize); 3]) -> usize {
    match offset {
        1 => 0,
        14 => 5,
        28 => 11,
        _ => positions.iter().map(|(_, length)| length).sum(),
    }
}

fn short_entry(alias: [u8; 11], cluster: u32, size: u32) -> [u8; 32] {
    let mut entry = [0; 32];
    entry[..11].copy_from_slice(&alias);
    entry[11] = 0x20;
    entry[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
    entry[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
    entry[28..32].copy_from_slice(&size.to_le_bytes());
    entry
}

fn short_name(name: &str) -> Result<[u8; 11], String> {
    let mut parts = name.split('.');
    let stem = parts.next().unwrap_or_default();
    let ext = parts.next().unwrap_or_default();
    if parts.next().is_some()
        || stem.is_empty()
        || stem.len() > 8
        || ext.len() > 3
        || !stem
            .bytes()
            .chain(ext.bytes())
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err("unsupported FAT short directory name".into());
    }
    let mut result = [b' '; 11];
    result[..stem.len()].copy_from_slice(stem.to_ascii_uppercase().as_bytes());
    result[8..8 + ext.len()].copy_from_slice(ext.to_ascii_uppercase().as_bytes());
    Ok(result)
}

fn short_checksum(alias: &[u8; 11]) -> u8 {
    alias
        .iter()
        .fold(0u8, |sum, byte| sum.rotate_right(1).wrapping_add(*byte))
}

fn read_at(file: &mut fs::File, offset: u64, bytes: &mut [u8]) -> Result<(), String> {
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| e.to_string())?;
    file.read_exact(bytes).map_err(|e| e.to_string())
}

fn write_at(file: &mut fs::File, offset: u64, bytes: &[u8]) -> Result<(), String> {
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| e.to_string())?;
    file.write_all(bytes).map_err(|e| e.to_string())
}

fn copy_directory(source: &Path, destination: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(source)?.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected directory",
        ));
    }
    fs::create_dir(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = destination.join(entry.file_name());
        if kind.is_dir() {
            copy_directory(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), target)?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "driver directories must contain only regular files and directories",
            ));
        }
    }
    Ok(())
}
