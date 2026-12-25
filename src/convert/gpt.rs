//! GPT handling for raw image conversion.
//!
//! [`SunxiGpt`] mirrors the vendor U-Boot conversion from a Sunxi MBR to a GPT
//! (`sunxi_mbr_convert_to_gpt`). The remaining helpers rewrite an existing GPT
//! and are only used by the legacy UFS layout.

use std::mem::size_of;

use crate::config::mbr_parser::SunxiMbr;

pub(crate) const SECTOR_SIZE: u64 = 512;
const GPT_SIGNATURE: &[u8; 8] = b"EFI PART";
const GPT_REVISION: u32 = 0x0001_0000;
const GPT_HEADER_SIZE: usize = 92;
const GPT_ENTRY_SIZE: usize = 128;
const GPT_ENTRIES_OFFSET: usize = 2 * SECTOR_SIZE as usize;
const GPT_NAME_OFFSET: usize = 56;
pub(crate) const GPT_MIN_HEADER_SIZE: usize = SECTOR_SIZE as usize + GPT_HEADER_SIZE;

/// Sectors kept free at the end of the disk for the backup entries and header.
pub(crate) const BACKUP_GPT_SECTORS: u64 = 32 + 1;

const DISK_GUID: [u8; 16] = [
    0x88, 0x38, 0x6f, 0xab, 0x9a, 0x56, 0x26, 0x49, 0x96, 0x68, 0x80, 0x94, 0x1d, 0xcb, 0x40, 0xbc,
];
const PARTITION_GUID: [u8; 16] = [
    0x46, 0x55, 0x08, 0xa0, 0x66, 0x41, 0x4a, 0x74, 0xa3, 0x53, 0xfc, 0xa9, 0x27, 0x2b, 0x8e, 0x45,
];
/// EBD0A0A2-B9E5-4433-87C0-68B6B72699C7 in on-disk byte order.
const BASIC_DATA_GUID: [u8; 16] = [
    0xa2, 0xa0, 0xd0, 0xeb, 0xe5, 0xb9, 0x33, 0x44, 0x87, 0xc0, 0x68, 0xb6, 0xb7, 0x26, 0x99, 0xc7,
];
const ATTRIBUTE_READ_ONLY: u64 = 0x6000 << 48;
const ATTRIBUTE_READ_WRITE: u64 = 0x8000 << 48;

#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
struct GptHeaderRaw {
    signature: [u8; 8],
    revision: u32,
    header_size: u32,
    header_crc32: u32,
    reserved: u32,
    my_lba: u64,
    alternate_lba: u64,
    first_usable_lba: u64,
    last_usable_lba: u64,
    disk_guid: [u8; 16],
    partition_entry_lba: u64,
    num_partition_entries: u32,
    size_of_partition_entry: u32,
    partition_entry_crc32: u32,
}

impl GptHeaderRaw {
    fn parse(data: &[u8]) -> Result<Self, String> {
        if data.len() < GPT_MIN_HEADER_SIZE {
            return Err(format!("GPT data is too small: {} bytes", data.len()));
        }
        let mut raw = Self::default();
        unsafe {
            std::ptr::copy_nonoverlapping(
                data[SECTOR_SIZE as usize..].as_ptr(),
                &mut raw as *mut Self as *mut u8,
                size_of::<Self>(),
            );
        }
        if &raw.signature != GPT_SIGNATURE {
            return Err("Invalid GPT signature".to_string());
        }
        if raw.header_size < GPT_HEADER_SIZE as u32 || raw.header_size as usize > GPT_HEADER_SIZE {
            let header_size = raw.header_size;
            return Err(format!("Invalid GPT header size: {header_size}"));
        }
        Ok(raw)
    }

    fn write_at_header_offset(&self, data: &mut [u8]) -> Result<(), String> {
        if data.len() < GPT_MIN_HEADER_SIZE {
            return Err(format!("GPT data is too small: {} bytes", data.len()));
        }
        unsafe {
            std::ptr::copy_nonoverlapping(
                self as *const Self as *const u8,
                data[SECTOR_SIZE as usize..].as_mut_ptr(),
                size_of::<Self>(),
            );
        }
        Ok(())
    }

