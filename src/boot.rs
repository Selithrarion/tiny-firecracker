use crate::guest_memory::GuestMemory;
use anyhow::Result;
use std::fs;
use std::path::Path;

use thiserror::Error;

#[derive(Error, Debug)]
pub enum BootError {
    #[error("failed to read kernel file {0}: {1}")]
    KernelRead(String, #[source] std::io::Error),
    #[error("kernel file is too large: kernel_size={kernel_size}, mem_size={mem_size}")]
    KernelTooLarge { kernel_size: usize, mem_size: usize },
    #[error("invalid bzImage header: {0}")]
    InvalidBzImage(String),
}

const KERNEL_LOAD_ADDR: u64 = 0x10_0000; // 1 MiB
const ZERO_PAGE_ADDR: u64 = 0x7000;
const ZERO_PAGE_SIZE: usize = 4096;
const LINUX_BOOT_HDR_MAGIC: u32 = 0x53726448; // "HdrS"

// TODO: add  e820_map

#[allow(dead_code)]
#[derive(Clone, Copy)]
pub struct KernelLoadResult {
    pub entry_addr: u64,
    pub kernel_size: u64,
    pub boot_params_addr: Option<u64>,
}

pub fn load_kernel(
    kernel_path: &Path,
    guest_mem: &GuestMemory,
    boot_args: Option<&str>,
) -> Result<KernelLoadResult, BootError> {
    let kernel_data = fs::read(kernel_path)
        .map_err(|e| BootError::KernelRead(kernel_path.to_string_lossy().to_string(), e))?;
    log::info!(
        "[boot]: kernel file {:?}, size: {} bytes",
        kernel_path,
        kernel_data.len()
    );

    if kernel_data.len() + KERNEL_LOAD_ADDR as usize > guest_mem.size {
        return Err(BootError::KernelTooLarge {
            kernel_size: kernel_data.len(),
            mem_size: guest_mem.size,
        });
    }

    if is_bzimage(&kernel_data) {
        load_bzimage(&kernel_data, guest_mem, boot_args)
    } else {
        load_raw_binary(&kernel_data, guest_mem)
    }
}
fn is_bzimage(data: &[u8]) -> bool {
    if data.len() < 0x206 {
        return false;
    }
    let magic = u32::from_le_bytes([data[0x202], data[0x203], data[0x204], data[0x205]]);
    magic == LINUX_BOOT_HDR_MAGIC
}
fn load_bzimage(
    data: &[u8],
    guest_mem: &GuestMemory,
    boot_args: Option<&str>,
) -> Result<KernelLoadResult, BootError> {
    log::info!("[boot]: detected Linux bzImage");
    let setup_sects = if data[0x1f1] == 0 {
        4
    } else {
        data[0x1f1] as usize
    };
    let setup_size = (setup_sects + 1) * 512; // +1 for boot sector
    if setup_size >= data.len() {
        return Err(BootError::InvalidBzImage(format!(
            "setup_size {} is larger than file size {}",
            setup_size,
            data.len()
        )));
    }

    let kernel_payload = &data[setup_size..];
    let setup_header = &data[..setup_size];
    log::info!(
        "[boot]: setup sectors: {}, setup size: {}, kernel payload: {} bytes",
        setup_sects,
        setup_size,
        kernel_payload.len()
    );

    let mem_slice = guest_mem.as_slice();
    mem_slice[ZERO_PAGE_ADDR as usize..ZERO_PAGE_ADDR as usize + ZERO_PAGE_SIZE].fill(0);

    let header_copy_len = setup_size.min(ZERO_PAGE_SIZE);
    mem_slice[ZERO_PAGE_ADDR as usize..ZERO_PAGE_ADDR as usize + header_copy_len]
        .copy_from_slice(&setup_header[..header_copy_len]);

    mem_slice[ZERO_PAGE_ADDR as usize + 0x210] = 0xff; // undefined loader
    mem_slice[ZERO_PAGE_ADDR as usize + 0x211] |= 0x01; // LOADED_HIGH

    let cmdline_addr: u64 = 0x20000; // place cmdline at 128KB
    let cmdline_bytes = (cmdline_addr as u32).to_le_bytes();
    mem_slice[ZERO_PAGE_ADDR as usize + 0x228..ZERO_PAGE_ADDR as usize + 0x22c]
        .copy_from_slice(&cmdline_bytes);

    let cmdline = boot_args.unwrap_or("console=ttyS0 console=hvc0 reboot=k panic=1 pci=off");
    let cmdline_with_null = format!("{}\0", cmdline);
    mem_slice[cmdline_addr as usize..cmdline_addr as usize + cmdline_with_null.len()]
        .copy_from_slice(cmdline_with_null.as_bytes());
    log::info!("[boot]: boot args: {:?}", cmdline);

    mem_slice[KERNEL_LOAD_ADDR as usize..KERNEL_LOAD_ADDR as usize + kernel_payload.len()]
        .copy_from_slice(kernel_payload);
    log::info!(
        "[boot]: kernel loaded at {:#x}, entry point at {:#x}, zero page at {:#x}",
        KERNEL_LOAD_ADDR,
        KERNEL_LOAD_ADDR,
        ZERO_PAGE_ADDR
    );

    Ok(KernelLoadResult {
        entry_addr: KERNEL_LOAD_ADDR,
        kernel_size: kernel_payload.len() as u64,
        boot_params_addr: Some(ZERO_PAGE_ADDR),
    })
}
fn load_raw_binary(data: &[u8], guest_mem: &GuestMemory) -> Result<KernelLoadResult, BootError> {
    log::info!("[boot]: loading as raw binary");
    let mem_slice = guest_mem.as_slice();
    mem_slice[KERNEL_LOAD_ADDR as usize..KERNEL_LOAD_ADDR as usize + data.len()]
        .copy_from_slice(data);
    log::info!(
        "[boot]: raw kernel loaded at {:#x}, size: {} bytes",
        KERNEL_LOAD_ADDR,
        data.len()
    );
    Ok(KernelLoadResult {
        entry_addr: KERNEL_LOAD_ADDR,
        kernel_size: data.len() as u64,
        boot_params_addr: None,
    })
}
