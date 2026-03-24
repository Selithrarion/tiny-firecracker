use crate::vmm::{VmmAction, VmmRequest};
use crate::vmm::{VmmData, VmmError, VmmResponse};
use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, put},
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use thiserror::Error;
use tokio::net::UnixListener;
use tokio::sync::{Mutex, mpsc, oneshot};
use vmm_sys_util::eventfd::EventFd;

#[derive(Error, Debug)]
pub enum ApiError {
    #[error("internal server error: {0}")]
    Internal(#[from] anyhow::Error),
    #[error("failed to send request to vmm")]
    VmmSendError,
    #[error("vmm action failed: {0}")]
    VmmActionError(#[from] VmmError),
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, error_message) = match &self {
            ApiError::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, self.to_string()),
            ApiError::VmmSendError => (StatusCode::INTERNAL_SERVER_ERROR, self.to_string()),
            ApiError::VmmActionError(vmm_err) => match vmm_err {
                VmmError::InvalidVmState(_) => (StatusCode::CONFLICT, vmm_err.to_string()),
                _ => (StatusCode::BAD_REQUEST, vmm_err.to_string()),
            },
        };
        let body = Json(serde_json::json!({ "error": error_message }));
        (status, body).into_response()
    }
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq)]
#[serde(rename_all = "PascalCase")]
pub enum VmStatus {
    NotStarted,
    Running,
    Halted,
    Paused,
    Failed,
}

#[allow(dead_code)]
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct MachineConfig {
    pub vcpu_count: u8,
    pub mem_size_mib: u32,
    // pub smt: bool,
    // pub track_dirty_pages: bool,
    // pub huge_pages: HugePageConfig,
}

