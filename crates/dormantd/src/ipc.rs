//! IPC server for `dormantctl` communication.
//!
//! Listens on a Unix-domain socket (path from config, with an XDG-based
//! default chain) on Unix, or a Windows named pipe (`\\.\pipe\dormant-<user>`)
//! on Windows.  Accepts line-delimited JSON [`IpcRequest`]s, dispatches them to
//! the engine via [`ControlMsg`] channels, and writes [`IpcResponse`]s (or
//! `DaemonEvent` streams) back.  The connection handler is transport-generic;
//! only the accept loop differs per platform.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(unix)]
use anyhow::Context;
use anyhow::Result;
use dormant_core::ipc_proto::{
    BlankRequestMode, IpcRequest, IpcResponse, WearSamplingStatus, WearSamplingStatusMapEntry,
};
use dormant_core::observation::ReloadSource;
use dormant_core::reload::ReloadRequester;
use dormant_core::rules::{ControlMsg, DaemonEvent};
use dormant_doctor::DoctorService;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixListener;
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeServer;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::active_sampler::{
    ActiveSamplerHandle, SamplerCommand, SamplerError, SamplingState, SharedSamplerRegistry,
};
use crate::direct_switch::{DirectSwitchHandle, SwitchReason, switch_outcome_label};
use crate::state_publisher::SnapshotResult;

#[cfg(windows)]
use crate::ipc_pipe_security::PipeSecurity;

#[cfg(any(windows, test))]
pub(crate) fn protected_pipe_sddl(user_sid: &str) -> String {
    // An elevated token can default to the Administrators group as owner.
    // FA includes FILE_CREATE_PIPE_INSTANCE, which the daemon needs for replacement instances.
    format!("O:{user_sid}D:P(A;;FA;;;{user_sid})")
}

/// Maximum line length for IPC requests/responses (1 MB).
const MAX_LINE_BYTES: usize = 1_048_576;
const WEAR_SAMPLING_CONSENT_BUSY: &str = "wear_sampling_consent_busy";
type SelectedDisplays = Arc<dyn Fn() -> Vec<String> + Send + Sync>;
type CompositorOutputResolver = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

#[cfg(unix)]
struct SocketSetupGuard<'a> {
    socket_path: &'a Path,
    armed: bool,
}

#[cfg(unix)]
impl<'a> SocketSetupGuard<'a> {
    fn new(socket_path: &'a Path) -> Self {
        Self {
            socket_path,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for SocketSetupGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(self.socket_path);
        }
    }
}

#[cfg(unix)]
fn bind_socket(socket_path: &Path) -> Result<UnixListener> {
    let old_umask = unsafe { libc::umask(0o077) };
    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("bind Unix socket '{}'", socket_path.display()));
    unsafe { libc::umask(old_umask) };
    listener
}

#[cfg(unix)]
fn finish_socket_setup(
    listener: UnixListener,
    socket_path: &Path,
    set_permissions: impl FnOnce(&Path, std::fs::Permissions) -> std::io::Result<()>,
) -> Result<UnixListener> {
    let mut socket_setup = SocketSetupGuard::new(socket_path);
    let metadata = std::fs::metadata(socket_path)
        .with_context(|| format!("stat socket '{}'", socket_path.display()))?;
    let mut perms = metadata.permissions();
    perms.set_mode(0o600);
    set_permissions(socket_path, perms)
        .with_context(|| format!("set socket permissions '{}'", socket_path.display()))?;
    socket_setup.disarm();
    Ok(listener)
}

/// Unix-only listener setup: stale-socket recovery, parent-directory permission
/// checks, umask-guarded bind, and explicit `0o600`.
#[cfg(unix)]
fn bind_unix_listener(socket_path: &Path) -> Result<UnixListener> {
    use std::os::unix::fs::MetadataExt;

    // Stale-socket recovery: connect-test before bind so we never silently
    // replace a live daemon's socket.
    if socket_path.exists() {
        match std::os::unix::net::UnixStream::connect(socket_path) {
            Ok(_) => {
                anyhow::bail!(
                    "socket '{}' is already in use by a running daemon",
                    socket_path.display()
                );
            }
            Err(_) => {
                let _ = std::fs::remove_file(socket_path);
            }
        }
    }

    // Ensure parent directory exists with 0o700 permissions.
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create socket parent directory '{}'", parent.display()))?;
        // Refuse if group/world-writable or not owned by us.
        let meta = std::fs::metadata(parent)
            .with_context(|| format!("stat parent directory '{}'", parent.display()))?;
        let mode = meta.permissions().mode();
        // Check the write bits specifically (0o022 = group-write, 0o002 =
        // world-write).  Read/execute for group/world is acceptable (e.g.
        // /tmp with 0o1777 has the sticky bit but is world-writable — we
        // still reject that; the daemon should use a private subdir).
        if mode & 0o022 != 0 {
            anyhow::bail!(
                "socket parent directory '{}' has permissions {:#o}; \
                 group/world-writable directories are not allowed",
                parent.display(),
                mode & 0o777,
            );
        }
        let uid = unsafe { libc::geteuid() };
        if meta.uid() != uid {
            anyhow::bail!(
                "socket parent directory '{}' is owned by uid {} but we are {}",
                parent.display(),
                meta.uid(),
                uid,
            );
        }
    }

    // Use umask to ensure the socket is created 0o600 even before the
    // explicit set_permissions call.  At this point no concurrent
    // file-creating tasks are running — the engine and sensor sources open
    // sockets and serial ports, not files.  Umask is process-wide, so the
    // narrow window is safe.  The post-bind set_permissions is kept as
    // belt-and-braces.
    let listener = bind_socket(socket_path)?;

    // Explicit 0o600 after bind (belt-and-braces — umask already narrowed).
    finish_socket_setup(listener, socket_path, |path, permissions| {
        std::fs::set_permissions(path, permissions)
    })
}

#[derive(Clone)]
struct WearSamplingControls {
    sampler_registry: SharedSamplerRegistry,
    selected_displays: SelectedDisplays,
    compositor_output: CompositorOutputResolver,
    consent_gate: ConsentGate,
}

/// Daemon-wide ownership of the one portal consent dialog the operator can
/// meaningfully distinguish at a time.
#[derive(Clone, Debug, Default)]
pub(crate) struct ConsentGate {
    holder: Arc<Mutex<Option<String>>>,
}

impl ConsentGate {
    pub(crate) fn try_acquire(&self, display: &str) -> Result<ConsentGateLease, String> {
        let mut holder = self
            .holder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(current) = holder.as_deref() {
            Err(current.to_owned())
        } else {
            *holder = Some(display.to_owned());
            Ok(ConsentGateLease {
                gate: self.clone(),
                display: display.to_owned(),
            })
        }
    }
}

/// Releases the daemon-wide gate when the waiting IPC request reaches any
/// terminal result, including a dropped sampler reply during reload.
#[derive(Debug)]
pub(crate) struct ConsentGateLease {
    gate: ConsentGate,
    display: String,
}

impl Drop for ConsentGateLease {
    fn drop(&mut self) {
        let mut holder = self
            .gate
            .holder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if holder.as_deref() == Some(self.display.as_str()) {
            *holder = None;
        }
    }
}

/// Spawn the IPC server on a background task.
///
/// On Unix, binds `socket_path` with `0o600` permissions (umask-guarded to
/// avoid a race between `bind` and `set_permissions`).  If the socket file
/// already exists, attempts to connect to it first — if the connection
/// succeeds the old daemon is alive and we error out; if it fails (dead
/// daemon) we unlink and bind fresh.
///
/// On Windows, `socket_path` carries the named-pipe name
/// (`\\.\pipe\dormant-<user>`).  The first pipe instance is created with
/// `first_pipe_instance(true)`; if another daemon already holds it, creation
/// fails with `ERROR_ACCESS_DENIED` and we error out — the named-pipe analogue
/// of the Unix connect-test guard.
///
/// Either way, connections are accepted in a loop until `cancel` is triggered,
/// and each connection is handled by a spawned per-connection task.
///
/// `doctor_service` is intercepted by the connection handler for
/// [`IpcRequest::Doctor`] (a non-engine path — see the module docstring).
///
/// # Errors
///
/// - Bind/create failure (address in use by a live daemon, permission denied, …).
/// - Unix only: permission set failure, or a parent directory that is
///   group/world-writable or not owned by us.
#[allow(
    clippy::too_many_arguments,
    reason = "IPC server dependencies are explicit at the daemon lifecycle boundary; grouping them into a context type would obscure ownership and is not worth the indirection for this single-call surface."
)]
pub fn spawn(
    socket_path: &Path,
    ctl_tx: mpsc::Sender<ControlMsg>,
    reload_requester: ReloadRequester,
    doctor_service: DoctorService,
    direct_switch: Arc<DirectSwitchHandle>,
    sampler_registry: SharedSamplerRegistry,
    cancel: CancellationToken,
    selected_displays: SelectedDisplays,
    compositor_output: CompositorOutputResolver,
) -> Result<JoinHandle<()>> {
    let wear_sampling = WearSamplingControls {
        sampler_registry,
        selected_displays,
        compositor_output,
        consent_gate: ConsentGate::default(),
    };

    #[cfg(unix)]
    {
        let listener = bind_unix_listener(socket_path)?;
        tracing::info!(event = "ipc_listening", socket = %socket_path.display());
        let socket_owned = socket_path.to_path_buf();
        Ok(tokio::spawn(async move {
            run_unix(
                listener,
                ctl_tx,
                reload_requester,
                doctor_service,
                direct_switch,
                cancel,
                &socket_owned,
                wear_sampling,
            )
            .await;
        }))
    }

    #[cfg(windows)]
    {
        let pipe_name = socket_path.as_os_str().to_os_string();
        let security = PipeSecurity::for_current_user()?;
        let first = create_first_pipe_instance(&pipe_name, &security)?;
        tracing::info!(event = "ipc_listening", pipe = %pipe_name.to_string_lossy());
        Ok(tokio::spawn(async move {
            run_pipe(
                first,
                pipe_name,
                security,
                ctl_tx,
                reload_requester,
                doctor_service,
                direct_switch,
                cancel,
                wear_sampling,
            )
            .await;
        }))
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = (
            socket_path,
            ctl_tx,
            reload_requester,
            doctor_service,
            direct_switch,
            cancel,
            wear_sampling,
        );
        anyhow::bail!("IPC server is unsupported on this platform");
    }
}

/// Create the first named-pipe instance, mapping the "another daemon already
/// owns the first instance" failure to the same error shape the Unix path
/// produces for a live daemon.
#[cfg(windows)]
fn create_first_pipe_instance(
    pipe_name: &std::ffi::OsStr,
    security: &PipeSecurity,
) -> Result<NamedPipeServer> {
    // ERROR_ACCESS_DENIED (Win32 error 5) is what `CreateNamedPipe` returns
    // when `first_pipe_instance(true)` is requested but another process already
    // holds the first instance — the named-pipe analogue of a live daemon's
    // socket.
    const ERROR_ACCESS_DENIED: i32 = 5;
    security.create(pipe_name, true).map_err(|e| {
        if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) {
            anyhow::anyhow!(
                "pipe '{}' is already in use by a running daemon",
                pipe_name.to_string_lossy()
            )
        } else {
            anyhow::Error::new(e).context(format!(
                "create named pipe '{}'",
                pipe_name.to_string_lossy()
            ))
        }
    })
}

/// Spawn a per-connection handler task, cloning the shared dependencies.
///
/// Shared by the Unix and Windows accept loops so the connection path is
/// identical across transports.
fn spawn_connection<S>(
    stream: S,
    peer_pid: Option<u32>,
    ctl_tx: &mpsc::Sender<ControlMsg>,
    reload_requester: &ReloadRequester,
    doctor_service: &DoctorService,
    direct_switch: &Arc<DirectSwitchHandle>,
    wear_sampling: &WearSamplingControls,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(handle_connection(
        stream,
        peer_pid,
        ctl_tx.clone(),
        reload_requester.clone(),
        doctor_service.clone(),
        direct_switch.clone(),
        wear_sampling.clone(),
    ));
}

#[cfg(target_os = "linux")]
fn unix_peer_pid(stream: &tokio::net::UnixStream) -> Option<u32> {
    u32::try_from(stream.peer_cred().ok()?.pid()?).ok()
}

#[cfg(target_os = "macos")]
fn unix_peer_pid(stream: &tokio::net::UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;

    let mut pid: libc::pid_t = 0;
    let mut size = libc::socklen_t::try_from(std::mem::size_of_val(&pid)).ok()?;
    // SAFETY: The socket is open. The two pointers refer to writable values.
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            std::ptr::from_mut(&mut pid).cast(),
            &raw mut size,
        )
    };
    if status != 0 || pid <= 0 {
        return None;
    }
    u32::try_from(pid).ok()
}

