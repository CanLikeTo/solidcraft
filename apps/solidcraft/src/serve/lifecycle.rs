//! Single-owner hosted controller lifecycle, bounded command submission, cached immutable status,
//! autonomous worker/timer scheduling, and monotonic graceful shutdown (D02, D03, C03, C08 / M1/T03).

use std::collections::BTreeMap;
use std::fmt;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use solidcraft_engine::Session;
use solidcraft_remote_protocol::{IntentOutcome, ProofAction, ProofIntentReply, ProofIntentRequest, ProofSnapshot};
use solidcraft_ui_egui::hosted::{HostedController, HostedUiEffect};
use solidcraft_ui_egui::{HostedConfig, HostedWakeFn};
use solidcraft_ui_intent::{Effect, InstanceEpoch, Intent, ModuleId};

use super::signals::SignalGuard;
use super::workspace::{HostedWorkspace, WorkspaceError, WorkspaceLock};

/// Default monotonic graceful shutdown grace period (10 seconds).
pub const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
/// Default off-thread apply wait window for hosted dialog commits (matches desktop `APPLY_AT_ONCE`).
pub const DEFAULT_APPLY_OFF_THREAD_WAIT: Duration = Duration::from_millis(150);
/// Hard upper bound on simultaneously tracked coalesced timers in the owner loop.
pub const MAX_SCHEDULED_TIMERS: usize = 64;
/// Explicit stack size for the single hosted controller owner thread so `SolveApp` construction
/// and deep kernel evaluations never hit Rust's 2 MiB default child-thread stack limit on `x86_64`.
const OWNER_THREAD_STACK_SIZE: usize = 16 * 1024 * 1024;

/// Configuration for starting [`HostedRuntime`].
#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    pub listen: SocketAddr,
    pub workspace: PathBuf,
    pub shutdown_grace: Duration,
    pub apply_off_thread: Option<Duration>,
}

impl RuntimeConfig {
    pub fn new(listen: SocketAddr, workspace: PathBuf) -> Self {
        Self { listen, workspace, shutdown_grace: DEFAULT_SHUTDOWN_GRACE, apply_off_thread: Some(DEFAULT_APPLY_OFF_THREAD_WAIT) }
    }
}

/// Errors returned while starting [`HostedRuntime`].
#[derive(Debug)]
pub enum ServeError {
    NonLoopbackListen(SocketAddr),
    Workspace(WorkspaceError),
    ImportCacheConflict { active: PathBuf, requested: PathBuf },
    BindFailed { addr: SocketAddr, source: std::io::Error },
    EpochGenerationFailed,
    OwnerSpawnFailed(std::io::Error),
    OwnerInitFailed(String),
}

impl fmt::Display for ServeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonLoopbackListen(addr) => write!(f, "refusing non-loopback bind address `{addr}`"),
            Self::Workspace(err) => write!(f, "{err}"),
            Self::ImportCacheConflict { active, requested } => {
                write!(f, "import cache root is already fixed to `{}` for this process; cannot switch to `{}`", active.display(), requested.display())
            }
            Self::BindFailed { addr, source } => write!(f, "could not bind loopback listener `{addr}`: {source}"),
            Self::EpochGenerationFailed => write!(f, "could not generate random server_epoch identity"),
            Self::OwnerSpawnFailed(source) => write!(f, "could not spawn hosted controller owner thread: {source}"),
            Self::OwnerInitFailed(reason) => write!(f, "hosted controller initialization failed: {reason}"),
        }
    }
}

impl std::error::Error for ServeError {}

/// Lifecycle phase published through cached immutable [`HostedStatus`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifecyclePhase {
    Starting,
    Ready,
    Stopping,
    Stopped,
    ShutdownTimedOut,
}

/// Persistence capability truthfully advertised at the current milestone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PersistenceCapability {
    /// M1/T03: document state lives in memory only; Save and recovery are owned by T11.
    InMemoryOnly,
}

/// Truthful persistence and recovery status published in [`HostedStatus`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersistenceStatus {
    pub capability: PersistenceCapability,
    pub recovery_available: bool,
    pub saved_revision: Option<u64>,
    pub has_unsaved_changes: bool,
}

/// Execution phase of an admitted mutable operation currently occupying the single active slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveOperationPhase {
    /// Executing synchronously on the single controller owner thread.
    OwnerRunning,
    /// Waiting on a tracked background computation worker (`Applying` / `PendingFeatureEdit`).
    BackgroundComputing,
}

/// Description of the currently admitted operation (distinguished from [`LastCompletedState`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveOperationStatus {
    pub operation_id: u64,
    pub label: String,
    pub phase: ActiveOperationPhase,
}

/// Last coherent completed controller state published alongside any active work.
#[derive(Clone, Debug, PartialEq)]
pub struct LastCompletedState {
    pub snapshot_id: u64,
    pub document_id: String,
    pub document_uid: u64,
    pub document_revision: u64,
    pub scene_id: u64,
    pub feature_count: usize,
    pub body_count: usize,
    pub total_volume_mm3: f64,
    pub active_tool_epoch: Option<u64>,
    pub can_undo: bool,
    pub can_redo: bool,
    pub last_outcome: Option<IntentOutcome>,
    pub status_message: Option<String>,
    pub error_message: Option<String>,
}

