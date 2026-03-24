use crate::api::{BootSource, Drive, NetworkInterface, Vsock};
use crate::api::{MachineConfig, VmStatus};
use crate::boot;
use crate::boot::BootError;
use crate::boot::KernelLoadResult;
use crate::devices::{DeviceManager, MmioBus};
use crate::guest_memory::GuestMemory;
use anyhow::{Context, Result, anyhow};
use kvm_bindings::{kvm_pit_config, kvm_segment, kvm_userspace_memory_region};
use kvm_ioctls::{Kvm, VcpuExit, VcpuFd, VmFd};
use nix::sys::pthread::Pthread;
use nix::sys::signal::Signal;
use std::arch::global_asm;
use std::mem::size_of;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::Arc;
use thiserror::Error;
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::Mutex;
use tokio::sync::{mpsc, oneshot};
use tokio::task::spawn_blocking;
use vmm_sys_util::eventfd::EventFd;
use x86_64::{
    PhysAddr, VirtAddr,
    registers::control::{Cr0Flags, Cr4Flags, EferFlags},
    structures::gdt::{Descriptor, DescriptorFlags, GlobalDescriptorTable},
    structures::idt::{InterruptDescriptorTable, InterruptStackFrame},
    structures::paging::{PageTable, PageTableFlags},
};
// TODO: higher-half mem after nimbOS
const TRAMPOLINE_ADDR: u64 = 0x1000;
const GDT_ADDR: u64 = 0x1500;
const PML4_ADDR: u64 = 0x2000;
const PDPT_ADDR: u64 = 0x3000;
const PD_ADDR: u64 = 0x4000;
const IDT_ADDR: u64 = 0x6000;

const GDT_CODE64_SELECTOR: u16 = 1 * 8;
const GDT_DATA_SELECTOR: u16 = 2 * 8;

const TIMER_INTERRUPT_VECTOR: u8 = 0x21;
const SPURIOUS_INTERRUPT_VECTOR: u8 = 0xff;
const LAPIC_BASE: u32 = 0xfee00000;

const COM1_PORT: u16 = 0x3f8;
const DEBUG_PORT: u16 = 0xE9;

global_asm!(
    ".global trampoline_start",
    "trampoline_start:",
    ".code64",
    "mov ax, {data_selector}",
    "mov ds, ax",
    "mov es, ax",
    "mov ss, ax",

    "lea rsi, [rip + hello_msg]", // getting hello fn

    "2:", // hello fn
    "lodsb", // mov al, [rsi] , inc rsi
    "test al, al",  // check if al is zero
    "jz 3f", // if zero, jump to 3:
    "mov dx, {com1_port}",
    "out dx, al", // print
    "jmp 2b", // repeat

    "3:",
    "hlt",

    // "mov eax, {lapic_base}",
    // "mov dword ptr [rax + 0xf0], {spurious_vector} | (1 << 8)",

    "hello_msg:",
    ".asciz \"hello from guest\\n\"",

    ".global trampoline_end",
    "trampoline_end:",

    data_selector = const GDT_DATA_SELECTOR,
    com1_port = const COM1_PORT,
    // lapic_base = const LAPIC_BASE,
    // spurious_vector = const SPURIOUS_INTERRUPT_VECTOR,
);

unsafe extern "C" {
    fn trampoline_start();
    fn trampoline_end();
}

#[derive(Debug)]
pub enum VmmAction {
    Start,
    Configure(MachineConfig),
    Pause(oneshot::Sender<Result<(), String>>),
    Resume(oneshot::Sender<Result<(), String>>),
    SetBootSource(BootSource),
    AddDrive(Drive),
    AddConsole,
    AddNetworkInterface(NetworkInterface),
    AddVsock(Vsock),
    CreateSnapshot,
    LoadSnapshot,
}

#[derive(Debug)]
pub enum VmmRequest {
    Action(VmmAction),
    GetConfig,
}

#[derive(Debug)]
pub enum VmmData {
    Empty,
    MachineConfig(MachineConfig),
}

pub type VmmResponse = Result<VmmData, VmmError>;

