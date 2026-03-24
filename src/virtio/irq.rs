use anyhow::Result;
use std::sync::atomic::{AtomicU32, Ordering};
use vmm_sys_util::eventfd::{EFD_CLOEXEC, EventFd};

pub struct IrqTrigger {
    pub irq_status: AtomicU32,
    pub irq_evt: EventFd,
}

impl IrqTrigger {
    pub fn new() -> Result<Self> {
        Ok(IrqTrigger {
            irq_status: AtomicU32::new(0),
            irq_evt: EventFd::new(EFD_CLOEXEC)?,
        })
    }

    pub fn trigger(&self) -> Result<()> {
        self.irq_status.fetch_or(1, Ordering::SeqCst);
        self.irq_evt.write(1)?;
        Ok(())
    }
}
