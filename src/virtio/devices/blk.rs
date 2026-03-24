use crate::api::Drive;
use crate::guest_memory::GuestMemory;
use crate::virtio::irq::IrqTrigger;
use crate::virtio::queue::Queue;
use crate::virtio::queue::{VirtioVringDesc, VirtioVringUsedElem};
use crate::virtio::{VirtioDevice, VirtioDeviceType};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Arc;
use std::sync::atomic::AtomicU16;
use tokio::io::unix::AsyncFd;
use tokio::sync::Mutex;
use tokio::task::{JoinHandle, spawn_blocking};
use tokio_util::sync::CancellationToken;

const VIRTIO_BLK_F_RO: u64 = 5;
const VIRTIO_BLK_F_CONFIG_WCE: u64 = 11;

const SECTOR_SIZE: u64 = 512;
mod regs {
    pub const BLK_CAPACITY_LOW: u64 = 0x100;
    pub const BLK_CAPACITY_HIGH: u64 = 0x104;
}

mod req {
    pub const VIRTIO_BLK_T_IN: u32 = 0; // read
    pub const VIRTIO_BLK_T_OUT: u32 = 1; // write
    pub const VIRTIO_BLK_T_FLUSH: u32 = 4;

    #[repr(C)]
    #[derive(Debug, Copy, Clone, Default)]
    pub struct VirtioBlkReq {
        pub req_type: u32,
        pub reserved: u32,
        pub sector: u64,
    }
}

pub struct VirtioBlock {
    pub irq_trigger: Arc<IrqTrigger>,
    pub queues: Vec<Queue>,
    queue_sel: u32,
    features: u64,
    guest_memory: Option<Arc<GuestMemory>>,
    disk_image: Arc<Mutex<File>>,
    worker_handle: Option<JoinHandle<Result<()>>>,
}

#[async_trait]
impl VirtioDevice for VirtioBlock {
    fn device_type(&self) -> VirtioDeviceType {
        VirtioDeviceType::Block
    }

    fn num_queues(&self) -> usize {
        1
    }

    fn activate(&mut self) -> Result<()> {
        // TODO: not sure, activation logic is in the device manager
        log::info!("[virtio-blk]: device activated");
        Ok(())
    }

    fn set_guest_memory(&mut self, mem: Arc<GuestMemory>) {
        self.guest_memory = Some(mem);
    }

    fn worker_handle(&mut self) -> &mut Option<JoinHandle<Result<()>>> {
        &mut self.worker_handle
    }

    fn irq_trigger(&self) -> &Arc<IrqTrigger> {
        &self.irq_trigger
    }

    fn queues(&self) -> &Vec<Queue> {
        &self.queues
    }

    fn set_worker_handle(&mut self, handle: JoinHandle<Result<()>>) {
        self.worker_handle = Some(handle);
    }

    fn get_features(&self) -> u64 {
        self.features
    }

    fn set_features(&mut self, features: u64) {
        self.features = features;
    }

    fn get_queues(&mut self) -> &mut Vec<Queue> {
        &mut self.queues
    }

    fn set_queue_sel(&mut self, val: u32) {
        self.queue_sel = val;
    }

    fn get_queue_sel(&self) -> u32 {
        self.queue_sel
    }

    async fn read_device_config(&self, offset: u64) -> u32 {
        match offset {
            regs::BLK_CAPACITY_LOW => self.get_capacity_low(),
            regs::BLK_CAPACITY_HIGH => self.get_capacity_high(),
            _ => {
                log::warn!(
                    "[virtio-blk]: unhandled read from device config space at offset {:#x}",
                    offset
                );
                0
            }
        }
    }

    async fn write_device_config(&mut self, offset: u64, value: u32) {
        log::warn!(
            "[virtio-blk]: unhandled write to device config space at offset {:#x}, value: {:#x}",
            offset,
            value
        );
    }
}