/// Immutable status snapshot readable at any time without blocking on the owner thread.
#[derive(Clone, Debug)]
pub struct HostedStatus {
    pub server_epoch: String,
    pub phase: LifecyclePhase,
    pub bound_addr: SocketAddr,
    pub http_transport_available: bool,
    pub cancel_running_operation: bool,
    pub admitting: bool,
    pub active_operation: Option<ActiveOperationStatus>,
    pub last_completed: LastCompletedState,
    pub persistence: PersistenceStatus,
    pub active_worker_count: usize,
    pub pending_timer_count: usize,
    pub timer_wakeups_processed: u64,
    pub worker_completions_processed: u64,
    pub last_snapshot: Option<Arc<ProofSnapshot>>,
}

/// Errors returned immediately when a submission is rejected before controller admission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubmitError {
    /// Another mutable operation occupies the single active slot; no edit backlog is queued.
    Busy { admitted: bool, active: ActiveOperationStatus },
    /// Shutdown has already started and new admission is closed.
    ShuttingDown { admitted: bool },
    /// The owner thread is no longer running.
    Stopped { admitted: bool },
}

impl fmt::Display for SubmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy { active, .. } => {
                write!(f, "busy (admitted: false): operation {} (`{}`) is already in progress", active.operation_id, active.label)
            }
            Self::ShuttingDown { .. } => write!(f, "shutting down (admitted: false): server is no longer admitting new work"),
            Self::Stopped { .. } => write!(f, "stopped (admitted: false): hosted controller owner is stopped"),
        }
    }
}

impl std::error::Error for SubmitError {}

/// Outcome of a clean graceful shutdown where active work settled and workers were reaped.
#[derive(Clone, Debug)]
pub struct ShutdownReport {
    pub server_epoch: String,
    pub final_status: Arc<HostedStatus>,
    pub discarded_idle_draft: bool,
    pub workers_reaped: usize,
}

/// Outcome when graceful shutdown's monotonic grace deadline expires while work is still active.
///
/// Retains full ownership of [`HostedRuntime`] — including the live owner thread and the exclusive
/// workspace lock — so in-process callers never falsely report stopped or release the lock while a
/// worker continues running. Never asserts cancellation, rollback, persistence, or recovery.
pub struct ShutdownTimedOut {
    pub runtime: HostedRuntime,
    pub status: Arc<HostedStatus>,
    pub elapsed: Duration,
}

impl fmt::Debug for ShutdownTimedOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShutdownTimedOut")
            .field("server_epoch", &self.status.server_epoch)
            .field("phase", &self.status.phase)
            .field("active_operation", &self.status.active_operation)
            .field("last_completed_revision", &self.status.last_completed.document_revision)
            .field("elapsed", &self.elapsed)
            .finish()
    }
}

impl ShutdownTimedOut {
    /// Continue waiting for the live runtime to settle after a timeout (for in-process recovery/tests).
    pub fn wait_until_stopped(self, extra_grace: Duration) -> Result<ShutdownReport, Box<ShutdownTimedOut>> {
        self.runtime.shutdown(extra_grace)
    }

    /// Truthful diagnostic summary preserving known completed state and making no false rollback,
    /// cancellation, or persistence claims.
    pub fn summary(&self) -> String {
        let active = match &self.status.active_operation {
            Some(op) => format!("operation {} (`{}`, {:?})", op.operation_id, op.label, op.phase),
            None => "controller owner shutdown".into(),
        };
        format!(
            "graceful shutdown timed out after {:.3}s with unsettled work ({active}); outcome of active work is unknown (not cancelled or rolled back); last completed revision={}; persistence=in_memory_only (unsaved={})",
            self.elapsed.as_secs_f64(),
            self.status.last_completed.document_revision,
            self.status.persistence.has_unsaved_changes,
        )
    }
}

/// Key identifying a coalesced timer in the bounded owner timer table.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TimerKey {
    /// `Effect::WakeAfter` bound to a `ui-intent` module instance.
    UiModule { module: ModuleId, instance_module: String, instance_id: u64 },
    /// Tool-scoped wakeup bound to an open dialog's `InstanceEpoch`.
    ToolInstance { instance: u64 },
}

impl TimerKey {
    fn ui_module(module: ModuleId, instance: &InstanceEpoch) -> Self {
        Self::UiModule { module, instance_module: instance.module.clone(), instance_id: instance.instance }
    }
}

/// Bounded coalescing timer scheduler driven on the controller owner thread (no per-timer threads).
#[derive(Debug, Default)]
pub(super) struct TimerQueue {
    timers: BTreeMap<TimerKey, Instant>,
}

impl TimerQueue {
    pub(super) fn schedule(&mut self, key: TimerKey, deadline: Instant) -> bool {
        if let Some(existing) = self.timers.get_mut(&key) {
            if deadline < *existing {
                *existing = deadline;
            }
            return true;
        }
        if self.timers.len() >= MAX_SCHEDULED_TIMERS {
            log::warn!("serve: bounded timer table full ({MAX_SCHEDULED_TIMERS}); dropping timer {key:?}");
            return false;
        }
        self.timers.insert(key, deadline);
        true
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.timers.values().copied().min()
    }

    fn take_due(&mut self, now: Instant) -> Vec<TimerKey> {
        let due: Vec<TimerKey> = self.timers.iter().filter(|&(_, &d)| d <= now).map(|(k, _)| k.clone()).collect();
        for key in &due {
            self.timers.remove(key);
        }
        due
    }

    fn retire_stale(&mut self, controller: &HostedController) {
        let active_tool = controller.active_tool_epoch();
        self.timers.retain(|key, _| match key {
            TimerKey::ToolInstance { instance } => active_tool == Some(*instance),
            TimerKey::UiModule { module, instance_module, instance_id } => {
                controller.module_instance(module).is_some_and(|current| current.module == *instance_module && current.instance == *instance_id)
            }
        });
    }

