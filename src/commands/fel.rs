//! Low-level access to devices in FEL (USB Boot) mode

use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

use anyhow::{bail, ensure, Context as _};
use indicatif::{ProgressBar, ProgressStyle};
use libefex::{payloads, Context, DeviceMode, PayloadArch};

use crate::cli::{FelArch, FelCommand};
use crate::flash::protocol::FelOps;

const CHUNK_SIZE: usize = 64 * 1024;
const ADDRESS_SPACE: u64 = 1 << 32;

/// 32-bit register access by code that runs on the device. Plain FEL transfers
/// copy bytes, which many registers do not accept.
trait RegisterOps: FelOps {
    fn read32(&self, arch: FelArch, addr: u32) -> Result<u32, String>;
    fn write32(&self, arch: FelArch, addr: u32, value: u32) -> Result<(), String>;
}

impl RegisterOps for Context {
    fn read32(&self, arch: FelArch, addr: u32) -> Result<u32, String> {
        payloads::init(arch.into())
            .and_then(|()| payloads::readl(self, addr))
            .map_err(|error| error.to_string())
    }

    fn write32(&self, arch: FelArch, addr: u32, value: u32) -> Result<(), String> {
        payloads::init(arch.into())
            .and_then(|()| payloads::writel(self, value, addr))
            .map_err(|error| error.to_string())
    }
}

impl From<FelArch> for PayloadArch {
    fn from(arch: FelArch) -> Self {
        match arch {
            FelArch::Arm32 => Self::Arm32,
            FelArch::Riscv => Self::Riscv,
        }
    }
}

/// What the device reported about itself.
struct DeviceInfo {
    id: u32,
    firmware: u32,
    scratchpad: u32,
}

pub async fn execute(bus: Option<u8>, port: Option<u8>, command: FelCommand) -> anyhow::Result<()> {
    let devices: Vec<_> = Context::scan_usb_devices()?
        .into_iter()
        .map(|device| (device.bus, device.port))
        .collect();
    let (bus, port) = select_device(&devices, bus, port)?;

    let mut context = Context::new();
    context.scan_usb_device_at(bus, port)?;
    context.usb_init()?;
    context.efex_init()?;
    if context.get_device_mode() != DeviceMode::Fel {
        bail!(
            "The device is in {} mode, but this command needs FEL mode",
            context.get_device_mode_str()
        );
    }
    // SAFETY: `context` was initialized above and outlives the reference.
    let response = unsafe { &(*context.as_ptr()).resp };
    let info = DeviceInfo {
        id: response.id,
        firmware: response.firmware,
        scratchpad: response.data_start_address,
    };
    run(&context, &info, command, &mut std::io::stdout())
}

/// Find the only device that matches the given location.
fn select_device(
    devices: &[(u8, u8)],
    bus: Option<u8>,
    port: Option<u8>,
) -> anyhow::Result<(u8, u8)> {
    let matching: Vec<_> = devices
        .iter()
        .copied()
        .filter(|device| bus.is_none_or(|bus| bus == device.0))
        .filter(|device| port.is_none_or(|port| port == device.1))
        .collect();
    match matching.as_slice() {
        [] => bail!("No matching device found"),
        [device] => Ok(*device),
        _ => {
            let list: Vec<_> = matching
                .iter()
                .map(|(bus, port)| format!("--bus {bus} --port {port}"))
                .collect();
            bail!("Several devices found, select one of: {}", list.join(", "))
        }
    }
}

fn run(
    ops: &dyn RegisterOps,
    info: &DeviceInfo,
    command: FelCommand,
    output: &mut dyn Write,
) -> anyhow::Result<()> {
    match command {
        FelCommand::Version => {
            writeln!(output, "ID:         0x{:08x}", info.id)?;
            writeln!(output, "Firmware:   0x{:08x}", info.firmware)?;
            writeln!(output, "Scratchpad: 0x{:08x}", info.scratchpad)?;
        }
        FelCommand::Hexdump { address, length } => {
            let mut line_address = address;
            read_memory(ops, address, length, |data| {
                for line in data.chunks(16) {
                    writeln!(output, "{}", hexdump_line(line_address, line))?;
                    line_address = line_address.wrapping_add(16);
                }
                Ok(())
            })?;
        }
        FelCommand::Dump { address, length } => {
            read_memory(ops, address, length, |data| Ok(output.write_all(data)?))?;
        }
        FelCommand::Read {
            address,
            length,
            file,
        } => read_to_file(ops, address, length, &file)?,
        FelCommand::Write { address, file } => write_from_file(ops, address, &file)?,
        FelCommand::Exec { address } => ops.fel_exec(address).map_err(anyhow::Error::msg)?,
        FelCommand::Read32 { address, arch } => {
            check_alignment(address)?;
            let value = ops
                .read32(arch, address)
                .map_err(anyhow::Error::msg)
                .with_context(|| format!("Failed to read the register at 0x{address:08x}"))?;
            writeln!(output, "0x{value:08x}")?;
        }
        FelCommand::Write32 {
            address,
            value,
            arch,
        } => {
            check_alignment(address)?;
            ops.write32(arch, address, value)
                .map_err(anyhow::Error::msg)
                .with_context(|| format!("Failed to write the register at 0x{address:08x}"))?;
        }
    }
    output.flush()?;
    Ok(())
}