impl VirtioBlock {
    fn get_capacity_low(&self) -> u32 {
        let capacity_bytes = self
            .disk_image
            .blocking_lock()
            .metadata()
            .map(|m| m.len())
            .unwrap_or(0);
        (capacity_bytes & 0xFFFFFFFF) as u32
    }

    fn get_capacity_high(&self) -> u32 {
        let capacity_bytes = self
            .disk_image
            .as_ref()
            .blocking_lock()
            .metadata()
            .map(|m| m.len())
            .unwrap_or(0);
        (capacity_bytes >> 32) as u32
    }
}

impl VirtioBlock {
    pub fn new(drive: Drive) -> Result<Self> {
        let mut features = 1 << VIRTIO_BLK_F_CONFIG_WCE;
        if drive.is_read_only {
            features |= 1 << VIRTIO_BLK_F_RO;
        }

        let disk_image = Arc::new(Mutex::new(
            std::fs::OpenOptions::new()
                .read(true)
                .write(!drive.is_read_only)
                .open(drive.path_on_host)?,
        ));

        Ok(VirtioBlock {
            irq_trigger: Arc::new(IrqTrigger::new()?),
            queues: vec![Queue::new(256)],
            queue_sel: 0,
            features,
            guest_memory: None,
            disk_image,
            worker_handle: None,
        })
    }

    pub fn spawn_worker(
        device_arc: Arc<Mutex<VirtioBlock>>,
        cancel_token: CancellationToken,
    ) -> JoinHandle<Result<()>> {
        tokio::spawn(virtio_block_worker_task(device_arc, cancel_token))
    }
}

async fn virtio_block_worker_task(
    device_arc: Arc<Mutex<VirtioBlock>>,
    cancel_token: CancellationToken,
) -> Result<()> {
    log::info!("[virtio-blk-worker]: worker task started");

    let async_kick_evt = {
        let guard = device_arc.lock().await;
        // dup the eventfd because both kvm (for ioeventfd) and the worker (for readable())
        // need a file descriptor to the same underlying eventfd kernel object
        let kick_evt_cloned = guard.queues[0]
            .kick_evt
            .as_ref()
            .expect("kick_evt not set")
            .try_clone() // TODO: replace with clone
            .expect("failed to dup eventfd");
        AsyncFd::new(kick_evt_cloned)?
    };

    loop {
        tokio::select! {
            _ = cancel_token.cancelled() => {
                log::info!("[virtio-blk-worker]: cancellation requested, exiting");
                break;
            }
            guard = async_kick_evt.readable() => {
                let mut guard = guard?;
                let _ = guard.get_inner().read(); // consume the event
                log::debug!("[virtio-blk-worker]: kick event received from guest");

                let mut device_guard = device_arc.lock().await;
                let guest_mem = device_guard.guest_memory.as_ref().expect("guest memory not set").clone();

                let queue = &mut device_guard.queues[0]; // TODO: handle multiple queues
                if !queue.ready {
                    log::warn!("[virtio-blk-worker]: queue not ready, skipping");
                    guard.clear_ready();
                    continue;
                }

                unsafe { process_queue(&mut device_guard, &guest_mem).await?; }

                guard.clear_ready();
            }
        }
    }
    Ok(())
}

