use crate::api::Drive;
use crate::guest_memory::GuestMemory;
use crate::virtio::VirtioDevice;
use crate::virtio::common::regs::QUEUE_NOTIFY;
use crate::virtio::devices::blk::VirtioBlock;
use crate::virtio::devices::console::VirtioConsole;
use anyhow::{Context, Result};
use kvm_ioctls::{IoEventAddress, NoDatamatch, VmFd};
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

const MMIO_ADDRESS_START: u64 = 0xd0000000; // ~3.5gb pci hole
const MMIO_DEVICE_SIZE: u64 = 0x1000; // 4 KiB

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DeviceId(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IrqNum(u32);

pub struct DeviceManager {
    mmio_bus: Arc<MmioBus>,
    irq_num_map: HashMap<IrqNum, DeviceId>,
    // TODO: irq_manager
}

pub struct MmioBus {
    devices: Mutex<HashMap<DeviceId, (Range<u64>, Arc<Mutex<dyn VirtioDevice>>)>>,
    next_address: AtomicU64,
    cancellation_tokens: Mutex<HashMap<DeviceId, CancellationToken>>,
}

impl MmioBus {
    fn new() -> Self {
        MmioBus {
            devices: Mutex::new(HashMap::new()),
            next_address: AtomicU64::new(MMIO_ADDRESS_START),
            cancellation_tokens: Mutex::new(HashMap::new()),
        }
    }

    pub async fn find_device_by_addr(
        &self,
        addr: u64,
    ) -> Option<(Range<u64>, Arc<Mutex<dyn VirtioDevice>>)> {
        self.devices
            .lock()
            .await
            .values()
            .find(|(range, _)| range.contains(&addr))
            .cloned()
    }
}

impl DeviceManager {
    pub fn new() -> Self {
        Self {
            mmio_bus: Arc::new(MmioBus::new()),
            irq_num_map: HashMap::new(),
        }
    }

    pub fn mmio_bus(&self) -> Arc<MmioBus> {
        self.mmio_bus.clone()
    }

    pub async fn get_all_device_ids(&self) -> Vec<DeviceId> {
        self.mmio_bus.devices.lock().await.keys().cloned().collect()
    }

    pub async fn add_drive(
        &mut self,
        vm_fd: Arc<VmFd>,
        guest_mem: Arc<GuestMemory>,
        drive: Drive,
    ) -> Result<()> {
        let device_id = DeviceId(drive.drive_id.clone());
        let blk_device = VirtioBlock::new(drive)?;
        let irq_num = IrqNum(4); // TODO: dynamic irq allocation

        vm_fd.register_irqfd(&blk_device.irq_trigger.irq_evt, irq_num.0)?;
        self.irq_num_map.insert(irq_num, device_id.clone());

        let mut blk_device = blk_device;
        blk_device.set_guest_memory(guest_mem);

        let kick_evt = blk_device.queues[0]
            .kick_evt
            .as_ref()
            .expect("kick_evt not initialized")
            .try_clone()?;
        let mmio_addr = self.mmio_bus.next_address.load(Ordering::Relaxed) + QUEUE_NOTIFY;

        vm_fd.register_ioevent(&kick_evt, &IoEventAddress::Mmio(mmio_addr), NoDatamatch)?;

        let cancel_token = CancellationToken::new();

        let device_arc = Arc::new(Mutex::new(blk_device));

        let worker_handle = VirtioBlock::spawn_worker(device_arc.clone(), cancel_token.clone());

        device_arc.lock().await.set_worker_handle(worker_handle);

        let range = self
            .add_device_to_bus(device_id.clone(), device_arc, MMIO_DEVICE_SIZE)
            .await;
        self.mmio_bus
            .cancellation_tokens
            .lock()
            .await
            .insert(device_id.clone(), cancel_token);

        log::info!(
            "[dev-manager]: virtio-blk device '{:?}' added at mmio range {:#x}..{:#x}",
            device_id,
            range.start,
            range.end
        );

        Ok(())
    }

    // TODO: can 2 devices be added at the same time?
    pub async fn add_console(
        &mut self,
        vm_fd: Arc<VmFd>,
        guest_mem: Arc<GuestMemory>,
        stdout_tx: mpsc::Sender<Vec<u8>>,
        stdin_rx: Arc<Mutex<mpsc::Receiver<u8>>>,
    ) -> Result<()> {
        let device_id = DeviceId("console0".to_string());
        let mut console_device = VirtioConsole::new(stdout_tx, stdin_rx)?;
        let irq_num = IrqNum(5); // TODO: dynamic irq allocation

        vm_fd.register_irqfd(&console_device.irq_trigger.irq_evt, irq_num.0)?;
        self.irq_num_map.insert(irq_num, device_id.clone());

        console_device.set_guest_memory(guest_mem);

        let notify_base_addr = self.mmio_bus.next_address.load(Ordering::Relaxed) + QUEUE_NOTIFY;
        for (i, queue) in console_device.queues.iter().enumerate() {
            let kick_evt = queue
                .kick_evt
                .as_ref()
                .context(format!("kick_evt not initialized for queue {}", i))?
                .try_clone()?;
            vm_fd.register_ioevent(&kick_evt, &IoEventAddress::Mmio(notify_base_addr), i as u32)?;
        }

        let cancel_token = CancellationToken::new();
        let device_arc = Arc::new(Mutex::new(console_device));
        let worker_handle = VirtioConsole::spawn_worker(device_arc.clone(), cancel_token.clone());
        device_arc.lock().await.set_worker_handle(worker_handle);

        let range = self
            .add_device_to_bus(device_id.clone(), device_arc, MMIO_DEVICE_SIZE)
            .await;
        self.mmio_bus
            .cancellation_tokens
            .lock()
            .await
            .insert(device_id.clone(), cancel_token);

        log::info!(
            "[dev-manager]: virtio-console device '{:?}' added at mmio range {:#x}..{:#x}",
            device_id.0,
            range.start,
            range.end
        );
        Ok(())
    }

    async fn add_device_to_bus(
        &self,
        id: DeviceId,
        device: Arc<Mutex<dyn VirtioDevice>>,
        size: u64,
    ) -> Range<u64> {
        let start = self
            .mmio_bus
            .next_address
            .fetch_add(size, Ordering::Relaxed);
        let end = start + size;
        self.mmio_bus
            .devices
            .lock()
            .await
            .insert(id, (start..end, device));
        start..end
    }

    pub async fn remove_device(&mut self, vm_fd: &Arc<VmFd>, device_id: &DeviceId) -> Result<()> {
        log::info!("[dev-manager]: removing device '{:?}'", device_id);

        let mut bus_tokens = self.mmio_bus.cancellation_tokens.lock().await;
        if let Some(cancel_token) = bus_tokens.remove(device_id) {
            cancel_token.cancel();
        }

        let (range, device_arc) = self
            .mmio_bus
            .devices
            .lock()
            .await
            .remove(device_id)
            .expect("device not found in mmio bus");

        let mut guard = device_arc.lock().await; // TODO: this might deadlock if worker is holding lock
        if let Some(worker_handle) = guard.worker_handle().take() {
            worker_handle.await??;
        }

        let irq_num = self
            .irq_num_map
            .iter()
            .find(|(_, id)| **id == *device_id)
            .map(|(num, _)| num.0)
            .expect("irq number not found for device");
        vm_fd.unregister_irqfd(&guard.irq_trigger().irq_evt, irq_num)?;

        let mmio_notify_offset = QUEUE_NOTIFY;
        let mmio_addr = range.start + mmio_notify_offset;
        vm_fd.unregister_ioevent(
            &guard.queues()[0]
                .kick_evt
                .as_ref()
                .expect("kick_evt not initialized"),
            &IoEventAddress::Mmio(mmio_addr),
            NoDatamatch,
        )?;

        log::info!(
            "[dev-manager]: device '{:?}' removed successfully",
            device_id
        );
        Ok(())
    }
}
