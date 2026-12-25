//! Conversion from Allwinner IMAGEWTY packages to raw programmer images.

mod block;
mod flashmap;
mod gpt;
mod image_device;

use std::ffi::OsString;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use clap::ValueEnum;
use log::{info, warn};

use crate::config::boot_header::{BOOT_FILE_MODE_NORMAL, BOOT_FILE_MODE_PKG, BOOT_FILE_MODE_TOC};
use crate::config::mbr_parser::{SunxiMbr, MBR_SIZE};
use crate::config::partition::OpenixPartition;
use crate::firmware::sparse::{SparseHeader, SPARSE_HEADER_SIZE};
use crate::firmware::{OpenixPacker, StorageType};
use crate::flash::{DeviceSelector, FesHandler, FlashMode, FlashRequest, PostAction};
use crate::utils::Logger;

use flashmap::{extract_dtb_from_uboot, parse_flash_offsets, FlashOffsets};
use image_device::{trailing_sectors, DeviceConfig, ImageDevice};

const SECTOR_SIZE: u64 = 512;
const MEBIBYTE: u64 = 1024 * 1024;
const SECTORS_PER_MEBIBYTE: u64 = MEBIBYTE / SECTOR_SIZE;

const DEFAULT_MMC_LOGIC_OFFSET: u64 = 40_960;
const DEFAULT_NOR_LOGIC_OFFSET: u64 = 2016;
const DEFAULT_NOR_UBOOT_START: u64 = 128;
const DEFAULT_NOR_SIZE_MIB: u64 = 16;
/// U-Boot packs one MBR copy for SPI NOR and four for every other storage.
const BLOCK_MBR_COPIES: usize = 4;
/// Zeroed space kept for a last partition without an image, like U-Boot erases it.
const EMPTY_LAST_PARTITION_SECTORS: u64 = 8 * SECTORS_PER_MEBIBYTE;

/// Target storage layout for raw programmer image conversion.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum ConvertTarget {
    /// SPI NOR full-flash image.
    Spinor,
    /// SD card programmer image.
    Sdcard,
    /// eMMC programmer image.
    Emmc,
    /// SD NAND programmer image (uses the eMMC boot layout).
    Sdnand,
    /// UFS programmer image.
    Ufs,
}

impl ConvertTarget {
    fn output_suffix(self) -> &'static str {
        match self {
            Self::Spinor => "_full_img.bin",
            _ => "_programmer.bin",
        }
    }

    fn is_nor(self) -> bool {
        self == Self::Spinor
    }
}

/// Controls secure boot component selection during conversion.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum SecureMode {
    /// Detect from the flashing U-Boot header's `secure_mode` flag.
    Auto,
    /// Force TOC0/TOC1 secure boot components.
    Enabled,
    /// Force Boot0/BOOTPKG normal boot components.
    Disabled,
}

/// User-facing conversion options.
#[derive(Debug, Clone)]
pub struct ConvertOptions {
    pub firmware_path: PathBuf,
    pub output: Option<PathBuf>,
    pub target: ConvertTarget,
    /// Logical offset in 512-byte sectors.
    pub logic_offset: Option<u64>,
    /// SPI NOR U-Boot offset in 512-byte sectors.
    pub uboot_start: Option<u64>,
    /// SPI NOR capacity in MiB, detected from the firmware when omitted.
    pub nor_size: Option<u64>,
    /// Image size (`auto`, a byte count, or a KB/MB/GB value).
    pub storage_size: String,
    pub secure: SecureMode,
}

/// Successful conversion summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertResult {
    pub output_path: PathBuf,
    pub output_size: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct PartitionEntry {
    pub(crate) name: String,
    pub(crate) size: u64,
    pub(crate) download_file: String,
}

pub(crate) struct BlockConfig {
    pub(crate) output_path: PathBuf,
    pub(crate) logic_offset: u64,
    pub(crate) partitions: Vec<PartitionEntry>,
    pub(crate) is_secure: bool,
    pub(crate) storage_size: Option<u64>,
}

