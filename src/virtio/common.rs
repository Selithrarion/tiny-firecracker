use crate::virtio::VirtioDevice;

pub mod regs {
    pub const MAGIC_VALUE: u64 = 0x00;
    pub const VERSION: u64 = 0x04;
    pub const DEVICE_ID: u64 = 0x08;
    pub const VENDOR_ID: u64 = 0x0c;
    pub const DEVICE_FEATURES: u64 = 0x10;
    pub const DRIVER_FEATURES: u64 = 0x20;
    pub const QUEUE_SEL: u64 = 0x30;
    pub const QUEUE_NUM: u64 = 0x34;
    pub const QUEUE_NOTIFY: u64 = 0x50;
    pub const QUEUE_READY: u64 = 0x44;
    pub const QUEUE_DESC_LOW: u64 = 0x80;
    pub const QUEUE_DESC_HIGH: u64 = 0x84;
    pub const QUEUE_AVAIL_LOW: u64 = 0x90;
    pub const QUEUE_AVAIL_HIGH: u64 = 0x94;
    pub const QUEUE_USED_LOW: u64 = 0xa0;
    pub const QUEUE_USED_HIGH: u64 = 0xa4;
    pub const CONFIG_GENERATION: u64 = 0xfc;
    pub const STATUS: u64 = 0x70;
}

pub async fn read_config<T: VirtioDevice + ?Sized>(device: &T, offset: u64, data: &mut [u8]) {
    let val = match offset {
        regs::MAGIC_VALUE => 0x74726976, // "virt"
        regs::VERSION => 0x2,            // virtio 1.1+
        regs::DEVICE_ID => device.device_type() as u32,
        regs::VENDOR_ID => 0x1337, // custom
        regs::DEVICE_FEATURES => device.get_features() as u32,
        regs::QUEUE_NUM => 256, // TODO: make this configurable per queue
        regs::CONFIG_GENERATION => 0,
        _ => {
            if offset >= 0x100 {
                device.read_device_config(offset).await
            } else {
                log::warn!(
                    "[virtio-common]: unhandled read from config space at offset {:#x}",
                    offset
                );
                0
            }
        }
    };
    data.copy_from_slice(&val.to_le_bytes());
}

pub async fn write_config<T: VirtioDevice + ?Sized>(device: &mut T, offset: u64, data: &[u8]) {
    let mut buffer = [0u8; 4];
    let len = data.len().min(4);
    buffer[..len].copy_from_slice(&data[..len]);
    let val = u32::from_le_bytes(buffer);

    match offset {
        regs::DRIVER_FEATURES => {
            let features = device.get_features() & val as u64;
            device.set_features(features);
            log::debug!("[virtio-common]: negotiated features: {:#x}", features);
        }
        regs::QUEUE_SEL => {
            device.set_queue_sel(val);
            log::debug!("[virtio-common]: queue selected: {}", val);
        }
        regs::QUEUE_NUM => {
            let sel = device.get_queue_sel();
            if let Some(queue) = device.get_queues().get_mut(sel as usize) {
                queue.size = val as u16;
                log::debug!("[virtio-common]: queue {} size set to {}", sel, val);
            } else {
                log::warn!(
                    "[virtio-common]: attempt to set size for non-existent queue {}",
                    sel
                );
            }
        }
        regs::QUEUE_DESC_LOW => {
            let sel = device.get_queue_sel();
            if let Some(queue) = device.get_queues().get_mut(sel as usize) {
                queue.desc_table = (queue.desc_table & 0xFFFFFFFF_00000000) | (val as u64);
            }
        }
        regs::QUEUE_DESC_HIGH => {
            let sel = device.get_queue_sel();
            if let Some(queue) = device.get_queues().get_mut(sel as usize) {
                queue.desc_table = (queue.desc_table & 0x00000000_FFFFFFFF) | ((val as u64) << 32);
            }
        }
        regs::QUEUE_AVAIL_LOW => {
            let sel = device.get_queue_sel();
            if let Some(queue) = device.get_queues().get_mut(sel as usize) {
                queue.avail_ring = (queue.avail_ring & 0xFFFFFFFF_00000000) | (val as u64);
            }
        }
        regs::QUEUE_AVAIL_HIGH => {
            let sel = device.get_queue_sel();
            if let Some(queue) = device.get_queues().get_mut(sel as usize) {
                queue.avail_ring = (queue.avail_ring & 0x00000000_FFFFFFFF) | ((val as u64) << 32);
            }
        }
        regs::QUEUE_USED_LOW => {
            let sel = device.get_queue_sel();
            if let Some(queue) = device.get_queues().get_mut(sel as usize) {
                queue.used_ring = (queue.used_ring & 0xFFFFFFFF_00000000) | (val as u64);
            }
        }
        regs::QUEUE_USED_HIGH => {
            let sel = device.get_queue_sel();
            if let Some(queue) = device.get_queues().get_mut(sel as usize) {
                queue.used_ring = (queue.used_ring & 0x00000000_FFFFFFFF) | ((val as u64) << 32);
            }
        }
        regs::QUEUE_READY => {
            let sel = device.get_queue_sel();
            if let Some(queue) = device.get_queues().get_mut(sel as usize) {
                queue.ready = val == 1;
                log::debug!("[virtio-common]: queue {} ready: {}", sel, val == 1);
            }
        }
        regs::STATUS => {
            log::debug!("[virtio-common]: status changed to {:#x}", val);
            if val & 4 != 0 {
                log::debug!("[virtio-common]: status -> DRIVER_OK, device is live");
            }
        }
        _ => {
            if offset >= 0x100 {
                device.write_device_config(offset, val).await;
            } else {
                log::warn!(
                    "[virtio-common]: unhandled write to config space at offset {:#x}, data: {:?}",
                    offset,
                    data
                );
            }
        }
    }
}