    fn clear(&mut self) {
        self.timers.clear();
    }

    fn len(&self) -> usize {
        self.timers.len()
    }
}

enum CommandPayload {
    ProofAction {
        request: ProofIntentRequest,
        reply: mpsc::SyncSender<ProofIntentReply>,
    },
    UiModuleIntent {
        intent: Intent,
        reply: mpsc::SyncSender<Result<Vec<HostedUiEffect>, String>>,
    },
    #[cfg(test)]
    OwnerProbe {
        task: Box<dyn FnOnce(&mut HostedController, &mut TimerQueue) + Send + 'static>,
        reply: mpsc::SyncSender<()>,
    },
}

struct OwnerCommand {
    operation_id: u64,
    label: String,
    payload: CommandPayload,
}

struct ControlState {
    admitting: bool,
    shutdown_requested: bool,
    in_flight: Option<ActiveOperationStatus>,
    next_operation_id: u64,
    pending_command: Option<OwnerCommand>,
    worker_woke: bool,
    owner_exited: bool,
    shutdown_report: Option<ShutdownReport>,
}

struct SharedControl {
    state: Mutex<ControlState>,
    /// Exclusively waited on by the single controller owner thread so command/worker notifications
    /// can never be consumed by a competing shutdown supervisor waiter.
    owner_wake: Condvar,
    /// Exclusively waited on by [`HostedRuntime::wait_for_shutdown_request`] supervisors.
    shutdown_requested_cv: Condvar,
    /// Notified once the owner thread finishes shutting down and exits.
    shutdown_done: Condvar,
    status: RwLock<Arc<HostedStatus>>,
}

impl SharedControl {
    fn read_status(&self) -> Arc<HostedStatus> {
        let guard = self.status.read().unwrap_or_else(|e| e.into_inner());
        Arc::clone(&guard)
    }

    fn publish_status(&self, next: HostedStatus) {
        let mut guard = self.status.write().unwrap_or_else(|e| e.into_inner());
        *guard = Arc::new(next);
    }

    fn update_status(&self, mutate: impl FnOnce(&mut HostedStatus)) {
        let mut guard = self.status.write().unwrap_or_else(|e| e.into_inner());
        let mut updated = (**guard).clone();
        mutate(&mut updated);
        *guard = Arc::new(updated);
    }
}

/// Small, cloneable handle to the single-owner hosted runtime for T04 HTTP handlers and tests.
///
/// Mutable `SolveApp` / `HostedController` state never leaves the owner thread.
#[derive(Clone)]
pub struct HostedHandle {
    shared: Arc<SharedControl>,
}

impl HostedHandle {
    /// Non-blocking read of the latest cached immutable [`HostedStatus`].
    ///
    /// Clones an already published `Arc<HostedStatus>` without waiting in the owner command queue,
    /// generating snapshots, or meshing geometry.
    pub fn status(&self) -> Arc<HostedStatus> {
        self.shared.read_status()
    }

    /// Submit one typed controller action through the single-operation admission boundary.
    ///
    /// Rejects immediately with [`SubmitError::Busy`] (`admitted: false`) if another mutable
    /// operation is active (on the owner thread or in a background worker), or
    /// [`SubmitError::ShuttingDown`] (`admitted: false`) once shutdown begins.
    pub fn submit_action(&self, request: ProofIntentRequest) -> Result<ProofIntentReply, SubmitError> {
        let label = proof_action_label(&request.action);
        let (tx, rx) = mpsc::sync_channel(1);
        self.admit_command(label, CommandPayload::ProofAction { request, reply: tx })?;
        rx.recv().map_err(|_| SubmitError::Stopped { admitted: false })
    }

    /// Submit a `ui-intent` module intent to `ui_runtime` on the owner thread and return any
    /// emitted effects (including `Effect::WakeAfter`, which is also armed in the owner timer queue).
    pub fn submit_ui_intent(&self, intent: Intent) -> Result<Result<Vec<HostedUiEffect>, String>, SubmitError> {
        let label = format!("ui_intent:{}", intent.node);
        let (tx, rx) = mpsc::sync_channel(1);
        self.admit_command(label, CommandPayload::UiModuleIntent { intent, reply: tx })?;
        rx.recv().map_err(|_| SubmitError::Stopped { admitted: false })
    }