#[derive(Error, Debug)]
pub enum VmmError {
    #[error("invalid vm state for action: vm is {0:?}, expected NotStarted")]
    InvalidVmState(VmStatus),
    #[error("boot source path does not exist or is not a file: {0}")]
    InvalidBootSource(String),
    #[error("kernel is too large to fit in guest memory")]
    KernelTooLarge,
    #[error("failed to create guest memory: {0}")]
    GuestMemory(#[from] anyhow::Error),
    #[error("KVM ioctl failed: {0}")]
    KvmIoctl(#[from] kvm_ioctls::Error),
    #[error("boot error: {0}")]
    Boot(#[from] BootError),
    #[error("failed to get kernel metadata: {0}")]
    KernelMetadata(#[from] std::io::Error),
    #[error("failed to send message over channel: {0}")]
    ChannelSendError(#[from] mpsc::error::SendError<Box<VmmResponse>>),
}

#[derive(Debug)]
pub enum VmmToVcpuEvent {
    Pause,
    Resume,
    // Stop,
}

#[derive(Debug)]
pub enum VcpuToVmmEvent {
    VcpuStatus(VmStatus),
}

extern "x86-interrupt" fn page_fault_handler(stack_frame: InterruptStackFrame, error_code: u64) {
    let rip = stack_frame.instruction_pointer;
    let cr2 = x86_64::registers::control::Cr2::read();
    log::error!(
        "EXCEPTION: PAGE FAULT while accessing {cr2:?}\nInstruction Pointer: {rip:?}\nError Code: {error_code:b}\n{stack_frame:#?}"
    );
    unsafe {
        core::arch::asm!("hlt", options(nomem, nostack));
    }
}

extern "x86-interrupt" fn timer_handler(_stack_frame: InterruptStackFrame) {
    unsafe {
        core::arch::asm!("mov dword ptr [{lapic_base} + 0xb0], 0", lapic_base = const LAPIC_BASE, options(nomem, nostack));
    }
}

extern "x86-interrupt" fn spurious_interrupt_handler(_stack_frame: InterruptStackFrame) {
    unsafe {
        core::arch::asm!("mov dword ptr [{lapic_base} + 0xb0], 0", lapic_base = const LAPIC_BASE, options(nomem, nostack));
    }
}

pub struct Vmm {
    kvm: Kvm,
    vm_fd: Arc<VmFd>,
    status: VmStatus,
    config: MachineConfig,
    from_api_rx: mpsc::Receiver<VmmRequest>,
    boot_source: Option<BootSource>,
    to_api_tx: mpsc::Sender<Box<VmmResponse>>,
    api_event_fd: Arc<EventFd>,
    id: u64,
    guest_memory: Option<Arc<GuestMemory>>,
    vcpu_to_vmm_tx: mpsc::Sender<VcpuToVmmEvent>,
    pause_resume_resp_tx: Option<oneshot::Sender<Result<(), String>>>,
    irq_trigger: Option<Arc<crate::virtio::irq::IrqTrigger>>,
    vmm_to_vcpu_tx: Option<mpsc::Sender<VmmToVcpuEvent>>,
    vcpu_handle: Option<tokio::task::JoinHandle<Result<()>>>,
    vcpu_thread_id: Option<Pthread>,
    device_manager: DeviceManager,
}

impl Vmm {
    pub fn new(
        from_api_rx: mpsc::Receiver<VmmRequest>,
        to_api_tx: mpsc::Sender<Box<VmmResponse>>,
        api_event_fd: Arc<EventFd>,
        vcpu_to_vmm_tx: mpsc::Sender<VcpuToVmmEvent>,
    ) -> Result<Self> {
        log::info!("[vmm]: initializing vmm");
        let kvm = Kvm::new()?;
        log::info!("[vmm]: kvm api version: {}", kvm.get_api_version());

        if !kvm.check_extension(kvm_ioctls::Cap::UserMemory) {
            return Err(anyhow!("[vmm]: kvm user memory extension not available"));
        }

        let vm_fd = Arc::new(kvm.create_vm()?);
        log::info!("[vmm]: vm created with fd: {}", vm_fd.as_raw_fd());

        vm_fd.create_irq_chip()?;
        vm_fd.create_pit2(kvm_pit_config::default())?;
        log::info!("[vmm]: vm created with fd: {}", vm_fd.as_raw_fd());

        Ok(Self {
            kvm,
            vm_fd,
            status: VmStatus::NotStarted,
            config: MachineConfig {
                vcpu_count: 1,
                mem_size_mib: 64,
            },
            from_api_rx,
            to_api_tx,
            boot_source: None,
            api_event_fd,
            id: subscriber_id(),
            guest_memory: None,
            vcpu_to_vmm_tx,
            pause_resume_resp_tx: None,
            irq_trigger: None,
            vmm_to_vcpu_tx: None,
            vcpu_handle: None,
            vcpu_thread_id: None,
            device_manager: DeviceManager::new(),
        })
    }

    fn configure_guest(
        vcpu_fd: &VcpuFd,
        guest_mem: Arc<GuestMemory>,
        _config: &MachineConfig,
        boot_source: Option<&BootSource>,
    ) -> Result<()> {
        log::debug!("[vmm]: configuring guest sregs, regs, and memory layout");
        let mut sregs = vcpu_fd.get_sregs()?;

        let kernel_load_result = Self::configure_boot(&guest_mem, boot_source)?;
        Self::configure_gdt(&guest_mem, &mut sregs)?;
        Self::configure_idt(&guest_mem, &mut sregs)?;
        Self::configure_page_tables(&guest_mem)?;
        Self::configure_registers(vcpu_fd, &guest_mem, &mut sregs, kernel_load_result)?;

        Ok(())
    }

    fn configure_gdt(guest_mem: &GuestMemory, sregs: &mut kvm_bindings::kvm_sregs) -> Result<()> {
        let mut gdt = GlobalDescriptorTable::new();
        let code64_segment = Descriptor::UserSegment(
            (DescriptorFlags::PRESENT
                | DescriptorFlags::EXECUTABLE
                | DescriptorFlags::USER_SEGMENT
                | DescriptorFlags::LONG_MODE)
                .bits(),
        );
        let data_segment = Descriptor::UserSegment(
            (DescriptorFlags::PRESENT | DescriptorFlags::WRITABLE | DescriptorFlags::USER_SEGMENT)
                .bits(),
        );
        gdt.append(code64_segment);
        gdt.append(data_segment);
        let mem_slice = guest_mem.as_slice();
        let gdt_bytes = unsafe {
            std::slice::from_raw_parts(
                &gdt as *const _ as *const u8,
                size_of::<GlobalDescriptorTable>(),
            )
        };
        guest_mem.write_slice(gdt_bytes, GDT_ADDR)?;

        sregs.gdt.base = GDT_ADDR;
        sregs.gdt.limit = (size_of::<GlobalDescriptorTable>() - 1) as u16;
        log::debug!("[vmm]: gdt configured");

        Ok(())
    }

    fn configure_idt(guest_mem: &GuestMemory, sregs: &mut kvm_bindings::kvm_sregs) -> Result<()> {
        let mut idt = InterruptDescriptorTable::new();

        let pf_handler_addr = page_fault_handler as *const () as u64;
        unsafe {
            idt.page_fault
                .set_handler_addr(VirtAddr::new(pf_handler_addr));
        }

        let timer_handler_addr = timer_handler as *const () as u64;
        unsafe {
            idt[TIMER_INTERRUPT_VECTOR].set_handler_addr(VirtAddr::new(timer_handler_addr));
        }

        let spurious_handler_addr = spurious_interrupt_handler as *const () as u64;
        unsafe {
            idt[SPURIOUS_INTERRUPT_VECTOR].set_handler_addr(VirtAddr::new(spurious_handler_addr));
        }

        let mem_slice = guest_mem.as_slice();
        let idt_bytes = unsafe {
            std::slice::from_raw_parts(
                &idt as *const _ as *const u8,
                size_of::<InterruptDescriptorTable>(),
            )
        };
        guest_mem.write_slice(idt_bytes, IDT_ADDR)?;

        sregs.idt.base = IDT_ADDR;
        sregs.idt.limit = (size_of::<InterruptDescriptorTable>() - 1) as u16;
        log::debug!("[vmm]: idt configured");

        Ok(())
    }

    fn configure_page_tables(guest_mem: &GuestMemory) -> Result<()> {
        let mem_slice = guest_mem.as_slice();
        let pml4 = &mut unsafe {
            &mut *((mem_slice.as_mut_ptr().add(PML4_ADDR as usize)) as *mut PageTable)
        };
        let pdpt = &mut unsafe {
            &mut *((mem_slice.as_mut_ptr().add(PDPT_ADDR as usize)) as *mut PageTable)
        };
        let pd = &mut unsafe {
            &mut *((mem_slice.as_mut_ptr().add(PD_ADDR as usize)) as *mut PageTable)
        };
        pml4.zero();
        pdpt.zero();
        pd.zero();

        pml4[0].set_addr(
            PhysAddr::new(PDPT_ADDR),
            PageTableFlags::PRESENT | PageTableFlags::WRITABLE,
        );
        pdpt[0].set_addr(
            PhysAddr::new(PD_ADDR),
            PageTableFlags::PRESENT | PageTableFlags::WRITABLE,
        );
        pd[0].set_addr(
            PhysAddr::new(0x0),
            PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::HUGE_PAGE,
        );
        log::debug!("[vmm]: page tables configured for long mode");

        Ok(())
    }

    fn configure_boot(
        guest_mem: &GuestMemory,
        boot_source: Option<&BootSource>,
    ) -> Result<Option<KernelLoadResult>> {
        if let Some(bs) = boot_source {
            let boot_args = bs.boot_args.as_deref();
            let result = boot::load_kernel(&bs.kernel_image_path, guest_mem, boot_args)?;
            log::info!(
                "[vmm]: kernel loaded, entry at {:#x}, boot_params at {:#x}",
                result.entry_addr,
                result.boot_params_addr.unwrap_or(0)
            );
            Ok(Some(result))
        } else {
            let trampoline_size =
                trampoline_end as *const () as usize - trampoline_start as *const () as usize;
            let trampoline_bytes = unsafe {
                std::slice::from_raw_parts(trampoline_start as *const u8, trampoline_size)
            };
            guest_mem.write_slice(trampoline_bytes, TRAMPOLINE_ADDR)?;
            log::debug!("[vmm]: trampoline copied to guest memory");
            Ok(None)
        }
    }

    fn configure_registers(
        vcpu_fd: &VcpuFd,
        guest_mem: &GuestMemory,
        sregs: &mut kvm_bindings::kvm_sregs,
        kernel_load_result: Option<KernelLoadResult>,
    ) -> Result<()> {
        // doing minimalist boot like firecracker (no bios)
        sregs.cr0 = (Cr0Flags::PROTECTED_MODE_ENABLE | Cr0Flags::PAGING).bits(); // protected required for 32, paging required for 64
        sregs.cr4 = Cr4Flags::PHYSICAL_ADDRESS_EXTENSION.bits(); // 32-bit required
        sregs.efer = (EferFlags::LONG_MODE_ENABLE | EferFlags::LONG_MODE_ACTIVE).bits();
        sregs.cr3 = PML4_ADDR; // 64-bit required
        log::debug!("[vmm]: control registers configured");

        // maybe reread docs and replace with kernel_code segment
        sregs.cs = kvm_segment {
            base: 0,
            limit: 0xffffffff,
            selector: GDT_CODE64_SELECTOR,
            present: 1,
            type_: 11, // 1011: Accessed, Readable, Executable
            dpl: 0,
            db: 0, // 1 for 32-bit, 0 for 64-bit
            s: 1,  // code/data segment
            l: 1,  // 0 for 32-bit, 1 for 64-bit
            g: 1,  // 4kb granularity
            ..Default::default()
        };
        sregs.ds = kvm_segment {
            base: 0,
            limit: 0xffffffff,
            selector: GDT_DATA_SELECTOR,
            present: 1,
            type_: 3, // 0011: Accessed, Writable
            dpl: 0,
            db: 0, // 1 for 32-bit, 0 for 64-bit (( do we need to set 1 for data here even in 64bit ? ))
            s: 1,  // code/data segment
            l: 0,  // always zero for data
            g: 1,  // 4kb granularity
            ..Default::default()
        };
        sregs.ss = sregs.ds;
        sregs.es = sregs.ds;
        sregs.fs = sregs.ds;
        sregs.gs = sregs.ds;
        log::debug!("[vmm]: segment registers configured");
        vcpu_fd.set_sregs(&sregs).expect("failed to set sregs");

        let mut regs = vcpu_fd.get_regs().expect("failed to get regs");

        if let Some(kl) = kernel_load_result {
            regs.rip = kl.entry_addr;
            if let Some(bp_addr) = kl.boot_params_addr {
                regs.rsi = bp_addr; // linux boot protocol, zero page
            }
            log::info!(
                "[vmm]: kernel entry at {:#x}, boot_params at RSI={:#x}",
                regs.rip,
                regs.rsi
            );
        } else {
            regs.rip = TRAMPOLINE_ADDR;
            log::info!(
                "[vmm]: no kernel loaded, using trampoline at {:#x}",
                regs.rip
            );
        }

        regs.rsp = guest_mem.size as u64;
        regs.rflags = 0x2u64;
        log::debug!("[vmm]: general purpose registers configured");
        vcpu_fd.set_regs(&regs).expect("failed to set regs");

        Ok(())
    }

    async fn process_api_requests(&mut self) -> Result<()> {
        while let Ok(request) = self.from_api_rx.try_recv() {
            let response = match request {
                VmmRequest::Action(action) => {
                    log::info!("[vmm]: processing VmmAction: {:?}", action);
                    self.handle_action(action).await
                }
                VmmRequest::GetConfig => {
                    log::info!("[vmm]: received getconfig request");
                    Ok(VmmData::MachineConfig(self.config.clone()))
                }
            };
            self.to_api_tx.send(Box::new(response)).await?;
        }
        Ok(())
    }

    async fn handle_action(&mut self, action: VmmAction) -> VmmResponse {
        match action {
            VmmAction::Start => self.handle_start().await,
            VmmAction::Configure(config) => self.handle_configure(config),
            VmmAction::Pause(resp_tx) => self.handle_pause(resp_tx),
            VmmAction::Resume(resp_tx) => self.handle_resume(resp_tx),
            VmmAction::SetBootSource(boot_source) => self.handle_set_boot_source(boot_source),
            VmmAction::AddDrive(drive) => self.handle_add_drive(drive).await,
            VmmAction::AddConsole => self.handle_add_console().await,
            VmmAction::AddNetworkInterface(net_iface) => self.handle_add_net(net_iface),
            VmmAction::AddVsock(vsock) => self.handle_add_vsock(vsock),
            VmmAction::CreateSnapshot => self.handle_create_snapshot(),
            VmmAction::LoadSnapshot => self.handle_load_snapshot(),
        }
    }

    async fn handle_start(&mut self) -> VmmResponse {
        if self.status != VmStatus::NotStarted && self.status != VmStatus::Halted {
            return Err(VmmError::InvalidVmState(self.status.clone()));
        }

        log::info!("[vmm]: received start action, spawning vcpu thread");
        let vcpu_fd = self.vm_fd.create_vcpu(0).map_err(VmmError::KvmIoctl)?;
        log::info!("[vmm]: vcpu created with fd: {}", vcpu_fd.as_raw_fd());

        let (vmm_to_vcpu_tx, vmm_to_vcpu_rx) = mpsc::channel(10);
        self.vmm_to_vcpu_tx = Some(vmm_to_vcpu_tx);

        let (tid_tx, mut tid_rx) = mpsc::channel(1);

        let mem_size = self.config.mem_size_mib as usize * 1024 * 1024;
        let guest_mem = Arc::new(GuestMemory::new(mem_size).map_err(VmmError::GuestMemory)?);
        log::info!("[vmm]: guest memory created");

        let mem_region = kvm_userspace_memory_region {
            slot: 0,
            guest_phys_addr: 0, // TODO: GuestAddress(0)
            memory_size: mem_size as u64,
            userspace_addr: guest_mem.mem as u64,
            flags: 0,
        };
        log::info!("[vmm]: setting user memory region for the vm");
        self.guest_memory = Some(guest_mem.clone());
        unsafe { self.vm_fd.set_user_memory_region(mem_region) }?;

        let config_clone = self.config.clone();
        let vcpu_to_vmm_tx_clone = self.vcpu_to_vmm_tx.clone();
        let guest_mem_clone = guest_mem.clone();
        let boot_source_clone = self.boot_source.clone();
        let mmio_bus = self.device_manager.mmio_bus();

        self.vcpu_handle = Some(spawn_blocking(move || {
            log::info!("[vcpu_thread]: vcpu thread started");

            let tid: Pthread = nix::sys::pthread::pthread_self();
            // important: "as 64" needed for musl
            tid_tx
                .blocking_send(tid as u64)
                .expect("failed to send thread id");

            if let Err(e) = Self::configure_guest(
                &vcpu_fd,
                guest_mem_clone,
                &config_clone,
                boot_source_clone.as_ref(),
            ) {
                log::error!("[vcpu_thread]: failed to configure guest: {}", e);
                let _ = vcpu_to_vmm_tx_clone
                    .blocking_send(VcpuToVmmEvent::VcpuStatus(VmStatus::Failed));
                return Err(e);
            };

            // TODO: recheck
            let result = run_vcpu_loop(vcpu_fd, vmm_to_vcpu_rx, mmio_bus, vcpu_to_vmm_tx_clone);
            log::info!("[vcpu_thread]: vcpu thread finished");
            result.map_err(anyhow::Error::from) // TODO: replace with proper err
        }));

        if let Some(tid_val) = tid_rx.recv().await {
            self.vcpu_thread_id = Some(tid_val as Pthread);
        }

        self.status = VmStatus::Running;
        log::info!("[vmm]: status changed to running");
        Ok(VmmData::Empty)
    }

    fn handle_configure(&mut self, new_config: MachineConfig) -> VmmResponse {
        if self.status != VmStatus::NotStarted {
            return Err(VmmError::InvalidVmState(self.status.clone()));
        }
        self.config = new_config;
        log::info!("[vmm]: vm configured with {:?}", self.config);
        Ok(VmmData::Empty)
    }

    fn handle_pause(&mut self, resp_tx: oneshot::Sender<Result<(), String>>) -> VmmResponse {
        if self.status != VmStatus::Running {
            let _ = resp_tx.send(Err(format!("cannot pause vm in state {:?}", self.status)));
        } else if let Some(vcpu_tx) = &self.vmm_to_vcpu_tx {
            self.pause_resume_resp_tx = Some(resp_tx);
            if let Err(e) = vcpu_tx.try_send(VmmToVcpuEvent::Pause) {
                log::error!("[vmm]: failed to send pause event to vcpu: {}", e);
            } else if let Some(tid) = self.vcpu_thread_id {
                if let Err(e) = nix::sys::pthread::pthread_kill(tid, Some(Signal::SIGUSR1)) {
                    log::error!("[vmm]: failed to send signal to vcpu thread: {}", e);
                }
            }
        }
        Ok(VmmData::Empty)
    }

    fn handle_resume(&mut self, resp_tx: oneshot::Sender<Result<(), String>>) -> VmmResponse {
        if self.status != VmStatus::Paused {
            let _ = resp_tx.send(Err(format!("cannot resume vm in state {:?}", self.status)));
        } else if let Some(vcpu_tx) = &self.vmm_to_vcpu_tx {
            self.pause_resume_resp_tx = Some(resp_tx);
            if let Err(e) = vcpu_tx.try_send(VmmToVcpuEvent::Resume) {
                log::error!("[vmm]: failed to send resume event to vcpu: {}", e);
            }
        }
        Ok(VmmData::Empty)
    }

    fn handle_set_boot_source(&mut self, boot_source: BootSource) -> VmmResponse {
        if self.status != VmStatus::NotStarted {
            return Err(VmmError::InvalidVmState(self.status.clone()));
        }

        let kernel_path = Path::new(&boot_source.kernel_image_path);
        if !kernel_path.exists() || !kernel_path.is_file() {
            return Err(VmmError::InvalidBootSource(
                boot_source.kernel_image_path.to_string_lossy().to_string(),
            ));
        }

        let kernel_size = kernel_path.metadata()?.len();
        if kernel_size > self.config.mem_size_mib as u64 * 1024 * 1024 {
            return Err(VmmError::KernelTooLarge);
        }

        log::info!(
            "[vmm]: boot source configured: kernel at {:?}, size: {} bytes",
            boot_source.kernel_image_path,
            kernel_size
        );
        self.boot_source = Some(boot_source);
        Ok(VmmData::Empty)
    }

    async fn handle_add_drive(&mut self, drive: Drive) -> VmmResponse {
        log::info!("[vmm]: received AddDrive action: {:?}", drive);
        let guest_mem = self
            .guest_memory
            .clone()
            .context("guest memory not initialized")?;
        self.device_manager
            .add_drive(self.vm_fd.clone(), guest_mem, drive)
            .await?;
        Ok(VmmData::Empty)
    }

    async fn handle_add_console(&mut self) -> VmmResponse {
        log::info!("[vmm]: received AddConsole action");
        let guest_mem = self
            .guest_memory
            .clone()
            .context("guest memory not initialized")?; // TODO: this should be done on start

        let (stdin_tx, stdin_rx) = mpsc::channel::<u8>(128);
        let (stdout_tx, mut stdout_rx) = mpsc::channel::<Vec<u8>>(128);

        tokio::spawn(async move {
            let mut stdin = tokio::io::stdin();
            loop {
                let mut buf = [0u8; 1];
                // TODO: this should be enabled only when terminal is in raw mode
                if stdin.read_exact(&mut buf).await.is_ok() {
                    if stdin_tx.send(buf[0]).await.is_err() {
                        log::warn!("[stdin-task]: virtio-console worker err");
                        break;
                    }
                }
            }
        });

        tokio::spawn(async move {
            let mut stdout = tokio::io::stdout();
            while let Some(data) = stdout_rx.recv().await {
                if let Err(e) = stdout.write_all(&data).await {
                    log::warn!("[stdout-task]: failed to write to stdout: {}, exiting", e);
                    break;
                }
                stdout.flush().await.ok();
            }
        });

        self.device_manager
            .add_console(
                self.vm_fd.clone(),
                guest_mem,
                stdout_tx,
                Arc::new(Mutex::new(stdin_rx)),
            )
            .await?;

        Ok(VmmData::Empty)
    }

    fn handle_add_net(&self, net_iface: NetworkInterface) -> VmmResponse {
        log::info!(
            "[vmm]: received AddNetworkInterface action: {:?}",
            net_iface
        );
        Ok(VmmData::Empty)
    }

    fn handle_add_vsock(&self, vsock: Vsock) -> VmmResponse {
        log::info!("[vmm]: received AddVsock action: {:?}", vsock);
        Ok(VmmData::Empty)
    }

    fn handle_create_snapshot(&self) -> VmmResponse {
        log::info!("[vmm]: received CreateSnapshot action");
        Ok(VmmData::Empty)
    }

    fn handle_load_snapshot(&self) -> VmmResponse {
        log::info!("[vmm]: received LoadSnapshot action");
        Ok(VmmData::Empty)
    }
}

pub async fn run_vmm(
    vmm_arc: Arc<Mutex<Vmm>>,
    mut vcpu_to_vmm_rx: mpsc::Receiver<VcpuToVmmEvent>,
) -> Result<()> {
    log::info!("[vmm]: starting vmm event loop");
    let api_event_fd_arc = {
        let vmm = vmm_arc.lock().await;
        vmm.api_event_fd.clone()
    };
    let api_event_fd = AsyncFd::new(api_event_fd_arc)?;
    let mut sigint = signal(SignalKind::interrupt())?;

    loop {
        tokio::select! {
            biased;

            vcpu_event = vcpu_to_vmm_rx.recv() => {
                 match vcpu_event {
                     Some(VcpuToVmmEvent::VcpuStatus(status)) => {
                        let mut vmm = vmm_arc.lock().await;
                        vmm.status = status.clone();
                        log::info!("[vmm]: vcpu thread confirmed status change to {:?}", vmm.status);
                         if status == VmStatus::Halted || status == VmStatus::Failed {
                             vmm.vcpu_thread_id = None;
                             vmm.vcpu_handle = None;
                         }
                        if let Some(resp_tx) = vmm.pause_resume_resp_tx.take() {
                            let _ = resp_tx.send(Ok(()));
                        }
                     }
                     None => {
                         log::warn!("[vmm]: vmm event channel closed unexpectedly");
                     }
                 }
             }

            guard = api_event_fd.readable() => {
                let mut guard = guard?;
                match guard.get_inner().read() {
                    Ok(_) => {
                        log::info!("[vmm]: processing api event");
                        if let Err(e) = vmm_arc.lock().await.process_api_requests().await {
                            log::error!("[vmm]: failed to send response to api: {}", e);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        log::debug!("[vmm]: api_event_fd returned EAGAIN (spurious wakeup)");
                    }
                    Err(e) => {
                        return Err(anyhow!("[vmm]: failed to read from api_event_fd: {}", e));
                    }
                }
                guard.clear_ready();
            }
            _ = sigint.recv() => {
                log::info!("[vmm]: received SIGINT, shutting down");
                break;
            }
        }
    }

    log::info!("[vmm]: shutting down, cleaning up devices");
    let mut vmm = vmm_arc.lock().await;
    let vmm_fd_clone = vmm.vm_fd.clone();
    let device_ids = vmm.device_manager.get_all_device_ids().await;
    for device_id in &device_ids {
        if let Err(e) = vmm
            .device_manager
            .remove_device(&vmm_fd_clone, &device_id)
            .await
        {
            log::error!("[vmm]: failed to remove device {:?}: {}", device_id, e);
        }
    }
    log::info!("[vmm]: all devices removed, shutdown complete");

    Ok(())
}

fn run_vcpu_loop(
    mut vcpu_fd: VcpuFd,
    mut vmm_to_vcpu_rx: mpsc::Receiver<VmmToVcpuEvent>,
    mmio_bus: Arc<MmioBus>,
    vcpu_to_vmm_tx: mpsc::Sender<VcpuToVmmEvent>,
) -> Result<()> {
    log::info!("[vcpu_thread]: vcpu loop started");
    // TODO: use tokio Mutex for mmio_bus ?
    'vcpu_loop: loop {
        while let Ok(event) = vmm_to_vcpu_rx.try_recv() {
            match event {
                VmmToVcpuEvent::Pause => {
                    log::info!(
                        "[vcpu_thread]: received pause event, sending confirmation and entering paused state"
                    );
                    let _ =
                        vcpu_to_vmm_tx.blocking_send(VcpuToVmmEvent::VcpuStatus(VmStatus::Paused));
                    match vmm_to_vcpu_rx.blocking_recv() {
                        Some(VmmToVcpuEvent::Resume) => {
                            log::info!(
                                "[vcpu_thread]: received resume event, sending confirmation and exiting paused state"
                            );
                            let _ = vcpu_to_vmm_tx
                                .blocking_send(VcpuToVmmEvent::VcpuStatus(VmStatus::Running));
                            continue 'vcpu_loop;
                        }
                        Some(other_event) => {
                            log::warn!(
                                "[vcpu_thread]: received unexpected event while paused: {:?}",
                                other_event
                            );
                            let _ = vcpu_to_vmm_tx
                                .blocking_send(VcpuToVmmEvent::VcpuStatus(VmStatus::Failed));
                            break 'vcpu_loop;
                            // TODO: handle stop event
                        }
                        None => {
                            log::info!("[vcpu_thread]: event channel closed, exiting");
                            let _ = vcpu_to_vmm_tx
                                .blocking_send(VcpuToVmmEvent::VcpuStatus(VmStatus::Failed));
                            break 'vcpu_loop;
                        }
                    }
                }
                VmmToVcpuEvent::Resume => {
                    log::warn!("[vcpu_thread]: received resume event while already running");
                }
            }
        }

        match vcpu_fd.run() {
            Ok(exit_reason) => {
                if let Some(new_status) = handle_vmexit(exit_reason, &mmio_bus)? {
                    log::info!(
                        "[vcpu_thread]: vcpu signaled exit with status {:?}",
                        new_status
                    );
                    vcpu_to_vmm_tx.blocking_send(VcpuToVmmEvent::VcpuStatus(new_status))?;
                    break 'vcpu_loop;
                }
            }
            Err(e) => {
                if e.errno() == libc::EAGAIN {
                    continue 'vcpu_loop;
                }
                if e.errno() == libc::EINTR {
                    log::debug!("[vcpu_thread]: vcpu run interrupted by signal");
                    continue 'vcpu_loop;
                }
                log::error!("[vcpu_thread]: vcpu run error: {}", e);
                vcpu_to_vmm_tx.blocking_send(VcpuToVmmEvent::VcpuStatus(VmStatus::Failed))?;
                return Err(e.into());
            }
        }
    }
    Ok(())
}

fn handle_vmexit(exit_reason: VcpuExit<'_>, mmio_bus: &MmioBus) -> Result<Option<VmStatus>> {
    match exit_reason {
        VcpuExit::Hlt => {
            log::info!("[vcpu_thread]: guest halted");
            Ok(Some(VmStatus::Halted))
        }
        VcpuExit::IoIn(addr, _data) => {
            log::debug!("[vcpu_thread]: guest IoIn on port {:#x}", addr);
            if addr != COM1_PORT {
                log::warn!("[vcpu_thread]: unhandled io_in port {:#x}", addr);
            }
            Ok(None)
        }
        VcpuExit::IoOut(addr, data) => {
            if addr == COM1_PORT || addr == DEBUG_PORT {
                for b in data {
                    print!("{}", *b as char);
                }
            } else {
                log::warn!("[vcpu_thread]: unhandled io_out port {:#x}", addr);
            }
            Ok(None)
        }
        VcpuExit::MmioRead(addr, data) => {
            // TODO: make devices sync instead
            let rt = tokio::runtime::Handle::current();
            if let Some((range, device)) = rt.block_on(mmio_bus.find_device_by_addr(addr)) {
                let offset = addr - range.start;
                let _ = rt.block_on(device.lock()).read_config(offset, data);
            } else {
                log::warn!(
                    "[vcpu_thread]: unhandled mmio read at {:#x}, data length: {}",
                    addr,
                    data.len()
                );
            }
            Ok(None)
        }
        VcpuExit::MmioWrite(addr, data) => {
            // TODO: make devices sync instead
            let rt = tokio::runtime::Handle::current();
            if let Some((range, device)) = rt.block_on(mmio_bus.find_device_by_addr(addr)) {
                let offset = addr - range.start;
                let _ = rt.block_on(device.lock()).write_config(offset, data);
            } else {
                log::warn!(
                    "[vcpu_thread]: unhandled mmio write at {:#x}, data: {:?}",
                    addr,
                    data
                );
            }
            Ok(None)
        }
        VcpuExit::Shutdown => {
            log::error!("[vcpu_thread]: received shutdown exit. fatal guest error (triple fault).");
            Ok(Some(VmStatus::Failed))
        }
        other => panic!("[vcpu_thread]: unhandled vm exit: {:?}", other),
    }
}

pub fn subscriber_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}