#[cfg(target_os = "linux")]
fn peer_executable(pid: u32) -> Option<String> {
    let path = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    Some(path.file_name()?.to_string_lossy().into_owned())
}

#[cfg(target_os = "macos")]
fn peer_executable(pid: u32) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;

    let mut bytes = [0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let pid = libc::pid_t::try_from(pid).ok()?;
    let size = u32::try_from(bytes.len()).ok()?;
    // SAFETY: The buffer is writable for the number of bytes in size.
    if unsafe { libc::proc_pidpath(pid, bytes.as_mut_ptr().cast(), size) } <= 0 {
        return None;
    }
    let name = std::ffi::CStr::from_bytes_until_nul(&bytes).ok()?;
    let path = Path::new(std::ffi::OsStr::from_bytes(name.to_bytes()));
    Some(path.file_name()?.to_string_lossy().into_owned())
}

/// The Unix accept loop — runs until cancelled.
#[cfg(unix)]
#[allow(
    clippy::too_many_arguments,
    reason = "IPC dependencies remain explicit at the daemon lifecycle boundary."
)]
async fn run_unix(
    listener: UnixListener,
    ctl_tx: mpsc::Sender<ControlMsg>,
    reload_requester: ReloadRequester,
    doctor_service: DoctorService,
    direct_switch: Arc<DirectSwitchHandle>,
    cancel: CancellationToken,
    socket_path: &std::path::Path,
    wear_sampling: WearSamplingControls,
) {
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                tracing::info!(event = "ipc_shutdown", socket = %socket_path.display());
                let _ = std::fs::remove_file(socket_path);
                break;
            }
            accept = listener.accept() => {
                match accept {
                    Ok((stream, addr)) => {
                        #[cfg(any(target_os = "linux", target_os = "macos"))]
                        let peer_pid = unix_peer_pid(&stream);
                        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                        let peer_pid = None;
                        spawn_connection(stream, peer_pid, &ctl_tx, &reload_requester, &doctor_service, &direct_switch, &wear_sampling);
                        let _ = addr; // Unix socket peer address (debug).
                    }
                    Err(e) => {
                        tracing::error!(event = "ipc_accept_error", error = %e);
                    }
                }
            }
        }
    }
}

/// The Windows named-pipe accept loop — runs until cancelled.
///
/// Named pipes have no listener object: each instance is created, then waited
/// on for a client.  After a client connects, the connected instance is handed
/// to a per-connection task and the NEXT instance is created immediately, so a
/// client arriving while the previous connection is still being served is not
/// refused with `ERROR_PIPE_BUSY`.
#[cfg(windows)]
#[allow(
    clippy::too_many_arguments,
    reason = "IPC dependencies remain explicit at the daemon lifecycle boundary."
)]
async fn run_pipe(
    mut server: NamedPipeServer,
    pipe_name: std::ffi::OsString,
    security: PipeSecurity,
    ctl_tx: mpsc::Sender<ControlMsg>,
    reload_requester: ReloadRequester,
    doctor_service: DoctorService,
    direct_switch: Arc<DirectSwitchHandle>,
    cancel: CancellationToken,
    wear_sampling: WearSamplingControls,
) {
    loop {
        let connected = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                tracing::info!(event = "ipc_shutdown", pipe = %pipe_name.to_string_lossy());
                // Unlike the Unix socket, there is no filesystem entry to
                // unlink on shutdown: a named pipe vanishes once its last
                // handle closes, so dropping `server` is the whole cleanup.
                break;
            }
            result = server.connect() => result,
        };

        match connected {
            Ok(()) => {
                let connected_server = server;
                spawn_connection(
                    connected_server,
                    None,
                    &ctl_tx,
                    &reload_requester,
                    &doctor_service,
                    &direct_switch,
                    &wear_sampling,
                );
                server = match security.create(&pipe_name, false) {
                    Ok(next) => next,
                    Err(e) => {
                        tracing::error!(event = "ipc_pipe_create_error", error = %e);
                        break;
                    }
                };
            }
            Err(e) => {
                tracing::error!(event = "ipc_accept_error", error = %e);
            }
        }
    }
}

/// Dispatch requests and write responses for one client connection.
/// If a request line has more than [`MAX_LINE_BYTES`] bytes, reply with an error and close.
#[allow(
    clippy::too_many_lines,
    reason = "IPC variants deliberately remain visible in one exhaustive dispatch match."
)]
async fn handle_connection<S>(
    stream: S,
    peer_pid: Option<u32>,
    ctl_tx: mpsc::Sender<ControlMsg>,
    reload_requester: ReloadRequester,
    doctor_service: DoctorService,
    direct_switch: Arc<DirectSwitchHandle>,
    wear_sampling: WearSamplingControls,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let WearSamplingControls {
        sampler_registry,
        selected_displays,
        compositor_output,
        consent_gate,
    } = wear_sampling;

    loop {
        let line = match read_line_bounded(&mut reader).await {
            Ok(Some(l)) => l,
            Ok(None) => return, // clean disconnect
            Err(e) => {
                tracing::warn!(event = "ipc_read_error", error = %e);
                if e.is::<RequestTooLarge>() {
                    let resp =
                        IpcResponse::error(format!("request exceeds {MAX_LINE_BYTES} bytes"));
                    let _ = write_json(&mut writer, &resp).await;
                }
                return;
            }
        };

        let trimmed = line.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }

        let request: IpcRequest = match serde_json::from_str(&trimmed) {
            Ok(r) => r,
            Err(e) => {
                let resp = IpcResponse::error(format!("bad request: {e}"));
                let _ = write_json(&mut writer, &resp).await;
                continue;
            }
        };

        match request {
            IpcRequest::Status => {
                let resp = handle_status(&ctl_tx, &sampler_registry).await;
                let _ = write_json(&mut writer, &resp).await;
            }
            IpcRequest::Pause { rule, duration_s } => {
                let resp = handle_pause(&ctl_tx, rule, duration_s).await;
                let _ = write_json(&mut writer, &resp).await;
            }
            IpcRequest::Resume { rule } => {
                let resp = handle_resume(&ctl_tx, rule).await;
                let _ = write_json(&mut writer, &resp).await;
            }
            IpcRequest::Blank { display, mode } => {
                let resp = handle_blank(&ctl_tx, &display, mode).await;
                let _ = write_json(&mut writer, &resp).await;
            }
            IpcRequest::Wake { display } => {
                let resp = handle_wake(&ctl_tx, &display).await;
                let _ = write_json(&mut writer, &resp).await;
            }
            IpcRequest::Events => {
                handle_events(&ctl_tx, &mut writer).await;
                return; // events stream owns the connection until disconnect
            }
            IpcRequest::Reload => {
                let _ = reload_requester.notify(ReloadSource::Ipc).await;
                let resp = IpcResponse::ok(None);
                let _ = write_json(&mut writer, &resp).await;
            }
            IpcRequest::Doctor => {
                // Intercepted before the engine path: doctor reports
                // owned-state from the live snapshot + active network
                // probes, never re-opens held handles, and is
                // coalesced across concurrent callers.
                let report = doctor_service.run().await;
                let resp = IpcResponse::doctor(report);
                let _ = write_json(&mut writer, &resp).await;
            }
            IpcRequest::EmergencyWake => {
                let resp = handle_emergency_wake(&ctl_tx).await;
                let _ = write_json(&mut writer, &resp).await;
            }
            IpcRequest::Exercise {
                display,
                force_unobserved,
            } => {
                let resp = handle_exercise(&ctl_tx, &display, force_unobserved).await;
                let _ = write_json(&mut writer, &resp).await;
            }
            IpcRequest::SwitchToLocal { display, force } => {
                let resp = handle_switch_local(&direct_switch, &display, force, peer_pid).await;
                let _ = write_json(&mut writer, &resp).await;
            }
            IpcRequest::SwitchToPeer { display, force } => {
                let resp = handle_switch_peer(&direct_switch, &display, force, peer_pid).await;
                let _ = write_json(&mut writer, &resp).await;
            }
            IpcRequest::Lock { display, code } => {
                let resp = handle_input_lock(
                    &direct_switch,
                    display,
                    crate::input_lock::LockRequest::Lock(code),
                )
                .await;
                let _ = write_json(&mut writer, &resp).await;
            }
            IpcRequest::Unlock { display } => {
                let resp = handle_input_lock(
                    &direct_switch,
                    display,
                    crate::input_lock::LockRequest::Unlock,
                )
                .await;
                let _ = write_json(&mut writer, &resp).await;
            }
            IpcRequest::WearSamplingEnable => {
                let resp = handle_wear_enable_unit(
                    &sampler_registry,
                    &selected_displays,
                    &compositor_output,
                    &consent_gate,
                )
                .await;
                let _ = write_json(&mut writer, &resp).await;
            }
            IpcRequest::WearSamplingStatus => {
                let resp = handle_wear_status_unit(&sampler_registry, &selected_displays);
                let _ = write_json(&mut writer, &resp).await;
            }
            IpcRequest::WearSamplingDisable { forget } => {
                let resp =
                    handle_wear_disable_unit(&sampler_registry, forget, &selected_displays).await;
                let _ = write_json(&mut writer, &resp).await;
            }
            IpcRequest::WearSamplingEnableFor { display } => {
                let resp = handle_wear_enable_for(
                    &sampler_registry,
                    &display,
                    &selected_displays,
                    &compositor_output,
                    &consent_gate,
                )
                .await;
                let _ = write_json(&mut writer, &resp).await;
            }
            IpcRequest::WearSamplingStatusFor { display } => {
                let resp = handle_wear_status_for(&sampler_registry, &display, &selected_displays);
                let _ = write_json(&mut writer, &resp).await;
            }
            IpcRequest::WearSamplingDisableFor { display, forget } => {
                let resp = handle_wear_disable_for(
                    &sampler_registry,
                    &display,
                    forget,
                    &selected_displays,
                )
                .await;
                let _ = write_json(&mut writer, &resp).await;
            }
        }
    }
}

fn sampler_for_display(
    sampler_registry: &SharedSamplerRegistry,
    display: &str,
) -> Option<ActiveSamplerHandle> {
    sampler_registry.read().ok().and_then(|registry| {
        registry
            .get(&dormant_core::types::DisplayId(display.to_owned()))
            .cloned()
    })
}

fn unsupported_sampling_response() -> IpcResponse {
    IpcResponse::wear_sampling(WearSamplingStatus::Error(
        "wear_sampling_unsupported".to_owned(),
    ))
}

async fn handle_wear_enable_unit(
    sampler_registry: &SharedSamplerRegistry,
    selected_displays: &Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    compositor_output: &CompositorOutputResolver,
    consent_gate: &ConsentGate,
) -> IpcResponse {
    let selected = selected_displays();
    if selected.len() > 1 {
        return IpcResponse::error(
            "E_CONFIG_INVALID: multiple displays configured — use the per-display request",
        );
    }
    let Some(display) = selected.first() else {
        return unsupported_sampling_response();
    };
    handle_wear_enable_for(
        sampler_registry,
        display,
        selected_displays,
        compositor_output,
        consent_gate,
    )
    .await
}

fn handle_wear_status_unit(
    sampler_registry: &SharedSamplerRegistry,
    selected_displays: &Arc<dyn Fn() -> Vec<String> + Send + Sync>,
) -> IpcResponse {
    let selected = selected_displays();
    if selected.len() > 1 {
        return IpcResponse::error(
            "E_CONFIG_INVALID: multiple displays configured — use the per-display request",
        );
    }
    let Some(display) = selected.first() else {
        return unsupported_sampling_response();
    };
    handle_wear_status_for(sampler_registry, display, selected_displays)
}

async fn handle_wear_disable_unit(
    sampler_registry: &SharedSamplerRegistry,
    forget: bool,
    selected_displays: &Arc<dyn Fn() -> Vec<String> + Send + Sync>,
) -> IpcResponse {
    let selected = selected_displays();
    if selected.len() > 1 {
        return IpcResponse::error(
            "E_CONFIG_INVALID: multiple displays configured — use the per-display request",
        );
    }
    let Some(display) = selected.first() else {
        return unsupported_sampling_response();
    };
    handle_wear_disable_for(sampler_registry, display, forget, selected_displays).await
}

