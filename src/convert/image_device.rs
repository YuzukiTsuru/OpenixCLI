//! Virtual flashing device backed by an image file.
//!
//! [`ImageDevice`] implements [`FesOps`] the way the vendor U-Boot does while it
//! is flashing over USB, so the regular flashing flow can produce an image that
//! is written to an SD card, eMMC or SPI NOR with a programmer.

use std::cell::{Cell, RefCell};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};

use libefex::{FesDataType, FesToolMode};
use log::{debug, info, warn};

use crate::config::boot_header::{BOOT0_MAGIC, BOOT_FILE_MODE_TOC};
use crate::config::mbr_parser::{SunxiMbr, EFEX_CRC32_VALID_FLAG, MBR_SIZE};
use crate::firmware::sparse::add_sum;
use crate::firmware::StorageType;
use crate::flash::protocol::{FesOps, VerifyResponse};

use super::gpt::{build_from_sunxi_mbr, BACKUP_GPT_SECTORS, SECTOR_SIZE};

const CHECKSUM_STAMP: u32 = 0x5f0a_6c39;
const TOC0_MAGIC: &str = "TOC0.GLH";
const TOC1_MAGIC: u32 = 0x8911_9800;
/// Unused firmware items are packed as tiny files that only hold a file name.
const MIN_COMPONENT_SIZE: usize = 64;
const BUFFER_SIZE: usize = 1024 * 1024;

// MMC layout, in 512-byte sectors.
const MMC_BOOT0: u64 = 16;
const MMC_BOOT0_BACKUP: u64 = 256;
const MMC_BOOT0_BACKUP_WITH_PREBOOT: u64 = 2064;
const MMC_PREBOOT: u64 = 1040;
const MMC_PREBOOT_BACKUP: u64 = 3088;
const MMC_UBOOT: u64 = 32_800;
const MMC_UBOOT_BACKUP: u64 = 24_576;

// SPI NOR layout, in 512-byte sectors.
const NOR_BOOT_PARAM_SECTORS: u64 = 8;
const NOR_COPY_ALIGNMENT: u64 = 128;

/// Static description of the emulated device. Offsets are in sectors.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DeviceConfig {
    pub(crate) storage: StorageType,
    /// One of the `BOOT_FILE_MODE_*` values.
    pub(crate) boot_mode: u32,
    pub(crate) logic_offset: u64,
    pub(crate) total_sectors: u64,
    /// Only used by SPI NOR; the MMC locations are fixed.
    pub(crate) nor_uboot_start: u64,
}

impl DeviceConfig {
    fn is_nor(&self) -> bool {
        self.storage == StorageType::Spinor
    }
}

#[derive(Debug, Clone)]
struct Region {
    name: String,
    start: u64,
    end: u64,
}

pub(crate) struct ImageDevice {
    config: DeviceConfig,
    file: RefCell<File>,
    /// Partition ranges in logical sectors, known once the MBR was received.
    partitions: RefCell<Vec<Region>>,
    boot_regions: RefCell<Vec<Region>>,
    has_preboot: Cell<bool>,
}

impl ImageDevice {
    /// Create the device on an empty file and give it its erased content.
    pub(crate) fn new(mut file: File, config: DeviceConfig) -> Result<Self, String> {
        let size = config
            .total_sectors
            .checked_mul(SECTOR_SIZE)
            .ok_or_else(|| "Image size overflows u64".to_string())?;
        if config.logic_offset >= config.total_sectors {
            return Err(format!(
                "Logic offset {} is outside of the image ({} sectors)",
                config.logic_offset, config.total_sectors
            ));
        }
        if config.is_nor() {
            let erased = vec![0xffu8; BUFFER_SIZE];
            let mut remaining = size;
            while remaining > 0 {
                let amount = remaining.min(erased.len() as u64);
                file.write_all(&erased[..amount as usize])
                    .map_err(|error| format!("Failed to initialize image: {error}"))?;
                remaining -= amount;
            }
        } else {
            file.set_len(size)
                .map_err(|error| format!("Failed to size image: {error}"))?;
        }
        Ok(Self {
            config,
            file: RefCell::new(file),
            partitions: RefCell::new(Vec::new()),
            boot_regions: RefCell::new(Vec::new()),
            has_preboot: Cell::new(false),
        })
    }