    /// Immediately close new admission, publish [`LifecyclePhase::Stopping`] through cached status,
    /// and wake the owner loop to settle active work and exit cleanly.
    ///
    /// Safe to invoke from signal handlers or external supervisors even while the owner thread is
    /// busy in a long synchronous operation.
    pub fn request_shutdown(&self) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.admitting = false;
        st.shutdown_requested = true;
        let already_exited = st.owner_exited;
        drop(st);
        if !already_exited {
            self.shared.update_status(|status| {
                if !matches!(status.phase, LifecyclePhase::Stopped | LifecyclePhase::ShutdownTimedOut) {
                    status.phase = LifecyclePhase::Stopping;
                }
                status.admitting = false;
            });
        }
        self.shared.owner_wake.notify_all();
        self.shared.shutdown_requested_cv.notify_all();
    }

    /// Whether shutdown has been requested.
    pub fn is_shutdown_requested(&self) -> bool {
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner()).shutdown_requested
    }

    fn admit_command(&self, label: String, payload: CommandPayload) -> Result<u64, SubmitError> {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.owner_exited {
            return Err(SubmitError::Stopped { admitted: false });
        }
        if !st.admitting || st.shutdown_requested {
            return Err(SubmitError::ShuttingDown { admitted: false });
        }
        if let Some(active) = st.in_flight.clone() {
            return Err(SubmitError::Busy { admitted: false, active });
        }
        if st.pending_command.is_some() {
            return Err(SubmitError::Busy {
                admitted: false,
                active: ActiveOperationStatus {
                    operation_id: st.next_operation_id,
                    label: "pending".into(),
                    phase: ActiveOperationPhase::OwnerRunning,
                },
            });
        }
        st.next_operation_id = st.next_operation_id.saturating_add(1);
        let operation_id = st.next_operation_id;
        let active = ActiveOperationStatus { operation_id, label: label.clone(), phase: ActiveOperationPhase::OwnerRunning };
        st.in_flight = Some(active.clone());
        st.pending_command = Some(OwnerCommand { operation_id, label, payload });
        drop(st);

        self.shared.update_status(|status| {
            status.active_operation = Some(active);
        });
        self.shared.owner_wake.notify_one();
        Ok(operation_id)
    }

    #[cfg(test)]
    pub(super) fn submit_owner_probe(
        &self,
        label: impl Into<String>,
        task: impl FnOnce(&mut HostedController, &mut TimerQueue) + Send + 'static,
    ) -> Result<(), SubmitError> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.admit_command(label.into(), CommandPayload::OwnerProbe { task: Box::new(task), reply: tx })?;
        rx.recv().map_err(|_| SubmitError::Stopped { admitted: false })
    }
}

/// Running native hosted server lifecycle foundation.
///
/// Owns the exclusive workspace lock, bound loopback listener (ready to hand to T04 without
/// close-and-rebind), optional signal supervision guard, and single controller owner thread.
pub struct HostedRuntime {
    workspace: HostedWorkspace,
    listener: Option<TcpListener>,
    bound_addr: SocketAddr,
    server_epoch: String,
    shutdown_grace: Duration,
    handle: HostedHandle,
    shared: Arc<SharedControl>,
    owner_thread: Option<JoinHandle<()>>,
    signals: Option<SignalGuard>,
}