pub(crate) async fn handle_wear_enable_for(
    sampler_registry: &SharedSamplerRegistry,
    display: &str,
    selected_displays: &Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    compositor_output: &CompositorOutputResolver,
    consent_gate: &ConsentGate,
) -> IpcResponse {
    if !selected_displays()
        .iter()
        .any(|selected| selected == display)
    {
        return IpcResponse::error(format!(
            "E_CONFIG_INVALID: display '{display}' is not a selected wear-sampling display",
        ));
    }
    let Some(active_sampler) = sampler_for_display(sampler_registry, display) else {
        return unsupported_sampling_response();
    };
    let consent_lease = match consent_gate.try_acquire(display) {
        Ok(lease) => lease,
        Err(holder) => {
            return IpcResponse::wear_sampling(WearSamplingStatus::Error(format!(
                "{WEAR_SAMPLING_CONSENT_BUSY}: {holder}"
            )));
        }
    };
    if active_sampler.status().borrow().state == SamplingState::NeedsConsent {
        let target_display = display;
        tracing::info!(
            event = "wear_sampling_consent_target",
            display = %target_display,
            compositor_output = ?compositor_output(target_display),
        );
    }
    let (reply_tx, reply_rx) = oneshot::channel();
    if let Err(error) = active_sampler
        .send(SamplerCommand::Enable { reply: reply_tx })
        .await
    {
        return IpcResponse::wear_sampling(WearSamplingStatus::Error(sampler_error_reason(&error)));
    }
    let status = match reply_rx.await {
        Ok(status) => status.into_ipc_status(),
        Err(_) => WearSamplingStatus::Error("wear_sampling_command_closed".to_owned()),
    };
    drop(consent_lease);
    IpcResponse::wear_sampling(status)
}

fn handle_wear_status_for(
    sampler_registry: &SharedSamplerRegistry,
    display: &str,
    selected_displays: &Arc<dyn Fn() -> Vec<String> + Send + Sync>,
) -> IpcResponse {
    if !selected_displays()
        .iter()
        .any(|selected| selected == display)
    {
        return IpcResponse::error(format!(
            "E_CONFIG_INVALID: display '{display}' is not a selected wear-sampling display",
        ));
    }
    let Some(active_sampler) = sampler_for_display(sampler_registry, display) else {
        return unsupported_sampling_response();
    };
    let status = active_sampler.status().borrow().state;
    let status = match status {
        SamplingState::ConsentPending => WearSamplingStatus::AwaitingConsent,
        SamplingState::NeedsConsent => {
            WearSamplingStatus::Error("wear_sampling_needs_consent".to_owned())
        }
        SamplingState::Connecting | SamplingState::Streaming => WearSamplingStatus::Granted,
        SamplingState::Disabled | SamplingState::Suspended | SamplingState::Cooldown => {
            WearSamplingStatus::Error("wear_sampling_not_active".to_owned())
        }
    };
    IpcResponse::wear_sampling(status)
}

async fn handle_wear_disable_for(
    sampler_registry: &SharedSamplerRegistry,
    display: &str,
    forget: bool,
    selected_displays: &Arc<dyn Fn() -> Vec<String> + Send + Sync>,
) -> IpcResponse {
    if !selected_displays()
        .iter()
        .any(|selected| selected == display)
    {
        return IpcResponse::error(format!(
            "E_CONFIG_INVALID: display '{display}' is not a selected wear-sampling display",
        ));
    }
    let Some(active_sampler) = sampler_for_display(sampler_registry, display) else {
        return unsupported_sampling_response();
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    if let Err(error) = active_sampler
        .send(SamplerCommand::Disable {
            forget,
            reply: reply_tx,
        })
        .await
    {
        return IpcResponse::wear_sampling(WearSamplingStatus::Error(sampler_error_reason(&error)));
    }
    match reply_rx.await {
        Ok(Ok(())) => IpcResponse::wear_sampling(WearSamplingStatus::Granted),
        Ok(Err(error)) => {
            IpcResponse::wear_sampling(WearSamplingStatus::Error(sampler_error_reason(&error)))
        }
        Err(_) => IpcResponse::wear_sampling(WearSamplingStatus::Error(
            "wear_sampling_command_closed".to_owned(),
        )),
    }
}

fn sampler_error_reason(error: &SamplerError) -> String {
    match error {
        SamplerError::DisabledByConfig | SamplerError::SamplingDisabled => {
            "wear_sampling_disabled".to_owned()
        }
        SamplerError::FlowAlreadyActive => "wear_sampling_flow_already_active".to_owned(),
        SamplerError::NoGraphicalSession => "wear_sampling_no_graphical_session".to_owned(),
        SamplerError::CommandChannelClosed => "wear_sampling_command_closed".to_owned(),
        SamplerError::Store(_) => "wear_sampling_store_error".to_owned(),
        SamplerError::AdministrativelySuspended => {
            "wear_sampling_administratively_suspended".to_owned()
        }
    }
}

// ── Request handlers ──────────────────────────────────────────────────────────

fn sampler_status_views(
    statuses: Vec<(
        dormant_core::types::DisplayId,
        crate::active_sampler::SamplerStatus,
    )>,
    now: dormant_core::types::Tick,
) -> (
    Option<dormant_core::wear::WearSamplingStatus>,
    dormant_core::ipc_proto::WearSamplingStatusMap,
) {
    let mut redacted = Vec::with_capacity(statuses.len());
    let mut status_map = std::collections::BTreeMap::new();
    for (display_id, status) in statuses {
        let wire = status.redacted(now);
        status_map.insert(
            display_id.0,
            WearSamplingStatusMapEntry {
                state: wire.state,
                uniform_reason: wire.uniform_reason.clone(),
                compositor_output: wire.compositor_output.clone(),
                source_gate: wire.source_gate.clone(),
            },
        );
        redacted.push(wire);
    }
    let singular = (redacted.len() == 1)
        .then(|| redacted.into_iter().next())
        .flatten();
    (singular, status_map)
}

/// Fetch a snapshot and return it.
async fn handle_status(
    ctl_tx: &mpsc::Sender<ControlMsg>,
    sampler_registry: &SharedSamplerRegistry,
) -> IpcResponse {
    match request_snapshot(ctl_tx).await {
        SnapshotResult::Ready(mut snap) => {
            let now = dormant_core::types::Tick::now();
            let handles = sampler_registry.read().map_or_else(
                |_| Vec::new(),
                |registry| {
                    registry
                        .iter()
                        .map(|(display, handle)| (display.clone(), handle.clone()))
                        .collect::<Vec<_>>()
                },
            );
            let statuses = handles
                .into_iter()
                .map(|(display_id, handle)| {
                    let status_rx = handle.status();
                    let status = status_rx.borrow().clone();
                    (display_id, status)
                })
                .collect();
            let (status, statuses) = sampler_status_views(statuses, now);
            snap.wear_sampling_status.clone_from(&status);
            let mut response = IpcResponse::ok(Some(*snap));
            response.wear_sampling_status = status;
            response.wear_sampling_statuses = Some(statuses);
            response
        }
        SnapshotResult::Cancelled | SnapshotResult::Unavailable => {
            IpcResponse::error("engine not available")
        }
    }
}

/// Pause blanking.
async fn handle_pause(
    ctl_tx: &mpsc::Sender<ControlMsg>,
    rule: Option<String>,
    duration_s: Option<u64>,
) -> IpcResponse {
    let rule_id = rule.map(dormant_core::types::RuleId);
    let until = match duration_s {
        Some(s) => match std::time::SystemTime::now().checked_add(Duration::from_secs(s)) {
            Some(t) => Some(dormant_core::types::Timestamp(t)),
            None => {
                return IpcResponse::error("duration overflow");
            }
        },
        None => None,
    };
    let msg = ControlMsg::Pause {
        rule: rule_id,
        until,
    };
    if ctl_tx.send(msg).await.is_err() {
        return IpcResponse::error("engine not available");
    }
    IpcResponse::ok(None)
}

/// Resume blanking.
async fn handle_resume(ctl_tx: &mpsc::Sender<ControlMsg>, rule: Option<String>) -> IpcResponse {
    let rule_id = rule.map(dormant_core::types::RuleId);
    let msg = ControlMsg::Resume { rule: rule_id };
    if ctl_tx.send(msg).await.is_err() {
        return IpcResponse::error("engine not available");
    }
    IpcResponse::ok(None)
}

/// Blank a display — validates the display name against a snapshot first, then
/// dispatches either the soft ladder path or the operator-override hardware
/// path per the requested [`BlankRequestMode`].  Issue #124 forced this split:
/// `Hard` issues a `PowerOff` that hard-powers a shared panel and can take the
/// USB hub (and downstream sensors) down with it, while `Soft` walks the
/// configured render/stage/controller ladder from its first stage and is the
/// safe default.
async fn handle_blank(
    ctl_tx: &mpsc::Sender<ControlMsg>,
    display: &str,
    mode: BlankRequestMode,
) -> IpcResponse {
    match validate_display_name(ctl_tx, display).await {
        DisplayCheck::Known => {}
        DisplayCheck::Unknown(error) | DisplayCheck::Unavailable(error) => return error,
    }
    let target = dormant_core::types::DisplayId(display.to_string());
    let msg = match mode {
        BlankRequestMode::Soft => ControlMsg::SoftBlank(target),
        BlankRequestMode::Hard => ControlMsg::ForceBlank(target),
    };
    if ctl_tx.send(msg).await.is_err() {
        return IpcResponse::error("engine not available");
    }
    IpcResponse::ok(None)
}

/// Force-wake a display — validates the display name against a snapshot first.
async fn handle_wake(ctl_tx: &mpsc::Sender<ControlMsg>, display: &str) -> IpcResponse {
    match validate_display_name(ctl_tx, display).await {
        DisplayCheck::Known => {}
        DisplayCheck::Unknown(error) | DisplayCheck::Unavailable(error) => return error,
    }
    let msg = ControlMsg::ForceWake(dormant_core::types::DisplayId(display.to_string()));
    if ctl_tx.send(msg).await.is_err() {
        return IpcResponse::error("engine not available");
    }
    IpcResponse::ok(None)
}

/// Bounded-wait wrapper around `ControlMsg::EmergencyWake`.
///
/// The CLI's `emergency-wake` path uses this as the IPC fast-path.  The
/// 2-second window is the budget for "the daemon is healthy and we should
/// route through it" — beyond it the CLI falls back to constructing display
/// controllers directly from the loaded config + credentials (so a wedged
/// daemon never blocks recovery).
async fn handle_emergency_wake(ctl_tx: &mpsc::Sender<ControlMsg>) -> IpcResponse {
    const EMERGENCY_WAKE_IPC_TIMEOUT: Duration = Duration::from_secs(2);

    let (tx, rx) = oneshot::channel();
    let msg = ControlMsg::EmergencyWake { reply: tx };
    if ctl_tx.send(msg).await.is_err() {
        return IpcResponse::error("engine not available");
    }
    match tokio::time::timeout(EMERGENCY_WAKE_IPC_TIMEOUT, rx).await {
        Ok(Ok(report)) => IpcResponse::emergency(report),
        Ok(Err(_recv_dropped)) => IpcResponse::error("emergency_wake: engine dropped reply"),
        Err(_elapsed) => IpcResponse::error("emergency_wake: timed out"),
    }
}

/// Bound on how long the IPC server waits for an `Exercise` reply from the
/// engine.  The engine's actual work (blank → read → wake → read → restore)
/// is bounded internally by per-read timeouts on `read_state`, so this
/// window only bounds the IPC wait — the rule-pause release is guaranteed
/// engine-side regardless (see `ExerciseResume` in the internal results
/// channel), so a timeout here CANNOT strand a paused rule.
const EXERCISE_IPC_TIMEOUT: Duration = Duration::from_secs(20);

/// Dispatch `ControlMsg::Exercise` and wait for the engine's
/// [`ExerciseReport`] reply.  Waits up to [`EXERCISE_IPC_TIMEOUT`].
/// The engine owns the rule-pause window — the IPC layer does not
/// forward a `Resume` (that would strand the pause if this caller
/// timed out or disconnected); the resume fires from the engine's
/// internal results channel as soon as the spawned sequence completes.
async fn handle_exercise(
    ctl_tx: &mpsc::Sender<ControlMsg>,
    display: &str,
    force_unobserved: bool,
) -> IpcResponse {
    match validate_display_name(ctl_tx, display).await {
        DisplayCheck::Known => {}
        DisplayCheck::Unknown(error) | DisplayCheck::Unavailable(error) => return error,
    }

    let (tx, rx) = oneshot::channel();
    let msg = ControlMsg::Exercise {
        display: dormant_core::types::DisplayId(display.to_string()),
        force_unobserved,
        reply: tx,
    };
    if ctl_tx.send(msg).await.is_err() {
        return IpcResponse::error("engine not available");
    }
    match tokio::time::timeout(EXERCISE_IPC_TIMEOUT, rx).await {
        Ok(Ok(report)) => IpcResponse::exercise(report),
        Ok(Err(_recv_dropped)) => IpcResponse::error("exercise: engine dropped reply"),
        Err(_elapsed) => IpcResponse::error("exercise: timed out"),
    }
}

/// Subscribe to the event stream and write events as JSON lines until the
/// client disconnects or the stream lags.
async fn handle_events<W>(ctl_tx: &mpsc::Sender<ControlMsg>, writer: &mut W)
where
    W: AsyncWrite + Unpin,
{
    let (tx, rx) = oneshot::channel();
    let msg = ControlMsg::SubscribeEvents(tx);
    if ctl_tx.send(msg).await.is_err() {
        let _ = write_json(writer, &IpcResponse::error("engine not available")).await;
        return;
    }
    let Ok(mut events) = rx.await else { return };
    let line = serde_json::to_string(&DaemonEvent::Subscribed)
        .expect("DaemonEvent::Subscribed serializes");
    if write_line(writer, &line).await.is_err() {
        return;
    }

    loop {
        match events.recv().await {
            Ok(event) => {
                let line = serde_json::to_string(&event).expect("DaemonEvent serializes");
                if write_line(writer, &line).await.is_err() {
                    return; // client disconnected
                }
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                let lagged = serde_json::json!({"event":"stream_lagged","skipped":n});
                let line = serde_json::to_string(&lagged).expect("lagged frame serializes");
                if write_line(writer, &line).await.is_err() {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Closed) => {
                return;
            }
        }
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Fetch a snapshot from the engine with a two-second liveness bound.
///
/// Display-specific blank, wake, and exercise requests reject when this bound
/// expires rather than dispatching an unchecked display identifier.
async fn request_snapshot(ctl_tx: &mpsc::Sender<ControlMsg>) -> SnapshotResult {
    let (tx, rx) = oneshot::channel();
    if ctl_tx.send(ControlMsg::Snapshot(tx)).await.is_err() {
        return SnapshotResult::Unavailable;
    }
    match tokio::time::timeout(Duration::from_secs(2), rx).await {
        Ok(Ok(snapshot)) => SnapshotResult::Ready(Box::new(snapshot)),
        Ok(Err(_)) | Err(_) => SnapshotResult::Unavailable,
    }
}

/// Handle a direct local switch — write the local input code.
async fn handle_switch_local(
    direct_switch: &DirectSwitchHandle,
    display: &str,
    force: bool,
    peer_pid: Option<u32>,
) -> IpcResponse {
    let reason = SwitchReason::Cli;
    let outcome = direct_switch
        .pull(
            dormant_core::types::DisplayId(display.to_string()),
            reason,
            force,
        )
        .await;
    log_switch_request(peer_pid, display, "pull", reason, &outcome);
    switch_outcome_to_response(outcome, display)
}

/// Handle a direct peer switch — write the peer input code.
async fn handle_switch_peer(
    direct_switch: &DirectSwitchHandle,
    display: &str,
    force: bool,
    peer_pid: Option<u32>,
) -> IpcResponse {
    let reason = SwitchReason::Cli;
    let outcome = direct_switch
        .push(
            dormant_core::types::DisplayId(display.to_string()),
            reason,
            force,
        )
        .await;
    log_switch_request(peer_pid, display, "push", reason, &outcome);
    switch_outcome_to_response(outcome, display)
}

fn log_switch_request(
    peer_pid: Option<u32>,
    display_name: &str,
    direction: &'static str,
    reason: SwitchReason,
    outcome: &crate::direct_switch::SwitchOutcome,
) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let executable = peer_pid.and_then(peer_executable);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let peer = executable.as_deref().unwrap_or("unknown");
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let peer = "unknown";
    tracing::info!(
        event = "ipc_switch_request",
        display = display_name,
        direction,
        reason = reason.as_str(),
        outcome = switch_outcome_label(outcome),
        peer_pid,
        peer,
        in_process = peer_pid == Some(std::process::id()),
    );
}

/// Map a [`SwitchOutcome`] to an [`IpcResponse`], with specific errors for
/// each failure mode so the operator can distinguish "no such display" from
/// "this display isn't shared" from "the write failed."
///
/// Every variant now carries the stable [`switch_outcome_label`] on the
/// wire so the CLI can distinguish `Switched` from the idempotent
/// `AlreadyLocal` / `AlreadyPeer` no-ops (issue #246).  Success-class
/// outcomes (`Switched`, `AlreadyLocal`, `AlreadyPeer`) keep `ok = true`;
/// the rest map to a specific error string and `ok = false`.  The
/// `switch_outcome` field is the canonical string the CLI greps; the
/// legacy `error` field stays unchanged for backward-compatible tooling.
async fn handle_input_lock(
    handle: &DirectSwitchHandle,
    display: String,
    request: crate::input_lock::LockRequest,
) -> IpcResponse {
    match handle
        .set_input_lock(&dormant_core::types::DisplayId(display), request)
        .await
    {
        Ok(()) => IpcResponse::ok(None),
        Err(error) => IpcResponse::error(error),
    }
}

fn switch_outcome_to_response(
    outcome: crate::direct_switch::SwitchOutcome,
    display: &str,
) -> IpcResponse {
    let label = switch_outcome_label(&outcome);
    match outcome {
        crate::direct_switch::SwitchOutcome::Locked { error } => {
            IpcResponse::switch(label, false, Some(error))
        }
        crate::direct_switch::SwitchOutcome::Switched
        | crate::direct_switch::SwitchOutcome::AlreadyLocal
        | crate::direct_switch::SwitchOutcome::AlreadyPeer => {
            IpcResponse::switch(label, true, None)
        }
        crate::direct_switch::SwitchOutcome::NotConfigured => IpcResponse::switch(
            label,
            false,
            Some(format!(
                "display '{display}' is shared but peer input write code is not configured"
            )),
        ),
        crate::direct_switch::SwitchOutcome::Unsupported => IpcResponse::switch(
            label,
            false,
            Some(format!(
                "display '{display}' is not shared or has no input code configured"
            )),
        ),
        crate::direct_switch::SwitchOutcome::HookAborted { reason } => {
            IpcResponse::switch(label, false, Some(format!("switch hook aborted: {reason}")))
        }
        crate::direct_switch::SwitchOutcome::WriteFailed { error } => {
            IpcResponse::switch(label, false, Some(format!("write failed: {error}")))
        }
        crate::direct_switch::SwitchOutcome::Cooldown => IpcResponse::switch(
            label,
            false,
            Some("switch suppressed by activity cooldown".into()),
        ),
    }
}

/// Outcome of checking a display name against the current engine snapshot.
enum DisplayCheck {
    Known,
    Unknown(IpcResponse),
    Unavailable(IpcResponse),
}

/// Validate that a display name exists in the current engine snapshot.
async fn validate_display_name(ctl_tx: &mpsc::Sender<ControlMsg>, display: &str) -> DisplayCheck {
    let SnapshotResult::Ready(snap) = request_snapshot(ctl_tx).await else {
        return DisplayCheck::Unavailable(IpcResponse::error(format!(
            "cannot verify display '{display}': engine did not respond"
        )));
    };
    let known: std::collections::HashSet<&str> =
        snap.displays.iter().map(|(id, _)| id.as_str()).collect();
    if !known.contains(display) {
        return DisplayCheck::Unknown(IpcResponse::error(format!("unknown display '{display}'")));
    }
    DisplayCheck::Known
}

#[derive(Debug)]
struct RequestTooLarge;

impl std::fmt::Display for RequestTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "line exceeds maximum length of {MAX_LINE_BYTES} bytes")
    }
}