    /// Flush everything to disk.
    pub(crate) fn finish(self) -> Result<(), String> {
        self.file
            .into_inner()
            .sync_all()
            .map_err(|error| format!("Failed to flush image: {error}"))
    }

    fn write_at(&self, sector: u64, data: &[u8]) -> Result<(), String> {
        let end = sector
            .checked_add((data.len() as u64).div_ceil(SECTOR_SIZE))
            .filter(|end| *end <= self.config.total_sectors)
            .ok_or_else(|| {
                format!(
                    "Write of {} bytes at sector {sector} exceeds the image",
                    data.len()
                )
            })?;
        let mut file = self.file.borrow_mut();
        file.seek(SeekFrom::Start(sector * SECTOR_SIZE))
            .and_then(|_| file.write_all(data))
            .map_err(|error| format!("Failed to write sectors {sector}..{end}: {error}"))
    }

    fn write_mbr(&self, data: &[u8]) -> Result<(), String> {
        let mbr = SunxiMbr::parse(data)?;
        let crc = crc32fast::hash(&data[4..MBR_SIZE]);
        if crc != mbr.crc32 {
            return Err(format!(
                "Sunxi MBR CRC mismatch: expected 0x{:08x}, calculated 0x{crc:08x}",
                mbr.crc32
            ));
        }
        for partition in &mbr.partitions {
            if partition.keydata == 0x8000 {
                warn!(
                    "Partition {} is marked as key data; the GPT attribute is not set",
                    partition.name
                );
            }
        }

        // SPI NOR partitions are addressed relative to the logic offset, while
        // MMC uses one table for the whole disk.
        let DeviceConfig {
            logic_offset,
            total_sectors,
            ..
        } = self.config;
        let (lba_offset, table_sectors) = if self.config.is_nor() {
            (0, total_sectors - logic_offset)
        } else {
            (logic_offset, total_sectors)
        };
        let gpt = build_from_sunxi_mbr(&mbr, lba_offset, table_sectors, !self.config.is_nor())?;
        let gpt_sectors = gpt.primary.len() as u64 / SECTOR_SIZE;
        if !self.config.is_nor() && gpt_sectors > MMC_BOOT0 {
            return Err(format!(
                "{} partitions do not fit into the GPT area before Boot0",
                mbr.partitions.len()
            ));
        }
        if gpt_sectors > mbr.partitions[0].address() {
            return Err("The first partition overlaps the GPT".to_string());
        }

        // U-Boot reads the copy at the logic offset, the kernel the one at LBA 0.
        self.write_at(logic_offset, &gpt.primary)?;
        if let Some(backup) = &gpt.backup {
            self.write_at(0, &gpt.primary)?;
            self.write_at(backup.entries_lba, &backup.entries)?;
            self.write_at(backup.header_lba, &backup.header)?;
        }

        let logical_end = gpt.last_usable_lba + 1 - lba_offset;
        let last = mbr.partitions.len() - 1;
        *self.partitions.borrow_mut() = mbr
            .partitions
            .iter()
            .enumerate()
            .map(|(index, partition)| Region {
                name: partition.name.clone(),
                start: partition.address(),
                end: if index == last {
                    logical_end
                } else {
                    partition.address() + partition.length()
                },
            })
            .collect();
        info!(
            "GPT written: {} partitions, last usable sector {}",
            mbr.partitions.len(),
            gpt.last_usable_lba
        );
        Ok(())
    }

    fn write_partition_data(&self, address: u32, data: &[u8]) -> Result<(), String> {
        let start = u64::from(address);
        let end = start + (data.len() as u64).div_ceil(SECTOR_SIZE);
        let partitions = self.partitions.borrow();
        let partition = partitions
            .iter()
            .find(|partition| (partition.start..partition.end).contains(&start))
            .ok_or_else(|| format!("Sector {start} does not belong to any partition"))?;
        if end > partition.end {
            return Err(format!(
                "Data for partition {} exceeds its size: ends at sector {end}, limit is {}",
                partition.name, partition.end
            ));
        }
        self.write_at(self.config.logic_offset + start, data)
    }