fn check_alignment(address: u32) -> anyhow::Result<()> {
    ensure!(
        address.is_multiple_of(4),
        "Address 0x{address:08x} is not aligned to 4 bytes"
    );
    Ok(())
}

fn check_range(address: u32, length: u64) -> anyhow::Result<()> {
    ensure!(length > 0, "Nothing to transfer");
    ensure!(
        u64::from(address) + length <= ADDRESS_SPACE,
        "0x{length:x} bytes at 0x{address:08x} exceed the 32-bit address space"
    );
    Ok(())
}

fn read_memory(
    ops: &dyn RegisterOps,
    address: u32,
    length: u32,
    mut consume: impl FnMut(&[u8]) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    check_range(address, length.into())?;
    let mut buffer = vec![0; CHUNK_SIZE.min(length as usize)];
    let mut done = 0;
    while done < length {
        let amount = buffer.len().min((length - done) as usize);
        ops.fel_read(address + done, &mut buffer[..amount])
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("Failed to read memory at 0x{:08x}", address + done))?;
        consume(&buffer[..amount])?;
        done += amount as u32;
    }
    Ok(())
}

fn read_to_file(
    ops: &dyn RegisterOps,
    address: u32,
    length: u32,
    path: &Path,
) -> anyhow::Result<()> {
    let progress = transfer_progress(length.into());
    // Created with the first data, so an unreadable address keeps an existing file.
    let mut file = None;
    read_memory(ops, address, length, |data| {
        let file = match &mut file {
            Some(file) => file,
            None => file.insert(
                File::create(path)
                    .with_context(|| format!("Failed to create {}", path.display()))?,
            ),
        };
        file.write_all(data)
            .with_context(|| format!("Failed to write {}", path.display()))?;
        progress.inc(data.len() as u64);
        Ok(())
    })?;
    progress.finish();
    Ok(())
}

fn write_from_file(ops: &dyn RegisterOps, address: u32, path: &Path) -> anyhow::Result<()> {
    let mut file =
        File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
    let length = file.metadata()?.len();
    check_range(address, length)?;
    let progress = transfer_progress(length);
    let mut buffer = vec![0; CHUNK_SIZE.min(length as usize)];
    let mut done = 0;
    while done < length {
        let amount = (buffer.len() as u64).min(length - done) as usize;
        file.read_exact(&mut buffer[..amount])
            .with_context(|| format!("Failed to read {}", path.display()))?;
        let target = address + done as u32;
        ops.fel_write(target, &buffer[..amount])
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("Failed to write memory at 0x{target:08x}"))?;
        done += amount as u64;
        progress.inc(amount as u64);
    }
    progress.finish();
    Ok(())
}

fn transfer_progress(length: u64) -> ProgressBar {
    let style = ProgressStyle::with_template("[{bar:40}] {bytes}/{total_bytes} {bytes_per_sec}")
        .unwrap_or_else(|_| ProgressStyle::default_bar());
    ProgressBar::new(length).with_style(style)
}