impl std::error::Error for RequestTooLarge {}

/// Read one line. Count only the bytes before the newline against [`MAX_LINE_BYTES`].
async fn read_line_bounded<R>(reader: &mut BufReader<R>) -> Result<Option<String>>
where
    R: AsyncRead + Unpin,
{
    let mut buf = Vec::with_capacity(4096);
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }

        let newline = chunk.iter().position(|&b| b == b'\n');
        let end = newline.unwrap_or(chunk.len());
        if end > MAX_LINE_BYTES - buf.len() {
            return Err(RequestTooLarge.into());
        }

        buf.extend_from_slice(&chunk[..end]);
        reader.consume(end + usize::from(newline.is_some()));
        if newline.is_some() {
            break;
        }
    }

    let line = String::from_utf8(buf).map_err(|_| anyhow::anyhow!("invalid UTF-8 in request"))?;
    Ok(Some(line))
}

/// Serialize a value as a JSON line and write it to the stream.
async fn write_json<W, T>(writer: &mut W, value: &T) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: serde::Serialize,
{
    let line = serde_json::to_string(value)?;
    write_line(writer, &line).await
}

/// Write a line (plus newline) to the stream.
async fn write_line<W>(writer: &mut W, line: &str) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    if line.len() > MAX_LINE_BYTES {
        anyhow::bail!("response line exceeds maximum length of {MAX_LINE_BYTES} bytes");
    }
    let mut buf = line.as_bytes().to_vec();
    buf.push(b'\n');
    writer.write_all(&buf).await?;
    writer.flush().await?;
    Ok(())
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use indexmap::IndexMap;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::{mpsc, oneshot, watch};
    use tokio_util::sync::CancellationToken;

    use dormant_core::config::schema::{Config, Credentials, DaemonConfig};
    use dormant_doctor::DoctorService;

    use super::DirectSwitchHandle;
    use super::{
        CompositorOutputResolver, ConsentGate, handle_wear_enable_for, sampler_status_views,
        switch_outcome_to_response,
    };
    use crate::direct_switch::SwitchOutcome;

    #[test]
    fn consent_gate_rejects_a_different_display_and_names_the_holder() {
        let gate = super::ConsentGate::default();
        let first = gate.try_acquire("oled-a").expect("first display acquires");

        assert_eq!(
            gate.try_acquire("oled-b")
                .expect_err("second display is busy"),
            "oled-a"
        );
        drop(first);
        assert!(
            gate.try_acquire("oled-b").is_ok(),
            "the released holder must not block a different display"
        );
    }

    #[test]
    fn consent_gate_releases_after_the_terminal_flow_guard_drops() {
        let gate = super::ConsentGate::default();
        let first = gate.try_acquire("oled-a").expect("first display acquires");
        assert_eq!(
            gate.try_acquire("oled-b")
                .expect_err("different display is blocked until release"),
            "oled-a"
        );
        drop(first);

        assert!(
            gate.try_acquire("oled-b").is_ok(),
            "a terminal flow must not wedge consent for another display"
        );
    }

    #[test]
    fn consent_gate_rejects_same_display_through_a_clone() {
        let gate = ConsentGate::default();
        let other_connection = gate.clone();
        let first = gate.try_acquire("oled-a").expect("first display acquires");

        assert_eq!(
            other_connection
                .try_acquire("oled-a")
                .expect_err("same-display retry must be busy while the first lease is held"),
            "oled-a"
        );
        drop(first);
        assert!(
            other_connection.try_acquire("oled-a").is_ok(),
            "same-display retry must succeed after the first lease drops"
        );
    }

    fn consent_test_registry() -> (
        crate::active_sampler::SharedSamplerRegistry,
        mpsc::Receiver<crate::active_sampler::SamplerCommand>,
        mpsc::Receiver<crate::active_sampler::SamplerCommand>,
    ) {
        let (oled_a, oled_a_rx) = crate::active_sampler::ActiveSamplerHandle::test_handle();
        let (tv, tv_rx) = crate::active_sampler::ActiveSamplerHandle::test_handle();
        let registry = Arc::new(std::sync::RwLock::new(std::collections::BTreeMap::from([
            (dormant_core::types::DisplayId("oled-a".to_owned()), oled_a),
            (dormant_core::types::DisplayId("tv".to_owned()), tv),
        ])));
        (registry, oled_a_rx, tv_rx)
    }

    fn selected_consent_displays() -> Arc<dyn Fn() -> Vec<String> + Send + Sync> {
        Arc::new(|| vec!["oled-a".to_owned(), "tv".to_owned()])
    }

    fn consent_outputs() -> CompositorOutputResolver {
        Arc::new(|display| (display == "tv").then(|| "HDMI-A-1".to_owned()))
    }

    #[tokio::test]
    async fn concurrent_different_display_enable_rejects_busy_before_second_portal_request() {
        let (registry, mut oled_a_rx, mut tv_rx) = consent_test_registry();
        let selected = selected_consent_displays();
        let outputs = consent_outputs();
        let gate = ConsentGate::default();
        let requests_a = Arc::new(AtomicUsize::new(0));
        let requests_b = Arc::new(AtomicUsize::new(0));
        let (opened_tx, opened_rx) = oneshot::channel();
        let (resolve_tx, resolve_rx) = oneshot::channel();
        let first_request_count = requests_a.clone();
        tokio::spawn(async move {
            let Some(crate::active_sampler::SamplerCommand::Enable { reply }) =
                oled_a_rx.recv().await
            else {
                panic!("oled-a sampler must receive the first enable");
            };
            first_request_count.fetch_add(1, Ordering::SeqCst);
            let _ = opened_tx.send(());
            let _ = reply.send(resolve_rx.await.expect("resolve first portal flow"));
        });
        let second_request_count = requests_b.clone();
        let tv_task = tokio::spawn(async move {
            if let Some(crate::active_sampler::SamplerCommand::Enable { reply }) =
                tv_rx.recv().await
            {
                second_request_count.fetch_add(1, Ordering::SeqCst);
                let _ = reply.send(crate::active_sampler::ConsentFlowStatus::Granted);
            }
        });

        let first_registry = registry.clone();
        let first_selected = selected.clone();
        let first_outputs = outputs.clone();
        let first_gate = gate.clone();
        let first = tokio::spawn(async move {
            handle_wear_enable_for(
                &first_registry,
                "oled-a",
                &first_selected,
                &first_outputs,
                &first_gate,
            )
            .await
        });
        opened_rx
            .await
            .expect("first portal request entered fake source");

        let second = handle_wear_enable_for(&registry, "tv", &selected, &outputs, &gate).await;
        assert_eq!(
            second.wear_sampling,
            Some(dormant_core::ipc_proto::WearSamplingStatus::Error(
                "wear_sampling_consent_busy: oled-a".to_owned()
            ))
        );
        assert_eq!(requests_a.load(Ordering::SeqCst), 1);
        assert_eq!(requests_b.load(Ordering::SeqCst), 0);

        let _ = resolve_tx.send(crate::active_sampler::ConsentFlowStatus::Granted);
        assert_eq!(
            first.await.expect("first IPC task").wear_sampling,
            Some(dormant_core::ipc_proto::WearSamplingStatus::Granted)
        );
        let second = handle_wear_enable_for(&registry, "tv", &selected, &outputs, &gate).await;
        assert_eq!(
            second.wear_sampling,
            Some(dormant_core::ipc_proto::WearSamplingStatus::Granted)
        );
        assert_eq!(requests_b.load(Ordering::SeqCst), 1);
        tv_task.await.expect("tv sampler task");
    }

    #[tokio::test]
    async fn terminal_consent_outcomes_release_the_gate_for_another_display() {
        for terminal in [
            crate::active_sampler::ConsentFlowStatus::Granted,
            crate::active_sampler::ConsentFlowStatus::Denied,
            crate::active_sampler::ConsentFlowStatus::TimedOut,
        ] {
            let (registry, mut oled_a_rx, mut tv_rx) = consent_test_registry();
            let selected = selected_consent_displays();
            let outputs = consent_outputs();
            let gate = ConsentGate::default();
            let requests_a = Arc::new(AtomicUsize::new(0));
            let requests_b = Arc::new(AtomicUsize::new(0));
            let (opened_tx, opened_rx) = oneshot::channel();
            let (resolve_tx, resolve_rx) = oneshot::channel();
            let first_request_count = requests_a.clone();
            let terminal_result = terminal.clone();
            tokio::spawn(async move {
                let Some(crate::active_sampler::SamplerCommand::Enable { reply }) =
                    oled_a_rx.recv().await
                else {
                    panic!("oled-a sampler must receive first enable");
                };
                first_request_count.fetch_add(1, Ordering::SeqCst);
                let _ = opened_tx.send(());
                let _ = reply.send(resolve_rx.await.unwrap_or(terminal_result));
            });
            let second_request_count = requests_b.clone();
            tokio::spawn(async move {
                let Some(crate::active_sampler::SamplerCommand::Enable { reply }) =
                    tv_rx.recv().await
                else {
                    panic!("tv sampler must receive second enable");
                };
                second_request_count.fetch_add(1, Ordering::SeqCst);
                let _ = reply.send(crate::active_sampler::ConsentFlowStatus::Granted);
            });

            let first_registry = registry.clone();
            let first_selected = selected.clone();
            let first_outputs = outputs.clone();
            let first_gate = gate.clone();
            let first = tokio::spawn(async move {
                handle_wear_enable_for(
                    &first_registry,
                    "oled-a",
                    &first_selected,
                    &first_outputs,
                    &first_gate,
                )
                .await
            });
            opened_rx
                .await
                .expect("first portal request entered fake source");
            let busy = handle_wear_enable_for(&registry, "tv", &selected, &outputs, &gate).await;
            assert_eq!(
                busy.wear_sampling,
                Some(dormant_core::ipc_proto::WearSamplingStatus::Error(
                    "wear_sampling_consent_busy: oled-a".to_owned()
                )),
                "terminal={terminal:?} must reject while the first portal flow is open"
            );
            let _ = resolve_tx.send(terminal.clone());
            assert!(
                first.await.expect("first IPC task").wear_sampling.is_some(),
                "terminal flow must return to the IPC caller"
            );
            let second = handle_wear_enable_for(&registry, "tv", &selected, &outputs, &gate).await;
            assert_eq!(
                second.wear_sampling,
                Some(dormant_core::ipc_proto::WearSamplingStatus::Granted),
                "terminal={terminal:?} must release the next display"
            );
            assert_eq!(
                requests_a.load(Ordering::SeqCst),
                1,
                "terminal={terminal:?}"
            );
            assert_eq!(
                requests_b.load(Ordering::SeqCst),
                1,
                "terminal={terminal:?}"
            );
        }
    }

    #[tokio::test]
    async fn dropped_sampler_reply_during_reload_releases_the_gate() {
        let (registry, mut oled_a_rx, mut tv_rx) = consent_test_registry();
        let selected = selected_consent_displays();
        let outputs = consent_outputs();
        let gate = ConsentGate::default();
        let (opened_tx, opened_rx) = oneshot::channel();
        let (drop_reply_tx, drop_reply_rx) = oneshot::channel();
        tokio::spawn(async move {
            let Some(crate::active_sampler::SamplerCommand::Enable { reply }) =
                oled_a_rx.recv().await
            else {
                panic!("oled-a sampler must receive reload-interrupted enable");
            };
            let _ = opened_tx.send(());
            let _ = drop_reply_rx.await;
            drop(reply);
        });
        tokio::spawn(async move {
            let Some(crate::active_sampler::SamplerCommand::Enable { reply }) = tv_rx.recv().await
            else {
                panic!("tv sampler must receive enable after reload");
            };
            let _ = reply.send(crate::active_sampler::ConsentFlowStatus::Granted);
        });

        let first_registry = registry.clone();
        let first_selected = selected.clone();
        let first_outputs = outputs.clone();
        let first_gate = gate.clone();
        let first = tokio::spawn(async move {
            handle_wear_enable_for(
                &first_registry,
                "oled-a",
                &first_selected,
                &first_outputs,
                &first_gate,
            )
            .await
        });
        opened_rx
            .await
            .expect("first portal request entered fake source");
        let busy = handle_wear_enable_for(&registry, "tv", &selected, &outputs, &gate).await;
        assert_eq!(
            busy.wear_sampling,
            Some(dormant_core::ipc_proto::WearSamplingStatus::Error(
                "wear_sampling_consent_busy: oled-a".to_owned()
            ))
        );
        let _ = drop_reply_tx.send(());
        assert_eq!(
            first
                .await
                .expect("reload-interrupted IPC task")
                .wear_sampling,
            Some(dormant_core::ipc_proto::WearSamplingStatus::Error(
                "wear_sampling_command_closed".to_owned()
            ))
        );

        let second = handle_wear_enable_for(&registry, "tv", &selected, &outputs, &gate).await;
        assert_eq!(
            second.wear_sampling,
            Some(dormant_core::ipc_proto::WearSamplingStatus::Granted)
        );
    }

    #[tokio::test]
    async fn legacy_wear_requests_require_at_most_one_selected_display() {
        use dormant_core::ipc_proto::WearSamplingStatus;

        let registry = crate::active_sampler::SharedSamplerRegistry::default();
        let gate = ConsentGate::default();
        for count in 0..=2 {
            let selected: super::SelectedDisplays = Arc::new(move || {
                ["oled-a", "tv"]
                    .into_iter()
                    .take(count)
                    .map(str::to_owned)
                    .collect()
            });
            let responses = [
                (
                    "enable",
                    super::handle_wear_enable_unit(&registry, &selected, &consent_outputs(), &gate)
                        .await,
                ),
                (
                    "status",
                    super::handle_wear_status_unit(&registry, &selected),
                ),
                (
                    "disable",
                    super::handle_wear_disable_unit(&registry, false, &selected).await,
                ),
            ];
            for (action, response) in responses {
                if count == 2 {
                    assert_eq!(
                        response.error.as_deref(),
                        Some(
                            "E_CONFIG_INVALID: multiple displays configured — use the per-display request"
                        ),
                        "legacy {action} must require an explicit display when two are selected"
                    );
                } else {
                    assert_eq!(
                        response.wear_sampling,
                        Some(WearSamplingStatus::Error(
                            "wear_sampling_unsupported".to_owned()
                        )),
                        "legacy {action} must allow {count} selected displays without a sampler"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn wear_requests_reject_an_unselected_display_even_if_its_sampler_exists() {
        let (registry, mut oled_a_rx, _tv_rx) = consent_test_registry();
        oled_a_rx.close();
        let selected: super::SelectedDisplays = Arc::new(|| vec!["tv".to_owned()]);
        let responses = [
            (
                "enable",
                handle_wear_enable_for(
                    &registry,
                    "oled-a",
                    &selected,
                    &consent_outputs(),
                    &ConsentGate::default(),
                )
                .await,
            ),
            (
                "status",
                super::handle_wear_status_for(&registry, "oled-a", &selected),
            ),
            (
                "disable",
                super::handle_wear_disable_for(&registry, "oled-a", true, &selected).await,
            ),
        ];
        for (action, response) in responses {
            assert_eq!(
                response.error.as_deref(),
                Some("E_CONFIG_INVALID: display 'oled-a' is not a selected wear-sampling display"),
                "{action} must reject a sampler whose display is not selected"
            );
        }
    }

    #[tokio::test]
    async fn closed_sampler_command_reports_the_error_and_releases_consent() {
        use dormant_core::ipc_proto::WearSamplingStatus;

        let (registry, oled_a_rx, _tv_rx) = consent_test_registry();
        drop(oled_a_rx);
        let gate = ConsentGate::default();
        let response = handle_wear_enable_for(
            &registry,
            "oled-a",
            &selected_consent_displays(),
            &consent_outputs(),
            &gate,
        )
        .await;

        assert_eq!(
            response.wear_sampling,
            Some(WearSamplingStatus::Error(
                "wear_sampling_command_closed".to_owned()
            )),
            "a closed command channel must return a specific sampler error"
        );
        assert!(
            gate.try_acquire("tv").is_ok(),
            "send failure must release consent"
        );
    }

    #[tokio::test]
    async fn wear_enable_resolves_the_compositor_output_when_consent_is_needed() {
        let _subscriber = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(std::io::sink)
                .finish(),
        );
        let (registry, oled_a_rx, _tv_rx) = consent_test_registry();
        drop(oled_a_rx);
        let calls = Arc::new(AtomicUsize::new(0));
        let recorded = calls.clone();
        let outputs: CompositorOutputResolver = Arc::new(move |display| {
            assert_eq!(
                display, "oled-a",
                "resolve the output for the consent target"
            );
            recorded.fetch_add(1, Ordering::Relaxed);
            Some("DP-1".to_owned())
        });

        handle_wear_enable_for(
            &registry,
            "oled-a",
            &selected_consent_displays(),
            &outputs,
            &ConsentGate::default(),
        )
        .await;
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "include the compositor output in the consent diagnostic"
        );
    }

    #[test]
    fn sampler_status_views_keep_two_display_lifecycles_independent() {
        let now = dormant_core::types::Tick::now();
        let statuses = vec![
            (
                dormant_core::types::DisplayId("oled-a".to_owned()),
                crate::active_sampler::SamplerStatus {
                    state: crate::active_sampler::SamplingState::Streaming,
                    last_capture: Some(now),
                    uniform_reason: None,
                    bound_display: Some("oled-a".to_owned()),
                    compositor_output: Some("DP-1".to_owned()),
                    granted_at: None,
                    source_gate: None,
                },
            ),
            (
                dormant_core::types::DisplayId("oled-b".to_owned()),
                crate::active_sampler::SamplerStatus {
                    state: crate::active_sampler::SamplingState::Cooldown,
                    last_capture: None,
                    uniform_reason: Some(crate::active_sampler::WEAR_SAMPLING_CAPTURE_FAILED),
                    bound_display: Some("oled-b".to_owned()),
                    compositor_output: Some("HDMI-A-1".to_owned()),
                    granted_at: None,
                    source_gate: None,
                },
            ),
        ];

        let (singular, status_map) = sampler_status_views(statuses, now);

        assert!(singular.is_none());
        assert_eq!(
            status_map["oled-a"].state,
            dormant_core::wear::WearSamplingState::Streaming
        );
        assert_eq!(
            status_map["oled-b"].state,
            dormant_core::wear::WearSamplingState::Cooldown
        );
        assert_eq!(
            status_map["oled-b"].uniform_reason.as_deref(),
            Some(crate::active_sampler::WEAR_SAMPLING_CAPTURE_FAILED)
        );
    }

    /// Minimal fake engine for unit tests.
    fn fake_engine() -> (mpsc::Sender<super::ControlMsg>, CancellationToken) {
        let (tx, _rx) = mpsc::channel(64);
        let cancel = CancellationToken::new();
        // Drop rx immediately — the IPC server will get send errors and
        // respond with "engine not available", which is fine for these tests.
        (tx, cancel)
    }

    /// Build a throwaway [`DirectSwitchHandle`] with no displays — all
    /// switch attempts will return `Unsupported`.
    fn fake_direct_switch(ctl_tx: mpsc::Sender<super::ControlMsg>) -> Arc<DirectSwitchHandle> {
        use std::collections::HashMap;

        let (_, executors_rx) = watch::channel(Arc::new(HashMap::new()));
        let (_, config_rx) = watch::channel(Arc::new(Config {
            coordination: dormant_core::config::CoordinationConfig::default(),
            config_version: 1,
            daemon: DaemonConfig::default(),
            wear: dormant_core::config::schema::WearConfig::default(),
            notifications: dormant_core::config::schema::NotificationsConfig::default(),
            watchdog: dormant_core::config::schema::WatchdogConfig::default(),
            audio: dormant_core::config::schema::AudioConfig::default(),
            sensors: IndexMap::default(),
            zones: IndexMap::default(),
            displays: IndexMap::default(),
            rules: IndexMap::default(),
            keymap: dormant_core::config::KeymapConfig::default(),
            input_filter: dormant_core::config::InputFilterConfig::default(),
            publish: dormant_core::config::PublishConfig::default(),
        }));
        let publisher = Arc::new(crate::hooks::MqttPublisher::new(String::new(), None));
        let hook_engine = Arc::new(crate::hooks::HookEngine::new(publisher));
        Arc::new(DirectSwitchHandle::new(
            executors_rx,
            config_rx,
            hook_engine,
            ctl_tx,
            None,
        ))
    }

    /// Build a throwaway `DoctorService` wired to a dummy channel/watch
    /// (these tests don't exercise the doctor path).
    fn fake_doctor(ctl_tx: mpsc::Sender<super::ControlMsg>) -> DoctorService {
        let (config_tx, config_rx) = watch::channel(Arc::new(Config {
            coordination: dormant_core::config::CoordinationConfig::default(),
            config_version: 1,
            daemon: DaemonConfig::default(),
            wear: dormant_core::config::schema::WearConfig::default(),
            notifications: dormant_core::config::schema::NotificationsConfig::default(),
            watchdog: dormant_core::config::schema::WatchdogConfig::default(),
            audio: dormant_core::config::schema::AudioConfig::default(),
            sensors: IndexMap::default(),
            zones: IndexMap::default(),
            displays: IndexMap::default(),
            rules: IndexMap::default(),
            keymap: dormant_core::config::KeymapConfig::default(),
            input_filter: dormant_core::config::InputFilterConfig::default(),
            publish: dormant_core::config::PublishConfig::default(),
        }));
        let (creds_tx, creds_rx) = watch::channel(Arc::new(Credentials::default()));
        drop(config_tx);
        drop(creds_tx);
        DoctorService::new(ctl_tx, config_rx, creds_rx)
    }

    #[test]
    fn resolve_socket_path_from_config() {
        let p =
            dormant_core::paths::resolve_socket_path(Some(std::path::Path::new("/tmp/test.sock")));
        assert_eq!(p, std::path::PathBuf::from("/tmp/test.sock"));
    }

    #[test]
    fn resolve_socket_path_default_xdg() {
        let p = dormant_core::paths::resolve_socket_path(None);
        // Just verify the function returns something (env-dependent).
        assert!(!p.as_os_str().is_empty());
    }

    #[test]
    fn resolve_socket_path_fallback() {
        let p = dormant_core::paths::resolve_socket_path(None);
        assert!(!p.as_os_str().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn parent_dir_group_writable_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("dormant.sock");
        // Make parent group-writable.
        let meta = std::fs::metadata(dir.path()).unwrap();
        let mut perms = meta.permissions();
        perms.set_mode(0o775);
        std::fs::set_permissions(dir.path(), perms).unwrap();

        let (ctl_tx, cancel) = fake_engine();
        let (reload_tx, _reload_rx) = mpsc::channel::<dormant_core::reload::ReloadRequest>(8);
        let doctor = fake_doctor(ctl_tx.clone());
        let ds = fake_direct_switch(ctl_tx.clone());

        let result = crate::ipc::spawn(
            &socket_path,
            ctl_tx,
            dormant_core::reload::ReloadRequester::new(reload_tx),
            doctor,
            ds,
            Arc::new(std::sync::RwLock::new(std::collections::BTreeMap::default())),
            cancel,
            std::sync::Arc::new(Vec::new),
            std::sync::Arc::new(|_| None),
        );
        assert!(result.is_err(), "group-writable parent should be rejected");
        let err = format!("{}", result.unwrap_err());
        assert!(
            err.contains("group/world-writable"),
            "error should mention writable: {err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn parent_dir_plain_tempdir_ok() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("dormant.sock");

        let (ctl_tx, cancel) = fake_engine();
        let (reload_tx, _reload_rx) = mpsc::channel::<dormant_core::reload::ReloadRequest>(8);
        let doctor = fake_doctor(ctl_tx.clone());
        let ds = fake_direct_switch(ctl_tx.clone());

        let result = crate::ipc::spawn(
            &socket_path,
            ctl_tx,
            dormant_core::reload::ReloadRequester::new(reload_tx),
            doctor,
            ds,
            Arc::new(std::sync::RwLock::new(std::collections::BTreeMap::default())),
            cancel.clone(),
            std::sync::Arc::new(Vec::new),
            std::sync::Arc::new(|_| None),
        );
        assert!(
            result.is_ok(),
            "plain tempdir should be accepted: {result:?}"
        );
        cancel.cancel();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn socket_is_unlinked_when_permission_setup_fails_after_bind() {
        use std::os::unix::fs::FileTypeExt as _;

        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("dormant.sock");
        let listener = super::bind_socket(&socket_path).expect("bind Unix socket");
        let metadata = std::fs::symlink_metadata(&socket_path).expect("stat bound socket");
        assert!(
            metadata.file_type().is_socket(),
            "UnixListener::bind must create the socket before permission setup"
        );

        let error = super::finish_socket_setup(listener, &socket_path, |_, _| {
            Err(std::io::Error::other("forced socket permission failure"))
        })
        .expect_err("forced permission setup failure should abort IPC startup");
        assert!(
            error.to_string().contains("set socket permissions"),
            "failure must occur during permission setup: {error:#}"
        );
        assert!(
            !socket_path.exists(),
            "the bound socket must be unlinked when permission setup fails"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bind_socket_limits_initial_permissions_and_restores_umask() {
        const CHILD: &str = "DORMANT_IPC_UMASK_TEST_CHILD";
        const CALLER_MASK: libc::mode_t = 0o027;
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "ipc::tests::bind_socket_limits_initial_permissions_and_restores_umask",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .expect("run the umask check in a separate process");
            assert!(
                output.status.success(),
                "isolated umask check failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        unsafe { libc::umask(CALLER_MASK) };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dormant.sock");
        let _listener = super::bind_socket(&path).expect("bind a new socket");
        assert_eq!(
            unsafe { libc::umask(CALLER_MASK) },
            CALLER_MASK,
            "successful bind must restore the caller's umask"
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o077,
            0,
            "a newly bound socket must not grant group or other access before chmod"
        );

        super::bind_socket(&path).expect_err("bind must fail at an occupied path");
        assert_eq!(
            unsafe { libc::umask(CALLER_MASK) },
            CALLER_MASK,
            "failed bind must restore the caller's umask"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_server_replaces_stale_socket_serves_clients_and_unlinks_on_shutdown() {
        use std::time::Duration;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dormant.sock");
        drop(std::os::unix::net::UnixListener::bind(&path).expect("leave a stale socket"));

        let (ctl_tx, cancel) = fake_engine();
        let (reload_tx, _reload_rx) = mpsc::channel(8);
        let server = super::spawn(
            &path,
            ctl_tx.clone(),
            dormant_core::reload::ReloadRequester::new(reload_tx),
            fake_doctor(ctl_tx.clone()),
            fake_direct_switch(ctl_tx),
            Arc::new(std::sync::RwLock::new(std::collections::BTreeMap::new())),
            cancel.clone(),
            Arc::new(Vec::new),
            Arc::new(|_| None),
        )
        .expect("replace a stale socket at startup");
        assert_eq!(
            std::fs::metadata(&path)
                .expect("successful startup must keep the socket linked")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "the live socket must allow read and write only for the owner"
        );
        assert!(
            super::bind_unix_listener(&path)
                .expect_err("refuse to replace a live socket")
                .to_string()
                .contains("already in use"),
            "identify the running daemon"
        );

        let mut client = tokio::net::UnixStream::connect(&path)
            .await
            .expect("connect to the live socket");
        client.write_all(b"{\"req\":\"status\"}\n").await.unwrap();
        let mut line = String::new();
        tokio::time::timeout(
            Duration::from_secs(5),
            BufReader::new(client).read_line(&mut line),
        )
        .await
        .expect("the Unix accept loop must serve the connection")
        .expect("read the status reply");
        let response: dormant_core::ipc_proto::IpcResponse = serde_json::from_str(&line)
            .expect("the accepted connection must return a status reply");
        assert_eq!(response.error.as_deref(), Some("engine not available"));

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("cancellation must end the accept loop")
            .expect("join the Unix accept loop");
        assert!(!path.exists(), "shutdown must unlink the socket");
    }

    fn spawn_duplex_handler(server: tokio::io::DuplexStream) -> tokio::task::JoinHandle<()> {
        let (ctl_tx, _cancel) = fake_engine();
        let (reload_tx, _reload_rx) = mpsc::channel::<dormant_core::reload::ReloadRequest>(8);
        let doctor = fake_doctor(ctl_tx.clone());
        let ds = fake_direct_switch(ctl_tx.clone());
        let wear_sampling = super::WearSamplingControls {
            sampler_registry: Arc::new(std::sync::RwLock::new(
                std::collections::BTreeMap::default(),
            )),
            selected_displays: std::sync::Arc::new(Vec::new),
            compositor_output: std::sync::Arc::new(|_| None),
            consent_gate: ConsentGate::default(),
        };

        tokio::spawn(super::handle_connection(
            server,
            None,
            ctl_tx,
            dormant_core::reload::ReloadRequester::new(reload_tx),
            doctor,
            ds,
            wear_sampling,
        ))
    }

    /// The connection handler is transport-generic: driving it over a
    /// `tokio::io::duplex` pair (not a `UnixStream`) proves the bound is real
    /// and is the seam the Windows named-pipe transport reuses.
    #[tokio::test]
    async fn handle_connection_is_transport_generic_over_duplex() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (mut client, server) = tokio::io::duplex(4096);
        let handler = spawn_duplex_handler(server);

        client
            .write_all(b"{\"req\":\"status\"}\n")
            .await
            .expect("write request over duplex");
        let response: dormant_core::ipc_proto::IpcResponse = {
            let mut reader = BufReader::new(&mut client);
            let mut line = String::new();
            // Hang detector, not a latency budget: the duplex pair is
            // in-memory, so a real response lands in microseconds. Without
            // the bound, a handler that stops responding parks this test
            // until the harness-level timeout minutes later instead of
            // failing here with a readable message.
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                reader.read_line(&mut line),
            )
            .await
            .expect("handler must answer over the duplex transport within 10s")
            .expect("read response over duplex");
            serde_json::from_str(line.trim()).expect("response is valid JSON")
        };
        assert!(
            !response.ok,
            "a dropped engine must yield an error response over the duplex transport"
        );

        drop(client);
        handler.await.expect("handler task completes on disconnect");
    }

    #[tokio::test]
    async fn oversized_request_replies_with_error_then_closes() {
        use dormant_core::ipc_proto::IpcResponse;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let mut request = vec![b'x'; 1_048_577];
        request.push(b'\n');
        let (mut client, server) = tokio::io::duplex(request.len());
        client.write_all(&request).await.expect("write request");
        let handler = spawn_duplex_handler(server);

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mut reader = BufReader::new(client);
            let mut line = String::new();
            let bytes = reader.read_line(&mut line).await.expect("read response");
            assert_ne!(bytes, 0, "oversized request must get an error before EOF");
            let response: IpcResponse = serde_json::from_str(&line).expect("valid error JSON");
            assert!(!response.ok);
            assert_eq!(
                response.error.as_deref(),
                Some("request exceeds 1048576 bytes")
            );
            assert_eq!(reader.read_line(&mut line).await.expect("read EOF"), 0);
            handler.await.expect("handler task completes");
        })
        .await
        .expect("handler must reply and close within 10s");
    }

    #[tokio::test]
    async fn bounded_read_counts_content_bytes_with_or_without_newline() {
        const CAP: usize = 1_048_576;
        for terminated in [false, true] {
            for length in [CAP, CAP + 1] {
                let mut input = vec![b'x'; length];
                if terminated {
                    input.push(b'\n');
                }
                let mut reader = tokio::io::BufReader::new(input.as_slice());
                let result = super::read_line_bounded(&mut reader).await;
                if length == CAP {
                    assert!(
                        result
                            .expect("accept content at the byte cap")
                            .as_deref()
                            .map(str::as_bytes)
                            == Some(&input[..length]),
                        "return the full request without the terminator (terminated={terminated})"
                    );
                } else {
                    assert!(
                        result
                            .expect_err("reject content one byte above the cap")
                            .to_string()
                            .contains("line exceeds maximum length"),
                        "report the byte cap (terminated={terminated})"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn bounded_write_counts_response_bytes_and_adds_newline() {
        const CAP: usize = 1_048_576;
        let mut output = Vec::new();
        let mut response = "é".repeat(CAP / 2);
        super::write_line(&mut output, &response)
            .await
            .expect("accept a response at the byte cap");
        assert!(
            output.strip_suffix(b"\n") == Some(response.as_bytes()),
            "write the entire response followed by exactly one newline"
        );

        output.clear();
        response.push('x');
        assert!(
            super::write_line(&mut output, &response)
                .await
                .expect_err("reject a response one byte above the cap")
                .to_string()
                .contains("response line exceeds maximum length"),
            "report the response byte cap"
        );
        assert!(output.is_empty(), "do not send an oversized response");
    }

    #[tokio::test(start_paused = true)]
    async fn events_subscribes_reports_lag_and_ends_when_the_engine_closes() {
        use dormant_core::rules::{ControlMsg, DaemonEvent};
        use serde_json::json;
        use tokio::io::AsyncReadExt as _;

        let (ctl_tx, mut ctl_rx) = mpsc::channel(1);
        let (mut client, mut server) = tokio::io::duplex(1024);
        let handler = tokio::spawn(async move { super::handle_events(&ctl_tx, &mut server).await });
        let Some(ControlMsg::SubscribeEvents(reply)) = ctl_rx.recv().await else {
            panic!("events must ask the engine for a subscription");
        };
        let (events, receiver) = tokio::sync::broadcast::channel(1);
        events.send(DaemonEvent::ConfigReloaded).unwrap();
        events.send(DaemonEvent::ConfigReloaded).unwrap();
        drop(events);
        reply.send(receiver).unwrap();

        let mut wire = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client.read_to_string(&mut wire),
        )
        .await
        .expect("closing the event source must close the client stream")
        .unwrap();
        let messages: Vec<serde_json::Value> = wire
            .lines()
            .map(|line| serde_json::from_str(line).expect("parse event frame"))
            .collect();
        assert_eq!(
            messages,
            [
                json!({"event": "subscribed"}),
                json!({"event": "stream_lagged", "skipped": 1}),
                json!({"event": "config_reloaded"}),
            ],
            "send the subscription, lag and remaining event in order"
        );
        handler.await.unwrap();
    }

    // ── Fix C (#138): exit code stability ─────────────────────────────────

    /// `SwitchOutcome::WriteFailed` → `IpcResponse::error(...)` — the error
    /// mapping must always produce `ok: false` so the `dormantctl` CLI exits
    /// non-zero and prints `error:` on stdout.  A missing or silent-success
    /// mapping here is the root cause of the asymmetric exit codes.
    #[test]
    fn write_failed_maps_to_error_response() {
        let outcome = SwitchOutcome::WriteFailed {
            error: "E_DISPLAY_IO: something broke".to_string(),
        };
        let resp = switch_outcome_to_response(outcome, "monitor");
        assert!(!resp.ok, "WriteFailed must produce an error response");
        assert!(
            resp.error
                .as_deref()
                .is_some_and(|e| e.contains("write failed") && e.contains("E_DISPLAY_IO")),
            "error message must preserve the failure detail, got: {:?}",
            resp.error
        );
    }

    /// Every [`SwitchOutcome`] variant must map to a consistent IPC response —
    /// success-class outcomes (`Switched`, `AlreadyLocal`, `AlreadyPeer`)
    /// return `ok: true`; everything else returns `ok: false` with a
    /// specific error string.  This test is the exhaustive exit-code
    /// contract: a new variant that silently maps to `ok: true` would
    /// mask a failure as success.
    #[test]
    fn every_switch_outcome_has_consistent_response() {
        let outcomes = [
            (SwitchOutcome::Switched, true),
            (
                SwitchOutcome::WriteFailed {
                    error: "E_DISPLAY_IO: fail".to_string(),
                },
                false,
            ),
            (SwitchOutcome::Unsupported, false),
            (SwitchOutcome::NotConfigured, false),
            (
                SwitchOutcome::HookAborted {
                    reason: "timed out".to_string(),
                },
                false,
            ),
            (SwitchOutcome::Cooldown, false),
            (SwitchOutcome::AlreadyLocal, true),
            (SwitchOutcome::AlreadyPeer, true),
        ];
        for (outcome, expected_ok) in outcomes {
            let resp = switch_outcome_to_response(outcome, "monitor");
            assert_eq!(
                resp.ok, expected_ok,
                "SwitchOutcome variant must consistently map ok={expected_ok}"
            );
            assert!(
                resp.switch_outcome.is_some(),
                "every switch response must carry a switch_outcome label"
            );
        }
    }

    /// Issue #246 — every success-class outcome must carry the literal
    /// label the CLI greps for.  `AlreadyLocal` and `AlreadyPeer` are the
    /// new success-class variants the idempotency guard introduces; the
    /// CLI prints `"already local — no action"` / `"already peer — no
    /// action"` only when those labels reach it.
    #[test]
    fn already_outcomes_carry_stable_labels() {
        let resp = switch_outcome_to_response(SwitchOutcome::AlreadyLocal, "monitor");
        assert!(resp.ok);
        assert_eq!(resp.switch_outcome.as_deref(), Some("already_local"));

        let resp = switch_outcome_to_response(SwitchOutcome::AlreadyPeer, "monitor");
        assert!(resp.ok);
        assert_eq!(resp.switch_outcome.as_deref(), Some("already_peer"));

        let resp = switch_outcome_to_response(SwitchOutcome::Switched, "monitor");
        assert_eq!(resp.switch_outcome.as_deref(), Some("switched"));
    }

    // ── Blank soft/hard routing (issue #124) ─────────────────────────────
    mod blank_routing {
        use crate::ipc::{handle_blank, handle_exercise, handle_wake};
        use dormant_core::ipc_proto::{BlankRequestMode, IpcResponse};
        use dormant_core::rules::{ControlMsg, DisplaySnapshot, ExerciseReport, StateSnapshot};
        use dormant_core::types::DisplayId;
        use std::sync::Arc;
        use std::time::Duration;
        use tokio::sync::mpsc;
        use tokio::task::JoinHandle;
        use tokio::time::{Instant, timeout};
        use tokio_util::sync::CancellationToken;

        fn single_display_snapshot(display: &str) -> StateSnapshot {
            StateSnapshot {
                sensors: vec![],
                zones: vec![],
                displays: vec![(
                    display.to_string(),
                    DisplaySnapshot {
                        phase: "active".into(),
                        inhibited: false,
                        paused: false,
                        cmd_gen: 1,
                        scope: dormant_core::config::DisplayScope::Private,
                        owned: true,
                        observed_input_code: None,
                        panel_state: None,
                        controllers: vec![],
                        wake_attempts: 0,
                        last_blank_failed: false,
                        stage: None,
                        rules: vec![],
                    },
                )],
                pending_reload: None,
                rollback: None,
                kvm: None,
                wear_sampling_status: None,
            }
        }

        /// Spawn a fake engine that responds to `ControlMsg::Snapshot` with a
        /// snapshot containing one configured display, and records the LAST
        /// non-snapshot `ControlMsg` it received.
        fn spawn_blank_fake_engine(
            display: &str,
        ) -> (
            mpsc::Sender<ControlMsg>,
            Arc<std::sync::Mutex<Option<ControlMsg>>>,
            CancellationToken,
        ) {
            let (ctl_tx, mut ctl_rx) = mpsc::channel::<ControlMsg>(64);
            let last_msg = Arc::new(std::sync::Mutex::new(None::<ControlMsg>));
            let record = last_msg.clone();
            let snap = single_display_snapshot(display);
            tokio::spawn(async move {
                while let Some(msg) = ctl_rx.recv().await {
                    match msg {
                        ControlMsg::Snapshot(tx) => {
                            let _ = tx.send(snap.clone());
                        }
                        other => {
                            *record.lock().unwrap() = Some(other);
                        }
                    }
                }
            });
            (ctl_tx, last_msg, CancellationToken::new())
        }

        /// `Blank { mode: Soft }` must reach the engine as `ControlMsg::SoftBlank`
        /// — the safe ladder path.  This is the wire-boundary contract for
        /// `dormantctl blank` and any legacy `Blank` frame (no `mode`).
        #[tokio::test]
        async fn handle_blank_soft_sends_soft_blank() {
            let (ctl_tx, last_msg, _cancel) = spawn_blank_fake_engine("main");
            let resp = handle_blank(&ctl_tx, "main", BlankRequestMode::Soft).await;
            assert!(resp.ok, "soft blank should succeed: {resp:?}");

            // The recorder task is a separate spawn; give it a tick to land.
            tokio::task::yield_now().await;

            let msg = last_msg.lock().unwrap().take();
            assert!(
                matches!(msg, Some(ControlMsg::SoftBlank(ref id)) if id.0 == "main"),
                "expected ControlMsg::SoftBlank(main), got {msg:?}"
            );
        }

        /// `Blank { mode: Hard }` must reach the engine as `ControlMsg::ForceBlank`
        /// — the operator-override hardware-primary path.  This is the wire-boundary
        /// contract for `dormantctl blank --hard` and the tray/web "Force blank"
        /// buttons.
        #[tokio::test]
        async fn handle_blank_hard_sends_force_blank() {
            let (ctl_tx, last_msg, _cancel) = spawn_blank_fake_engine("main");
            let resp = handle_blank(&ctl_tx, "main", BlankRequestMode::Hard).await;
            assert!(resp.ok, "hard blank should succeed: {resp:?}");

            tokio::task::yield_now().await;

            let msg = last_msg.lock().unwrap().take();
            assert!(
                matches!(msg, Some(ControlMsg::ForceBlank(ref id)) if id.0 == "main"),
                "expected ControlMsg::ForceBlank(main), got {msg:?}"
            );
        }

        /// `Blank` for an unknown display returns an error and DOES NOT send
        /// any control message.  Pin: a routing fix must not regress this.
        #[tokio::test]
        async fn handle_blank_unknown_display_does_not_send() {
            let (ctl_tx, last_msg, _cancel) = spawn_blank_fake_engine("main");
            let resp = handle_blank(&ctl_tx, "missing", BlankRequestMode::Hard).await;
            assert!(!resp.ok, "unknown display should error");
            assert!(
                resp.error.as_deref().is_some_and(|e| e.contains("missing")),
                "error should name the display, got: {:?}",
                resp.error
            );

            // Give the recorder a chance to swallow a wrongly-sent message.
            tokio::task::yield_now().await;
            assert!(
                last_msg.lock().unwrap().is_none(),
                "must not send any control message for an unknown display"
            );
        }

        async fn assert_missing_snapshot_rejects(
            mut ctl_rx: mpsc::Receiver<ControlMsg>,
            handler: JoinHandle<IpcResponse>,
        ) {
            let Some(ControlMsg::Snapshot(reply)) = ctl_rx.recv().await else {
                panic!("handler should request a snapshot");
            };

            let resp = handler.await.expect("handler task should complete");
            // Keep the reply sender alive until the handler has timed out.
            drop(reply);
            assert!(!resp.ok, "missing snapshot should reject the command");
            assert!(
                resp.error
                    .as_deref()
                    .is_some_and(|error| error.contains("cannot verify display")),
                "error should explain that validation did not run, got: {:?}",
                resp.error
            );
            assert!(
                matches!(
                    ctl_rx.try_recv(),
                    Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected)
                ),
                "must not send a display command after an unavailable snapshot"
            );
        }

        /// A missing snapshot reply must reject blank rather than send an
        /// unverified display identifier to the engine.
        #[tokio::test(start_paused = true)]
        async fn handle_blank_rejects_when_snapshot_does_not_arrive() {
            let (ctl_tx, ctl_rx) = mpsc::channel(8);
            let handler = tokio::spawn(async move {
                handle_blank(&ctl_tx, "missing", BlankRequestMode::Hard).await
            });
            assert_missing_snapshot_rejects(ctl_rx, handler).await;
        }

        /// A missing snapshot reply must reject wake rather than send an
        /// unverified display identifier to the engine.
        #[tokio::test(start_paused = true)]
        async fn handle_wake_rejects_when_snapshot_does_not_arrive() {
            let (ctl_tx, ctl_rx) = mpsc::channel(8);
            let handler = tokio::spawn(async move { handle_wake(&ctl_tx, "missing").await });
            assert_missing_snapshot_rejects(ctl_rx, handler).await;
        }

        /// A missing snapshot reply must reject exercise rather than send an
        /// unverified display identifier to the engine.
        #[tokio::test(start_paused = true)]
        async fn handle_exercise_rejects_when_snapshot_does_not_arrive() {
            let (ctl_tx, ctl_rx) = mpsc::channel(8);
            let handler =
                tokio::spawn(async move { handle_exercise(&ctl_tx, "missing", false).await });
            assert_missing_snapshot_rejects(ctl_rx, handler).await;
        }

        #[tokio::test(start_paused = true)]
        async fn wake_dispatches_only_the_display_named_in_the_snapshot() {
            for display in ["main", "missing"] {
                let (ctl_tx, mut ctl_rx) = mpsc::channel(2);
                let handler = tokio::spawn(async move { handle_wake(&ctl_tx, display).await });
                let Some(ControlMsg::Snapshot(reply)) = ctl_rx.recv().await else {
                    panic!("wake must request a snapshot before dispatch");
                };
                reply.send(single_display_snapshot("main")).unwrap();

                let response = handler.await.unwrap();
                let dispatched = ctl_rx.try_recv().ok();
                if display == "main" {
                    assert!(response.ok, "wake for a known display must succeed");
                    assert!(
                        matches!(dispatched, Some(ControlMsg::ForceWake(ref id)) if id.0 == display),
                        "known display must dispatch ForceWake(main), got {dispatched:?}"
                    );
                } else {
                    assert!(!response.ok, "wake for an unknown display must fail");
                    assert_eq!(response.error.as_deref(), Some("unknown display 'missing'"));
                    assert!(dispatched.is_none(), "must not dispatch an unknown display");
                }
            }
        }

        #[tokio::test(start_paused = true)]
        async fn exercise_dispatches_and_maps_terminal_engine_replies() {
            let expected = ExerciseReport {
                display: DisplayId("main".to_owned()),
                pre_phase: "active".to_owned(),
                operation_id: Some(7),
                generation: None,
                paused_rules: Vec::new(),
                steps: Vec::new(),
            };
            for expected_error in [
                None,
                Some("exercise: engine dropped reply"),
                Some("exercise: timed out"),
            ] {
                let (ctl_tx, mut ctl_rx) = mpsc::channel(2);
                let force = expected_error.is_none();
                let handler =
                    tokio::spawn(async move { handle_exercise(&ctl_tx, "main", force).await });
                let Some(ControlMsg::Snapshot(reply)) = ctl_rx.recv().await else {
                    panic!("exercise must request a snapshot before dispatch");
                };
                reply.send(single_display_snapshot("main")).unwrap();
                let start = Instant::now();
                let Some(ControlMsg::Exercise {
                    display,
                    force_unobserved,
                    reply,
                }) = ctl_rx.recv().await
                else {
                    panic!("exercise must dispatch its control request");
                };
                assert_eq!(display, expected.display);
                assert_eq!(force_unobserved, force);

                let pending_reply = match expected_error {
                    None => {
                        reply.send(expected.clone()).unwrap();
                        None
                    }
                    Some("exercise: engine dropped reply") => {
                        drop(reply);
                        None
                    }
                    _ => Some(reply),
                };
                let response = timeout(Duration::from_secs(21), handler)
                    .await
                    .expect("exercise must stop waiting for a pending reply")
                    .unwrap();
                assert_eq!(
                    response.ok,
                    expected_error.is_none(),
                    "exercise reply status"
                );
                assert_eq!(
                    response.error.as_deref(),
                    expected_error,
                    "exercise reply error"
                );
                if pending_reply.is_some() {
                    assert!(
                        start.elapsed() >= Duration::from_secs(20),
                        "exercise must give the engine its full reply window"
                    );
                }
                if expected_error.is_none() {
                    assert_eq!(response.exercise_report.as_ref(), Some(&expected));
                } else {
                    assert!(response.exercise_report.is_none());
                }
            }
        }
    }

    // ── Windows named-pipe transport ─────────────────────────────────────

    #[test]
    fn windows_pipe_sddl_grants_file_all_access_to_only_the_user_sid() {
        assert_eq!(
            super::protected_pipe_sddl("S-1-5-21-123-456-789-1001"),
            "O:S-1-5-21-123-456-789-1001D:P(A;;FA;;;S-1-5-21-123-456-789-1001)",
            "SDDL must set the user SID as owner and grant only that SID full access"
        );
    }

    /// Unique pipe name per test so parallel runs cannot collide.
    #[cfg(windows)]
    fn unique_pipe_name(tag: &str) -> String {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        format!(r"\\.\pipe\dormant-test-{tag}-{}-{n}", std::process::id())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_named_pipe_dacl_is_protected_and_user_only() {
        let pipe_name = unique_pipe_name("protected-dacl");
        let name = std::ffi::OsStr::new(&pipe_name);
        let security =
            super::PipeSecurity::for_current_user().expect("build pipe security descriptor");
        let first =
            super::create_first_pipe_instance(name, &security).expect("create first pipe instance");
        crate::ipc_pipe_security::assert_current_user_pipe_security(&first, "first instance");

        let next = security
            .create(name, false)
            .expect("create replacement pipe while the first instance is open");
        crate::ipc_pipe_security::assert_current_user_pipe_security(&next, "replacement instance");
    }

    /// Round-trip over a real Windows named pipe: create a server instance,
    /// connect a client, send a request, and read the response.  The handler
    /// is the same generic `handle_connection` the Unix path uses.
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_named_pipe_round_trip() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::windows::named_pipe::ClientOptions;

        let pipe_name = unique_pipe_name("round-trip");
        let name = std::ffi::OsString::from(&pipe_name);
        let security =
            super::PipeSecurity::for_current_user().expect("build pipe security descriptor");
        let server = super::create_first_pipe_instance(&name, &security)
            .expect("create first pipe instance");

        let (ctl_tx, _cancel) = fake_engine();
        let (reload_tx, _reload_rx) = mpsc::channel::<dormant_core::reload::ReloadRequest>(8);
        let doctor = fake_doctor(ctl_tx.clone());
        let ds = fake_direct_switch(ctl_tx.clone());
        let wear_sampling = super::WearSamplingControls {
            sampler_registry: Arc::new(std::sync::RwLock::new(
                std::collections::BTreeMap::default(),
            )),
            selected_displays: std::sync::Arc::new(Vec::new),
            compositor_output: std::sync::Arc::new(|_| None),
            consent_gate: ConsentGate::default(),
        };

        let cancel = CancellationToken::new();
        let server_task = tokio::spawn(super::run_pipe(
            server,
            name,
            security,
            ctl_tx,
            dormant_core::reload::ReloadRequester::new(reload_tx),
            doctor,
            ds,
            cancel.clone(),
            wear_sampling,
        ));

        let mut client = ClientOptions::new()
            .open(&pipe_name)
            .expect("open named-pipe client");
        client
            .write_all(b"{\"req\":\"status\"}\n")
            .await
            .expect("write request over the pipe");
        let response: dormant_core::ipc_proto::IpcResponse = {
            let mut reader = BufReader::new(&mut client);
            let mut line = String::new();
            // Hang detector, not a latency budget: without the bound a handler
            // that stops responding parks this test until the harness timeout.
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                reader.read_line(&mut line),
            )
            .await
            .expect("handler must answer over the named pipe within 10s")
            .expect("read response over the pipe");
            serde_json::from_str(line.trim()).expect("response is valid JSON")
        };
        assert!(
            !response.ok,
            "a dropped engine must yield an error response over the named pipe"
        );

        let replacement = ClientOptions::new()
            .open(&pipe_name)
            .expect("open another client while the first client is connected");
        drop((replacement, client));

        let response = tokio::task::spawn_blocking(move || {
            dormantctl::client::send_request(
                std::path::Path::new(&pipe_name),
                &dormant_core::ipc_proto::IpcRequest::Status,
            )
        })
        .await
        .expect("client task joins")
        .expect("production client accepts the daemon pipe owner and gets a response");
        assert!(!response.ok, "the engine is still disconnected");

        cancel.cancel();
        server_task
            .await
            .expect("server task completes on disconnect");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_emergency_wake_named_pipe_round_trip() {
        use dormant_core::ipc_proto::IpcRequest;
        use dormant_core::rules::EmergencyWakeReport;
        use std::{path::Path, time::Duration};

        let pipe_name = unique_pipe_name("emergency-wake");
        let name = std::ffi::OsStr::new(&pipe_name);
        let security = super::PipeSecurity::for_current_user().expect("build pipe security");
        let server = super::create_first_pipe_instance(name, &security).expect("create test pipe");
        let (ctl_tx, mut ctl_rx) = mpsc::channel(8);
        let (reload_tx, _reload_rx) = mpsc::channel(8);
        let doctor = fake_doctor(ctl_tx.clone());
        let direct_switch = fake_direct_switch(ctl_tx.clone());
        let wear_sampling = super::WearSamplingControls {
            sampler_registry: Arc::new(std::sync::RwLock::new(
                std::collections::BTreeMap::default(),
            )),
            selected_displays: Arc::new(Vec::new),
            compositor_output: Arc::new(|_| None),
            consent_gate: ConsentGate::default(),
        };
        let cancel = CancellationToken::new();
        let server_task = tokio::spawn(super::run_pipe(
            server,
            name.to_os_string(),
            security,
            ctl_tx,
            dormant_core::reload::ReloadRequester::new(reload_tx),
            doctor,
            direct_switch,
            cancel.clone(),
            wear_sampling,
        ));
        let engine_task = tokio::spawn(async move {
            let Some(super::ControlMsg::EmergencyWake { reply }) = ctl_rx.recv().await else {
                panic!("daemon handler must dispatch EmergencyWake to the engine");
            };
            reply
                .send(EmergencyWakeReport {
                    operation_id: None,
                    generation: None,
                    paused: true,
                    displays: vec![],
                })
                .expect("daemon handler still waits for the report");
        });

        let response = tokio::time::timeout(
            Duration::from_secs(10),
            dormantctl::client::send_request_async(
                Path::new(&pipe_name),
                &IpcRequest::EmergencyWake,
            ),
        )
        .await
        .expect("emergency-wake named-pipe request must return")
        .expect("emergency-wake must reach the daemon over its named pipe");
        assert!(
            response.ok,
            "daemon rejected emergency-wake: {:?}",
            response.error
        );
        assert!(
            response
                .emergency_report
                .expect("daemon returns the report")
                .paused
        );

        engine_task.await.expect("engine task completes");
        cancel.cancel();
        server_task.await.expect("pipe listener stops");
    }

    /// The single-instance guarantee: a second `first_pipe_instance(true)`
    /// create on the same name must fail with `ERROR_ACCESS_DENIED` while the
    /// first instance is held.
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_second_first_pipe_instance_is_refused() {
        use tokio::net::windows::named_pipe::ServerOptions;

        let pipe_name = unique_pipe_name("single-instance");
        let _first = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe_name)
            .expect("first pipe instance is created");

        let second = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe_name);
        let error = second.expect_err("a second first-instance create must be refused");
        assert_eq!(
            error.raw_os_error(),
            Some(5),
            "the refusal must be ERROR_ACCESS_DENIED (5): {error}"
        );
    }

    /// The test above proves the OS primitive refuses a second first-instance.
    /// This one proves the PRODUCTION function translates that refusal into the
    /// operator-facing "already in use by a running daemon" message rather than
    /// leaking a raw OS error — the half most likely to break silently if the
    /// error-code check is ever edited.
    // `#[tokio::test]`, not `#[test]`: `ServerOptions::create` registers the
    // pipe handle with the Tokio reactor, so it panics with "there is no
    // reactor running" outside a runtime context.
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_second_daemon_gets_the_already_running_error() {
        let pipe_name = unique_pipe_name("already-running");
        let name = std::ffi::OsString::from(&pipe_name);
        let security =
            super::PipeSecurity::for_current_user().expect("build pipe security descriptor");

        let _first = super::create_first_pipe_instance(&name, &security)
            .expect("first daemon creates the pipe");

        let error = super::create_first_pipe_instance(&name, &security)
            .expect_err("a second daemon must be refused the pipe");
        let rendered = format!("{error}");
        assert!(
            rendered.contains("already in use by a running daemon"),
            "a second daemon must get the already-running message, got: {rendered}"
        );
        assert!(
            rendered.contains(&pipe_name),
            "the error must name the pipe so the operator can identify it, got: {rendered}"
        );
    }
}