pub(crate) fn default_output_path(input: &Path, target: ConvertTarget) -> PathBuf {
    let stem = input.file_stem().unwrap_or(input.as_os_str());
    let mut name = OsString::from(stem);
    name.push(target.output_suffix());
    input.with_file_name(name)
}

pub(crate) fn parse_storage_size(value: &str) -> Result<Option<u64>, String> {
    let normalized = value.trim().to_ascii_lowercase();
    if normalized.is_empty() || normalized == "auto" {
        return Ok(None);
    }

    let (number, multiplier) = if let Some(number) = normalized.strip_suffix("gb") {
        (number, 1024_u64.pow(3))
    } else if let Some(number) = normalized.strip_suffix("mb") {
        (number, 1024_u64.pow(2))
    } else if let Some(number) = normalized.strip_suffix("kb") {
        (number, 1024_u64)
    } else if let Some(number) = normalized.strip_suffix('g') {
        (number, 1024_u64.pow(3))
    } else if let Some(number) = normalized.strip_suffix('m') {
        (number, 1024_u64.pow(2))
    } else if let Some(number) = normalized.strip_suffix('k') {
        (number, 1024_u64)
    } else {
        (normalized.as_str(), 1)
    };

    let amount = number
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("Invalid storage size: {value}"))?;
    amount
        .checked_mul(multiplier)
        .map(Some)
        .ok_or_else(|| format!("Storage size overflows u64: {value}"))
}

fn checked_scale(value: u64, scale: u64, label: &str) -> Result<u64, String> {
    value
        .checked_mul(scale)
        .ok_or_else(|| format!("{label} overflows u64"))
}

fn load_partitions(packer: &mut OpenixPacker) -> Result<Vec<PartitionEntry>, String> {
    let data = match packer.get_sys_partition() {
        Ok(data) => data,
        Err(_) => {
            warn!("sys_partition was not found; converting boot components only");
            return Ok(Vec::new());
        }
    };
    let mut parser = OpenixPartition::new();
    parser.parse_from_data(&data);
    parser
        .get_partitions()
        .iter()
        .map(|partition| {
            Ok(PartitionEntry {
                name: partition.name.clone(),
                size: checked_scale(
                    partition.size,
                    SECTOR_SIZE,
                    &format!("Partition {} size", partition.name),
                )?,
                download_file: partition.downloadfile.clone(),
            })
        })
        .collect()
}

fn detect_flash_offsets(packer: &mut OpenixPacker) -> FlashOffsets {
    if let Ok(dtb) = packer.get_dtb() {
        if let Ok(offsets) = parse_flash_offsets(&dtb) {
            return offsets;
        }
    }
    if let Ok(uboot) = packer.get_uboot() {
        if let Some(dtb) = extract_dtb_from_uboot(&uboot) {
            if let Ok(offsets) = parse_flash_offsets(dtb) {
                return offsets;
            }
        }
    }
    FlashOffsets::default()
}

fn reject_input_as_output(input: &Path, output: &Path) -> Result<(), String> {
    if input == output {
        return Err("Output path must differ from the input firmware path".to_string());
    }
    if output.exists() {
        let input = input
            .canonicalize()
            .map_err(|error| format!("Failed to resolve input path: {error}"))?;
        let output = output
            .canonicalize()
            .map_err(|error| format!("Failed to resolve output path: {error}"))?;
        if input == output {
            return Err("Output path must differ from the input firmware path".to_string());
        }
    }
    Ok(())
}

/// Reject firmware that was packed for another kind of storage.
///
/// SPI NOR firmware often also contains SD card boot components, but its
/// partition table is only valid on SPI NOR, and the other way round.
fn check_firmware_target(mbr: &[u8], target: ConvertTarget) -> Result<(), String> {
    let firmware_is_nor = match mbr.len() {
        MBR_SIZE => true,
        size if size == MBR_SIZE * BLOCK_MBR_COPIES => false,
        size => return Err(format!("Unexpected Sunxi MBR size: {size} bytes")),
    };
    match (firmware_is_nor, target.is_nor()) {
        (true, false) => Err(
            "This is SPI NOR firmware and can only be converted with --target spinor".to_string(),
        ),
        (false, true) => Err("This firmware is not for SPI NOR; \
             use --target sdcard, emmc, sdnand or ufs"
            .to_string()),
        _ => Ok(()),
    }
}

