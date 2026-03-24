use anyhow::{Result, anyhow};
use std::ptr::null_mut;
use std::sync::Arc;

#[derive(Debug)]
pub struct GuestMemory {
    pub mem: *mut libc::c_void,
    pub size: usize,
}

impl GuestMemory {
    pub fn new(size: usize) -> Result<Self> {
        log::info!("[memory]: mmap-ing {size} bytes for guest memory");
        let mem = unsafe {
            libc::mmap(
                null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_ANONYMOUS | libc::MAP_SHARED,
                -1,
                0,
            )
        };

        if mem == libc::MAP_FAILED {
            return Err(anyhow!(
                "[memory]: failed to mmap guest memory: {}",
                std::io::Error::last_os_error()
            ));
        }

        Ok(GuestMemory { mem, size })
    }

    pub fn as_slice(&self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.mem as *mut u8, self.size) }
    }

    fn check_bounds(&self, addr: u64, len: usize) -> Result<()> {
        if addr + len as u64 > self.size as u64 {
            Err(anyhow!(
                "[memory]: access out of bounds: addr={:#x}, len={}",
                addr,
                len
            ))
        } else {
            Ok(())
        }
    }

    pub unsafe fn read<T>(&self, addr: u64) -> Result<T>
    where
        T: Copy,
    {
        self.check_bounds(addr, size_of::<T>())?;
        let ptr = unsafe { (self.mem as *const u8).add(addr as usize) as *const T };
        Ok(unsafe { ptr.read_volatile() })
    }

    pub unsafe fn write<T>(&self, val: T, addr: u64) -> Result<()>
    where
        T: Copy,
    {
        self.check_bounds(addr, size_of::<T>())?;
        let ptr = unsafe { (self.mem as *mut u8).add(addr as usize) as *mut T };
        unsafe {
            ptr.write_volatile(val);
        }
        Ok(())
    }

    // dangerous and potential memory data races (multiple mutable slices), should not be added
    // pub fn get_slice(&self, addr: u64, len: usize) -> Result<&mut [u8]> {
    //     Ok(unsafe { std::slice::from_raw_parts_mut((self.mem as *mut u8).add(addr as usize), len) })
    // }

    pub fn read_slice(&self, buf: &mut [u8], addr: u64) -> Result<()> {
        let len = buf.len();
        self.check_bounds(addr, len)?;
        let src =
            unsafe { std::slice::from_raw_parts((self.mem as *const u8).add(addr as usize), len) };
        buf.copy_from_slice(src);
        Ok(())
    }

    pub fn write_slice(&self, buf: &[u8], addr: u64) -> Result<()> {
        self.check_bounds(addr, buf.len())?;
        unsafe {
            std::slice::from_raw_parts_mut((self.mem as *mut u8).add(addr as usize), buf.len())
        }
        .copy_from_slice(buf);
        Ok(())
    }

    pub fn get_host_address(&self, guest_addr: u64) -> Result<*mut u8> {
        self.check_bounds(guest_addr, 1)?;
        Ok(unsafe { (self.mem as *mut u8).add(guest_addr as usize) })
    }
}

unsafe impl Send for GuestMemory {}
unsafe impl Sync for GuestMemory {}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        log::info!("[memory]: unmap-ing guest memory");
        unsafe {
            libc::munmap(self.mem, self.size);
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct GuestAddress(pub u64);

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestRegionType {
    Dram,
    Hotpluggable,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct GuestMemorySlot {
    pub slot: u32,
    pub guest_addr: GuestAddress,
    pub size: u64,
    pub userspace_addr: u64, // host virtual address
}

#[allow(dead_code)]
#[derive(Debug)]
pub struct GuestRegionMmapExt {
    pub inner: Arc<GuestMemory>,
    pub region_type: GuestRegionType,
    pub slots: Vec<GuestMemorySlot>,
    // pub plugged: Mutex<BitVec>,
}

#[allow(dead_code)]
impl GuestRegionMmapExt {
    pub fn new(
        inner: Arc<GuestMemory>,
        region_type: GuestRegionType,
        slots: Vec<GuestMemorySlot>,
    ) -> Self {
        GuestRegionMmapExt {
            inner,
            region_type,
            slots,
        }
    }
}
