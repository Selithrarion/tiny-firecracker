use std::cell::UnsafeCell;
use std::sync::atomic::AtomicU16;
use vmm_sys_util::eventfd::{EFD_CLOEXEC, EventFd};

#[derive(Debug, Default)]
pub struct Queue {
    pub size: u16,
    pub ready: bool,
    pub desc_table: u64,
    pub avail_ring: u64,
    pub used_ring: u64,
    pub last_seen_avail: u16,
    pub kick_evt: Option<EventFd>,
}

impl Queue {
    pub fn new(size: u16) -> Self {
        Queue {
            size,
            ready: false,
            desc_table: 0,
            avail_ring: 0,
            used_ring: 0,
            last_seen_avail: 0,
            kick_evt: Some(EventFd::new(EFD_CLOEXEC).expect("failed to create eventfd")),
        }
    }
}

pub const VIRTIO_RING_F_INDIRECT: u16 = 1 << 0;
pub const VIRTIO_RING_F_USED_EVENT: u16 = 1 << 1;
pub const VIRTIO_RING_F_AVAIL_EVENT: u16 = 1 << 2;

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct VirtioVringDesc {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct VirtioVringUsedElem {
    pub id: u32,
    pub len: u32,
}

#[repr(C)]
#[derive(Debug)]
pub struct VirtioVringAvail {
    pub flags: u16,
    pub idx: AtomicU16,
    pub ring: UnsafeCell<[u16; 0]>,
}

#[repr(C)]
#[derive(Debug)]
pub struct VirtioVringUsed {
    pub flags: u16,
    pub idx: AtomicU16,
    pub ring: UnsafeCell<[VirtioVringUsedElem; 0]>,
}
