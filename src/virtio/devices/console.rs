use crate::guest_memory::GuestMemory;
use crate::virtio::irq::IrqTrigger;
use crate::virtio::queue::{
    Queue, VirtioVringAvail, VirtioVringDesc, VirtioVringUsed, VirtioVringUsedElem,
};
use crate::virtio::{VirtioDevice, VirtioDeviceType};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::io::unix::AsyncFd;
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const VIRTIO_CONSOLE_F_SIZE: u64 = 0;

pub struct VirtioConsole {
    pub irq_trigger: Arc<IrqTrigger>,
    pub queues: Vec<Queue>,
    queue_sel: u32,
    features: u64,
    guest_memory: Option<Arc<GuestMemory>>,
    worker_handle: Option<JoinHandle<Result<()>>>,
    host_stdout_tx: mpsc::Sender<Vec<u8>>,
    host_stdin_rx: Arc<Mutex<mpsc::Receiver<u8>>>,
}

#[async_trait]
impl VirtioDevice for VirtioConsole {
    fn device_type(&self) -> VirtioDeviceType {
        VirtioDeviceType::Console
    }

    fn num_queues(&self) -> usize {
        2
    }

    fn activate(&mut self) -> Result<()> {
        // TODO: not sure, activation logic is in the device manager
        log::info!("[virtio-console]: device activated");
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
        log::warn!(
            "[virtio-console]: unhandled read from device config space at offset {:#x}",
            offset
        );
        0
    }

    async fn write_device_config(&mut self, offset: u64, value: u32) {
        log::warn!(
            "[virtio-console]: unhandled write to device config space at offset {:#x}, value: {:#x}",
            offset,
            value
        );
    }
}

impl VirtioConsole {
    pub fn new(
        host_stdout_tx: mpsc::Sender<Vec<u8>>,
        host_stdin_rx: Arc<Mutex<mpsc::Receiver<u8>>>,
    ) -> Result<Self> {
        let features = 1 << VIRTIO_CONSOLE_F_SIZE;
        Ok(VirtioConsole {
            irq_trigger: Arc::new(IrqTrigger::new()?),
            queues: vec![Queue::new(256), Queue::new(256)], // 0: receiveq, 1: transmitq
            queue_sel: 0,
            features,
            guest_memory: None,
            worker_handle: None,
            host_stdout_tx,
            host_stdin_rx,
        })
    }

    pub fn spawn_worker(
        device_arc: Arc<Mutex<VirtioConsole>>,
        cancel_token: CancellationToken,
    ) -> JoinHandle<Result<()>> {
        tokio::spawn(virtio_console_worker_task(device_arc, cancel_token))
    }
}

async fn virtio_console_worker_task(
    device_arc: Arc<Mutex<VirtioConsole>>,
    cancel_token: CancellationToken,
) -> Result<()> {
    log::info!("[virtio-console-worker]: worker task started");

    let (kick_evt_rx, kick_evt_tx, host_stdin_rx) = {
        let guard = device_arc.lock().await;
        let kick_rx = guard.queues[0]
            .kick_evt
            .as_ref()
            .expect("kick_evt not set for receiveq")
            .try_clone()
            .context("failed to clone kick_evt for receiveq")?;
        let kick_tx = guard.queues[1]
            .kick_evt
            .as_ref()
            .expect("kick_evt not set for transmitq")
            .try_clone()
            .context("failed to clone kick_evt for transmitq")?;

        (
            AsyncFd::new(kick_rx)?,
            AsyncFd::new(kick_tx)?,
            guard.host_stdin_rx.clone(),
        )
    };

    loop {
        let stdin_recv = async { host_stdin_rx.lock().await.recv().await };

        tokio::select! {
            biased;

            _ = cancel_token.cancelled() => {
                log::info!("[virtio-console-worker]: cancellation requested, exiting");
                break;
            }

            // guest to host
            guard = kick_evt_tx.readable() => {
                let mut guard = guard?;
                let _ = guard.get_inner().read();
                log::debug!("[virtio-console-worker]: kick on transmitq");

                let mut device_guard = device_arc.lock().await;
                 if let Err(e) = process_transmit_queue(&mut device_guard).await {
                     log::error!("[virtio-console-worker]: error processing transmitq: {}", e);
                 }
                guard.clear_ready();
            }

            // host to guest
            result = stdin_recv => {
                if let Some(byte) = result {
                    log::debug!("[virtio-console-worker]: received byte from host stdin: {}", byte as char);
                    let mut device_guard = device_arc.lock().await;
                    if let Err(e) = process_receive_queue(&mut device_guard, byte).await {
                        log::error!("[virtio-console-worker]: error processing receiveq: {}", e);
                    }
                }
            }

            // guest provides new buffers for host to write into
            guard = kick_evt_rx.readable() => {
                let mut guard = guard?;
                let _ = guard.get_inner().read();
                // log::debug!("[virtio-console-worker]: kick on receiveq (guest provided new buffers)");
                guard.clear_ready();
            }
        }
    }

    Ok(())
}