    /// Reserve `length` bytes at `sector` for a boot component.
    fn claim_boot_region(&self, name: &str, sector: u64, length: usize) -> Result<(), String> {
        let end = sector + (length as u64).div_ceil(SECTOR_SIZE);
        if end > self.config.logic_offset {
            return Err(format!(
                "{name} ends at sector {end} and overlaps the partitions at sector {}",
                self.config.logic_offset
            ));
        }
        let mut regions = self.boot_regions.borrow_mut();
        for other in regions.iter() {
            if sector < other.end && other.start < end {
                if other.name != name {
                    return Err(format!(
                        "{name} at sectors {sector}..{end} overlaps {} at {}..{}",
                        other.name, other.start, other.end
                    ));
                }
                warn!("{name} is too large: its backup copy is overwritten by the main copy");
            }
        }
        regions.push(Region {
            name: name.to_string(),
            start: sector,
            end,
        });
        Ok(())
    }

    /// Write the copies in order; the main copy comes last so it always wins.
    fn write_copies(&self, name: &str, sectors: &[u64], data: &[u8]) -> Result<(), String> {
        for &sector in sectors {
            self.claim_boot_region(name, sector, data.len())?;
            self.write_at(sector, data)?;
        }
        info!("{name}: {} bytes at sectors {sectors:?}", data.len());
        Ok(())
    }

    /// Repeat a component on SPI NOR as often as it fits before `limit`.
    fn write_nor_copies(
        &self,
        name: &str,
        start: u64,
        limit: u64,
        data: &[u8],
    ) -> Result<(), String> {
        let length = (data.len() as u64).div_ceil(SECTOR_SIZE);
        let step = length.next_multiple_of(NOR_COPY_ALIGNMENT);
        let sectors: Vec<u64> = (0..)
            .map(|index| start + index * step)
            .take_while(|sector| sector + length <= limit)
            .collect();
        if sectors.is_empty() {
            return Err(format!(
                "{name} needs {length} sectors at sector {start}, but the area ends at {limit}"
            ));
        }
        self.write_copies(name, &sectors, data)
    }

    fn write_boot0(&self, data: &[u8]) -> Result<(), String> {
        let data = checked_spl("Boot0", data, self.config.boot_mode)?;
        if self.config.is_nor() {
            let limit = self
                .config
                .nor_uboot_start
                .saturating_sub(NOR_BOOT_PARAM_SECTORS);
            return self.write_nor_copies("Boot0", 0, limit, data);
        }
        let backup = if self.has_preboot.get() {
            MMC_BOOT0_BACKUP_WITH_PREBOOT
        } else {
            MMC_BOOT0_BACKUP
        };
        self.write_copies("Boot0", &[backup, MMC_BOOT0], data)
    }

    fn write_preboot(&self, data: &[u8]) -> Result<(), String> {
        if data.len() < MIN_COMPONENT_SIZE {
            debug!("Ignoring the Preboot placeholder");
            return Ok(());
        }
        let data = checked_spl("Preboot", data, self.config.boot_mode)?;
        if self.config.is_nor() {
            return Err("Preboot is not supported on SPI NOR".to_string());
        }
        self.has_preboot.set(true);
        self.write_copies("Preboot", &[MMC_PREBOOT_BACKUP, MMC_PREBOOT], data)
    }

    fn write_uboot(&self, data: &[u8]) -> Result<(), String> {
        let data = checked_uboot(data)?;
        if self.config.is_nor() {
            self.write_nor_copies(
                "U-Boot",
                self.config.nor_uboot_start,
                self.config.logic_offset,
                data,
            )
        } else {
            self.write_copies("U-Boot", &[MMC_UBOOT_BACKUP, MMC_UBOOT], data)
        }
    }
}

fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ])
}

/// Return the part of `data` covered by its header after checking the checksum.
fn checked_component<'a>(
    name: &str,
    data: &'a [u8],
    length: u32,
    checksum: u32,
) -> Result<&'a [u8], String> {
    let content = usize::try_from(length)
        .ok()
        .filter(|length| *length >= MIN_COMPONENT_SIZE && length % 4 == 0)
        .and_then(|length| data.get(..length))
        .ok_or_else(|| {
            format!(
                "{name} header has an invalid length: {length} of {} bytes",
                data.len()
            )
        })?;
    let calculated = add_sum(content, 0)
        .wrapping_sub(checksum)
        .wrapping_add(CHECKSUM_STAMP);
    if calculated != checksum {
        return Err(format!(
            "{name} checksum mismatch: expected 0x{checksum:08x}, calculated 0x{calculated:08x}"
        ));
    }
    Ok(content)
}

