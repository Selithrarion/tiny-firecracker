use crate::guest_memory::GuestMemory;
use crate::virtio::irq::IrqTrigger;
use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;
use tokio::task::JoinHandle;

pub mod common;
pub mod devices;
pub mod irq;
pub mod queue;
pub mod virtio_ids;

#[allow(dead_code)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum VirtioDeviceType {
    Net = virtio_ids::VIRTIO_ID_NET,
    Block = virtio_ids::VIRTIO_ID_BLOCK,
    Console = virtio_ids::VIRTIO_ID_CONSOLE,
    Rng = virtio_ids::VIRTIO_ID_RNG,
    Balloon = virtio_ids::VIRTIO_ID_BALLOON,
    Vsock = virtio_ids::VIRTIO_ID_VSOCK,
}

#[allow(dead_code)]
#[async_trait]
pub trait VirtioDevice: Send + Sync {
    fn device_type(&self) -> VirtioDeviceType;

    fn num_queues(&self) -> usize;

    fn activate(&mut self) -> Result<()>;

    async fn read_config(&self, offset: u64, data: &mut [u8]) {
        common::read_config(self, offset, data).await
    }
    async fn write_config(&mut self, offset: u64, data: &[u8]) {
        common::write_config(self, offset, data).await
    }

    fn set_guest_memory(&mut self, mem: Arc<GuestMemory>);

    fn worker_handle(&mut self) -> &mut Option<JoinHandle<Result<()>>>;

    fn irq_trigger(&self) -> &Arc<IrqTrigger>;

    fn queues(&self) -> &Vec<queue::Queue>;

    fn set_worker_handle(&mut self, handle: JoinHandle<Result<()>>);

    fn get_features(&self) -> u64;
    fn set_features(&mut self, features: u64);
    fn get_queues(&mut self) -> &mut Vec<queue::Queue>;
    fn set_queue_sel(&mut self, val: u32);
    fn get_queue_sel(&self) -> u32;

    async fn read_device_config(&self, offset: u64) -> u32;
    async fn write_device_config(&mut self, offset: u64, value: u32);
}