    fn update_crc32(&mut self) {
        self.header_crc32 = 0;
        let bytes = unsafe {
            std::slice::from_raw_parts(self as *const Self as *const u8, size_of::<Self>())
        };
        self.header_crc32 = crc32fast::hash(bytes);
    }

    fn partition_entry_sectors(&self) -> Result<u64, String> {
        let bytes = u64::from(self.num_partition_entries)
            .checked_mul(u64::from(self.size_of_partition_entry))
            .ok_or_else(|| "GPT partition entry size overflows u64".to_string())?;
        Ok(bytes.div_ceil(SECTOR_SIZE))
    }
}

/// Backup GPT placed at the end of the disk.
#[derive(Debug)]
pub(crate) struct BackupGpt {
    pub(crate) entries_lba: u64,
    pub(crate) entries: Vec<u8>,
    pub(crate) header_lba: u64,
    pub(crate) header: Vec<u8>,
}

/// GPT generated from a Sunxi MBR.
#[derive(Debug)]
pub(crate) struct SunxiGpt {
    /// Protective MBR, primary header and entries, padded to whole sectors.
    pub(crate) primary: Vec<u8>,
    pub(crate) last_usable_lba: u64,
    pub(crate) backup: Option<BackupGpt>,
}

/// Convert a Sunxi MBR into a GPT.
///
/// `lba_offset` is added to every partition address and `total_sectors` is the
/// size of the address space described by the table. SPI NOR has no room for a
/// backup GPT, so `with_backup` lets the last partition use the whole space.
///
/// Unlike the vendor code the last partition keeps its `UDISK` name and the
/// header's reserved field stays zero, because the final name is a U-Boot build
/// option. U-Boot versions that support it finish the rename on first boot.
pub(crate) fn build_from_sunxi_mbr(
    mbr: &SunxiMbr,
    lba_offset: u64,
    total_sectors: u64,
    with_backup: bool,
) -> Result<SunxiGpt, String> {
    let first = mbr
        .partitions
        .first()
        .ok_or_else(|| "Sunxi MBR contains no partitions".to_string())?;
    let reserved = if with_backup { BACKUP_GPT_SECTORS } else { 0 };
    let last_usable_lba = total_sectors
        .checked_sub(reserved + 1)
        .ok_or_else(|| "Storage is too small for a GPT".to_string())?;

    let entries_size = mbr.partitions.len() * GPT_ENTRY_SIZE;
    let mut primary =
        vec![0u8; (GPT_ENTRIES_OFFSET + entries_size).next_multiple_of(SECTOR_SIZE as usize)];
    write_protective_mbr(&mut primary);

    let last_index = mbr.partitions.len() - 1;
    let mut previous_end = 0;
    for (index, partition) in mbr.partitions.iter().enumerate() {
        let overflow = || format!("Partition {} range overflows u64", partition.name);
        let start = partition
            .address()
            .checked_add(lba_offset)
            .ok_or_else(overflow)?;
        let declared_end = start.checked_add(partition.length()).ok_or_else(overflow)?;
        if start < previous_end {
            return Err(format!(
                "Partition {} overlaps the previous partition",
                partition.name
            ));
        }
        if start > last_usable_lba || declared_end > last_usable_lba + 1 {
            return Err(format!(
                "Partition {} does not fit: it needs sectors {start}..{declared_end}, \
                 but the last usable sector is {last_usable_lba}",
                partition.name
            ));
        }
        let end = if index == last_index {
            last_usable_lba + 1
        } else {
            declared_end
        };
        if end == start {
            return Err(format!("Partition {} is empty", partition.name));
        }
        previous_end = end;

        let offset = GPT_ENTRIES_OFFSET + index * GPT_ENTRY_SIZE;
        let entry = &mut primary[offset..offset + GPT_ENTRY_SIZE];
        let mut guid = PARTITION_GUID;
        guid[15] = guid[15].wrapping_add(index as u8);
        let attributes = if partition.ro == 1 {
            ATTRIBUTE_READ_ONLY
        } else {
            ATTRIBUTE_READ_WRITE
        };
        entry[..16].copy_from_slice(&BASIC_DATA_GUID);
        entry[16..32].copy_from_slice(&guid);
        entry[32..40].copy_from_slice(&start.to_le_bytes());
        entry[40..48].copy_from_slice(&(end - 1).to_le_bytes());
        entry[48..56].copy_from_slice(&attributes.to_le_bytes());
        for (slot, unit) in entry[GPT_NAME_OFFSET..]
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(partition.name.encode_utf16())
        {
            slot.copy_from_slice(&unit.to_le_bytes());
        }
    }

    let entries = &primary[GPT_ENTRIES_OFFSET..];
    let mut header = GptHeaderRaw {
        signature: *GPT_SIGNATURE,
        revision: GPT_REVISION,
        header_size: GPT_HEADER_SIZE as u32,
        my_lba: 1,
        alternate_lba: total_sectors - 1,
        first_usable_lba: first.address() + lba_offset,
        last_usable_lba,
        disk_guid: DISK_GUID,
        partition_entry_lba: 2,
        num_partition_entries: mbr.partitions.len() as u32,
        size_of_partition_entry: GPT_ENTRY_SIZE as u32,
        partition_entry_crc32: crc32fast::hash(&entries[..entries_size]),
        ..GptHeaderRaw::default()
    };
    let entries = entries.to_vec();
    header.update_crc32();
    header.write_at_header_offset(&mut primary)?;

    let backup = if with_backup {
        header.my_lba = total_sectors - 1;
        header.alternate_lba = 1;
        header.partition_entry_lba = last_usable_lba + 1;
        header.update_crc32();
        let mut sectors = vec![0u8; 2 * SECTOR_SIZE as usize];
        header.write_at_header_offset(&mut sectors)?;
        Some(BackupGpt {
            entries_lba: last_usable_lba + 1,
            entries,
            header_lba: total_sectors - 1,
            header: sectors.split_off(SECTOR_SIZE as usize),
        })
    } else {
        None
    };

    Ok(SunxiGpt {
        primary,
        last_usable_lba,
        backup,
    })
}