/// Size of the image flashed to `partition` after sparse expansion, in bytes.
fn partition_payload_size(
    packer: &mut OpenixPacker,
    config: &OpenixPartition,
    partition: &str,
) -> Result<u64, String> {
    let Some(filename) = config
        .get_partition_by_name(partition)
        .map(|partition| partition.downloadfile.clone())
        .filter(|filename| !filename.is_empty())
    else {
        return Ok(0);
    };
    let subtype = packer.build_subtype_by_filename(&filename);
    for maintype in ["RFSFAT16", "12345678"] {
        let Some((_, length)) = packer.get_file_info_by_maintype_subtype(maintype, &subtype) else {
            continue;
        };
        if length >= SPARSE_HEADER_SIZE as u64 {
            let header = packer
                .get_file_data_range_by_maintype_subtype(
                    maintype,
                    &subtype,
                    0,
                    SPARSE_HEADER_SIZE as u64,
                )
                .map_err(|error| format!("Failed to read {filename}: {error}"))?;
            if let Some(header) = SparseHeader::parse(&header).filter(|header| header.is_valid()) {
                return Ok(u64::from(header.blk_sz) * u64::from(header.total_blks));
            }
        }
        return Ok(length);
    }
    Ok(0)
}

/// Smallest number of sectors that holds every partition of the firmware.
fn required_sectors(
    packer: &mut OpenixPacker,
    mbr: &SunxiMbr,
    storage: StorageType,
    logic_offset: u64,
) -> Result<u64, String> {
    let last = mbr
        .partitions
        .last()
        .ok_or_else(|| "Sunxi MBR contains no partitions".to_string())?;
    let mut config = OpenixPartition::new();
    if let Ok(data) = packer.get_sys_partition() {
        config.parse_from_data(&data);
    }
    let payload = partition_payload_size(packer, &config, &last.name)?.div_ceil(SECTOR_SIZE);
    let length = if last.length() > 0 {
        last.length()
    } else {
        payload.max(EMPTY_LAST_PARTITION_SECTORS)
    };
    logic_offset
        .checked_add(last.address())
        .and_then(|end| end.checked_add(length))
        .and_then(|end| end.checked_add(trailing_sectors(storage)))
        .ok_or_else(|| "Partition layout overflows u64".to_string())
}

/// Temporary output that is removed unless the conversion succeeds.
struct PartialOutput {
    path: PathBuf,
    destination: PathBuf,
    finished: bool,
}

impl PartialOutput {
    fn create(destination: &Path) -> Result<(Self, File), String> {
        if destination.exists() && !destination.is_file() {
            return Err(format!(
                "Output path is not a regular file: {}",
                destination.display()
            ));
        }
        let mut name = destination
            .file_name()
            .ok_or_else(|| format!("Invalid output path: {}", destination.display()))?
            .to_os_string();
        name.push(format!(".{}.part", std::process::id()));
        let path = destination.with_file_name(name);
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| format!("Failed to create {}: {error}", path.display()))?;
        let output = Self {
            path,
            destination: destination.to_path_buf(),
            finished: false,
        };
        Ok((output, file))
    }

    fn finish(mut self) -> Result<(), String> {
        fs::rename(&self.path, &self.destination).map_err(|error| {
            format!(
                "Failed to create output file {}: {error}",
                self.destination.display()
            )
        })?;
        self.finished = true;
        Ok(())
    }
}