/// Check an eGON (normal boot) or TOC0 (secure boot) image.
fn checked_spl<'a>(name: &str, data: &'a [u8], boot_mode: u32) -> Result<&'a [u8], String> {
    if data.len() < MIN_COMPONENT_SIZE {
        return Err(format!(
            "{name} is only a placeholder ({} bytes) in this firmware",
            data.len()
        ));
    }
    let (magic, magic_offset, length_offset) = if boot_mode == BOOT_FILE_MODE_TOC {
        (TOC0_MAGIC, 0, 28)
    } else {
        (BOOT0_MAGIC, 4, 16)
    };
    if &data[magic_offset..magic_offset + magic.len()] != magic.as_bytes() {
        return Err(format!("{name} magic is not {magic}"));
    }
    checked_component(name, data, u32_at(data, length_offset), u32_at(data, 12))
}

/// Check a boot package or TOC1. Other U-Boot formats are passed through.
fn checked_uboot(data: &[u8]) -> Result<&[u8], String> {
    if data.len() < MIN_COMPONENT_SIZE {
        return Err(format!(
            "U-Boot is only a placeholder ({} bytes) in this firmware",
            data.len()
        ));
    }
    if u32_at(data, 16) != TOC1_MAGIC {
        warn!("U-Boot is not a boot package; writing it without validation");
        return Ok(data);
    }
    checked_component("U-Boot", data, u32_at(data, 36), u32_at(data, 20))
}

impl FesOps for ImageDevice {
    fn fes_query_storage(&self) -> Result<u32, String> {
        Ok(self.config.storage as u32)
    }

    fn fes_query_secure(&self) -> Result<u32, String> {
        Ok(self.config.boot_mode)
    }

    fn fes_probe_flash_size(&self) -> Result<u32, String> {
        Ok(u32::try_from(self.config.total_sectors).unwrap_or(u32::MAX))
    }

    fn fes_flash_set_onoff(&self, _storage_type: u32, _on: bool) -> Result<(), String> {
        Ok(())
    }

    fn fes_down(&self, buf: &[u8], addr: u32, data_type: FesDataType) -> Result<(), String> {
        match data_type {
            FesDataType::Mbr => self.write_mbr(buf),
            FesDataType::Flash => self.write_partition_data(addr, buf),
            FesDataType::Preboot => self.write_preboot(buf),
            FesDataType::Boot1 => self.write_uboot(buf),
            FesDataType::Boot0 => self.write_boot0(buf),
            // A new image is already erased.
            FesDataType::Erase | FesDataType::Ext4Ubifs => Ok(()),
            other => Err(format!("Unsupported download type: {other:?}")),
        }
    }

    fn fes_down_with_progress<F>(
        &self,
        buf: &[u8],
        addr: u32,
        data_type: FesDataType,
        mut progress: F,
    ) -> Result<u64, String>
    where
        F: FnMut(u64, u64),
    {
        self.fes_down(buf, addr, data_type)?;
        let length = buf.len() as u64;
        progress(length, length);
        Ok(length)
    }

    fn fes_verify_value(&self, addr: u32, size: u64) -> Result<VerifyResponse, String> {
        let mut file = self.file.borrow_mut();
        let start = (self.config.logic_offset + u64::from(addr)) * SECTOR_SIZE;
        file.seek(SeekFrom::Start(start))
            .map_err(|error| format!("Failed to seek for verification: {error}"))?;
        let mut buffer = vec![0u8; BUFFER_SIZE];
        let mut remaining = size;
        let mut sum = 0;
        while remaining > 0 {
            let amount = remaining.min(buffer.len() as u64) as usize;
            file.read_exact(&mut buffer[..amount])
                .map_err(|error| format!("Failed to read back image: {error}"))?;
            sum = add_sum(&buffer[..amount], sum);
            remaining -= amount as u64;
        }
        Ok(VerifyResponse {
            flag: EFEX_CRC32_VALID_FLAG,
            media_crc: sum as i32,
        })
    }

    fn fes_verify_status(&self, _tag: u32) -> Result<VerifyResponse, String> {
        // Failed downloads are reported by `fes_down` itself.
        Ok(VerifyResponse {
            flag: EFEX_CRC32_VALID_FLAG,
            media_crc: 0,
        })
    }

    fn fes_tool_mode(
        &self,
        _tool_mode: FesToolMode,
        _next_mode: FesToolMode,
    ) -> Result<(), String> {
        Ok(())
    }
}