fn write_protective_mbr(data: &mut [u8]) {
    const RECORD: [u8; 16] = [
        0x00, 0x00, 0x02, 0x00, 0xee, 0xff, 0xff, 0xff, 0x01, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff,
        0xff,
    ];
    data[446..462].copy_from_slice(&RECORD);
    data[510..512].copy_from_slice(&[0x55, 0xaa]);
}

fn target_lbas(header: &GptHeaderRaw, total_size_bytes: u64) -> Result<(u64, u64), String> {
    let total_sectors = total_size_bytes / SECTOR_SIZE;
    let entries = header.partition_entry_sectors()?;
    let backup_lba = total_sectors
        .checked_sub(1)
        .ok_or_else(|| "GPT target size is too small".to_string())?;
    let last_usable_lba = backup_lba
        .checked_sub(entries + 1)
        .ok_or_else(|| "GPT target size is too small for partition entries".to_string())?;
    Ok((backup_lba, last_usable_lba))
}

pub(crate) fn modify_primary(data: &mut [u8], total_size_bytes: u64) -> Result<u64, String> {
    let mut header = GptHeaderRaw::parse(data)?;
    let (backup_lba, last_usable_lba) = target_lbas(&header, total_size_bytes)?;
    if last_usable_lba < header.last_usable_lba {
        header.last_usable_lba = last_usable_lba;
        header.alternate_lba = backup_lba;
        header.update_crc32();
        header.write_at_header_offset(data)?;
    }
    Ok(header.last_usable_lba)
}