impl Drop for PartialOutput {
    fn drop(&mut self) {
        if !self.finished {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Run the regular flashing flow against a virtual device backed by `output_path`.
fn flash_to_image(
    packer: &mut OpenixPacker,
    options: &ConvertOptions,
    mbr: &SunxiMbr,
    offsets: FlashOffsets,
    is_secure: bool,
    output_path: &Path,
) -> Result<u64, String> {
    let is_nor = options.target.is_nor();
    let storage = match options.target {
        ConvertTarget::Spinor => StorageType::Spinor,
        ConvertTarget::Sdcard => StorageType::Sdcard,
        ConvertTarget::Emmc | ConvertTarget::Sdnand => StorageType::Emmc,
        ConvertTarget::Ufs => return Err("UFS is not supported by the image device".to_string()),
    };
    let package = if is_nor {
        "BOOTPKG-NOR00000"
    } else {
        "BOOTPKG-00000000"
    };
    let boot_mode = if is_secure {
        BOOT_FILE_MODE_TOC
    } else if packer.find_file_header_by_subtype(package).is_some() {
        BOOT_FILE_MODE_PKG
    } else {
        BOOT_FILE_MODE_NORMAL
    };

    let (normal, secure, default) = if is_nor {
        (
            offsets.nor_logic_offset,
            offsets.nor_secure_logic_offset,
            DEFAULT_NOR_LOGIC_OFFSET,
        )
    } else {
        (
            offsets.sdmmc_logic_offset,
            offsets.sdmmc_secure_logic_offset,
            DEFAULT_MMC_LOGIC_OFFSET,
        )
    };
    let detected = if is_secure { secure.or(normal) } else { normal };
    let logic_offset = options.logic_offset.or(detected).unwrap_or(default);

    let total_sectors = if is_nor {
        match options.nor_size {
            Some(size) => checked_scale(size, SECTORS_PER_MEBIBYTE, "NOR size")?,
            None => offsets
                .nor_flash_size
                .map(|size| size * 1024 / SECTOR_SIZE)
                .unwrap_or(DEFAULT_NOR_SIZE_MIB * SECTORS_PER_MEBIBYTE),
        }
    } else {
        let required = required_sectors(packer, mbr, storage, logic_offset)?;
        match parse_storage_size(&options.storage_size)? {
            Some(size) if size / SECTOR_SIZE < required => {
                return Err(format!(
                    "Storage size {size} is too small: the firmware needs at least {} bytes",
                    required * SECTOR_SIZE
                ));
            }
            Some(size) => size / SECTOR_SIZE,
            None => required.next_multiple_of(SECTORS_PER_MEBIBYTE),
        }
    };

    let config = DeviceConfig {
        storage,
        boot_mode,
        logic_offset,
        total_sectors,
        nor_uboot_start: options
            .uboot_start
            .or(offsets.nor_uboot_start)
            .unwrap_or(DEFAULT_NOR_UBOOT_START),
    };
    info!(
        "Creating {storage} image: logic_offset={logic_offset} sectors, \
         size={total_sectors} sectors, secure={is_secure}"
    );

    let (output, file) = PartialOutput::create(output_path)?;
    let device = ImageDevice::new(file, config)?;
    let request = FlashRequest::new(
        DeviceSelector::default(),
        true,
        FlashMode::FullErase,
        None,
        PostAction::Reboot,
    );
    let mut logger = Logger::with_verbose(log::log_enabled!(log::Level::Debug));
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|error| format!("Failed to start conversion runtime: {error}"))?
        .block_on(FesHandler::new(&mut logger).handle(&device, packer, &request))
        .map_err(|error| match error {
            // The virtual device has no USB link; only its message matters.
            crate::utils::FlashError::UsbTransferError(message) => message,
            other => other.to_string(),
        })?;
    device.finish()?;
    output.finish()?;
    Ok(total_sectors * SECTOR_SIZE)
}

/// Write the legacy UFS programmer layout.
fn convert_ufs(
    packer: &mut OpenixPacker,
    options: &ConvertOptions,
    offsets: FlashOffsets,
    is_secure: bool,
    output_path: &Path,
) -> Result<u64, String> {
    warn!("UFS images use a legacy layout that differs from the one written by U-Boot");
    let logic_offset = options
        .logic_offset
        .or(offsets.sdmmc_logic_offset)
        .unwrap_or(DEFAULT_MMC_LOGIC_OFFSET);
    let config = BlockConfig {
        output_path: output_path.to_path_buf(),
        logic_offset: checked_scale(logic_offset, SECTOR_SIZE, "Logic offset")?,
        partitions: load_partitions(packer)?,
        is_secure,
        storage_size: parse_storage_size(&options.storage_size)?,
    };
    block::merge(packer, config)
}

/// Convert one IMAGEWTY firmware package into a raw programmer image.
pub fn convert(options: ConvertOptions) -> Result<ConvertResult, String> {
    if !options.firmware_path.is_file() {
        return Err(format!(
            "Firmware file not found: {}",
            options.firmware_path.display()
        ));
    }
    let output_path = options
        .output
        .clone()
        .unwrap_or_else(|| default_output_path(&options.firmware_path, options.target));
    reject_input_as_output(&options.firmware_path, &output_path)?;

    let mut packer = OpenixPacker::new();
    packer
        .load(&options.firmware_path)
        .map_err(|error| format!("Failed to load firmware: {error}"))?;

    let mbr_data = packer
        .get_mbr()
        .map_err(|error| format!("Failed to read the Sunxi MBR: {error}"))?;
    check_firmware_target(&mbr_data, options.target)?;
    let mbr = SunxiMbr::parse(&mbr_data)?;

    let offsets = detect_flash_offsets(&mut packer);
    let is_secure = match options.secure {
        SecureMode::Auto => packer.is_secure_firmware(),
        SecureMode::Enabled => true,
        SecureMode::Disabled => false,
    };

    let output_size = if options.target == ConvertTarget::Ufs {
        convert_ufs(&mut packer, &options, offsets, is_secure, &output_path)?
    } else {
        flash_to_image(
            &mut packer,
            &options,
            &mbr,
            offsets,
            is_secure,
            &output_path,
        )?
    };

    Ok(ConvertResult {
        output_path,
        output_size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        block_mbr_bytes, boot0_bytes, mbr_bytes, temp_dir, test_firmware, toc1_bytes,
        FirmwareEntry, TestDir, TestFile,
    };
    use std::io::{Read, Seek, SeekFrom};

    #[test]
    fn default_output_names_match_the_firmware_packer_workflow() {
        assert_eq!(
            default_output_path(Path::new("firmware.img"), ConvertTarget::Emmc),
            Path::new("firmware_programmer.bin")
        );
        assert_eq!(
            default_output_path(Path::new("firmware.img"), ConvertTarget::Spinor),
            Path::new("firmware_full_img.bin")
        );
        assert_eq!(
            default_output_path(Path::new("firmware"), ConvertTarget::Ufs),
            Path::new("firmware_programmer.bin")
        );
    }

    #[test]
    fn storage_sizes_accept_packer_units_and_reject_invalid_values() {
        assert_eq!(parse_storage_size("auto").unwrap(), None);
        assert_eq!(
            parse_storage_size("8GB").unwrap(),
            Some(8 * 1024 * 1024 * 1024)
        );
        assert_eq!(
            parse_storage_size("512 mb").unwrap(),
            Some(512 * 1024 * 1024)
        );
        assert!(parse_storage_size("1.5GB").is_err());
        assert!(parse_storage_size("18446744073709551615GB").is_err());
    }

    const PARTITION_CONFIG: &[u8] = b"[partition_start]\n\
        [partition]\nname=boot\nsize=64\ndownloadfile=boot.img\n\
        [partition]\nname=rootfs\nsize=64\ndownloadfile=rootfs.img\n\
        [partition]\nname=UDISK\n";

    fn entry<'a>(subtype: &'a str, data: &'a [u8]) -> FirmwareEntry<'a> {
        FirmwareEntry {
            filename: "component.fex",
            maintype: "12345678",
            subtype,
            data,
        }
    }

    fn sparse_image(payload: &[u8; 4096]) -> Vec<u8> {
        let mut image = Vec::new();
        for value in [0xed26_ff3au32, 1, 28 | 12 << 16, 4096, 3, 2, 0] {
            image.extend(value.to_le_bytes());
        }
        // One raw block followed by two skipped blocks.
        for value in [0xcac1u32, 1, 12 + 4096] {
            image.extend(value.to_le_bytes());
        }
        image.extend(payload);
        for value in [0xcac3u32, 2, 12] {
            image.extend(value.to_le_bytes());
        }
        image
    }

    struct Components {
        mbr: Vec<u8>,
        boot0: Vec<u8>,
        uboot: Vec<u8>,
        rootfs: Vec<u8>,
    }

    impl Components {
        fn block() -> Self {
            Self {
                mbr: block_mbr_bytes(&[
                    ("boot", 32_768, 64, false),
                    ("rootfs", 32_832, 64, false),
                    ("UDISK", 32_896, 0, false),
                ]),
                boot0: boot0_bytes(1024),
                uboot: toc1_bytes(2048),
                rootfs: sparse_image(&[0x5a; 4096]),
            }
        }

        fn nor() -> Self {
            Self {
                mbr: mbr_bytes(&[
                    ("boot", 32, 64, false),
                    ("rootfs", 96, 64, false),
                    ("UDISK", 160, 0, false),
                ]),
                rootfs: b"rootfs".to_vec(),
                ..Self::block()
            }
        }

        fn firmware(&self) -> TestFile {
            let packer = OpenixPacker::new();
            let boot_subtype = packer.build_subtype_by_filename("boot.img");
            let rootfs_subtype = packer.build_subtype_by_filename("rootfs.img");
            test_firmware(&[
                entry("1234567890___MBR", &self.mbr),
                entry("1234567890BOOT_0", &self.boot0),
                entry("1234567890BNOR_0", &self.boot0),
                entry("BOOTPKG-00000000", &self.uboot),
                entry("BOOTPKG-NOR00000", &self.uboot),
                entry("TOC0_00000000000", b"toc0.fex"),
                FirmwareEntry {
                    filename: "sys_partition.fex",
                    maintype: "COMMON",
                    subtype: "SYS_CONFIG000000",
                    data: PARTITION_CONFIG,
                },
                FirmwareEntry {
                    filename: "boot.img",
                    maintype: "RFSFAT16",
                    subtype: &boot_subtype,
                    data: b"kernel",
                },
                FirmwareEntry {
                    filename: "rootfs.img",
                    maintype: "RFSFAT16",
                    subtype: &rootfs_subtype,
                    data: &self.rootfs,
                },
            ])
        }
    }

    fn options(firmware: &TestFile, output: &Path, target: ConvertTarget) -> ConvertOptions {
        ConvertOptions {
            firmware_path: firmware.path().to_path_buf(),
            output: Some(output.to_path_buf()),
            target,
            logic_offset: None,
            uboot_start: None,
            nor_size: None,
            storage_size: "auto".to_string(),
            secure: SecureMode::Auto,
        }
    }

    fn sector(image: &[u8], sector: u64) -> &[u8] {
        &image[(sector * SECTOR_SIZE) as usize..]
    }

    fn file_count(directory: &TestDir) -> usize {
        fs::read_dir(directory.path()).unwrap().count()
    }

    #[test]
    fn mmc_partitions_follow_the_mbr_addresses() {
        let components = Components::block();
        let firmware = components.firmware();
        let directory = temp_dir("convert-mmc");
        for target in [
            ConvertTarget::Sdcard,
            ConvertTarget::Emmc,
            ConvertTarget::Sdnand,
        ] {
            let output = directory.path().join("card.img");
            let result = convert(options(&firmware, &output, target)).unwrap();
            let image = fs::read(&output).unwrap();
            // 40960 + 32896 + 8 MiB + backup GPT, rounded up to 1 MiB.
            assert_eq!(result.output_size, 45 * MEBIBYTE);
            assert_eq!(result.output_size, image.len() as u64);
            assert!(sector(&image, 1).starts_with(b"EFI PART"));
            assert!(sector(&image, 16).starts_with(&components.boot0));
            assert!(sector(&image, 32_800).starts_with(&components.uboot));
            assert!(sector(&image, 40_960 + 32_768).starts_with(b"kernel\0"));
            let rootfs = sector(&image, 40_960 + 32_832);
            assert_eq!(&rootfs[..4096], &[0x5a; 4096]);
            assert_eq!(&rootfs[4096..3 * 4096], &[0; 2 * 4096]);
            assert_eq!(file_count(&directory), 1);
        }
    }

    #[test]
    fn storage_size_sets_the_image_size_and_must_be_large_enough() {
        let firmware = Components::block().firmware();
        let directory = temp_dir("convert-size");
        let output = directory.path().join("card.img");
        let mut options = options(&firmware, &output, ConvertTarget::Sdcard);
        options.storage_size = "64MB".to_string();
        assert_eq!(convert(options.clone()).unwrap().output_size, 64 * MEBIBYTE);
        let mut image = File::open(&output).unwrap();
        image
            .seek(SeekFrom::Start(64 * MEBIBYTE - SECTOR_SIZE))
            .unwrap();
        let mut signature = [0; 8];
        image.read_exact(&mut signature).unwrap();
        assert_eq!(&signature, b"EFI PART");

        options.storage_size = "40MB".to_string();
        assert!(convert(options).unwrap_err().contains("too small"));
    }

    #[test]
    fn nor_image_uses_the_logic_offset_and_erased_background() {
        let components = Components::nor();
        let firmware = components.firmware();
        let directory = temp_dir("convert-nor");
        let output = directory.path().join("nor.img");
        let mut options = options(&firmware, &output, ConvertTarget::Spinor);
        assert_eq!(convert(options.clone()).unwrap().output_size, 16 * MEBIBYTE);

        options.nor_size = Some(8);
        assert_eq!(convert(options).unwrap().output_size, 8 * MEBIBYTE);
        let image = fs::read(&output).unwrap();
        assert!(image.starts_with(&components.boot0));
        assert!(sector(&image, 128).starts_with(&components.uboot));
        assert!(sector(&image, 2017).starts_with(b"EFI PART"));
        assert!(sector(&image, 2016 + 32).starts_with(b"kernel\xff"));
        assert!(sector(&image, 2016 + 96).starts_with(b"rootfs\xff"));
        assert_eq!(image.last(), Some(&0xff));
    }

    #[test]
    fn firmware_and_target_must_match() {
        let directory = temp_dir("convert-mismatch");
        let output = directory.path().join("out.img");
        let nor = Components::nor().firmware();
        for target in [
            ConvertTarget::Sdcard,
            ConvertTarget::Emmc,
            ConvertTarget::Sdnand,
            ConvertTarget::Ufs,
        ] {
            assert!(convert(options(&nor, &output, target))
                .unwrap_err()
                .contains("--target spinor"));
        }
        let block = Components::block().firmware();
        assert!(convert(options(&block, &output, ConvertTarget::Spinor))
            .unwrap_err()
            .contains("not for SPI NOR"));
        assert!(check_firmware_target(&[0; 100], ConvertTarget::Emmc).is_err());
        assert_eq!(file_count(&directory), 0);
    }

    #[test]
    fn failures_keep_an_existing_output_and_leave_no_partial_file() {
        let directory = temp_dir("convert-failure");
        let output = directory.path().join("card.img");
        fs::write(&output, b"previous").unwrap();

        let mut bad_boot0 = Components::block();
        bad_boot0.boot0[600] ^= 1;
        let mut bad_mbr = Components::block();
        bad_mbr.mbr[1000] ^= 1;
        let mut large_rootfs = Components::block();
        large_rootfs.rootfs = vec![1; 65 * 512];
        for (components, message) in [
            (bad_boot0, "checksum"),
            (bad_mbr, "CRC"),
            (large_rootfs, "exceeds its size"),
        ] {
            let firmware = components.firmware();
            let error = convert(options(&firmware, &output, ConvertTarget::Sdcard)).unwrap_err();
            assert!(error.contains(message), "{error}");
            assert_eq!(fs::read(&output).unwrap(), b"previous");
            assert_eq!(file_count(&directory), 1);
        }

        let firmware = Components::block().firmware();
        assert!(
            convert(options(&firmware, directory.path(), ConvertTarget::Sdcard))
                .unwrap_err()
                .contains("not a regular file")
        );
    }
}