impl HostedRuntime {
    /// Start the hosted runtime: validate/lock workspace, pin import cache, initialize minimal
    /// native kernel/UI tables, bind loopback listener, construct the hosted controller on its
    /// owner thread, and publish the initial cached status before returning.
    pub fn start(config: RuntimeConfig) -> Result<Self, ServeError> {
        if !config.listen.ip().is_loopback() {
            return Err(ServeError::NonLoopbackListen(config.listen));
        }

        // 1. Create/validate workspace, acquire exclusive process lock, and build PathScope.
        let workspace = HostedWorkspace::acquire(&config.workspace).map_err(ServeError::Workspace)?;

        // 2. Pin the workspace-scoped import cache BEFORE any import store or controller init.
        let import_cache_dir = workspace.import_cache_dir().to_path_buf();
        if let Err(active) = solidcraft_engine::try_use_import_cache_dir(import_cache_dir.clone()) {
            return Err(ServeError::ImportCacheConflict { active, requested: import_cache_dir });
        }

        // 3. Explicit minimal native kernel & table initialization (no desktop bootstrap, no
        //    ambient settings, no plugin compile cache, no slicer cleanup, no watchdog, no GPU).
        init_hosted_native_tables(&workspace);

        // 4. Bind the loopback listener directly and retain it for T04 without close-and-rebind.
        let listener = TcpListener::bind(config.listen).map_err(|source| ServeError::BindFailed { addr: config.listen, source })?;
        let bound_addr = listener.local_addr().map_err(|source| ServeError::BindFailed { addr: config.listen, source })?;

        // 5. Generate a fresh random server_epoch for this runtime incarnation.
        let server_epoch = solidcraft_control::server::new_token().ok_or(ServeError::EpochGenerationFailed)?;

        let initial_status = HostedStatus {
            server_epoch: server_epoch.clone(),
            phase: LifecyclePhase::Starting,
            bound_addr,
            http_transport_available: false,
            cancel_running_operation: false,
            admitting: false,
            active_operation: None,
            last_completed: LastCompletedState {
                snapshot_id: 0,
                document_id: String::new(),
                document_uid: 0,
                document_revision: 0,
                scene_id: 0,
                feature_count: 0,
                body_count: 0,
                total_volume_mm3: 0.0,
                active_tool_epoch: None,
                can_undo: false,
                can_redo: false,
                last_outcome: None,
                status_message: None,
                error_message: None,
            },
            persistence: PersistenceStatus {
                capability: PersistenceCapability::InMemoryOnly,
                recovery_available: false,
                saved_revision: None,
                has_unsaved_changes: false,
            },
            active_worker_count: 0,
            pending_timer_count: 0,
            timer_wakeups_processed: 0,
            worker_completions_processed: 0,
            last_snapshot: None,
        };

        let shared = Arc::new(SharedControl {
            state: Mutex::new(ControlState {
                admitting: false,
                shutdown_requested: false,
                in_flight: None,
                next_operation_id: 0,
                pending_command: None,
                worker_woke: false,
                owner_exited: false,
                shutdown_report: None,
            }),
            owner_wake: Condvar::new(),
            shutdown_requested_cv: Condvar::new(),
            shutdown_done: Condvar::new(),
            status: RwLock::new(Arc::new(initial_status)),
        });

        // 6. Spawn the single controller owner thread; `SolveApp` is constructed and owned there,
        //    and the owner thread co-owns the workspace lock so dropping a timed-out runtime never
        //    releases the lock while live work or the owner thread continues running.
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let owner_shared = Arc::clone(&shared);
        let path_scope = workspace.path_scope();
        let owner_lock = workspace.lock_arc();
        let owner_epoch = server_epoch.clone();
        let owner_apply_off_thread = config.apply_off_thread;
        let owner_thread = std::thread::Builder::new()
            .name("solidcraft-hosted-owner".into())
            .stack_size(OWNER_THREAD_STACK_SIZE)
            .spawn(move || {
                solidcraft_engine::io::vfs::scoped(Some(path_scope), || {
                    run_owner_loop(owner_shared, owner_epoch, bound_addr, import_cache_dir, owner_apply_off_thread, owner_lock, init_tx);
                });
            })
            .map_err(ServeError::OwnerSpawnFailed)?;

        match init_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(reason)) => {
                let _ = owner_thread.join();
                return Err(ServeError::OwnerInitFailed(reason));
            }
            Err(_) => {
                let _ = owner_thread.join();
                return Err(ServeError::OwnerInitFailed("hosted owner thread exited before publishing initial status".into()));
            }
        }

        let handle = HostedHandle { shared: Arc::clone(&shared) };
        Ok(Self {
            workspace,
            listener: Some(listener),
            bound_addr,
            server_epoch,
            shutdown_grace: config.shutdown_grace,
            handle,
            shared,
            owner_thread: Some(owner_thread),
            signals: None,
        })
    }

    /// Attach a [`SignalGuard`] owned by this runtime so clean shutdown stops and joins it before
    /// releasing the workspace lock.
    pub fn attach_signals(&mut self, signals: SignalGuard) {
        self.signals = Some(signals);
    }

    pub fn handle(&self) -> HostedHandle {
        self.handle.clone()
    }

    pub fn status(&self) -> Arc<HostedStatus> {
        self.handle.status()
    }

    pub fn bound_addr(&self) -> SocketAddr {
        self.bound_addr
    }

    pub fn server_epoch(&self) -> &str {
        &self.server_epoch
    }

    pub fn workspace_root(&self) -> &Path {
        self.workspace.root()
    }

    pub fn workspace_lock_path(&self) -> &Path {
        self.workspace.lock_path()
    }

    pub fn import_cache_dir(&self) -> &Path {
        self.workspace.import_cache_dir()
    }

    pub fn is_reserved_internal_path(&self, path: &Path) -> bool {
        self.workspace.is_reserved_internal_path(path)
    }

    /// Hand the already-bound loopback [`TcpListener`] directly to T04's HTTP transport without
    /// closing and rebinding the port.
    pub fn take_listener(&mut self) -> Option<TcpListener> {
        self.listener.take()
    }

    /// Block until shutdown has been requested (e.g. via signal handler or `handle.request_shutdown()`).
    pub fn wait_for_shutdown_request(&self) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        while !st.shutdown_requested && !st.owner_exited {
            st = self.shared.shutdown_requested_cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Perform graceful shutdown supervised by an external monotonic deadline.
    ///
    /// Stops admission immediately, waits up to `grace` for active controller/worker computations
    /// to settle without signalling `progress.cancel()`, joins owner/worker/signal threads, and
    /// releases the workspace lock last. If `grace` expires with active work still running, retains
    /// full ownership of `self` (and its workspace lock) inside [`ShutdownTimedOut`].
    pub fn shutdown(mut self, grace: Duration) -> Result<ShutdownReport, Box<ShutdownTimedOut>> {
        let started = Instant::now();
        let deadline = started + grace;
        self.handle.request_shutdown();

        let settled = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if st.owner_exited {
                    break true;
                }
                let now = Instant::now();
                if now >= deadline {
                    break false;
                }
                let wait = deadline.saturating_duration_since(now);
                let (next_st, wait_res) = self.shared.shutdown_done.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner());
                st = next_st;
                if st.owner_exited {
                    break true;
                }
                if wait_res.timed_out() && Instant::now() >= deadline {
                    break false;
                }
            }
        };

        if !settled {
            self.shared.update_status(|status| {
                if status.phase != LifecyclePhase::Stopped {
                    status.phase = LifecyclePhase::ShutdownTimedOut;
                }
                status.admitting = false;
            });
            let status = self.handle.status();
            return Err(Box::new(ShutdownTimedOut { runtime: self, status, elapsed: started.elapsed() }));
        }

        // Clean settlement: join owner thread, stop signal handler, release listener, then drop workspace lock.
        if let Some(owner) = self.owner_thread.take() {
            let _ = owner.join();
        }
        if let Some(signals) = self.signals.take() {
            signals.stop();
        }
        let _ = self.listener.take();

        let report = self.shared.state.lock().unwrap_or_else(|e| e.into_inner()).shutdown_report.take().unwrap_or_else(|| ShutdownReport {
            server_epoch: self.server_epoch.clone(),
            final_status: self.handle.status(),
            discarded_idle_draft: false,
            workers_reaped: 0,
        });
        // `self.workspace` (and its exclusive lock) drops here, strictly AFTER owner, workers, and signals stopped.
        Ok(report)
    }
}

impl Drop for HostedRuntime {
    fn drop(&mut self) {
        if self.owner_thread.is_none() {
            if let Some(signals) = self.signals.take() {
                signals.stop();
            }
            return;
        }
        // If an external shutdown already timed out, avoid blocking Drop for a second full grace
        // window; check briefly whether the owner exited in the meantime.
        let already_timed_out = self.handle.status().phase == LifecyclePhase::ShutdownTimedOut;
        self.handle.request_shutdown();
        let wait_limit = if already_timed_out { Duration::ZERO } else { self.shutdown_grace };
        let deadline = Instant::now() + wait_limit;
        let settled = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if st.owner_exited {
                    break true;
                }
                let now = Instant::now();
                if now >= deadline {
                    break false;
                }
                let (next_st, _) =
                    self.shared.shutdown_done.wait_timeout(st, deadline.saturating_duration_since(now)).unwrap_or_else(|e| e.into_inner());
                st = next_st;
            }
        };
        if settled && let Some(owner) = self.owner_thread.take() {
            let _ = owner.join();
        }
        if let Some(signals) = self.signals.take() {
            signals.stop();
        }
    }
}