async unsafe fn process_queue(
    device: &mut tokio::sync::MutexGuard<'_, VirtioBlock>,
    guest_mem: &GuestMemory,
) -> Result<()> {
    // TODO: use VirtioVringAvail etc.
    let avail_ring_idx_addr = device.queues[0].avail_ring + size_of::<u16>() as u64; // offset to get idx field
    let avail_idx: u16 = unsafe { guest_mem.read(avail_ring_idx_addr)? };

    while device.queues[0].last_seen_avail != avail_idx {
        let queue_size = device.queues[0].size;
        let current_avail_idx = device.queues[0].last_seen_avail % queue_size;
        if current_avail_idx as usize >= queue_size as usize {
            // TODO: thiserror types ?
            return Err(anyhow!("avail_idx out of bounds: {}", current_avail_idx));
        }

        let desc_head_idx_addr = device.queues[0].avail_ring
            + size_of::<u16>() as u64 // flags
            + size_of::<AtomicU16>() as u64 // idx
            + (current_avail_idx as u64 * size_of::<u16>() as u64); // offset in ring array
        let desc_head_idx: u16 = unsafe {
            guest_mem.read(desc_head_idx_addr).with_context(|| {
                format!(
                    "failed to read head index from avail ring at addr {:#x}",
                    desc_head_idx_addr
                )
            })?
        };
        let (_req_type, _sector, total_len, _status) = unsafe {
            match process_descriptor_chain(device, guest_mem, desc_head_idx).await {
                Ok(result) => result,
                Err(e) => {
                    log::error!(
                        "[virtio-blk-worker]: failed to process descriptor chain: {}",
                        e
                    );
                    // TODO: how to report error to guest? VIRTIO_BLK_S_IOERR in status desc ?
                    continue;
                }
            }
        };

        let used_elem = VirtioVringUsedElem {
            id: desc_head_idx as u32,
            len: total_len,
        };

        let used_ring_idx_addr = device.queues[0].used_ring + size_of::<u16>() as u64; // offset to get idx field
        let used_idx: u16 = unsafe { guest_mem.read(used_ring_idx_addr)? };
        if (used_idx % device.queues[0].size) as usize >= device.queues[0].size as usize {
            return Err(anyhow!("used_idx out of bounds: {}", used_idx));
        }
        let used_elem_addr = device.queues[0].used_ring
            + size_of::<u16>() as u64 // flags
            + size_of::<AtomicU16>() as u64 // idx
            + ((used_idx % device.queues[0].size) as u64 * size_of::<VirtioVringUsedElem>() as u64);
        unsafe {
            guest_mem
                .write(used_elem, used_elem_addr)
                .with_context(|| {
                    format!(
                        "failed to write used elem to used ring at addr {:#x}",
                        used_elem_addr
                    )
                })?;
        }

        // TODO: fetch_add
        unsafe {
            guest_mem.write(used_idx.wrapping_add(1), used_ring_idx_addr)?;
        }
        device.queues[0].last_seen_avail = device.queues[0].last_seen_avail.wrapping_add(1);
    }

    // TODO: check VIRTIO_RING_F_AVAIL_EVENT
    device.irq_trigger.trigger()?;

    Ok(())
}