async fn process_transmit_queue(
    device_guard: &mut tokio::sync::MutexGuard<'_, VirtioConsole>,
) -> Result<()> {
    let guest_mem = device_guard
        .guest_memory
        .as_ref()
        .context("guest memory not set")?
        .clone();
    if !device_guard.queues[1].ready {
        return Ok(());
    }

    let mut needs_irq = false;
    loop {
        let (buffer, desc_head_idx) = {
            let avail_ring_ptr = guest_mem.get_host_address(device_guard.queues[1].avail_ring)?
                as *const VirtioVringAvail;
            let avail_idx = unsafe { (*avail_ring_ptr).idx.load(Ordering::Acquire) };

            if device_guard.queues[1].last_seen_avail == avail_idx {
                break;
            }

            let desc_head_idx = unsafe {
                let ring_ptr = (*avail_ring_ptr).ring.get().cast::<u16>();
                let idx_ptr = ring_ptr.add(
                    (device_guard.queues[1].last_seen_avail % device_guard.queues[1].size) as usize,
                );
                std::ptr::read_volatile(idx_ptr)
            };

            let mut current_desc_idx = desc_head_idx;
            let mut buffer = Vec::new();

            loop {
                let desc_addr = device_guard.queues[1].desc_table
                    + (current_desc_idx as u64 * size_of::<VirtioVringDesc>() as u64);
                let desc: VirtioVringDesc = unsafe { guest_mem.read(desc_addr)? };

                let mut data_chunk = vec![0u8; desc.len as usize];
                guest_mem.read_slice(&mut data_chunk, desc.addr)?;
                buffer.extend_from_slice(&data_chunk);

                if (desc.flags & crate::virtio::queue::VIRTIO_RING_F_INDIRECT) == 0 {
                    // VIRTQ_DESC_F_NEXT
                    break;
                }
                current_desc_idx = desc.next;
            }
            (buffer, desc_head_idx)
        };

        device_guard
            .host_stdout_tx
            .send(buffer)
            .await
            .context("failed to send buffer to host stdout")?;

        let used_elem = VirtioVringUsedElem {
            id: desc_head_idx as u32,
            len: 0,
        };
        let used_ring_ptr =
            guest_mem.get_host_address(device_guard.queues[1].used_ring)? as *mut VirtioVringUsed;
        let used_idx = unsafe { (*used_ring_ptr).idx.load(Ordering::Relaxed) };
        let target_ptr = unsafe {
            let ring_ptr = (*used_ring_ptr).ring.get().cast::<VirtioVringUsedElem>();
            ring_ptr.add((used_idx % device_guard.queues[1].size) as usize)
        };
        unsafe { std::ptr::write_volatile(target_ptr, used_elem) };
        unsafe {
            (*used_ring_ptr)
                .idx
                .store(used_idx.wrapping_add(1), Ordering::Release);
        }
        device_guard.queues[1].last_seen_avail =
            device_guard.queues[1].last_seen_avail.wrapping_add(1);
        needs_irq = true;
    }

    if needs_irq {
        // TODO: check VIRTIO_RING_F_AVAIL_EVENT
        device_guard.irq_trigger.trigger()?;
    }

    Ok(())
}

async fn process_receive_queue(
    device_guard: &mut tokio::sync::MutexGuard<'_, VirtioConsole>,
    byte: u8,
) -> Result<()> {
    let guest_mem = device_guard
        .guest_memory
        .as_ref()
        .context("guest memory not set")?
        .clone();
    if !device_guard.queues[0].ready {
        return Err(anyhow!("receiveq not ready"));
    }

    let avail_ring_ptr =
        guest_mem.get_host_address(device_guard.queues[0].avail_ring)? as *const VirtioVringAvail;
    let avail_idx = unsafe { (*avail_ring_ptr).idx.load(Ordering::Acquire) };

    if device_guard.queues[0].last_seen_avail == avail_idx {
        log::warn!(
            "[virtio-console-worker]: no available buffers in receiveq to receive host data"
        );
        return Ok(());
    }

    let desc_head_idx = unsafe {
        let ring_ptr = (*avail_ring_ptr).ring.get().cast::<u16>();
        let idx_ptr = ring_ptr
            .add((device_guard.queues[0].last_seen_avail % device_guard.queues[0].size) as usize);
        std::ptr::read_volatile(idx_ptr)
    };

    let desc_addr = device_guard.queues[0].desc_table
        + (desc_head_idx as u64 * size_of::<VirtioVringDesc>() as u64);
    let desc: VirtioVringDesc = unsafe { guest_mem.read(desc_addr)? };

    if desc.len < 1 {
        return Err(anyhow!("receiveq descriptor buffer is too small"));
    }

    unsafe { guest_mem.write(byte, desc.addr)? };

    let used_elem = VirtioVringUsedElem {
        id: desc_head_idx as u32,
        len: 1,
    };

    let used_ring_ptr =
        guest_mem.get_host_address(device_guard.queues[0].used_ring)? as *mut VirtioVringUsed;
    let used_idx = unsafe { (*used_ring_ptr).idx.load(Ordering::Relaxed) };
    let target_ptr = unsafe {
        let ring_ptr = (*used_ring_ptr).ring.get().cast::<VirtioVringUsedElem>();
        ring_ptr.add((used_idx % device_guard.queues[0].size) as usize)
    };
    unsafe { std::ptr::write_volatile(target_ptr, used_elem) };

    unsafe {
        (*used_ring_ptr)
            .idx
            .store(used_idx.wrapping_add(1), Ordering::Release);
    }

    device_guard.queues[0].last_seen_avail = device_guard.queues[0].last_seen_avail.wrapping_add(1);

    // TODO: check VIRTIO_RING_F_AVAIL_EVENT
    device_guard.irq_trigger.trigger()?;

    Ok(())
}
