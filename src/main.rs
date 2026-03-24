use anyhow::Result;
use std::path::PathBuf;
use std::sync::Arc;
use tiny_firecracker::api;
use tiny_firecracker::terminal::enable_raw_mode;
use tiny_firecracker::vmm;
use tokio::sync::{Mutex, mpsc};
use tracing_subscriber::EnvFilter;
use vmm_sys_util::eventfd::{EFD_CLOEXEC, EventFd};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    let (to_vmm_tx, from_api_rx) = mpsc::channel::<vmm::VmmRequest>(128);
    let (to_api_tx, from_vmm_rx) = mpsc::channel::<Box<vmm::VmmResponse>>(128);
    let (vcpu_to_vmm_tx, vcpu_to_vmm_rx) = mpsc::channel(1);
    let api_event_fd = Arc::new(EventFd::new(EFD_CLOEXEC)?);

    let vmm = Arc::new(Mutex::new(vmm::Vmm::new(
        from_api_rx,
        to_api_tx,
        api_event_fd.clone(),
        vcpu_to_vmm_tx,
    )?));
    let socket_path = PathBuf::from("/tmp/tiny-firecracker.sock");
    let _raw_mode_guard = enable_raw_mode()?;

    let api_server = api::start_api_server(socket_path, to_vmm_tx, from_vmm_rx, api_event_fd);
    let vmm_loop = vmm::run_vmm(vmm, vcpu_to_vmm_rx);

    tokio::select! {
         _ = tokio::signal::ctrl_c() => {
            log::info!("ctrl-c received, shutting down");
        }
        res = api_server => if let Err(e) = res { log::error!("api server error: {}", e); },
        res = vmm_loop => if let Err(e) = res { log::error!("vmm event loop error: {:?}", e); },
    }

    Ok(())
}