/// Sectors needed behind the last partition's data on the given storage.
pub(crate) fn trailing_sectors(storage: StorageType) -> u64 {
    if storage == StorageType::Spinor {
        0
    } else {
        BACKUP_GPT_SECTORS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::boot_header::BOOT_FILE_MODE_PKG;
    use crate::test_support::{boot0_bytes, mbr_bytes, temp_dir, toc1_bytes, TestDir};
    use std::fs;

    const MMC: DeviceConfig = DeviceConfig {
        storage: StorageType::Sdcard,
        boot_mode: BOOT_FILE_MODE_PKG,
        logic_offset: 40_960,
        total_sectors: 100_000,
        nor_uboot_start: 0,
    };
    const NOR: DeviceConfig = DeviceConfig {
        storage: StorageType::Spinor,
        boot_mode: BOOT_FILE_MODE_PKG,
        logic_offset: 2016,
        total_sectors: 8192,
        nor_uboot_start: 128,
    };

    fn device(config: DeviceConfig) -> (ImageDevice, TestDir) {
        let directory = temp_dir("image-device");
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(directory.path().join("disk.img"))
            .unwrap();
        (ImageDevice::new(file, config).unwrap(), directory)
    }

    fn image(directory: &TestDir) -> Vec<u8> {
        fs::read(directory.path().join("disk.img")).unwrap()
    }

    fn sector(image: &[u8], sector: u64) -> &[u8] {
        &image[(sector * SECTOR_SIZE) as usize..]
    }

    #[test]
    fn mmc_places_boot_components_table_and_partition_data() {
        let (device, directory) = device(MMC);
        let boot0 = boot0_bytes(1024);
        let uboot = toc1_bytes(2048);
        let mbr = mbr_bytes(&[("boot", 32, 4, false), ("UDISK", 36, 0, false)]);
        device.fes_down(&mbr, 0, FesDataType::Mbr).unwrap();
        device
            .fes_down(b"payload!", 33, FesDataType::Flash)
            .unwrap();
        device.fes_down(&uboot, 0, FesDataType::Boot1).unwrap();
        device.fes_down(&boot0, 0, FesDataType::Boot0).unwrap();

        let verify = device.fes_verify_value(33, 8).unwrap();
        assert_eq!(verify.media_crc as u32, add_sum(b"payload!", 0));
        assert_eq!(verify.flag, EFEX_CRC32_VALID_FLAG);
        device.finish().unwrap();

        let image = image(&directory);
        assert_eq!(image.len(), 100_000 * 512);
        assert!(sector(&image, 1).starts_with(b"EFI PART"));
        assert!(sector(&image, 40_961).starts_with(b"EFI PART"));
        assert!(sector(&image, 99_999).starts_with(b"EFI PART"));
        assert!(sector(&image, 16).starts_with(&boot0));
        assert!(sector(&image, 256).starts_with(&boot0));
        assert!(sector(&image, 24_576).starts_with(&uboot));
        assert!(sector(&image, 32_800).starts_with(&uboot));
        assert!(sector(&image, 40_960 + 33).starts_with(b"payload!"));
    }

    #[test]
    fn preboot_moves_the_boot0_backup_and_placeholders_are_ignored() {
        let (device, directory) = device(MMC);
        let preboot = boot0_bytes(512);
        let boot0 = boot0_bytes(1024);
        device.fes_down(&preboot, 0, FesDataType::Preboot).unwrap();
        device.fes_down(&boot0, 0, FesDataType::Boot0).unwrap();
        let bytes = image(&directory);
        assert!(sector(&bytes, 1040).starts_with(&preboot));
        assert!(sector(&bytes, 3088).starts_with(&preboot));
        assert!(sector(&bytes, 2064).starts_with(&boot0));
        assert!(sector(&bytes, 256)[..512].iter().all(|byte| *byte == 0));

        let (device, directory) = self::device(MMC);
        device
            .fes_down(b"toc0.fex", 0, FesDataType::Preboot)
            .unwrap();
        device.fes_down(&boot0, 0, FesDataType::Boot0).unwrap();
        assert!(sector(&image(&directory), 256).starts_with(&boot0));
    }

    #[test]
    fn nor_repeats_boot_components_and_keeps_erased_bytes() {
        let (device, directory) = device(NOR);
        let boot0 = boot0_bytes(40 * 512);
        let uboot = toc1_bytes(1000 * 512);
        let mbr = mbr_bytes(&[("env", 32, 128, false), ("UDISK", 160, 0, false)]);
        device.fes_down(&mbr, 0, FesDataType::Mbr).unwrap();
        device.fes_down(b"env", 32, FesDataType::Flash).unwrap();
        device.fes_down(&uboot, 0, FesDataType::Boot1).unwrap();
        device.fes_down(&boot0, 0, FesDataType::Boot0).unwrap();
        assert!(device.fes_down(&boot0, 0, FesDataType::Preboot).is_err());

        let bytes = image(&directory);
        assert!(bytes.starts_with(&boot0));
        assert_eq!(bytes[boot0.len()], 0xff);
        assert!(sector(&bytes, 128).starts_with(&uboot));
        assert!(sector(&bytes, 2017).starts_with(b"EFI PART"));
        assert!(sector(&bytes, 2016 + 32).starts_with(b"env\xff"));
        assert!(sector(&bytes, 8191)[..512].iter().all(|byte| *byte == 0xff));

        // Small enough to be stored twice: 128 and 128 + 896.
        let (device, directory) = self::device(NOR);
        let uboot = toc1_bytes(800 * 512);
        device.fes_down(&uboot, 0, FesDataType::Boot1).unwrap();
        let bytes = image(&directory);
        assert!(sector(&bytes, 128).starts_with(&uboot));
        assert!(sector(&bytes, 1024).starts_with(&uboot));
    }

    #[test]
    fn rejects_corrupt_metadata_and_boot_components() {
        let (device, _directory) = device(MMC);
        let mut mbr = mbr_bytes(&[("boot", 32, 4, false)]);
        mbr[100] ^= 1;
        assert!(device
            .fes_down(&mbr, 0, FesDataType::Mbr)
            .unwrap_err()
            .contains("CRC"));

        let mut boot0 = boot0_bytes(1024);
        boot0[600] ^= 1;
        assert!(device
            .fes_down(&boot0, 0, FesDataType::Boot0)
            .unwrap_err()
            .contains("checksum"));
        assert!(device
            .fes_down(b"toc0.fex", 0, FesDataType::Boot0)
            .unwrap_err()
            .contains("placeholder"));
        assert!(device
            .fes_down(&[0; 1024], 0, FesDataType::Boot0)
            .unwrap_err()
            .contains("magic"));

        let mut uboot = toc1_bytes(1024);
        uboot[36..40].copy_from_slice(&4096u32.to_le_bytes());
        assert!(device
            .fes_down(&uboot, 0, FesDataType::Boot1)
            .unwrap_err()
            .contains("length"));
        assert!(device.fes_down(&[], 0, FesDataType::Dram).is_err());
    }

    #[test]
    fn rejects_writes_outside_of_their_area() {
        let (device, _directory) = device(MMC);
        assert!(device.fes_down(b"x", 32, FesDataType::Flash).is_err());
        let mbr = mbr_bytes(&[("boot", 32, 1, false), ("UDISK", 40, 0, false)]);
        device.fes_down(&mbr, 0, FesDataType::Mbr).unwrap();
        device.fes_down(&[1; 512], 32, FesDataType::Flash).unwrap();
        assert!(device
            .fes_down(&[1; 513], 32, FesDataType::Flash)
            .unwrap_err()
            .contains("exceeds its size"));
        assert!(device.fes_down(b"x", 35, FesDataType::Flash).is_err());
        let last = 100_000 - BACKUP_GPT_SECTORS - 40_960 - 1;
        device
            .fes_down(&[1; 512], last as u32, FesDataType::Flash)
            .unwrap();
        assert!(device
            .fes_down(&[1; 1024], last as u32, FesDataType::Flash)
            .is_err());

        let uboot = toc1_bytes(5 * 1024 * 1024);
        assert!(device.fes_down(&uboot, 0, FesDataType::Boot1).is_err());
        let (nor, _directory) = self::device(NOR);
        let boot0 = boot0_bytes(121 * 512);
        assert!(nor.fes_down(&boot0, 0, FesDataType::Boot0).is_err());
    }

    #[test]
    fn secure_devices_expect_toc0() {
        let (device, _directory) = device(DeviceConfig {
            boot_mode: BOOT_FILE_MODE_TOC,
            ..MMC
        });
        assert!(device
            .fes_down(&boot0_bytes(1024), 0, FesDataType::Boot0)
            .unwrap_err()
            .contains(TOC0_MAGIC));
    }
}