async unsafe fn process_descriptor_chain(
    device: &mut VirtioBlock,
    guest_mem: &GuestMemory,
    head_idx: u16,
) -> Result<(u32, u64, u32, u8)> {
    let queue = &device.queues[0];
    let desc_table_addr = queue.desc_table;

    let head_desc_addr = desc_table_addr + (head_idx as u64 * size_of::<VirtioVringDesc>() as u64);
    let head_desc: VirtioVringDesc = match unsafe { guest_mem.read(head_desc_addr) } {
        Ok(d) => d,
        Err(e) => {
            log::error!(
                "failed to read head descriptor at index {}: {}",
                head_idx,
                e
            );
            return Ok((0, 0, 0, 1)); // TODO: VIRTIO_BLK_S_IOERR
        }
    };
    let req_header: req::VirtioBlkReq = match unsafe { guest_mem.read(head_desc.addr) } {
        Ok(h) => h,
        Err(e) => {
            log::error!(
                "failed to read request header from guest address {:#x}: {}",
                head_desc.addr,
                e
            );
            return Ok((0, 0, 0, 1)); // TODO: VIRTIO_BLK_S_IOERR
        }
    };
    log::debug!("[virtio-blk-worker]: request header: {:?}", req_header);

    let data_desc_idx = head_desc.next;
    let data_desc_addr =
        desc_table_addr + (data_desc_idx as u64 * size_of::<VirtioVringDesc>() as u64);
    let data_desc: VirtioVringDesc = match unsafe { guest_mem.read(data_desc_addr) } {
        Ok(d) => d,
        Err(e) => {
            log::error!(
                "failed to read data descriptor at index {}: {}",
                data_desc_idx,
                e
            );
            return Ok((0, 0, 0, 1)); // TODO: VIRTIO_BLK_S_IOERR
        }
    };

    let status_desc_idx = data_desc.next;
    let status_desc_addr =
        desc_table_addr + (status_desc_idx as u64 * size_of::<VirtioVringDesc>() as u64);
    let status_desc: VirtioVringDesc = match unsafe { guest_mem.read(status_desc_addr) } {
        Ok(d) => d,
        Err(e) => {
            log::error!(
                "failed to read status descriptor at index {}: {}",
                status_desc_idx,
                e
            );
            return Ok((0, 0, 0, 1)); // VIRTIO_BLK_S_IOERR
        }
    };

    let mut total_len = 0;
    let status;
    match req_header.req_type {
        req::VIRTIO_BLK_T_IN => {
            let data_len = data_desc.len as usize;
            let sector = req_header.sector;
            let disk_image_clone = device.disk_image.clone();

            let read_result = spawn_blocking(move || -> Result<Vec<u8>> {
                let mut disk = disk_image_clone.blocking_lock();
                let mut buf = vec![0u8; data_len];
                disk.seek(SeekFrom::Start(sector * SECTOR_SIZE))?;
                disk.read_exact(&mut buf)?;
                Ok(buf) as Result<Vec<u8>>
            })
            .await?;

            match read_result {
                Ok(b) => {
                    guest_mem.write_slice(&b, data_desc.addr)?;
                    total_len = data_desc.len;
                    status = 0; // ok
                    log::debug!(
                        "[virtio-blk-worker]: read {} bytes from sector {}",
                        total_len,
                        sector
                    );
                }
                Err(e) => {
                    // TODO: report error to guest
                    log::error!("[virtio-blk-worker]: read error: {}", e);
                    status = 1; // ioerr, TODO: move to const/enum
                }
            }
        }
        req::VIRTIO_BLK_T_OUT => {
            let mut data_to_write = vec![0u8; data_desc.len as usize];
            guest_mem.read_slice(&mut data_to_write, data_desc.addr)?;
            let disk_image_clone = device.disk_image.clone();
            let data_len = data_to_write.len();
            let sector = req_header.sector;

            let write_result = spawn_blocking(move || -> Result<()> {
                let mut disk = disk_image_clone.blocking_lock();
                disk.seek(SeekFrom::Start(sector * SECTOR_SIZE))?;
                disk.write_all(&data_to_write)?;
                Ok(())
            })
            .await?;

            match write_result {
                Ok(()) => {
                    total_len = 0;
                    status = 0; // ok
                    log::debug!(
                        "[virtio-blk-worker]: wrote {} bytes to sector {}",
                        data_len,
                        sector
                    );
                }
                Err(e) => {
                    log::error!("[virtio-blk-worker]: write error: {}", e);
                    status = 1; // ioerr
                }
            }
        }
        req::VIRTIO_BLK_T_FLUSH => {
            let disk_image_clone = device.disk_image.clone();
            spawn_blocking(move || disk_image_clone.blocking_lock().sync_all()).await??;
            log::debug!("[virtio-blk-worker]: flush request");
            status = 0; // ok
        }
        _ => {
            log::warn!(
                "[virtio-blk-worker]: unhandled request type: {}",
                req_header.req_type
            );
            status = 2; // unsupp
        }
    }

    unsafe {
        guest_mem
            .write(status, status_desc.addr)
            .context("failed to write status")?;
    }

    Ok((req_header.req_type, req_header.sector, total_len, status))
}