pub(crate) fn modify_backup(
    backup_data: &mut [u8],
    total_size_bytes: u64,
    primary_data: &[u8],
) -> Result<(), String> {
    let primary = GptHeaderRaw::parse(primary_data)?;
    let (backup_lba, last_usable_lba) = target_lbas(&primary, total_size_bytes)?;
    let mut backup = primary;
    backup.my_lba = backup_lba;
    backup.alternate_lba = 1;
    backup.last_usable_lba = last_usable_lba;
    backup.partition_entry_lba = backup_lba
        .checked_sub(primary.partition_entry_sectors()?)
        .ok_or_else(|| "GPT target size is too small for backup entries".to_string())?;
    backup.update_crc32();
    backup.write_at_header_offset(backup_data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::mbr_bytes;

    fn mbr(partitions: &[(&str, u64, u64, bool)]) -> SunxiMbr {
        SunxiMbr::parse(&mbr_bytes(partitions)).unwrap()
    }

    fn assert_header_crc(sector: &[u8]) {
        let mut header = sector[..GPT_HEADER_SIZE].to_vec();
        let stored = u32::from_le_bytes(header[16..20].try_into().unwrap());
        header[16..20].fill(0);
        assert_eq!(crc32fast::hash(&header), stored);
    }

    fn u64_at(data: &[u8], offset: usize) -> u64 {
        u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
    }

    #[test]
    fn rejects_short_and_invalid_gpt_data() {
        assert!(modify_primary(&mut [], 1024 * 1024).is_err());
        let mut invalid = vec![0; GPT_MIN_HEADER_SIZE];
        assert!(modify_primary(&mut invalid, 1024 * 1024).is_err());
    }

    #[test]
    fn mmc_table_offsets_partitions_and_has_a_backup() {
        let mbr = mbr(&[("boot", 32768, 100, true), ("UDISK", 32868, 0, false)]);
        let gpt = build_from_sunxi_mbr(&mbr, 40960, 100_000, true).unwrap();

        assert_eq!(gpt.last_usable_lba, 99_966);
        assert_eq!(&gpt.primary[510..512], &[0x55, 0xaa]);
        let header = &gpt.primary[512..1024];
        assert_header_crc(header);
        assert_eq!(u64_at(header, 24), 1);
        assert_eq!(u64_at(header, 32), 99_999);
        assert_eq!(u64_at(header, 40), 73_728);

        let boot = &gpt.primary[1024..1152];
        assert_eq!((u64_at(boot, 32), u64_at(boot, 40)), (73_728, 73_827));
        assert_eq!(u64_at(boot, 48), ATTRIBUTE_READ_ONLY);
        assert_eq!(&boot[56..64], b"b\0o\0o\0t\0");
        let udisk = &gpt.primary[1152..1280];
        assert_eq!((u64_at(udisk, 32), u64_at(udisk, 40)), (73_828, 99_966));
        assert_eq!(u64_at(udisk, 48), ATTRIBUTE_READ_WRITE);

        let backup = gpt.backup.unwrap();
        assert_eq!((backup.entries_lba, backup.header_lba), (99_967, 99_999));
        assert_header_crc(&backup.header);
        assert_eq!(u64_at(&backup.header, 24), 99_999);
        assert_eq!(u64_at(&backup.header, 32), 1);
        assert_eq!(u64_at(&backup.header, 72), 99_967);
        assert_eq!(&backup.entries[..256], &gpt.primary[1024..1280]);
    }

    #[test]
    fn nor_table_uses_the_whole_logical_space_without_a_backup() {
        let mbr = mbr(&[("env", 32, 128, false), ("UDISK", 160, 0, false)]);
        let gpt = build_from_sunxi_mbr(&mbr, 0, 61_472, false).unwrap();
        assert_eq!(gpt.last_usable_lba, 61_471);
        assert!(gpt.backup.is_none());
        assert_eq!(u64_at(&gpt.primary, 1024 + 32), 32);
    }

    #[test]
    fn rejects_empty_overlapping_and_oversized_tables() {
        assert!(build_from_sunxi_mbr(&mbr(&[]), 0, 1000, true).is_err());
        assert!(build_from_sunxi_mbr(&mbr(&[("a", 32, 10, false)]), 0, 10, true).is_err());
        let overlap = mbr(&[("a", 32, 10, false), ("b", 40, 10, false)]);
        assert!(build_from_sunxi_mbr(&overlap, 0, 1000, true).is_err());
        let large = mbr(&[("a", 32, 1000, false)]);
        assert!(build_from_sunxi_mbr(&large, 0, 1000, true)
            .unwrap_err()
            .contains("does not fit"));
        let empty = mbr(&[("a", 32, 0, false), ("b", 32, 10, false)]);
        assert!(build_from_sunxi_mbr(&empty, 0, 1000, true).is_err());
    }
}