fn init_hosted_native_tables(workspace: &HostedWorkspace) {
    solidcraft_engine_app::install();
    solidcraft_engine::kernel::start();
    solidcraft_engine::kernel::rigor::follow_designs();
    solidcraft_cli::install_kernel();
    solidcraft_engine::io::vfs::scoped(Some(workspace.path_scope()), || {
        solidcraft_engine::use_step_import_store();
    });
    solidcraft_ui_egui::i18n::install();
    solidcraft_look::install_tables();
    solidcraft_ui_egui::workspace::install_tabs();
    solidcraft_ui_egui::navigation_slots::install();
}

fn run_owner_loop(
    shared: Arc<SharedControl>,
    server_epoch: String,
    bound_addr: SocketAddr,
    import_cache_dir: PathBuf,
    apply_off_thread: Option<Duration>,
    owner_lock: Arc<WorkspaceLock>,
    init_tx: mpsc::SyncSender<Result<(), String>>,
) {
    let wake_shared = Arc::clone(&shared);
    let wake: HostedWakeFn = Arc::new(move || {
        let mut st = wake_shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.worker_woke = true;
        wake_shared.owner_wake.notify_one();
    });

    let config = HostedConfig { apply_off_thread, import_cache_dir: Some(import_cache_dir), wake: Some(wake) };
    let mut controller = match HostedController::try_new(Session::default(), config) {
        Ok(controller) => controller,
        Err(reason) => {
            drop(owner_lock);
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.owner_exited = true;
            shared.shutdown_done.notify_all();
            shared.shutdown_requested_cv.notify_all();
            let _ = init_tx.send(Err(reason));
            return;
        }
    };

    let started = Instant::now();
    let mut timers = TimerQueue::default();
    let mut last_outcome: Option<IntentOutcome> = None;
    let mut timer_wakeups_processed: u64 = 0;
    let mut worker_completions_processed: u64 = 0;
    let mut total_workers_reaped: usize = 0;
    let mut polled_on_shutdown = false;

    let initial_snapshot = Arc::new(controller.snapshot());
    {
        let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.admitting = true;
        let phase = if st.shutdown_requested { LifecyclePhase::Stopping } else { LifecyclePhase::Ready };
        let admitting = !st.shutdown_requested;
        st.admitting = admitting;
        let status = build_status(
            &server_epoch,
            bound_addr,
            phase,
            admitting,
            None,
            &controller,
            &initial_snapshot,
            last_outcome.clone(),
            timers.len(),
            timer_wakeups_processed,
            worker_completions_processed,
        );
        shared.publish_status(status);
    }
    let _ = init_tx.send(Ok(()));

    loop {
        // 1. Check whether there is immediate work (pending command, worker notification, immediate
        //    `Applying::finished()` follow-up, due timer, or shutdown) before blocking.
        let mut command_to_run: Option<OwnerCommand> = None;
        let mut worker_triggered = false;
        let mut shutdown_requested;

        {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                shutdown_requested = st.shutdown_requested;
                if let Some(cmd) = st.pending_command.take() {
                    command_to_run = Some(cmd);
                    break;
                }
                if st.worker_woke {
                    st.worker_woke = false;
                    worker_triggered = true;
                    break;
                }
                if controller.needs_immediate_poll() {
                    worker_triggered = true;
                    break;
                }
                if shutdown_requested {
                    if !controller.is_busy() {
                        break;
                    }
                    if !polled_on_shutdown {
                        polled_on_shutdown = true;
                        worker_triggered = true;
                        break;
                    }
                }
                let now = Instant::now();
                if let Some(deadline) = timers.next_deadline() {
                    if deadline <= now {
                        break;
                    }
                    let wait = deadline.saturating_duration_since(now);
                    let (next_st, _) = shared.owner_wake.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner());
                    st = next_st;
                } else {
                    st = shared.owner_wake.wait(st).unwrap_or_else(|e| e.into_inner());
                }
            }
        }

        controller.set_monotonic_now_secs(started.elapsed().as_secs_f64());

        // 2. Execute admitted command if present.
        if let Some(cmd) = command_to_run {
            match cmd.payload {
                CommandPayload::ProofAction { request, reply } => {
                    let response = controller.handle_request(request);
                    last_outcome = Some(response.outcome.clone());
                    let latest_snapshot = Arc::new(response.snapshot.clone());
                    let effects = controller.step_ui_runtime();
                    schedule_ui_effects(&mut timers, &effects, Instant::now());
                    total_workers_reaped = total_workers_reaped.saturating_add(controller.reap_finished_workers());
                    timers.retire_stale(&controller);

                    let still_busy = controller.is_busy();
                    let (phase, admitting, active_op) = {
                        let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                        if still_busy {
                            let bg = ActiveOperationStatus {
                                operation_id: cmd.operation_id,
                                label: cmd.label.clone(),
                                phase: ActiveOperationPhase::BackgroundComputing,
                            };
                            st.in_flight = Some(bg.clone());
                            let phase = if st.shutdown_requested { LifecyclePhase::Stopping } else { LifecyclePhase::Ready };
                            (phase, st.admitting && !st.shutdown_requested, Some(bg))
                        } else {
                            st.in_flight = None;
                            let phase = if st.shutdown_requested { LifecyclePhase::Stopping } else { LifecyclePhase::Ready };
                            (phase, st.admitting && !st.shutdown_requested, None)
                        }
                    };
                    shared.publish_status(build_status(
                        &server_epoch,
                        bound_addr,
                        phase,
                        admitting,
                        active_op,
                        &controller,
                        &latest_snapshot,
                        last_outcome.clone(),
                        timers.len(),
                        timer_wakeups_processed,
                        worker_completions_processed,
                    ));
                    let _ = reply.send(response);
                }
                CommandPayload::UiModuleIntent { intent, reply } => {
                    let result = dispatch_ui_runtime_intent(&mut controller, intent);
                    if let Ok(ref effects) = result {
                        schedule_ui_effects(&mut timers, effects, Instant::now());
                    }
                    timers.retire_stale(&controller);
                    let latest_snapshot = Arc::new(controller.snapshot());

                    let (phase, admitting) = {
                        let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.in_flight = None;
                        let phase = if st.shutdown_requested { LifecyclePhase::Stopping } else { LifecyclePhase::Ready };
                        (phase, st.admitting && !st.shutdown_requested)
                    };
                    shared.publish_status(build_status(
                        &server_epoch,
                        bound_addr,
                        phase,
                        admitting,
                        None,
                        &controller,
                        &latest_snapshot,
                        last_outcome.clone(),
                        timers.len(),
                        timer_wakeups_processed,
                        worker_completions_processed,
                    ));
                    let _ = reply.send(result);
                }
                #[cfg(test)]
                CommandPayload::OwnerProbe { task, reply } => {
                    task(&mut controller, &mut timers);
                    timers.retire_stale(&controller);
                    let latest_snapshot = Arc::new(controller.snapshot());
                    let still_busy = controller.is_busy();
                    let (phase, admitting, active_op) = {
                        let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                        if still_busy {
                            let bg = ActiveOperationStatus {
                                operation_id: cmd.operation_id,
                                label: cmd.label.clone(),
                                phase: ActiveOperationPhase::BackgroundComputing,
                            };
                            st.in_flight = Some(bg.clone());
                            let phase = if st.shutdown_requested { LifecyclePhase::Stopping } else { LifecyclePhase::Ready };
                            (phase, st.admitting && !st.shutdown_requested, Some(bg))
                        } else {
                            st.in_flight = None;
                            let phase = if st.shutdown_requested { LifecyclePhase::Stopping } else { LifecyclePhase::Ready };
                            (phase, st.admitting && !st.shutdown_requested, None)
                        }
                    };
                    shared.publish_status(build_status(
                        &server_epoch,
                        bound_addr,
                        phase,
                        admitting,
                        active_op,
                        &controller,
                        &latest_snapshot,
                        last_outcome.clone(),
                        timers.len(),
                        timer_wakeups_processed,
                        worker_completions_processed,
                    ));
                    let _ = reply.send(());
                }
            }
        }

        // 3. Process background worker completions autonomously (no HTTP poll or manual Tick).
        if worker_triggered || controller.is_busy() {
            let step = controller.poll_background_work();
            total_workers_reaped = total_workers_reaped.saturating_add(step.reaped_workers);
            schedule_ui_effects(&mut timers, &step.ui_effects, Instant::now());
            timers.retire_stale(&controller);
            if step.state_changed || step.settled_outcome.is_some() || step.reaped_workers > 0 {
                if let Some(outcome) = step.settled_outcome {
                    last_outcome = Some(outcome);
                    worker_completions_processed = worker_completions_processed.saturating_add(1);
                }
                let latest_snapshot = Arc::new(controller.snapshot());
                let (phase, admitting, active_op) = {
                    let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                    if !step.still_busy {
                        st.in_flight = None;
                    }
                    let phase = if st.shutdown_requested { LifecyclePhase::Stopping } else { LifecyclePhase::Ready };
                    (phase, st.admitting && !st.shutdown_requested, st.in_flight.clone())
                };
                shared.publish_status(build_status(
                    &server_epoch,
                    bound_addr,
                    phase,
                    admitting,
                    active_op,
                    &controller,
                    &latest_snapshot,
                    last_outcome.clone(),
                    timers.len(),
                    timer_wakeups_processed,
                    worker_completions_processed,
                ));
            }
        }

        // 4. Process due timers autonomously (bounded coalescing table; retire stale tool/module timers).
        let due_timers = timers.take_due(Instant::now());
        if !due_timers.is_empty() {
            let mut fired_any = false;
            for key in due_timers {
                match key {
                    TimerKey::UiModule { module, instance_module, instance_id } => {
                        let expected = InstanceEpoch { module: instance_module, instance: instance_id };
                        if let Some(new_effects) = controller.refresh_ui_module_on_wakeup(&module, &expected) {
                            fired_any = true;
                            timer_wakeups_processed = timer_wakeups_processed.saturating_add(1);
                            schedule_ui_effects(&mut timers, &new_effects, Instant::now());
                        }
                    }
                    TimerKey::ToolInstance { instance } => {
                        if controller.active_tool_epoch() == Some(instance) {
                            fired_any = true;
                            timer_wakeups_processed = timer_wakeups_processed.saturating_add(1);
                            let step = controller.poll_background_work();
                            total_workers_reaped = total_workers_reaped.saturating_add(step.reaped_workers);
                            schedule_ui_effects(&mut timers, &step.ui_effects, Instant::now());
                            if let Some(outcome) = step.settled_outcome {
                                last_outcome = Some(outcome);
                                worker_completions_processed = worker_completions_processed.saturating_add(1);
                            }
                        }
                    }
                }
            }
            timers.retire_stale(&controller);
            if fired_any {
                let latest_snapshot = Arc::new(controller.snapshot());
                let (phase, admitting, active_op) = {
                    let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                    if !controller.is_busy() {
                        st.in_flight = None;
                    }
                    let phase = if st.shutdown_requested { LifecyclePhase::Stopping } else { LifecyclePhase::Ready };
                    (phase, st.admitting && !st.shutdown_requested, st.in_flight.clone())
                };
                shared.publish_status(build_status(
                    &server_epoch,
                    bound_addr,
                    phase,
                    admitting,
                    active_op,
                    &controller,
                    &latest_snapshot,
                    last_outcome.clone(),
                    timers.len(),
                    timer_wakeups_processed,
                    worker_completions_processed,
                ));
            }
        }

        // 5. Complete graceful shutdown once shutdown was requested and all admitted active work
        //    has settled (never signalling `progress.cancel()`).
        let can_exit = {
            let st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.shutdown_requested && st.pending_command.is_none() && !controller.is_busy()
        };
        if can_exit {
            timers.clear();
            let discarded_idle_draft = controller.discard_idle_draft_for_shutdown();
            total_workers_reaped = total_workers_reaped.saturating_add(controller.reap_finished_workers());
            let latest_snapshot = Arc::new(controller.snapshot());
            let final_status = Arc::new(build_status(
                &server_epoch,
                bound_addr,
                LifecyclePhase::Stopped,
                false,
                None,
                &controller,
                &latest_snapshot,
                last_outcome.clone(),
                0,
                timer_wakeups_processed,
                worker_completions_processed,
            ));
            // Drop controller (all workers already reaped) and release the owner's lock handle
            // before publishing `Stopped`. During normal `HostedRuntime::shutdown()`, the runtime
            // still holds its own `Arc<WorkspaceLock>` until owner/signals/listener finish; when a
            // timed-out runtime was already dropped, this releases the workspace lock strictly
            // after active work and controller teardown actually complete.
            drop(controller);
            drop(owner_lock);
            {
                let mut guard = shared.status.write().unwrap_or_else(|e| e.into_inner());
                *guard = Arc::clone(&final_status);
            }
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.admitting = false;
            st.in_flight = None;
            st.owner_exited = true;
            st.shutdown_report = Some(ShutdownReport { server_epoch, final_status, discarded_idle_draft, workers_reaped: total_workers_reaped });
            shared.shutdown_done.notify_all();
            shared.shutdown_requested_cv.notify_all();
            break;
        }
    }
}