#[allow(dead_code)]
#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum HugePageConfig {
    None,
    // TODO: 2MB, 1GB
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct BootSource {
    pub kernel_image_path: PathBuf,
    pub boot_args: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Drive {
    pub drive_id: String,
    pub path_on_host: PathBuf,
    pub is_root_device: bool,
    pub is_read_only: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct NetworkInterface {
    pub iface_id: String,
    pub host_dev_name: String,
    pub guest_mac: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Vsock {
    pub vsock_id: String,
    pub guest_cid: u32,
    // pub uds_path: PathBuf,
}

#[derive(Deserialize, Debug, PartialEq, Eq)]
pub enum VmActionType {
    InstanceStart,
    Pause,
    Resume,
}

#[derive(Deserialize)]
pub struct ActionRequest {
    pub action_type: VmActionType,
}

#[derive(Deserialize, Debug)]
pub struct CreateSnapshotRequest {
    // snapshot_type: "Full" | "Diff"
    // snapshot_path: PathBuf
    // mem_file_path: PathBuf
}

async fn put_actions(
    State(state): State<ApiState>,
    Json(payload): Json<ActionRequest>,
) -> Result<StatusCode, ApiError> {
    log::info!("[api]: received action request: {:?}", payload.action_type);

    let (action, requires_response) = match payload.action_type {
        VmActionType::InstanceStart => (VmmAction::Start, None),
        VmActionType::Pause => {
            let (resp_tx, resp_rx) = oneshot::channel();
            (VmmAction::Pause(resp_tx), Some(resp_rx))
        }
        VmActionType::Resume => {
            let (resp_tx, resp_rx) = oneshot::channel();
            (VmmAction::Resume(resp_tx), Some(resp_rx))
        }
    };

    if let Some(resp_rx) = requires_response {
        handle_oneshot_response(resp_rx).await
    } else {
        send_request_and_wait(&state, VmmRequest::Action(action)).await?;
        Ok(StatusCode::NO_CONTENT)
    }
}

async fn get_machine_config(
    State(state): State<ApiState>,
) -> Result<Json<MachineConfig>, ApiError> {
    log::info!("[api]: received get machine config request");

    let response = send_request_and_wait(&state, VmmRequest::GetConfig).await?;
    if let VmmData::MachineConfig(config) = response {
        Ok(Json(config))
    } else {
        Err(ApiError::Internal(anyhow::anyhow!(
            "vmm returned unexpected data for get_machine_config"
        )))
    }
}

async fn put_machine_config(
    State(state): State<ApiState>,
    Json(payload): Json<MachineConfig>,
) -> Result<StatusCode, ApiError> {
    log::info!("[api]: received put machine config request: {:?}", payload);
    send_request_and_wait(&state, VmmRequest::Action(VmmAction::Configure(payload))).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn put_boot_source(
    State(state): State<ApiState>,
    Json(payload): Json<BootSource>,
) -> Result<StatusCode, ApiError> {
    log::info!("[api]: received put boot source request: {:?}", payload);
    send_request_and_wait(
        &state,
        VmmRequest::Action(VmmAction::SetBootSource(payload)),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn send_request_and_wait(state: &ApiState, request: VmmRequest) -> Result<VmmData, ApiError> {
    state
        .to_vmm
        .send(request)
        .await
        .map_err(|_| ApiError::VmmSendError)?;

    state
        .api_event_fd
        .write(1)
        .map_err(|_| ApiError::VmmSendError)?;

    // TODO: potential deadlock, have to make process_api_requests async
    if let Some(response) = state.from_vmm.lock().await.recv().await {
        (*response).map_err(ApiError::VmmActionError)
    } else {
        Err(ApiError::Internal(anyhow::anyhow!("vmm did not respond")))
    }
}

async fn handle_oneshot_response(
    resp_rx: oneshot::Receiver<Result<(), String>>,
) -> Result<StatusCode, ApiError> {
    match resp_rx.await {
        Ok(Ok(_)) => Ok(StatusCode::NO_CONTENT),
        Ok(Err(e)) => Err(ApiError::Internal(anyhow::anyhow!(e))),
        Err(_) => Err(ApiError::Internal(anyhow::anyhow!("vmm did not respond"))),
    }
}

async fn put_console(State(state): State<ApiState>) -> Result<StatusCode, ApiError> {
    log::info!("[api]: received put console request");
    send_request_and_wait(&state, VmmRequest::Action(VmmAction::AddConsole)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn put_drive(
    State(state): State<ApiState>,
    Path(drive_id): Path<String>,
    Json(payload): Json<Drive>,
) -> Result<StatusCode, ApiError> {
    log::info!(
        "[api]: received put drive request for {}: {:?}",
        drive_id,
        payload
    );
    send_request_and_wait(&state, VmmRequest::Action(VmmAction::AddDrive(payload))).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn put_network_interface(
    Path(iface_id): Path<String>,
    Json(payload): Json<NetworkInterface>,
) -> Result<StatusCode, ApiError> {
    log::info!(
        "[api]: received put network interface request for {}: {:?}",
        iface_id,
        payload
    );
    Err(ApiError::Internal(anyhow::anyhow!("not implemented")))
}

async fn put_vsock() -> Result<StatusCode, ApiError> {
    log::info!("[api]: received put vsock request");
    Err(ApiError::Internal(anyhow::anyhow!("not implemented")))
}

async fn create_snapshot(
    Json(payload): Json<CreateSnapshotRequest>,
) -> Result<StatusCode, ApiError> {
    log::info!("[api]: received create snapshot request: {:?}", payload);
    Err(ApiError::Internal(anyhow::anyhow!("not implemented")))
}

async fn load_snapshot() -> Result<StatusCode, ApiError> {
    log::info!("[api]: received load snapshot request");
    Err(ApiError::Internal(anyhow::anyhow!("not implemented")))
}

#[derive(Clone)]
struct ApiState {
    to_vmm: mpsc::Sender<VmmRequest>,
    from_vmm: Arc<Mutex<mpsc::Receiver<Box<VmmResponse>>>>,
    api_event_fd: Arc<EventFd>,
}

pub async fn start_api_server(
    socket_path: PathBuf,
    to_vmm: mpsc::Sender<VmmRequest>,
    from_vmm: mpsc::Receiver<Box<VmmResponse>>,
    api_event_fd: Arc<EventFd>,
) -> Result<()> {
    log::info!("[api]: starting api server");
    if socket_path.exists() {
        std::fs::remove_file(&socket_path)?;
    }

    let app = Router::new()
        .route("/machine-config", get(get_machine_config))
        .route("/machine-config", put(put_machine_config))
        .route("/actions", put(put_actions))
        .route("/boot-source", put(put_boot_source))
        .route("/console", put(put_console))
        .route("/drives/{drive_id}", put(put_drive))
        .route("/network-interfaces/{iface_id}", put(put_network_interface))
        .route("/vsock", put(put_vsock))
        .route("/snapshot/create", put(create_snapshot))
        .route("/snapshot/load", put(load_snapshot))
        .route("/", get(|| async { "hello" }))
        .with_state(ApiState {
            to_vmm,
            from_vmm: Arc::new(Mutex::new(from_vmm)),
            api_event_fd,
        });

    let listener = UnixListener::bind(&socket_path).context("failed to bind to unix socket")?;
    log::info!("[api]: server listening on {:?}", &socket_path);
    axum::serve(listener, app.into_make_service())
        .await
        .context("axum server unexpectedly exited")
}