fn hexdump_line(address: u32, data: &[u8]) -> String {
    let hex: String = data.iter().map(|byte| format!("{byte:02x} ")).collect();
    let text: String = data
        .iter()
        .map(|&byte| match byte {
            0x20..=0x7e => byte as char,
            _ => '.',
        })
        .collect();
    format!("{address:08x}: {hex:<48} {text}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::temp_dir;
    use std::cell::RefCell;
    use std::fs;

    const INFO: DeviceInfo = DeviceInfo {
        id: 0x0018_5900,
        firmware: 1,
        scratchpad: 0x7e00,
    };

    /// Flat memory starting at address zero.
    struct Memory {
        bytes: RefCell<Vec<u8>>,
        executed: RefCell<Vec<u32>>,
        archs: RefCell<Vec<FelArch>>,
    }

    impl Memory {
        fn new(size: usize) -> Self {
            let bytes = (0..size).map(|index| (index % 251) as u8).collect();
            Self {
                bytes: RefCell::new(bytes),
                executed: RefCell::default(),
                archs: RefCell::default(),
            }
        }
    }

    impl FelOps for Memory {
        fn fel_exec(&self, addr: u32) -> Result<(), String> {
            self.executed.borrow_mut().push(addr);
            Ok(())
        }

        fn fel_read(&self, addr: u32, buf: &mut [u8]) -> Result<(), String> {
            let start = addr as usize;
            let bytes = self.bytes.borrow();
            let data = bytes.get(start..start + buf.len()).ok_or("bad address")?;
            buf.copy_from_slice(data);
            Ok(())
        }

        fn fel_write(&self, addr: u32, buf: &[u8]) -> Result<(), String> {
            let start = addr as usize;
            self.bytes
                .borrow_mut()
                .get_mut(start..start + buf.len())
                .ok_or("bad address")?
                .copy_from_slice(buf);
            Ok(())
        }
    }

    impl RegisterOps for Memory {
        fn read32(&self, arch: FelArch, addr: u32) -> Result<u32, String> {
            self.archs.borrow_mut().push(arch);
            let mut word = [0; 4];
            self.fel_read(addr, &mut word)?;
            Ok(u32::from_le_bytes(word))
        }

        fn write32(&self, arch: FelArch, addr: u32, value: u32) -> Result<(), String> {
            self.archs.borrow_mut().push(arch);
            self.fel_write(addr, &value.to_le_bytes())
        }
    }

    fn run_text(memory: &Memory, command: FelCommand) -> anyhow::Result<String> {
        let mut output = Vec::new();
        run(memory, &INFO, command, &mut output)?;
        Ok(String::from_utf8(output).unwrap())
    }

    #[test]
    fn selects_exactly_one_device() {
        let devices = [(1, 2), (1, 3), (2, 3)];
        assert_eq!(select_device(&devices[..1], None, None).unwrap(), (1, 2));
        assert_eq!(select_device(&devices, Some(2), None).unwrap(), (2, 3));
        assert_eq!(select_device(&devices, Some(1), Some(3)).unwrap(), (1, 3));
        assert!(select_device(&devices, None, Some(3))
            .unwrap_err()
            .to_string()
            .contains("--bus 1 --port 3, --bus 2 --port 3"));
        assert!(select_device(&devices, Some(9), None).is_err());
        assert!(select_device(&[], None, None).is_err());
    }

    #[test]
    fn version_shows_what_the_device_reported() {
        let text = run_text(&Memory::new(64), FelCommand::Version).unwrap();
        assert!(text.contains("0x00185900") && text.contains("0x00007e00"));
    }

    #[test]
    fn registers_are_accessed_with_the_selected_architecture() {
        let memory = Memory::new(64);
        let write = |address| FelCommand::Write32 {
            address,
            value: 0xcafe_f00d,
            arch: FelArch::Riscv,
        };
        let read = |address| FelCommand::Read32 {
            address,
            arch: FelArch::Arm32,
        };
        run_text(&memory, write(8)).unwrap();
        assert_eq!(run_text(&memory, read(8)).unwrap(), "0xcafef00d\n");
        for command in [write(6), read(6)] {
            let error = run_text(&memory, command).unwrap_err().to_string();
            assert!(error.contains("not aligned"));
        }
        assert_eq!(*memory.archs.borrow(), [FelArch::Riscv, FelArch::Arm32]);
    }

    #[test]
    fn executes_code_and_dumps_memory() {
        let memory = Memory::new(64);
        let exec = FelCommand::Exec { address: 0x40 };
        run_text(&memory, exec).unwrap();
        assert_eq!(*memory.executed.borrow(), [0x40]);
        let dump = FelCommand::Hexdump {
            address: 0x20,
            length: 18,
        };
        assert_eq!(
            run_text(&memory, dump).unwrap(),
            "00000020: 20 21 22 23 24 25 26 27 28 29 2a 2b 2c 2d 2e 2f   !\"#$%&'()*+,-./\n\
             00000030: 30 31                                            01\n"
        );
    }

    #[test]
    fn files_are_transferred_in_chunks() {
        let directory = temp_dir("fel-files");
        let path = directory.path().join("memory.bin");
        let size = 2 * CHUNK_SIZE + 100;
        let memory = Memory::new(size + 16);
        let read = FelCommand::Read {
            address: 16,
            length: size as u32,
            file: path.clone(),
        };
        run_text(&memory, read).unwrap();
        let data = fs::read(&path).unwrap();
        assert_eq!(data, memory.bytes.borrow()[16..]);

        let target = Memory::new(size + 16);
        target.bytes.borrow_mut().fill(0);
        let write = FelCommand::Write {
            address: 8,
            file: path.clone(),
        };
        run_text(&target, write).unwrap();
        assert_eq!(target.bytes.borrow()[8..8 + size], data);
        assert!(target.bytes.borrow()[8 + size..].iter().all(|b| *b == 0));

        let mut dumped = Vec::new();
        let dump = FelCommand::Dump {
            address: 16,
            length: size as u32,
        };
        run(&memory, &INFO, dump, &mut dumped).unwrap();
        assert_eq!(dumped, data);
    }

    #[test]
    fn invalid_transfers_keep_existing_files() {
        let directory = temp_dir("fel-errors");
        let path = directory.path().join("memory.bin");
        fs::write(&path, b"previous").unwrap();
        let memory = Memory::new(64);
        for (address, length) in [(0, 0), (u32::MAX, 2), (4096, 4)] {
            let read = FelCommand::Read {
                address,
                length,
                file: path.clone(),
            };
            assert!(run_text(&memory, read).is_err());
        }
        assert_eq!(fs::read(&path).unwrap(), b"previous");

        fs::write(&path, b"").unwrap();
        let write = FelCommand::Write {
            address: 0,
            file: path,
        };
        assert!(run_text(&memory, write).is_err());
        assert!(check_range(0xffff_0000, 0x1_0000).is_ok());
    }
}