fn dispatch_ui_runtime_intent(controller: &mut HostedController, intent: Intent) -> Result<Vec<HostedUiEffect>, String> {
    controller.post_ui_runtime_intent(intent)
}

fn schedule_ui_effects(timers: &mut TimerQueue, effects: &[HostedUiEffect], now: Instant) {
    for item in effects {
        if let Effect::WakeAfter { ms } = item.effect {
            let deadline = now + Duration::from_millis(ms);
            timers.schedule(TimerKey::ui_module(item.module.clone(), &item.instance), deadline);
        }
    }
}

fn proof_action_label(action: &ProofAction) -> String {
    match action {
        ProofAction::OpenTool { command } => format!("open_tool:{command}"),
        ProofAction::EditFeature { feature_id } => format!("edit_feature:{feature_id}"),
        ProofAction::Undo => "undo".into(),
        ProofAction::Redo => "redo".into(),
        ProofAction::Tick => "tick".into(),
        ProofAction::UiIntent { intent } => format!("ui_intent:{}", intent.node),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_status(
    server_epoch: &str,
    bound_addr: SocketAddr,
    phase: LifecyclePhase,
    admitting: bool,
    active_operation: Option<ActiveOperationStatus>,
    controller: &HostedController,
    snapshot: &Arc<ProofSnapshot>,
    last_outcome: Option<IntentOutcome>,
    pending_timer_count: usize,
    timer_wakeups_processed: u64,
    worker_completions_processed: u64,
) -> HostedStatus {
    HostedStatus {
        server_epoch: server_epoch.to_owned(),
        phase,
        bound_addr,
        http_transport_available: false,
        cancel_running_operation: false,
        admitting,
        active_operation,
        last_completed: LastCompletedState {
            snapshot_id: snapshot.snapshot_id,
            document_id: controller.document_id().to_owned(),
            document_uid: controller.document_uid(),
            document_revision: controller.document_revision(),
            scene_id: snapshot.scene.scene_id,
            feature_count: snapshot.feature_count,
            body_count: snapshot.body_count,
            total_volume_mm3: snapshot.total_volume_mm3,
            active_tool_epoch: controller.active_tool_epoch(),
            can_undo: snapshot.can_undo,
            can_redo: snapshot.can_redo,
            last_outcome,
            status_message: snapshot.status.clone(),
            error_message: snapshot.error.clone(),
        },
        persistence: PersistenceStatus {
            capability: PersistenceCapability::InMemoryOnly,
            recovery_available: false,
            saved_revision: None,
            has_unsaved_changes: controller.has_unsaved_changes(),
        },
        active_worker_count: controller.active_worker_count(),
        pending_timer_count,
        timer_wakeups_processed,
        worker_completions_processed,
        last_snapshot: Some(Arc::clone(snapshot)),
    }
}
